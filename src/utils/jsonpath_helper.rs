#![forbid(unsafe_code)]

use std::borrow::Cow;
use std::cmp::Ordering;
use std::fmt;
use std::sync::Arc;

use serde_json::{Map, Value};

use crate::utils::model_utils::{python_repr, python_repr_str};
use crate::utils::py_json;

pub const JSONPATH_NG_INSTALL_HINT: &str = "jsonpath_ng is not installed. Install the API extras to enable JSONPath tooling: pip install 'testzeus-hercules[api]' (provides jsonpath-ng).";

#[derive(Debug, Clone)]
pub enum JsonPathError {
    /// `JsonPathParserError`.
    Parse(String),
    /// `JsonPathLexerError`.
    Lexer(String),
    /// A runtime exception from evaluation (`class` is the Python class
    /// name, e.g. `KeyError`).
    Runtime { class: String, message: String },
}

impl fmt::Display for JsonPathError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            JsonPathError::Parse(msg) => write!(f, "JsonPathParserError: {}", msg),
            JsonPathError::Lexer(msg) => write!(f, "JsonPathLexerError: {}", msg),
            JsonPathError::Runtime { class, message } => write!(f, "{}: {}", class, message),
        }
    }
}

impl std::error::Error for JsonPathError {}

fn runtime_err(class: &str, message: impl Into<String>) -> JsonPathError {
    JsonPathError::Runtime {
        class: class.to_string(),
        message: message.into(),
    }
}

// ---------------------------------------------------------------------------
// JSONPath AST (jsonpath_ng node model)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub(crate) enum Node {
    Root,
    This,
    Parent,
    /// `*` / `[*]` — every child of an object or array (jsonpath_ng >= 1.8).
    Wildcard,
    Fields(Vec<String>),
    Index(i64),
    /// Comma-separated numeric index union, upstream `Index(*indices)`
    /// (order preserved, duplicates kept, OOB skipped).
    Indices(Vec<i64>),
    Slice {
        start: Option<i64>,
        end: Option<i64>,
        step: Option<i64>,
    },
    Child(Box<Node>, Box<Node>),
    Descendants(Box<Node>, Box<Node>),
    Union(Box<Node>, Box<Node>),
    Intersect(Box<Node>, Box<Node>),
    Where {
        left: Box<Node>,
        right: Box<Node>,
        negated: bool,
    },
    Filter(Vec<ExprNode>),
    Operation {
        left: Operand,
        op: OpKind,
        right: Operand,
    },
    Len,
    Keys,
    Path,
    SortedThis(Vec<(Box<Node>, bool)>),
    Split {
        chars: String,
        segment: String,
        max_split: i64,
        method: String,
    },
    Str,
    Sub {
        expr: String,
        repl: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OpKind {
    Add,
    Sub,
    Mul,
}

impl OpKind {
    fn symbol(self) -> &'static str {
        match self {
            OpKind::Add => "+",
            OpKind::Sub => "-",
            OpKind::Mul => "*",
        }
    }
}

/// Operand of an arithmetic `Operation`: a JSONPath or a literal scalar
/// (NUMBER int / FLOAT float / ID string; single-field `Fields` targets are
/// converted to their string by the parser, exactly like upstream).
#[derive(Debug, Clone)]
pub(crate) enum Operand {
    Path(Box<Node>),
    Scalar(Value),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FilterOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    RegexMatch,
    /// The 1.16 negation expression `!query`.
    Not,
}

impl FilterOp {
    fn parse(s: &str) -> FilterOp {
        match s {
            "=" | "==" => FilterOp::Eq,
            "!=" => FilterOp::Ne,
            "<" => FilterOp::Lt,
            "<=" => FilterOp::Le,
            ">" => FilterOp::Gt,
            ">=" => FilterOp::Ge,
            "=~" => FilterOp::RegexMatch,
            _ => FilterOp::Eq,
        }
    }

    fn symbol(self) -> &'static str {
        match self {
            FilterOp::Eq => "==",
            FilterOp::Ne => "!=",
            FilterOp::Lt => "<",
            FilterOp::Le => "<=",
            FilterOp::Gt => ">",
            FilterOp::Ge => ">=",
            FilterOp::RegexMatch => "=~",
            FilterOp::Not => "!",
        }
    }

    /// `EQUALITY_ONLY_OPERATOR_MAP` — ordering comparisons over values that
    /// are not two numbers or two strings reduce to equality (RFC 9535).
    fn equality_only(self, equal: bool) -> bool {
        match self {
            FilterOp::Eq | FilterOp::Le | FilterOp::Ge => equal,
            FilterOp::Ne => !equal,
            FilterOp::Lt | FilterOp::Gt => false,
            _ => equal,
        }
    }
}

/// RHS of a filter comparison: a literal (`None` = the `null` literal) or a
/// singular query operand (`@.x` / `$.y`).
#[derive(Debug, Clone)]
enum ExprValue {
    Literal(Option<Value>),
    Query(Node),
}

/// One entry of a filter's expression list: an `Expression`, or the RFC 9535
/// boolean operators (flat operand lists, like `_BooleanOperation`).
#[derive(Debug, Clone)]
pub(crate) enum ExprNode {
    Expr(Expression),
    BoolOp {
        is_or: bool,
        operands: Vec<ExprNode>,
    },
}

#[derive(Debug, Clone)]
pub(crate) struct Expression {
    target: Node,
    op: Option<FilterOp>,
    value: Option<ExprValue>,
}

// ---------------------------------------------------------------------------
// DatumInContext equivalent (O(1) shared value & parent context)
// ---------------------------------------------------------------------------

/// Shared JSON value reference: borrows directly from the root document when
/// descending through immutable document nodes (zero upfront conversion and
/// zero deep clones), and shares synthesized values via `Arc<Value>`.
#[derive(Debug, Clone)]
enum ValRef<'a> {
    Borrowed(&'a Value),
    Owned(Arc<Value>),
}

impl<'a> ValRef<'a> {
    #[inline]
    fn as_value(&self) -> &Value {
        match self {
            ValRef::Borrowed(v) => v,
            ValRef::Owned(arc) => arc.as_ref(),
        }
    }

    #[inline]
    fn into_value(self) -> Value {
        match self {
            ValRef::Borrowed(v) => v.clone(),
            ValRef::Owned(arc) => Arc::try_unwrap(arc).unwrap_or_else(|a| (*a).clone()),
        }
    }
}

/// Compact path segment recorded on each `Datum` for `` `path` `` rendering.
#[derive(Debug, Clone)]
enum DatumPath<'a> {
    This,
    Root,
    Index(i64),
    Field(Cow<'a, str>),
    Len,
    Keys,
    Path,
}

impl<'a> DatumPath<'a> {
    fn render(&self) -> String {
        match self {
            DatumPath::This => "`this`".to_string(),
            DatumPath::Root => "$".to_string(),
            DatumPath::Index(i) => format!("[{}]", i),
            DatumPath::Field(f) => render_field(f),
            DatumPath::Len => "`len`".to_string(),
            DatumPath::Keys => "`keys`".to_string(),
            DatumPath::Path => "`path`".to_string(),
        }
    }
}

static NULL_VALUE: Value = Value::Null;

#[derive(Debug, Clone)]
struct Datum<'a> {
    value: ValRef<'a>,
    path: DatumPath<'a>,
    context: Option<Arc<Datum<'a>>>,
}

impl<'a> Drop for Datum<'a> {
    fn drop(&mut self) {
        // Iterative drop avoids stack recursion on deep parent chains.
        let mut cur = self.context.take();
        while let Some(arc) = cur {
            match Arc::try_unwrap(arc) {
                Ok(mut inner) => {
                    cur = inner.context.take();
                }
                Err(_) => break,
            }
        }
    }
}

impl<'a> Datum<'a> {
    #[inline]
    fn take_value(&mut self) -> Value {
        let taken = std::mem::replace(&mut self.value, ValRef::Borrowed(&NULL_VALUE));
        taken.into_value()
    }
    #[inline]
    fn wrap_ref(value: &'a Value) -> Self {
        Datum {
            value: ValRef::Borrowed(value),
            path: DatumPath::This,
            context: None,
        }
    }

    #[inline]
    fn wrap_owned(value: Value) -> Self {
        Datum {
            value: ValRef::Owned(Arc::new(value)),
            path: DatumPath::This,
            context: None,
        }
    }

    #[inline]
    fn with_path(
        value: ValRef<'a>,
        path: DatumPath<'a>,
        context: Option<Arc<Datum<'a>>>,
    ) -> Self {
        Datum {
            value,
            path,
            context,
        }
    }

    #[inline]
    fn array_len(&self) -> Option<usize> {
        match self.value.as_value() {
            Value::Array(items) => Some(items.len()),
            _ => None,
        }
    }

    #[inline]
    fn child_index(&self, idx: usize) -> Option<ValRef<'a>> {
        match &self.value {
            ValRef::Borrowed(Value::Array(items)) => items.get(idx).map(ValRef::Borrowed),
            ValRef::Owned(arc) => match arc.as_ref() {
                Value::Array(items) => items
                    .get(idx)
                    .map(|v| ValRef::Owned(Arc::new(v.clone()))),
                _ => None,
            },
            _ => None,
        }
    }

    #[inline]
    fn child_field(&self, key: &str) -> Option<ValRef<'a>> {
        match &self.value {
            ValRef::Borrowed(Value::Object(map)) => map.get(key).map(ValRef::Borrowed),
            ValRef::Owned(arc) => match arc.as_ref() {
                Value::Object(map) => map
                    .get(key)
                    .map(|v| ValRef::Owned(Arc::new(v.clone()))),
                _ => None,
            },
            _ => None,
        }
    }
}

#[inline]
fn resolve_array_index(len: usize, index: i64) -> Option<usize> {
    let len_i64 = len as i64;
    if len_i64 > 0 && index >= -len_i64 && index < len_i64 {
        let j = if index < 0 {
            (len_i64 + index) as usize
        } else {
            index as usize
        };
        Some(j)
    } else {
        None
    }
}

/// Visit every immediate child of an array or object in order without deep-cloning
/// values or ancestor contexts.
fn for_each_child_datum<'a>(
    datum: &Arc<Datum<'a>>,
    mut f: impl FnMut(Arc<Datum<'a>>) -> Result<(), JsonPathError>,
) -> Result<(), JsonPathError> {
    match &datum.value {
        ValRef::Borrowed(Value::Array(items)) => {
            for (i, child) in items.iter().enumerate() {
                f(Arc::new(Datum::with_path(
                    ValRef::Borrowed(child),
                    DatumPath::Index(i as i64),
                    Some(Arc::clone(datum)),
                )))?;
            }
        }
        ValRef::Borrowed(Value::Object(map)) => {
            for (key, value) in map {
                f(Arc::new(Datum::with_path(
                    ValRef::Borrowed(value),
                    DatumPath::Field(Cow::Borrowed(key.as_str())),
                    Some(Arc::clone(datum)),
                )))?;
            }
        }
        ValRef::Owned(arc) => match arc.as_ref() {
            Value::Array(items) => {
                for (i, child) in items.iter().enumerate() {
                    f(Arc::new(Datum::with_path(
                        ValRef::Owned(Arc::new(child.clone())),
                        DatumPath::Index(i as i64),
                        Some(Arc::clone(datum)),
                    )))?;
                }
            }
            Value::Object(map) => {
                for (key, value) in map {
                    f(Arc::new(Datum::with_path(
                        ValRef::Owned(Arc::new(value.clone())),
                        DatumPath::Field(Cow::Owned(key.clone())),
                        Some(Arc::clone(datum)),
                    )))?;
                }
            }
            _ => {}
        },
        _ => {}
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// find() implementations — 1:1 with jsonpath_ng 1.16.0
// ---------------------------------------------------------------------------

fn find_node<'a>(node: &Node, datum: &Arc<Datum<'a>>) -> Result<Vec<Arc<Datum<'a>>>, JsonPathError> {
    match node {
        Node::Root => {
            let mut cur = datum;
            while let Some(ctx) = &cur.context {
                cur = ctx;
            }
            if matches!(cur.path, DatumPath::Root) {
                Ok(vec![Arc::clone(cur)])
            } else {
                Ok(vec![Arc::new(Datum::with_path(
                    cur.value.clone(),
                    DatumPath::Root,
                    None,
                ))])
            }
        }
        Node::This => Ok(vec![Arc::clone(datum)]),
        Node::Parent => {
            // 1.16 asserts a context exists; a bare datum raises AssertionError.
            match &datum.context {
                Some(ctx) => Ok(vec![Arc::clone(ctx)]),
                None => Err(runtime_err(
                    "AssertionError",
                    "Parent.find requires a context datum",
                )),
            }
        }
        Node::Wildcard => {
            // Every child of an object or array; nothing from a scalar.
            let mut out = Vec::new();
            for_each_child_datum(datum, |child| {
                out.push(child);
                Ok(())
            })?;
            Ok(out)
        }
        Node::Fields(fields) => {
            let mut out = Vec::new();
            if datum.value.as_value().is_object() {
                for field in fields {
                    if let Some(v) = datum.child_field(field) {
                        out.push(Arc::new(Datum::with_path(
                            v,
                            DatumPath::Field(Cow::Owned(field.clone())),
                            Some(Arc::clone(datum)),
                        )));
                    }
                }
            }
            // Non-dict values match nothing (upstream AttributeError caught).
            Ok(out)
        }
        Node::Index(index) => {
            // Integer indices only apply to arrays; invalid indices match
            // nothing (negative indices wrap within range).
            if let Some(len) = datum.array_len() {
                if let Some(j) = resolve_array_index(len, *index) {
                    if let Some(v) = datum.child_index(j) {
                        return Ok(vec![Arc::new(Datum::with_path(
                            v,
                            DatumPath::Index(*index),
                            Some(Arc::clone(datum)),
                        ))]);
                    }
                }
            }
            Ok(vec![])
        }
        Node::Indices(indices) => {
            // Upstream Index(*indices): iterate in written order, duplicates
            // kept, out-of-range indices skipped.
            let mut out = Vec::new();
            if let Some(len) = datum.array_len() {
                for index in indices {
                    if let Some(j) = resolve_array_index(len, *index) {
                        if let Some(v) = datum.child_index(j) {
                            out.push(Arc::new(Datum::with_path(
                                v,
                                DatumPath::Index(*index),
                                Some(Arc::clone(datum)),
                            )));
                        }
                    }
                }
            }
            Ok(out)
        }
        Node::Slice { start, end, step } => {
            if *step == Some(0) {
                return Ok(vec![]);
            }
            let Some(len) = datum.array_len() else {
                return Ok(vec![]);
            };
            let idxs = python_slice_indices(&len, *start, *end, *step)?;
            let mut out = Vec::with_capacity(idxs.len());
            for i in idxs {
                if let Some(v) = datum.child_index(i) {
                    out.push(Arc::new(Datum::with_path(
                        v,
                        DatumPath::Index(i as i64),
                        Some(Arc::clone(datum)),
                    )));
                }
            }
            Ok(out)
        }
        Node::Child(left, right) => {
            let mut out = Vec::new();
            for subdata in find_node(left, datum)? {
                out.extend(find_node(right, &subdata)?);
            }
            Ok(out)
        }
        Node::Descendants(left, right) => {
            let left_matches = find_node(left, datum)?;
            let mut out = Vec::new();
            for m in left_matches {
                find_descendants_recursively(&mut out, right, &m)?;
            }
            Ok(out)
        }
        Node::Union(left, right) => {
            let mut out = find_node(left, datum)?;
            out.extend(find_node(right, datum)?);
            Ok(out)
        }
        Node::Intersect(_, _) => Err(runtime_err(
            "NotImplementedError",
            "",
        )),
        Node::Where {
            left,
            right,
            negated,
        } => {
            let mut out = Vec::new();
            for subdata in find_node(left, datum)? {
                let has = !find_node(right, &subdata)?.is_empty();
                if has != *negated {
                    out.push(subdata);
                }
            }
            Ok(out)
        }
        Node::Filter(expressions) => find_filter(expressions, datum),
        Node::Operation { left, op, right } => find_operation(left, *op, right, datum),
        Node::Len => match datum.value.as_value() {
            Value::Array(a) => Ok(vec![Arc::new(Datum::with_path(
                ValRef::Owned(Arc::new(Value::from(a.len() as i64))),
                DatumPath::Len,
                None,
            ))]),
            Value::Object(o) => Ok(vec![Arc::new(Datum::with_path(
                ValRef::Owned(Arc::new(Value::from(o.len() as i64))),
                DatumPath::Len,
                None,
            ))]),
            Value::String(s) => Ok(vec![Arc::new(Datum::with_path(
                ValRef::Owned(Arc::new(Value::from(s.chars().count() as i64))),
                DatumPath::Len,
                None,
            ))]),
            // TypeError is caught upstream and yields no matches.
            _ => Ok(vec![]),
        },
        Node::Keys => match datum.value.as_value() {
            Value::Object(map) => Ok(map
                .keys()
                .map(|k| {
                    Arc::new(Datum::with_path(
                        ValRef::Owned(Arc::new(Value::String(k.clone()))),
                        DatumPath::Keys,
                        None,
                    ))
                })
                .collect()),
            _ => Ok(vec![]),
        },
        Node::Path => {
            let rendered = datum.path.render();
            Ok(vec![Arc::new(Datum::with_path(
                ValRef::Owned(Arc::new(Value::String(rendered))),
                DatumPath::Path,
                Some(Arc::clone(datum)),
            ))])
        }
        Node::SortedThis(expressions) => match datum.value.as_value() {
            Value::Object(map) => {
                if !expressions.is_empty() {
                    // Upstream returns the bare datum (not a list), which
                    // breaks iteration in Child; surfaced as TypeError here.
                    return Err(runtime_err(
                        "TypeError",
                        "'DatumInContext' object is not iterable",
                    ));
                }
                let mut keys: Vec<String> = map.keys().cloned().collect();
                py_sort_strings(&mut keys);
                Ok(vec![Arc::new(Datum::wrap_owned(Value::Array(
                    keys.into_iter().map(Value::String).collect(),
                )))])
            }
            Value::Array(items) => {
                if expressions.is_empty() {
                    let mut sorted_items = items.clone();
                    py_sort_values(&mut sorted_items)?;
                    Ok(vec![Arc::new(Datum::wrap_owned(Value::Array(sorted_items)))])
                } else {
                    let datums: Vec<Arc<Datum<'a>>> = match &datum.value {
                        ValRef::Borrowed(Value::Array(borrowed_items)) => borrowed_items
                            .iter()
                            .map(|item| Arc::new(Datum::wrap_ref(item)))
                            .collect(),
                        _ => items
                            .iter()
                            .map(|item| Arc::new(Datum::wrap_owned(item.clone())))
                            .collect(),
                    };
                    let sorted = py_sort_datums(datums, expressions)?;
                    Ok(vec![Arc::new(Datum::wrap_owned(Value::Array(
                        sorted.into_iter().map(unwrap_datum_value).collect(),
                    )))])
                }
            }
            _ => Ok(vec![Arc::clone(datum)]),
        },
        Node::Split {
            chars,
            segment,
            max_split,
            ..
        } => {
            let s = match datum.value.as_value() {
                Value::String(s) => s,
                _ => return Ok(vec![]),
            };
            let parts = py_split(s, chars, *max_split);
            if segment == "*" {
                Ok(vec![Arc::new(Datum::wrap_owned(Value::Array(
                    parts.into_iter().map(Value::String).collect(),
                )))])
            } else {
                match segment.parse::<usize>() {
                    Ok(i) if i < parts.len() => {
                        Ok(vec![Arc::new(Datum::wrap_owned(Value::String(
                            parts[i].clone(),
                        )))])
                    }
                    _ => Ok(vec![]),
                }
            }
        }
        Node::Str => {
            let rendered = match datum.value.as_value() {
                Value::String(s) => s.clone(),
                other => python_repr(other),
            };
            Ok(vec![Arc::new(Datum::wrap_owned(Value::String(rendered)))])
        }
        Node::Sub { expr, repl } => {
            let s = match datum.value.as_value() {
                Value::String(s) => s.clone(),
                other => python_repr(other),
            };
            let re = fancy_regex::Regex::new(expr)
                .map_err(|e| runtime_err("re.error", format!("{}", e)))?;
            let replaced = py_regex_sub(&re, repl, &s)?;
            if replaced == s {
                Ok(vec![])
            } else {
                Ok(vec![Arc::new(Datum::wrap_owned(Value::String(replaced)))])
            }
        }
    }
}

fn find_descendants_recursively<'a>(
    out: &mut Vec<Arc<Datum<'a>>>,
    right: &Node,
    datum: &Arc<Datum<'a>>,
) -> Result<(), JsonPathError> {
    out.extend(find_node(right, datum)?);
    for_each_child_datum(datum, |child_datum| {
        find_descendants_recursively(out, right, &child_datum)
    })
}

/// `Filter.find` — dict candidates are the items (Fields paths), list
/// candidates the elements (Index paths); all expressions must match.
fn find_filter<'a>(
    expressions: &[ExprNode],
    datum: &Arc<Datum<'a>>,
) -> Result<Vec<Arc<Datum<'a>>>, JsonPathError> {
    let mut out = Vec::new();
    for_each_child_datum(datum, |candidate| {
        // Candidates carry their parent context via Arc so `$` (root
        // references) climbs to the query root in O(1) per step.
        let mut all = true;
        for expr in expressions {
            let matched = !find_exprnode(expr, &candidate)?.is_empty();
            if !matched {
                all = false;
                break;
            }
        }
        if all {
            out.push(candidate);
        }
        Ok(())
    })?;
    Ok(out)
}

fn find_exprnode<'a>(
    node: &ExprNode,
    datum: &Arc<Datum<'a>>,
) -> Result<Vec<Arc<Datum<'a>>>, JsonPathError> {
    match node {
        ExprNode::Expr(e) => find_expression(e, datum),
        ExprNode::BoolOp { is_or, operands } => {
            let mut hit = *is_or;
            for op in operands {
                let matched = !find_exprnode(op, datum)?.is_empty();
                if *is_or {
                    if matched {
                        hit = true;
                        break;
                    }
                } else if !matched {
                    hit = false;
                    break;
                } else {
                    hit = true;
                }
            }
            if hit {
                Ok(vec![Arc::clone(datum)])
            } else {
                Ok(vec![])
            }
        }
    }
}

fn find_expression<'a>(
    expr: &Expression,
    datum: &Arc<Datum<'a>>,
) -> Result<Vec<Arc<Datum<'a>>>, JsonPathError> {
    let found = find_node(&expr.target, datum)?;
    let op = match expr.op {
        None => return Ok(found),
        Some(op) => op,
    };
    if op == FilterOp::Not {
        // Negation: matches the current datum when the query found nothing.
        return if found.is_empty() {
            Ok(vec![Arc::clone(datum)])
        } else {
            Ok(vec![])
        };
    }
    // Query operand: compare nodelists (RFC 9535).
    if let Some(ExprValue::Query(query)) = &expr.value {
        return find_expression_with_query(op, query, datum, found);
    }
    let null_comparison = matches!(expr.value, Some(ExprValue::Literal(None)));
    if found.is_empty() {
        // An empty nodelist is not equal to any value; only `!=` matches.
        return Ok(if op == FilterOp::Ne {
            vec![Arc::clone(datum)]
        } else {
            vec![]
        });
    }
    let rhs = match &expr.value {
        Some(ExprValue::Literal(Some(v))) => v,
        _ => &Value::Null,
    };
    let mut result = Vec::new();
    for data in found {
        let value = data.value.as_value();
        if null_comparison {
            if op.equality_only(value_as_null(value)) {
                result.push(data);
            }
            continue;
        }
        // A boolean is never equal to a number (RFC 9535), so bools compare
        // by identity only.
        if op != FilterOp::RegexMatch
            && (matches!(value, Value::Bool(_)) || matches!(rhs, Value::Bool(_)))
        {
            let same_bool = matches!(
                (value, rhs),
                (Value::Bool(a), Value::Bool(b)) if a == b
            );
            if op.equality_only(same_bool) {
                result.push(data);
            }
            continue;
        }
        let matched = match op {
            FilterOp::RegexMatch => py_regex_match(value, rhs)?,
            other => rfc_compare(other, value, rhs),
        };
        if matched {
            result.push(data);
        }
    }
    Ok(result)
}

fn value_as_null(v: &Value) -> bool {
    matches!(v, Value::Null)
}

fn py_regex_match(value: &Value, pattern: &Value) -> Result<bool, JsonPathError> {
    let a = match value {
        Value::String(s) => s,
        _ => return Ok(false),
    };
    let b = match pattern {
        Value::String(s) => s,
        _ => {
            return Err(runtime_err(
                "TypeError",
                "first argument must be string or compiled pattern",
            ))
        }
    };
    if let Some(msg) = py_re_compile_error(b) {
        return Err(runtime_err("PatternError", msg));
    }
    let re = fancy_regex::Regex::new(b).map_err(|e| runtime_err("PatternError", format!("{}", e)))?;
    let m = re
        .find(a)
        .map_err(|e| runtime_err("PatternError", format!("{}", e)))?;
    Ok(m.is_some())
}

fn py_re_compile_error(pattern: &str) -> Option<String> {
    let chars: Vec<char> = pattern.chars().collect();
    let n = chars.len();
    let mut i = 0usize;
    let mut groups: Vec<usize> = Vec::new();
    let mut item = false; // a repeatable item precedes the cursor
    let mut last_repeat = false; // the previous token was a quantifier
    let mut last_lazy = false; // the previous quantifier already took its `?`
    while i < n {
        let c = chars[i];
        match c {
            '\\' => {
                if i + 1 >= n {
                    return Some("bad escape (end of pattern)".to_string());
                }
                item = true;
                last_repeat = false;
                i += 2;
            }
            '[' => {
                let start = i;
                let mut j = i + 1;
                let mut first = true; // `]` as the first member is a literal
                while j < n {
                    if chars[j] == '\\' {
                        if j + 1 >= n {
                            return Some("bad escape (end of pattern)".to_string());
                        }
                        j += 2;
                        first = false;
                        continue;
                    }
                    if chars[j] == ']' && !first {
                        break;
                    }
                    if j + 2 < n
                        && chars[j + 1] == '-'
                        && chars[j + 2] != ']'
                        && chars[j] != '['
                        && chars[j + 2] != '['
                    {
                        let lo = chars[j];
                        let hi = chars[j + 2];
                        if lo.is_alphabetic() && hi.is_alphabetic() && lo > hi {
                            return Some(format!(
                                "bad character range {}-{} at position {}",
                                lo, hi, j
                            ));
                        }
                        j += 3;
                        first = false;
                        continue;
                    }
                    first = false;
                    j += 1;
                }
                if j >= n {
                    return Some(format!(
                        "unterminated character set at position {}",
                        start
                    ));
                }
                item = true;
                last_repeat = false;
                i = j + 1;
            }
            '(' => {
                if chars.get(i + 1) == Some(&'?') {
                    let e1 = chars.get(i + 2).cloned();
                    match e1 {
                        // (?#comment) — swallowed to `)`, no group opens.
                        Some('#') => {
                            let mut j = i + 3;
                            while j < n && chars[j] != ')' {
                                j += 1;
                            }
                            if j >= n {
                                return None; // unterminated comment: let fancy report
                            }
                            i = j + 1;
                        }
                        Some('P') if chars.get(i + 3) == Some(&'<') || chars.get(i + 3) == Some(&'\'') => {
                            let close = if chars[i + 3] == '<' { '>' } else { '\'' };
                            let mut k = i + 4;
                            while k < n && chars[k] != close && chars[k] != ')' {
                                k += 1;
                            }
                            if k >= n || chars[k] != close {
                                return Some(format!(
                                    "missing >, unterminated name at position {}",
                                    i + 4
                                ));
                            }
                            groups.push(i);
                            item = false;
                            last_repeat = false;
                            i = k + 1;
                        }
                        Some('P') if chars.get(i + 3) == Some(&'=') => {
                            let mut j = i + 4;
                            while j < n && chars[j] != ')' {
                                j += 1;
                            }
                            if j >= n {
                                return None;
                            }
                            item = true;
                            last_repeat = false;
                            i = j + 1;
                        }
                        Some('=') | Some('!') | Some(':') | Some('(') => {
                            groups.push(i);
                            item = false;
                            last_repeat = false;
                            i += 3;
                        }
                        // Inline flags: (?aiLmsux) / (?flags:...) / (?-flags:...)
                        Some(c1) if c1.is_ascii_alphabetic() || c1 == '-' => {
                            let mut j = i + 2;
                            let mut has_l = false;
                            while j < n {
                                let f = chars[j];
                                if f == ')' || f == ':' {
                                    break;
                                }
                                if f == 'L' {
                                    has_l = true;
                                }
                                j += 1;
                            }
                            if j >= n {
                                return None;
                            }
                            if has_l {
                                return Some(format!(
                                    "bad inline flags: cannot use 'L' flag with a str pattern at position {}",
                                    j
                                ));
                            }
                            if chars[j] == ':' {
                                groups.push(i);
                                item = false;
                                last_repeat = false;
                            } // a closing `)` ends flags-only syntax — no group
                            i = j + 1;
                        }
                        Some('<') => {
                            let e2 = chars.get(i + 3).cloned();
                            if e2 == Some('=') || e2 == Some('!') {
                                groups.push(i);
                                item = false;
                                last_repeat = false;
                                i += 4;
                            } else {
                                let c2 = e2.map(|c| c.to_string()).unwrap_or_default();
                                return Some(format!(
                                    "unknown extension ?<{} at position {}",
                                    c2,
                                    i + 1
                                ));
                            }
                        }
                        _ => return None, // exotic extension: let fancy decide
                    }
                } else {
                    groups.push(i);
                    item = false;
                    last_repeat = false;
                    i += 1;
                }
            }
            ')' => {
                if groups.pop().is_none() {
                    return Some(format!("unbalanced parenthesis at position {}", i));
                }
                item = true;
                last_repeat = false;
                i += 1;
            }
            '*' | '+' | '?' => {
                if !item {
                    return Some(format!("nothing to repeat at position {}", i));
                }
                if last_repeat {
                    if c == '?' && !last_lazy {
                        last_lazy = true;
                        i += 1;
                        continue;
                    }
                    return Some(format!("multiple repeat at position {}", i));
                }
                last_repeat = true;
                last_lazy = false;
                i += 1;
            }
            '{' => {
                let mut j = i + 1;
                let mut lo = String::new();
                while j < n && chars[j].is_ascii_digit() {
                    lo.push(chars[j]);
                    j += 1;
                }
                let mut hi = String::new();
                let mut has_comma = false;
                if j < n && chars[j] == ',' {
                    has_comma = true;
                    j += 1;
                    while j < n && chars[j].is_ascii_digit() {
                        hi.push(chars[j]);
                        j += 1;
                    }
                }
                let is_quantifier = j < n
                    && chars[j] == '}'
                    && (!lo.is_empty() || (has_comma && !hi.is_empty()));
                if is_quantifier {
                    if !hi.is_empty() {
                        let lov: u64 = lo.parse().unwrap_or(0);
                        let hiv: u64 = hi.parse().unwrap_or(u64::MAX);
                        if lov > hiv {
                            return Some(format!(
                                "min repeat greater than max repeat at position {}",
                                i + 1
                            ));
                        }
                    }
                    if !item {
                        return Some(format!("nothing to repeat at position {}", i));
                    }
                    if last_repeat {
                        return Some(format!("multiple repeat at position {}", i));
                    }
                    last_repeat = true;
                    last_lazy = false;
                    i = j + 1;
                } else {
                    item = true;
                    last_repeat = false;
                    i += 1;
                }
            }
            '|' => {
                item = false;
                last_repeat = false;
                i += 1;
            }
            '^' | '$' => {
                item = false;
                last_repeat = false;
                i += 1;
            }
            _ => {
                item = true;
                last_repeat = false;
                i += 1;
            }
        }
    }
    if let Some(&start) = groups.last() {
        return Some(format!(
            "missing ), unterminated subpattern at position {}",
            start
        ));
    }
    None
}

fn find_expression_with_query<'a>(
    op: FilterOp,
    query: &Node,
    datum: &Arc<Datum<'a>>,
    found: Vec<Arc<Datum<'a>>>,
) -> Result<Vec<Arc<Datum<'a>>>, JsonPathError> {
    let rhs_matches = find_node(query, datum)?;
    if found.is_empty() || rhs_matches.is_empty() {
        let both_empty = found.is_empty() && rhs_matches.is_empty();
        if op.equality_only(both_empty) {
            return Ok(if found.is_empty() {
                vec![Arc::clone(datum)]
            } else {
                found
            });
        }
        return Ok(vec![]);
    }
    let mut out = Vec::new();
    for m in found {
        if rhs_matches
            .iter()
            .any(|r| rfc_compare(op, m.value.as_value(), r.value.as_value()))
        {
            out.push(m);
        }
    }
    Ok(out)
}

/// RFC 9535 `_compare` — only two numbers or two strings are ordered; all
/// other ordering comparisons reduce to equality.
fn rfc_compare(op: FilterOp, left: &Value, right: &Value) -> bool {
    let is_number = |v: &Value| matches!(v, Value::Number(_));
    if is_number(left) && is_number(right) {
        let lnum = |v: &Value| v.as_f64().unwrap_or(0.0);
        return match op {
            FilterOp::Eq => py_eq(left, right),
            FilterOp::Ne => !py_eq(left, right),
            FilterOp::Lt => lnum(left) < lnum(right) || py_eq(left, right) && false,
            FilterOp::Le => lnum(left) <= lnum(right),
            FilterOp::Gt => lnum(left) > lnum(right),
            FilterOp::Ge => lnum(left) >= lnum(right),
            FilterOp::RegexMatch | FilterOp::Not => false,
        };
    }
    if matches!(left, Value::String(_)) && matches!(right, Value::String(_)) {
        let lstr = |v: &Value| v.as_str().unwrap_or("").to_string();
        let cmp = |a: String, b: String| -> bool {
            match op {
                FilterOp::Eq => a == b,
                FilterOp::Ne => a != b,
                FilterOp::Lt => a < b,
                FilterOp::Le => a <= b,
                FilterOp::Gt => a > b,
                FilterOp::Ge => a >= b,
                FilterOp::RegexMatch | FilterOp::Not => false,
            }
        };
        let result = cmp(lstr(left), lstr(right));
        return match op {
            FilterOp::Eq => result,
            FilterOp::Ne => result,
            FilterOp::Lt | FilterOp::Le | FilterOp::Gt | FilterOp::Ge => result,
            FilterOp::RegexMatch | FilterOp::Not => false,
        };
    }
    op.equality_only(rfc_equal(left, right))
}

/// RFC 9535 `_equal` — values of different types are never equal; booleans
/// never equal numbers; numbers cross-type compare numerically.
fn rfc_equal(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Bool(a), Value::Bool(b)) => a == b,
        (Value::Bool(_), _) | (_, Value::Bool(_)) => false,
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b.iter()).all(|(p, q)| rfc_equal(p, q))
        }
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(k, v)| b.get(k).map(|w| rfc_equal(v, w)).unwrap_or(false))
        }
        (Value::Array(_), _)
        | (_, Value::Array(_))
        | (Value::Object(_), _)
        | (_, Value::Object(_)) => false,
        (Value::Number(_), Value::Number(_)) => py_eq(left, right),
        (Value::String(a), Value::String(b)) => a == b,
        (Value::Null, Value::Null) => true,
        _ => false,
    }
}

fn python_type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(n) => {
            if n.is_i64() || n.is_u64() {
                "int"
            } else {
                "float"
            }
        }
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

/// Python `==` over JSON values (used by SortedThis and the arithmetic path).
fn py_eq(a: &Value, b: &Value) -> bool {
    let numeric = |v: &Value| -> Option<f64> {
        match v {
            Value::Number(n) => n.as_f64(),
            Value::Bool(true) => Some(1.0),
            Value::Bool(false) => Some(0.0),
            _ => None,
        }
    };
    match (a, b) {
        (Value::Null, Value::Null) => true,
        (Value::Null, _) | (_, Value::Null) => false,
        (Value::String(x), Value::String(y)) => x == y,
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y.iter()).all(|(p, q)| py_eq(p, q))
        }
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len()
                && x.iter()
                    .all(|(k, v)| y.get(k).map(|w| py_eq(v, w)).unwrap_or(false))
        }
        _ => match (numeric(a), numeric(b)) {
            (Some(x), Some(y)) => x == y,
            _ => false,
        },
    }
}

/// Python ordering operators (used by SortedThis); mixed types raise
/// `TypeError` like Python 3.
fn py_order(a: &Value, b: &Value, op_symbol: &str) -> Result<Ordering, JsonPathError> {
    let numeric = |v: &Value| -> Option<f64> {
        match v {
            Value::Number(n) => n.as_f64(),
            Value::Bool(true) => Some(1.0),
            Value::Bool(false) => Some(0.0),
            _ => None,
        }
    };
    match (a, b) {
        (Value::String(x), Value::String(y)) => Ok(x.cmp(y)),
        (Value::Array(x), Value::Array(y)) => {
            for (p, q) in x.iter().zip(y.iter()) {
                if !py_eq(p, q) {
                    return py_order(p, q, op_symbol);
                }
            }
            Ok(x.len().cmp(&y.len()))
        }
        _ => match (numeric(a), numeric(b)) {
            (Some(x), Some(y)) => Ok(x.partial_cmp(&y).unwrap_or(Ordering::Equal)),
            _ => Err(runtime_err(
                "TypeError",
                format!(
                    "'{}' not supported between instances of '{}' and '{}'",
                    op_symbol,
                    python_type_name(a),
                    python_type_name(b)
                ),
            )),
        },
    }
}

/// Python arithmetic for the `+ - * /` named operators; `TypeError` collapses
/// the match list to empty (upstream catches only TypeError), other errors
/// propagate (`ZeroDivisionError`).
fn py_arith(op: OpKind, a: &Value, b: &Value) -> Result<Value, JsonPathError> {
    let num = |v: &Value| -> Option<(Option<i64>, f64)> {
        match v {
            Value::Number(n) => match (n.as_i64(), n.as_f64()) {
                (Some(i), _) => Some((Some(i), i as f64)),
                (None, Some(f)) => Some((None, f)),
                _ => None,
            },
            Value::Bool(true) => Some((Some(1), 1.0)),
            Value::Bool(false) => Some((Some(0), 0.0)),
            _ => None,
        }
    };
    let type_err = || {
        Err::<Value, JsonPathError>(runtime_err(
            "TypeError",
            format!(
                "unsupported operand type(s) for {}: '{}' and '{}'",
                op.symbol(),
                python_type_name(a),
                python_type_name(b)
            ),
        ))
    };
    match op {
        OpKind::Add => match (a, b) {
            (Value::String(x), Value::String(y)) => Ok(Value::String(format!("{}{}", x, y))),
            (Value::Array(x), Value::Array(y)) => {
                let mut out = x.clone();
                out.extend(y.clone());
                Ok(Value::Array(out))
            }
            _ => match (num(a), num(b)) {
                (Some(x), Some(y)) => py_num_result(op, x, y),
                _ => type_err(),
            },
        },
        OpKind::Sub | OpKind::Mul => {
            if op == OpKind::Mul {
                // str * int, int * str, list * int
                let repeat = |s: &Value, n: &Value| -> Option<Value> {
                    let count = match n {
                        Value::Number(n) => n.as_i64()?,
                        Value::Bool(true) => 1,
                        Value::Bool(false) => 0,
                        _ => return None,
                    };
                    if count < 0 {
                        return Some(match s {
                            Value::String(_) => Value::String(String::new()),
                            Value::Array(_) => Value::Array(vec![]),
                            _ => return None,
                        });
                    }
                    match s {
                        Value::String(t) => Some(Value::String(t.repeat(count as usize))),
                        Value::Array(items) => {
                            let mut out = Vec::with_capacity(items.len() * count as usize);
                            for _ in 0..count {
                                out.extend(items.clone());
                            }
                            Some(Value::Array(out))
                        }
                        _ => None,
                    }
                };
                if let Some(v) = repeat(a, b).or_else(|| repeat(b, a)) {
                    return Ok(v);
                }
            }
            match (num(a), num(b)) {
                (Some(x), Some(y)) => py_num_result(op, x, y),
                _ => type_err(),
            }
        }
    }
}

fn py_num_result(
    op: OpKind,
    x: (Option<i64>, f64),
    y: (Option<i64>, f64),
) -> Result<Value, JsonPathError> {
    match op {
        OpKind::Add | OpKind::Sub | OpKind::Mul => {
            if let (Some(xi), Some(yi)) = (x.0, y.0) {
                let r = match op {
                    OpKind::Add => xi.checked_add(yi),
                    OpKind::Sub => xi.checked_sub(yi),
                    _ => xi.checked_mul(yi),
                };
                if let Some(v) = r {
                    return Ok(Value::from(v));
                }
            }
            let v = match op {
                OpKind::Add => x.1 + y.1,
                OpKind::Sub => x.1 - y.1,
                _ => x.1 * y.1,
            };
            Ok(Value::Number(crate::utils::py_json::number_from_f64_py(v)))
        }
    }
}

fn find_operation<'a>(
    left: &Operand,
    op: OpKind,
    right: &Operand,
    datum: &Arc<Datum<'a>>,
) -> Result<Vec<Arc<Datum<'a>>>, JsonPathError> {
    let mut out = Vec::new();
    match (left, right) {
        (Operand::Path(lp), Operand::Path(rp)) => {
            let lvals = find_node(lp, datum)?;
            let rvals = find_node(rp, datum)?;
            if !lvals.is_empty() && !rvals.is_empty() && lvals.len() == rvals.len() {
                for (l, r) in lvals.iter().zip(rvals.iter()) {
                    match py_arith(op, l.value.as_value(), r.value.as_value()) {
                        Ok(v) => out.push(Arc::new(Datum::wrap_owned(v))),
                        Err(JsonPathError::Runtime { class, .. }) if class == "TypeError" => {
                            return Ok(vec![])
                        }
                        Err(e) => return Err(e),
                    }
                }
            }
        }
        (Operand::Path(lp), Operand::Scalar(rv)) => {
            for l in find_node(lp, datum)? {
                match py_arith(op, l.value.as_value(), rv) {
                    Ok(v) => out.push(Arc::new(Datum::wrap_owned(v))),
                    Err(JsonPathError::Runtime { class, .. }) if class == "TypeError" => {
                        return Ok(vec![])
                    }
                    Err(e) => return Err(e),
                }
            }
        }
        (Operand::Scalar(lv), Operand::Path(rp)) => {
            for r in find_node(rp, datum)? {
                match py_arith(op, lv, r.value.as_value()) {
                    Ok(v) => out.push(Arc::new(Datum::wrap_owned(v))),
                    Err(JsonPathError::Runtime { class, .. }) if class == "TypeError" => {
                        return Ok(vec![])
                    }
                    Err(e) => return Err(e),
                }
            }
        }
        (Operand::Scalar(lv), Operand::Scalar(rv)) => {
            let v = py_arith(op, lv, rv)?;
            out.push(Arc::new(Datum::wrap_owned(v)));
        }
    }
    Ok(out)
}

/// Python `range(len)[start:end:step]` indices (slice.indices algorithm).
fn python_slice_indices(
    len: &usize,
    start: Option<i64>,
    end: Option<i64>,
    step: Option<i64>,
) -> Result<Vec<usize>, JsonPathError> {
    let n = *len as i64;
    let step = step.unwrap_or(1);
    if step == 0 {
        return Err(runtime_err("ValueError", "slice step cannot be zero"));
    }
    let (lower, upper) = if step < 0 { (-1, n - 1) } else { (0, n) };
    let start_idx = match start {
        None => {
            if step < 0 {
                upper
            } else {
                lower
            }
        }
        Some(s) => {
            if s < 0 {
                std::cmp::max(n + s, lower)
            } else {
                std::cmp::min(s, upper)
            }
        }
    };
    let stop_idx = match end {
        None => {
            if step < 0 {
                lower
            } else {
                upper
            }
        }
        Some(e) => {
            if e < 0 {
                std::cmp::max(n + e, lower)
            } else {
                std::cmp::min(e, upper)
            }
        }
    };
    let mut out = Vec::new();
    let mut i = start_idx;
    if step > 0 {
        while i < stop_idx {
            if i >= 0 && i < n {
                out.push(i as usize);
            }
            i += step;
        }
    } else {
        while i > stop_idx {
            if i >= 0 && i < n {
                out.push(i as usize);
            }
            i += step;
        }
    }
    Ok(out)
}

fn py_split(s: &str, sep: &str, max_split: i64) -> Vec<String> {
    if sep.is_empty() {
        return vec![s.to_string()];
    }
    let mut parts: Vec<String> = Vec::new();
    let mut rest = s;
    let mut count = 0i64;
    if max_split < 0 {
        for piece in rest.split(sep) {
            parts.push(piece.to_string());
        }
        return parts;
    }
    loop {
        if count >= max_split {
            break;
        }
        match rest.find(sep) {
            Some(pos) => {
                parts.push(rest[..pos].to_string());
                rest = &rest[pos + sep.len()..];
                count += 1;
            }
            None => break,
        }
    }
    parts.push(rest.to_string());
    parts
}

/// Stable sort by Python `<` semantics for `sorted()`; errors propagate.
fn py_sort_values(items: &mut [Value]) -> Result<(), JsonPathError> {
    let n = items.len();
    for i in 1..n {
        let mut j = i;
        while j > 0 {
            let lt = py_order(&items[j], &items[j - 1], "<")? == Ordering::Less;
            if lt {
                items.swap(j, j - 1);
                j -= 1;
            } else {
                break;
            }
        }
    }
    Ok(())
}

fn py_sort_strings(items: &mut [String]) {
    items.sort();
}

fn py_sort_datums<'a>(
    mut datums: Vec<Arc<Datum<'a>>>,
    expressions: &[(Box<Node>, bool)],
) -> Result<Vec<Arc<Datum<'a>>>, JsonPathError> {
    // Insertion sort with the upstream comparator (no panic on inconsistent
    // orders, unlike slice::sort_by).
    for i in 1..datums.len() {
        let mut j = i;
        while j > 0 {
            let ord = sorted_this_compare(&datums[j], &datums[j - 1], expressions)?;
            if ord == Ordering::Less {
                datums.swap(j, j - 1);
                j -= 1;
            } else {
                break;
            }
        }
    }
    Ok(datums)
}

fn sorted_this_compare<'a>(
    left: &Arc<Datum<'a>>,
    right: &Arc<Datum<'a>>,
    expressions: &[(Box<Node>, bool)],
) -> Result<Ordering, JsonPathError> {
    for (field, reverse) in expressions {
        let l_datum = find_node(field, left)?;
        let r_datum = find_node(field, right)?;
        if l_datum.is_empty()
            || r_datum.is_empty()
            || l_datum.len() > 1
            || r_datum.len() > 1
            || py_eq(l_datum[0].value.as_value(), r_datum[0].value.as_value())
        {
            continue;
        }
        if py_order(l_datum[0].value.as_value(), r_datum[0].value.as_value(), "<")? == Ordering::Less
        {
            return Ok(if *reverse {
                Ordering::Greater
            } else {
                Ordering::Less
            });
        } else {
            return Ok(if *reverse {
                Ordering::Less
            } else {
                Ordering::Greater
            });
        }
    }
    Ok(Ordering::Equal)
}

// ---------------------------------------------------------------------------
// Node rendering — jsonpath_ng 1.16.0 __str__/__repr__ shapes
// ---------------------------------------------------------------------------

/// Render one field name: bare if `^@?[A-Za-z_][A-Za-z0-9_@-]*$`, else Python repr.
fn render_field(f: &str) -> String {
    let simple = {
        let mut chars = f.chars();
        let first_ok =
            matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_' || c == '@');
        let rest_ok = f
            .chars()
            .skip(if f.starts_with('@') { 1 } else { 0 })
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '@' || c == '-');
        first_ok && rest_ok && !f.is_empty()
    };
    if simple {
        f.to_string()
    } else {
        python_repr_str(f)
    }
}

/// `Fields.__str__` — quote (Python repr) anything not matching
/// `^@?[A-Za-z_][A-Za-z0-9_@-]*$`.
fn render_fields(fields: &[String]) -> String {
    fields
        .iter()
        .map(|f| render_field(f))
        .collect::<Vec<_>>()
        .join(",")
}

/// `Slice.__str__` — `[:]`, `[1:]`, `[:3]`, `[1:3:2]` …
fn render_slice(start: &Option<i64>, end: &Option<i64>, step: &Option<i64>) -> String {
    let mut elements: Vec<String> = Vec::new();
    for (i, element) in [start, end, step].iter().enumerate() {
        if let Some(e) = element {
            while elements.len() < i {
                elements.push(String::new());
            }
            elements.push(e.to_string());
        }
    }
    if elements.len() == 1 {
        elements.push(String::new());
    }
    let joined = elements.join(":");
    format!("[{}]", if joined.is_empty() { ":".to_string() } else { joined })
}


#[allow(dead_code)]
fn opt_repr_int(v: &Option<i64>) -> String {
    match v {
        None => "None".to_string(),
        Some(i) => i.to_string(),
    }
}


/// `_query_to_str` — renders a filter query with `@` for the leading current
/// node and bracketed segments without a leading dot.
fn query_to_str(node: &Node, leading: bool) -> String {
    match node {
        Node::This => {
            if leading {
                "@".to_string()
            } else {
                "`this`".to_string()
            }
        }
        Node::Child(l, r) => {
            let left = query_to_str(l, leading);
            let right = query_to_str(r, false);
            if right.starts_with('[') {
                format!("{}{}", left, right)
            } else {
                format!("{}.{}", left, right)
            }
        }
        Node::Descendants(l, r) => format!(
            "({}..{})",
            query_to_str(l, leading),
            query_to_str(r, false)
        ),
        Node::Operation { left, op, right } => format!(
            "{} {} {}",
            operand_query_str(left),
            op.symbol(),
            operand_query_str(right)
        ),
        other => node_to_str(other),
    }
}

fn operand_query_str(op: &Operand) -> String {
    match op {
        Operand::Path(n) => query_to_str(n, true),
        Operand::Scalar(v) => python_repr(v),
    }
}

/// `str(node)` — 1:1 with jsonpath_ng 1.16.0 rendering.
pub(crate) fn node_to_str(node: &Node) -> String {
    match node {
        Node::Root => "$".to_string(),
        Node::This => "`this`".to_string(),
        Node::Parent => "`parent`".to_string(),
        Node::Wildcard => "*".to_string(),
        Node::Fields(fields) => render_fields(fields),
        Node::Index(i) => format!("[{}]", i),
        Node::Indices(ids) => {
            // upstream Index(*indices).__str__ renders [i,j,...]
            let parts: Vec<String> = ids.iter().map(|i| i.to_string()).collect();
            format!("[{}]", parts.join(","))
        }
        Node::Slice { start, end, step } => render_slice(start, end, step),
        Node::Child(l, r) => {
            // No period before Filter / SortedThis rights (would corrupt the
            // syntax and prevent re-parsing).
            if matches!(**r, Node::Filter(_) | Node::SortedThis(_)) {
                format!("{}{}", node_to_str(l), node_to_str(r))
            } else {
                format!("{}.{}", node_to_str(l), node_to_str(r))
            }
        }
        Node::Descendants(l, r) => format!("({}..{})", node_to_str(l), node_to_str(r)),
        Node::Union(l, r) => format!("{} | {}", node_to_str(l), node_to_str(r)),
        Node::Intersect(l, r) => format!("{} & {}", node_to_str(l), node_to_str(r)),
        Node::Where {
            left,
            right,
            negated,
        } => format!(
            "{} {} {}",
            node_to_str(left),
            if *negated { "wherenot" } else { "where" },
            node_to_str(right)
        ),
        Node::Filter(exprs) => {
            let group = exprs.len() > 1;
            let parts: Vec<String> = exprs
                .iter()
                .map(|e| match e {
                    ExprNode::Expr(expr) => expression_str(expr),
                    ExprNode::BoolOp { is_or: true, .. } if group => {
                        format!("({})", exprnode_str(e))
                    }
                    other => exprnode_str(other),
                })
                .collect();
            format!("[?{}]", parts.join(" && "))
        }
        Node::Operation { left, op, right } => format!(
            "{} {} {}",
            operand_to_str(left),
            op.symbol(),
            operand_to_str(right)
        ),
        Node::Len => "`len`".to_string(),
        Node::Keys => "`keys`".to_string(),
        Node::Path => "`path`".to_string(),
        Node::SortedThis(exprs) => {
            let inner: Vec<String> = exprs
                .iter()
                .map(|(n, rev)| format!("{}{}", if *rev { "\\" } else { "/" }, node_to_str(n)))
                .collect();
            format!("[{}]", inner.join(", "))
        }
        Node::Split { method, .. } => format!("`{}`", method),
        Node::Str => "`str()`".to_string(),
        Node::Sub { expr, repl } => format!("`sub(/{}/, {})`", expr, repl),
    }
}

fn expression_str(expr: &Expression) -> String {
    let target = query_to_str(&expr.target, true);
    match &expr.op {
        None => target,
        Some(FilterOp::Not) => format!("!{}", target),
        Some(op) => {
            let rendered = match &expr.value {
                Some(ExprValue::Query(n)) => query_to_str(n, true),
                Some(ExprValue::Literal(None)) => "null".to_string(),
                Some(ExprValue::Literal(Some(v))) => match v {
                    Value::Bool(true) => "true".to_string(),
                    Value::Bool(false) => "false".to_string(),
                    Value::String(s) => python_repr_str(s),
                    other => python_repr(other),
                },
                None => "null".to_string(),
            };
            format!("{} {} {}", target, op.symbol(), rendered)
        }
    }
}

fn exprnode_str(node: &ExprNode) -> String {
    match node {
        ExprNode::Expr(e) => expression_str(e),
        ExprNode::BoolOp { is_or, operands } => {
            let parts: Vec<String> = operands
                .iter()
                .map(|o| match (is_or, o) {
                    (false, ExprNode::BoolOp { is_or: true, .. }) => {
                        format!("({})", exprnode_str(o))
                    }
                    _ => exprnode_str(o),
                })
                .collect();
            format!(
                " {} ",
                if *is_or { "||" } else { "&&" }
            )
            .trim()
            .to_string()
            + &if parts.is_empty() {
                String::new()
            } else {
                format!(
                    "{}{}",
                    parts.join(if *is_or { " || " } else { " && " }),
                    ""
                )
            }
        }
    }
}

fn operand_to_str(op: &Operand) -> String {
    match op {
        Operand::Path(n) => node_to_str(n),
        Operand::Scalar(v) => python_repr(v),
    }
}


/// Python `re.sub(pattern, repl, text)` semantics: the replacement string
/// expands `\\1`/`\\g<name>` group references and `\\x` escapes like Python.
fn py_regex_sub(
    re: &fancy_regex::Regex,
    repl: &str,
    text: &str,
) -> Result<String, JsonPathError> {
    let mut out = String::new();
    let mut last = 0usize;
    for caps_result in re.captures_iter(text) {
        let caps = caps_result.map_err(|e| runtime_err("re.error", format!("{}", e)))?;
        let m = caps
            .get(0)
            .ok_or_else(|| runtime_err("re.error", "no match"))?;
        out.push_str(&text[last..m.start()]);
        expand_repl(repl, &caps, &mut out)?;
        last = m.end();
    }
    out.push_str(&text[last..]);
    Ok(out)
}

fn expand_repl(
    repl: &str,
    caps: &fancy_regex::Captures,
    out: &mut String,
) -> Result<(), JsonPathError> {
    let chars: Vec<char> = repl.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        let c = chars[i];
        if c != '\\' {
            out.push(c);
            i += 1;
            continue;
        }
        i += 1;
        if i >= chars.len() {
            return Err(runtime_err("re.error", "bad escape (end of pattern)"));
        }
        let e = chars[i];
        match e {
            'g' => {
                i += 1;
                if i >= chars.len() || chars[i] != '<' {
                    return Err(runtime_err("re.error", "missing <>"));
                }
                i += 1;
                let mut name = String::new();
                while i < chars.len() && chars[i] != '>' {
                    name.push(chars[i]);
                    i += 1;
                }
                if i >= chars.len() {
                    return Err(runtime_err("re.error", "missing >, unterminated name"));
                }
                i += 1;
                push_group(caps, &name, out)?;
            }
            d if d.is_ascii_digit() => {
                i += 1;
                let mut num = d.to_digit(10).unwrap_or(0) as usize;
                if i < chars.len() && chars[i].is_ascii_digit() {
                    let num2 = num * 10 + chars[i].to_digit(10).unwrap_or(0) as usize;
                    if caps.get(num2).is_some() {
                        num = num2;
                        i += 1;
                    }
                }
                match caps.get(num) {
                    Some(g) => out.push_str(g.as_str()),
                    None => {
                        return Err(runtime_err(
                            "re.error",
                            format!("invalid group reference {}", num),
                        ))
                    }
                }
            }
            'n' => {
                out.push('\n');
                i += 1;
            }
            't' => {
                out.push('\t');
                i += 1;
            }
            'r' => {
                out.push('\r');
                i += 1;
            }
            'f' => {
                out.push('\x0c');
                i += 1;
            }
            'v' => {
                out.push('\x0b');
                i += 1;
            }
            'a' => {
                out.push('\x07');
                i += 1;
            }
            'b' => {
                out.push('\x08');
                i += 1;
            }
            c if c.is_ascii_alphabetic() => {
                return Err(runtime_err("re.error", format!("bad escape \\{}", c)));
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    Ok(())
}

fn push_group(
    caps: &fancy_regex::Captures,
    name: &str,
    out: &mut String,
) -> Result<(), JsonPathError> {
    let group = if let Ok(idx) = name.parse::<usize>() {
        caps.get(idx)
    } else {
        caps.name(name)
    };
    match group {
        Some(g) => out.push_str(g.as_str()),
        None => {
            return Err(runtime_err(
                "re.error",
                format!("invalid group reference '{}'", name),
            ))
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Lexer — ExtendedJsonPathLexer (jsonpath_ng 1.16.0)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Dot,
    DotDot,
    Comma,
    Colon,
    Star,
    Pipe,
    Amp,
    Tilde,
    LBrack,
    RBrack,
    LParen,
    RParen,
    Dollar,
    Question,
    At,
    Plus,
    Minus,
    Slash,
    Backslash,
    Bang,
    Number(i64),
    Float(f64),
    Id(String),
    NamedOp(String),
    Where,
    WhereNot,
    FilterOp(String),
    Bool(bool),
    NullTok,
    AndAnd,
    OrOr,
}

#[derive(Debug, Clone, PartialEq)]
struct TokT {
    tok: Tok,
    lineno: usize,
    col: usize,
    num_text: Option<String>,
}

fn is_py_regex_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

/// `t_SORT_DIRECTION = r",?\s*(/|\\)"` — a function rule that outranks
/// `t_newline` and the literals, so it can match from ANY non-space/tab
/// position (a comma, a `\n`, a bare `/`). Returns `(direction, end_pos)`.
fn try_sort_dir(rest: &[char]) -> Option<(char, usize)> {
    let mut p = 0usize;
    if rest.first() == Some(&',') {
        p += 1;
    }
    while rest.get(p).is_some_and(|c| is_py_regex_space(*c)) {
        p += 1;
    }
    match rest.get(p) {
        Some('/') | Some('\\') => Some((rest[p], p + 1)),
        _ => None,
    }
}

fn py_int_display(digits: &str, neg: bool) -> String {
    let stripped = digits.trim_start_matches('0');
    if stripped.is_empty() {
        return "0".to_string();
    }
    if neg {
        format!("-{stripped}")
    } else {
        stripped.to_string()
    }
}

fn lex(input: &str) -> Result<(Vec<TokT>, Option<JsonPathError>), JsonPathError> {
    let chars: Vec<char> = input.chars().collect();
    let mut toks: Vec<TokT> = Vec::new();
    let mut pos = 0usize;
    let mut line = 1usize;
    let mut latest_newline = 0usize;
    let mut pending: Option<JsonPathError> = None;
    let lex_error = |line: usize, col: usize, ch: char| {
        JsonPathError::Lexer(format!(
            "Error on line {}, col {}: Unexpected character: {} ",
            line, col, ch
        ))
    };
    let quote_error = |state_line: usize, col: usize, kind: &str| {
        JsonPathError::Lexer(format!(
            "Error on line {}, col {} while lexing {}: Unexpected character: \\",
            state_line, col, kind
        ))
    };
    'outer: while pos < chars.len() {
        let c = chars[pos];
        match c {
            ' ' | '\t' => {
                pos += 1;
            }
            '\n' => {
                if let Some((dir, end)) = try_sort_dir(&chars[pos..]) {
                    toks.push(TokT {
                        tok: if dir == '/' { Tok::Slash } else { Tok::Backslash },
                        lineno: line,
                        col: pos - latest_newline,
                        num_text: None,
                    });
                    pos += end;
                    continue 'outer;
                }
                line += 1;
                latest_newline = pos;
                pos += 1;
            }
            _ => {
                let col = pos - latest_newline;
                if let Some((dir, end)) = try_sort_dir(&chars[pos..]) {
                    toks.push(TokT {
                        tok: if dir == '/' { Tok::Slash } else { Tok::Backslash },
                        lineno: line,
                        col,
                        num_text: None,
                    });
                    pos += end;
                    continue 'outer;
                }
                let rest_str: String = chars[pos..].iter().collect();
                for (word, val) in [("true", true), ("false", false)] {
                    if rest_str.starts_with(word) {
                        let after = rest_str.chars().nth(word.len());
                        let guarded = !after.is_some_and(|ch| {
                            ch.is_ascii_alphanumeric() || ch == '_' || ch == '@' || ch == '-'
                        });
                        if guarded {
                            toks.push(TokT {
                                tok: Tok::Bool(val),
                                lineno: line,
                                col,
                                num_text: None,
                            });
                            pos += word.len();
                            continue 'outer;
                        }
                    }
                }
                // t_AND / t_OR (string rules beat literals and FILTER_OP).
                if rest_str.starts_with("&&") {
                    toks.push(TokT {
                        tok: Tok::AndAnd,
                        lineno: line,
                        col,
                        num_text: None,
                    });
                    pos += 2;
                    continue 'outer;
                }
                if rest_str.starts_with("||") {
                    toks.push(TokT {
                        tok: Tok::OrOr,
                        lineno: line,
                        col,
                        num_text: None,
                    });
                    pos += 2;
                    continue 'outer;
                }
                // t_ID: @?[a-zA-Z_][a-zA-Z0-9_@\-]*  ("null" → NULL token)
                {
                    let mut p = pos;
                    let mut starts_ok = matches!(chars.get(p), Some(ch) if ch.is_ascii_alphabetic() || *ch == '_');
                    if !starts_ok && chars.get(p) == Some(&'@') {
                        if matches!(chars.get(p + 1), Some(ch) if ch.is_ascii_alphabetic() || *ch == '_') {
                            starts_ok = true;
                        }
                    }
                    if starts_ok {
                        let mut id = String::new();
                        if chars[p] == '@' {
                            id.push('@');
                            p += 1;
                        }
                        while matches!(chars.get(p), Some(ch)
                            if ch.is_ascii_alphanumeric() || *ch == '_' || *ch == '@' || *ch == '-')
                        {
                            id.push(chars[p]);
                            p += 1;
                        }
                        toks.push(TokT {
                            tok: match id.as_str() {
                                "where" => Tok::Where,
                                "wherenot" => Tok::WhereNot,
                                "null" => Tok::NullTok,
                                _ => Tok::Id(id),
                            },
                            lineno: line,
                            col,
                            num_text: None,
                        });
                        pos = p;
                        continue 'outer;
                    }
                }
                // t_FLOAT: -?\d+\.\d+   then   t_NUMBER: -?\d+
                {
                    let mut p = pos;
                    let mut neg = false;
                    if chars.get(p) == Some(&'-') {
                        neg = true;
                        p += 1;
                    }
                    let digit_start = p;
                    while matches!(chars.get(p), Some(ch) if ch.is_ascii_digit()) {
                        p += 1;
                    }
                    if p > digit_start {
                        let int_part: String = chars[digit_start..p].iter().collect();
                        if chars.get(p) == Some(&'.')
                            && matches!(chars.get(p + 1), Some(ch) if ch.is_ascii_digit())
                        {
                            let mut fp = p + 1;
                            while matches!(chars.get(fp), Some(ch) if ch.is_ascii_digit()) {
                                fp += 1;
                            }
                            let float_text: String = chars[digit_start..fp].iter().collect();
                            let v: f64 = float_text.parse().map_err(|_| lex_error(line, col, chars[pos]))?;
                            toks.push(TokT {
                                tok: Tok::Float(if neg { -v } else { v }),
                                lineno: line,
                                col,
                                num_text: None,
                            });
                            pos = fp;
                            continue 'outer;
                        }
                        let v: i64 = int_part.parse().unwrap_or(i64::MAX);
                        toks.push(TokT {
                            tok: Tok::Number(if neg {
                                v.saturating_neg()
                            } else {
                                v
                            }),
                            lineno: line,
                            col,
                            num_text: Some(py_int_display(&int_part, neg)),
                        });
                        pos = p;
                        continue 'outer;
                    } else if neg {
                        // '-' not followed by a digit is the ext lexer literal.
                        toks.push(TokT {
                            tok: Tok::Minus,
                            lineno: line,
                            col,
                            num_text: None,
                        });
                        pos += 1;
                        continue 'outer;
                    }
                }
                match c {
                    '\'' | '"' => {
                        let quote = c;
                        let kind = if quote == '\'' { "singlequoted field" } else { "doublequoted field" };
                        let mut p = pos + 1;
                        let mut sval = String::new();
                        let mut closed = false;
                        while p < chars.len() {
                            let sc = chars[p];
                            if sc == '\\' {
                                if p + 1 < chars.len() && chars[p + 1] != '\n' {
                                    sval.push(chars[p + 1]);
                                    p += 2;
                                } else {
                                    pending = Some(quote_error(line, p - latest_newline, kind));
                                    break 'outer;
                                }
                            } else if sc == quote {
                                closed = true;
                                p += 1;
                                break;
                            } else {
                                sval.push(sc);
                                p += 1;
                            }
                        }
                        if !closed {
                            pending = Some(JsonPathError::Lexer(
                                "Unexpected EOF in string literal or identifier".to_string(),
                            ));
                            break 'outer;
                        }
                        toks.push(TokT {
                            tok: Tok::Id(sval),
                            lineno: line,
                            col: (p - 1) - latest_newline,
                            num_text: None,
                        });
                        pos = p;
                        continue 'outer;
                    }
                    '`' => {
                        let mut p = pos + 1;
                        let mut sval = String::new();
                        let mut closed = false;
                        while p < chars.len() {
                            let sc = chars[p];
                            if sc == '\\' {
                                if p + 1 < chars.len() && chars[p + 1] != '\n' {
                                    sval.push(chars[p + 1]);
                                    p += 2;
                                } else {
                                    pending = Some(quote_error(
                                        line,
                                        p - latest_newline,
                                        "backquoted operator",
                                    ));
                                    break 'outer;
                                }
                            } else if sc == '`' {
                                closed = true;
                                p += 1;
                                break;
                            } else {
                                sval.push(sc);
                                p += 1;
                            }
                        }
                        if !closed {
                            pending = Some(JsonPathError::Lexer(
                                "Unexpected EOF in string literal or identifier".to_string(),
                            ));
                            break 'outer;
                        }
                        toks.push(TokT {
                            tok: Tok::NamedOp(sval),
                            lineno: line,
                            col: (p - 1) - latest_newline,
                            num_text: None,
                        });
                        pos = p;
                        continue 'outer;
                    }
                    _ => {}
                }
                // FILTER_OP string rule (longest-first): =~ == = <= >= != < >
                let filter_ops = ["=~", "==", "<=", ">=", "!=", "=", "<", ">"];
                if let Some(op) = filter_ops.iter().find(|op| rest_str.starts_with(**op)) {
                    toks.push(TokT {
                        tok: Tok::FilterOp((*op).to_string()),
                        lineno: line,
                        col,
                        num_text: None,
                    });
                    pos += op.chars().count();
                    continue 'outer;
                }
                if rest_str.starts_with("..") {
                    toks.push(TokT {
                        tok: Tok::DotDot,
                        lineno: line,
                        col,
                        num_text: None,
                    });
                    pos += 2;
                    continue 'outer;
                }
                let lit = match c {
                    '.' => Some(Tok::Dot),
                    ',' => Some(Tok::Comma),
                    ':' => Some(Tok::Colon),
                    '*' => Some(Tok::Star),
                    '|' => Some(Tok::Pipe),
                    '&' => Some(Tok::Amp),
                    '~' => Some(Tok::Tilde),
                    '[' => Some(Tok::LBrack),
                    ']' => Some(Tok::RBrack),
                    '(' => Some(Tok::LParen),
                    ')' => Some(Tok::RParen),
                    '$' => Some(Tok::Dollar),
                    '?' => Some(Tok::Question),
                    '@' => Some(Tok::At),
                    '+' => Some(Tok::Plus),
                    '!' => Some(Tok::Bang),
                    _ => None,
                };
                match lit {
                    Some(t) => {
                        toks.push(TokT {
                            tok: t,
                            lineno: line,
                            col,
                            num_text: None,
                        });
                        pos += 1;
                    }
                    None => {
                        let shown: String =
                            if c == py_json::MARK && py_json::is_marker_at(&chars, pos).is_some() {
                                chars[pos..pos + 6].iter().collect()
                            } else {
                                c.to_string()
                            };
                        pending = Some(JsonPathError::Lexer(format!(
                            "Error on line {}, col {}: Unexpected character: {} ",
                            line, col, shown
                        )));
                        break 'outer;
                    }
                }
            }
        }
    }
    Ok((toks, pending))
}

fn describe_token(tok: &Tok, num_text: Option<&str>) -> (String, &'static str) {
    match tok {
        Tok::Dot => (".".to_string(), "."),
        Tok::DotDot => ("..".to_string(), "DOUBLEDOT"),
        Tok::Comma => (",".to_string(), ","),
        Tok::Colon => (":".to_string(), ":"),
        Tok::Star => ("*".to_string(), "*"),
        Tok::Pipe => ("|".to_string(), "|"),
        Tok::Amp => ("&".to_string(), "&"),
        Tok::Tilde => ("~".to_string(), "~"),
        Tok::LBrack => ("[".to_string(), "["),
        Tok::RBrack => ("]".to_string(), "]"),
        Tok::LParen => ("(".to_string(), "("),
        Tok::RParen => (")".to_string(), ")"),
        Tok::Dollar => ("$".to_string(), "$"),
        Tok::Question => ("?".to_string(), "?"),
        Tok::At => ("@".to_string(), "@"),
        Tok::Plus => ("+".to_string(), "+"),
        Tok::Minus => ("-".to_string(), "-"),
        Tok::Slash => ("/".to_string(), "SORT_DIRECTION"),
        Tok::Backslash => ("\\".to_string(), "SORT_DIRECTION"),
        Tok::Bang => ("!".to_string(), "!"),
        Tok::Number(n) => (
            num_text.unwrap_or(&n.to_string()).to_string(),
            "NUMBER",
        ),
        Tok::Float(f) => (py_json::py_repr_f64(*f), "FLOAT"),
        Tok::Id(s) => (s.clone(), "ID"),
        Tok::NamedOp(s) => (s.clone(), "NAMED_OPERATOR"),
        Tok::Where => ("where".to_string(), "WHERE"),
        Tok::WhereNot => ("wherenot".to_string(), "WHERENOT"),
        Tok::FilterOp(s) => (s.clone(), "FILTER_OP"),
        Tok::Bool(b) => (
            if *b { "True".to_string() } else { "False".to_string() },
            "BOOL",
        ),
        Tok::NullTok => ("null".to_string(), "NULL"),
        Tok::AndAnd => ("&&".to_string(), "AND"),
        Tok::OrOr => ("||".to_string(), "OR"),
    }
}

// ---------------------------------------------------------------------------
// Parser — ExtendedJsonPathParser (jsonpath_ng 1.16.0 grammar)
// ---------------------------------------------------------------------------

struct Parser {
    toks: Vec<TokT>,
    pos: usize,
    pending_lex: Option<JsonPathError>,
}

impl Parser {
    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.pos).map(|t| &t.tok)
    }
    fn peek_tokt(&self) -> Option<&TokT> {
        self.toks.get(self.pos)
    }
    fn next(&mut self) -> Option<Tok> {
        let t = self.toks.get(self.pos).map(|t| t.tok.clone());
        if t.is_some() {
            self.pos += 1;
        }
        t
    }
    fn parse_error(&self) -> JsonPathError {
        match self.peek_tokt() {
            None => match &self.pending_lex {
                Some(err) => err.clone(),
                None => JsonPathError::Parse("Parse error near the end of string!".to_string()),
            },
            Some(t) => {
                let (value, type_name) = describe_token(&t.tok, t.num_text.as_deref());
                JsonPathError::Parse(format!(
                    "Parse error at {}:{} near token {} ({})",
                    t.lineno, t.col, value, type_name
                ))
            }
        }
    }

    fn expect_eof(&mut self) -> Result<(), JsonPathError> {
        if self.pos < self.toks.len() {
            return Err(self.parse_error());
        }
        // Upstream always pulls one lookahead past the last token before it
        // can accept — a pending lexer error fires there even on a clean end.
        if let Some(err) = &self.pending_lex {
            return Err(err.clone());
        }
        Ok(())
    }

    // Precedence ladder, loosest first (PLY: earlier list entries are lower):
    // + - < * / < , < .. < . < | < & < where < wherenot < postfix < primary
    fn parse_jsonpath(&mut self) -> Result<Node, JsonPathError> {
        self.parse_add_sub()
    }

    /// NUMBER/FLOAT tokens at an arithmetic operand position are literals
    /// (upstream `jsonpath : NUMBER operator NUMBER|jsonpath` productions);
    /// everywhere else a bare NUMBER parses as a numeric field name.
    fn parse_arith_operand(&mut self, mul_div_level: bool) -> Result<Operand, JsonPathError> {
        match self.peek() {
            Some(Tok::Number(n)) => {
                let n = *n;
                self.next();
                Ok(Operand::Scalar(Value::from(n)))
            }
            Some(Tok::Float(f)) => {
                let f = *f;
                self.next();
                Ok(Operand::Scalar(serde_json::json!(f)))
            }
            _ => {
                if mul_div_level {
                    Ok(node_operand(self.parse_comma_level()?))
                } else {
                    Ok(node_operand(self.parse_mul_div()?))
                }
            }
        }
    }

    fn parse_add_sub(&mut self) -> Result<Node, JsonPathError> {
        if matches!(self.peek(), Some(Tok::Number(_)) | Some(Tok::Float(_))) {
            let save = self.pos;
            let literal = match self.next() {
                Some(Tok::Number(n)) => Some((Value::from(n), false)),
                Some(Tok::Float(f)) => Some((serde_json::json!(f), true)),
                _ => None,
            };
            if let Some((literal, is_float)) = literal {
                if matches!(
                    self.peek(),
                    Some(Tok::Plus) | Some(Tok::Minus) | Some(Tok::Star)
                ) {
                    let op = match self.peek() {
                        Some(Tok::Plus) => OpKind::Add,
                        Some(Tok::Minus) => OpKind::Sub,
                        _ => OpKind::Mul,
                    };
                    self.next();
                    let right = self.parse_arith_operand(true)?;
                    let mut left = Node::Operation {
                        left: Operand::Scalar(literal),
                        op,
                        right,
                    };
                    loop {
                        let op = match self.peek() {
                            Some(Tok::Plus) => OpKind::Add,
                            Some(Tok::Minus) => OpKind::Sub,
                            _ => break,
                        };
                        self.next();
                        let right = self.parse_arith_operand(false)?;
                        left = Node::Operation {
                            left: node_operand(left),
                            op,
                            right,
                        };
                    }
                    return Ok(left);
                }
                if is_float {
                    return Err(self.parse_error());
                }
            }
            self.pos = save;
        }
        let mut left = self.parse_mul_div()?;
        loop {
            let op = match self.peek() {
                Some(Tok::Plus) => OpKind::Add,
                Some(Tok::Minus) => OpKind::Sub,
                _ => break,
            };
            self.next();
            let right = self.parse_arith_operand(false)?;
            left = Node::Operation {
                left: node_operand(left),
                op,
                right,
            };
        }
        Ok(left)
    }

    fn parse_mul_div(&mut self) -> Result<Node, JsonPathError> {
        let mut left = self.parse_comma_level()?;
        while matches!(self.peek(), Some(Tok::Star)) {
            self.next();
            let right = self.parse_arith_operand(true)?;
            left = Node::Operation {
                left: node_operand(left),
                op: OpKind::Mul,
                right,
            };
        }
        Ok(left)
    }

    /// `fields : fields ',' fields` — comma chains merge bare-ID Fields.
    fn parse_comma_level(&mut self) -> Result<Node, JsonPathError> {
        let mut left = self.parse_dotdot_level()?;
        while matches!(self.peek(), Some(Tok::Comma)) {
            self.next();
            let right = self.parse_dotdot_level()?;
            match (&left, &right) {
                (Node::Fields(l), Node::Fields(r)) => {
                    let mut merged = l.clone();
                    merged.extend(r.clone());
                    left = Node::Fields(merged);
                }
                _ => return Err(self.parse_error()),
            }
        }
        Ok(left)
    }

    fn parse_dotdot_level(&mut self) -> Result<Node, JsonPathError> {
        let mut left = self.parse_dot_level()?;
        while matches!(self.peek(), Some(Tok::DotDot)) {
            self.next();
            // `$..[?(...)]` / `$..[*]`: a bracket DIRECTLY after '..' is the
            // descendant selector itself, not a child of it.
            let right = if matches!(self.peek(), Some(Tok::LBrack)) {
                self.next();
                self.parse_bracket_content()?
            } else {
                self.parse_dot_level()?
            };
            left = Node::Descendants(Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn parse_dot_level(&mut self) -> Result<Node, JsonPathError> {
        let mut left = self.parse_pipe_level()?;
        loop {
            match self.peek() {
                Some(Tok::Dot) => {
                    self.next();
                    let right = self.parse_pipe_level()?;
                    left = Node::Child(Box::new(left), Box::new(right));
                }
                // '[' binds to the accumulated chain, not the last segment
                // (upstream jsonpath_ng parser.py:172-185).
                Some(Tok::LBrack) => {
                    self.next();
                    left = self.parse_bracket_suffix(left)?;
                }
                Some(Tok::Pipe) => {
                    self.next();
                    let right = self.parse_amp_level()?;
                    left = Node::Union(Box::new(left), Box::new(right));
                }
                _ => break,
            }
        }
        Ok(left)
    }

    fn parse_pipe_level(&mut self) -> Result<Node, JsonPathError> {
        let mut left = self.parse_amp_level()?;
        while matches!(self.peek(), Some(Tok::Pipe)) {
            self.next();
            let right = self.parse_amp_level()?;
            left = Node::Union(Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn parse_amp_level(&mut self) -> Result<Node, JsonPathError> {
        let mut left = self.parse_where_level()?;
        while matches!(self.peek(), Some(Tok::Amp)) {
            self.next();
            let right = self.parse_where_level()?;
            left = Node::Intersect(Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn parse_where_level(&mut self) -> Result<Node, JsonPathError> {
        let mut left = self.parse_wherenot_level()?;
        while matches!(self.peek(), Some(Tok::Where)) {
            self.next();
            let right = self.parse_wherenot_level()?;
            left = Node::Where {
                left: Box::new(left),
                right: Box::new(right),
                negated: false,
            };
        }
        Ok(left)
    }

    fn parse_wherenot_level(&mut self) -> Result<Node, JsonPathError> {
        let mut left = self.parse_postfix()?;
        while matches!(self.peek(), Some(Tok::WhereNot)) {
            self.next();
            let right = self.parse_postfix()?;
            left = Node::Where {
                left: Box::new(left),
                right: Box::new(right),
                negated: true,
            };
        }
        Ok(left)
    }

    fn parse_postfix(&mut self) -> Result<Node, JsonPathError> {
        self.parse_primary()
    }

    fn parse_bracket_suffix(&mut self, parent: Node) -> Result<Node, JsonPathError> {
        let right = self.parse_bracket_content()?;
        Ok(Node::Child(Box::new(parent), Box::new(right)))
    }

    /// Contents of `[ ... ]` after the opening bracket was consumed (except
    /// the closing RBrack).
    fn parse_bracket_content(&mut self) -> Result<Node, JsonPathError> {
        let right = match self.peek() {
            Some(Tok::Star) => {
                // slice : '*' → Wildcard in jsonpath_ng >= 1.8.
                self.next();
                match self.next() {
                    Some(Tok::RBrack) => Node::Wildcard,
                    _ => return Err(self.parse_error()),
                }
            }
            Some(Tok::Question) => {
                self.next();
                let exprs = self.parse_expressions()?;
                if !matches!(self.peek(), Some(Tok::RBrack)) {
                    return Err(self.parse_error());
                }
                self.next();
                Node::Filter(exprs)
            }
            Some(Tok::Slash) | Some(Tok::Backslash) => {
                let mut sorts = Vec::new();
                loop {
                    match self.peek() {
                        Some(Tok::Slash) | Some(Tok::Backslash) => {
                            let rev = matches!(self.next(), Some(Tok::Backslash));
                            let path = self.parse_jsonpath()?;
                            sorts.push((Box::new(path), rev));
                        }
                        _ => break,
                    }
                    if matches!(self.peek(), Some(Tok::Comma)) {
                        self.next();
                    } else {
                        break;
                    }
                }
                match self.next() {
                    Some(Tok::RBrack) => Node::SortedThis(sorts),
                    _ => return Err(self.parse_error()),
                }
            }
            _ => {
                let right = self.parse_bracket_inner()?;
                if !matches!(self.peek(), Some(Tok::RBrack)) {
                    return Err(self.parse_error());
                }
                self.next();
                right
            }
        };
        Ok(right)
    }

    /// Contents of `[ ... ]` (except `*`, filters and sorts): NUMBER → Index,
    /// slices, or comma-separated IDs → Fields.
    fn parse_bracket_inner(&mut self) -> Result<Node, JsonPathError> {
        match self.peek().cloned() {
            Some(Tok::Number(n)) => {
                self.next();
                if matches!(self.peek(), Some(Tok::Colon)) {
                    return self.parse_slice_from(Some(n));
                }
                let mut indices = vec![n];
                while matches!(self.peek(), Some(Tok::Comma)) {
                    self.next();
                    match self.peek().cloned() {
                        Some(Tok::Number(next_n)) => {
                            self.next();
                            indices.push(next_n);
                        }
                        _ => return Err(self.parse_error()),
                    }
                }
                if indices.len() == 1 {
                    Ok(Node::Index(n))
                } else {
                    Ok(Node::Indices(indices))
                }
            }
            Some(Tok::Colon) => self.parse_slice_from(None),
            Some(Tok::Id(_)) => {
                let mut fields = Vec::new();
                loop {
                    match self.next() {
                        Some(Tok::Id(s)) => fields.push(s),
                        _ => return Err(self.parse_error()),
                    }
                    if matches!(self.peek(), Some(Tok::Comma)) {
                        self.next();
                    } else {
                        break;
                    }
                }
                Ok(Node::Fields(fields))
            }
            _ => Err(self.parse_error()),
        }
    }

    fn parse_slice_from(&mut self, start: Option<i64>) -> Result<Node, JsonPathError> {
        let mut start_val = start;
        if start_val.is_none() && matches!(self.peek(), Some(Tok::Number(_))) {
            if let Some(Tok::Number(n)) = self.next() {
                start_val = Some(n);
            }
        }
        match self.next() {
            Some(Tok::Colon) => {}
            _ => return Err(self.parse_error()),
        }
        let mut end_val: Option<i64> = None;
        if let Some(Tok::Number(n)) = self.peek().cloned() {
            self.next();
            end_val = Some(n);
        }
        let mut step_val: Option<i64> = None;
        if matches!(self.peek(), Some(Tok::Colon)) {
            self.next();
            if let Some(Tok::Number(n)) = self.peek().cloned() {
                self.next();
                step_val = Some(n);
            }
        }
        Ok(Node::Slice {
            start: start_val,
            end: end_val,
            step: step_val,
        })
    }

    fn parse_primary(&mut self) -> Result<Node, JsonPathError> {
        match self.peek().cloned() {
            Some(Tok::Dollar) => {
                self.next();
                Ok(Node::Root)
            }
            Some(Tok::At) => {
                self.next();
                Ok(Node::This)
            }
            Some(Tok::Star) => {
                self.next();
                Ok(Node::Wildcard)
            }
            Some(Tok::Number(n)) => {
                self.next();
                Ok(Node::Fields(vec![n.to_string()]))
            }
            Some(Tok::Id(s)) => {
                self.next();
                Ok(Node::Fields(vec![s]))
            }
            Some(Tok::LBrack) => {
                self.next();
                self.parse_bracket_content()
            }
            Some(Tok::LParen) => {
                self.next();
                let inner = self.parse_jsonpath()?;
                match self.next() {
                    Some(Tok::RParen) => Ok(inner),
                    _ => Err(self.parse_error()),
                }
            }
            Some(Tok::NullTok) => {
                self.next();
                Ok(Node::Fields(vec!["null".to_string()]))
            }
            Some(Tok::Bool(b)) => {
                self.next();
                Ok(Node::Fields(vec![
                    if b { "true" } else { "false" }.to_string()
                ]))
            }
            Some(Tok::NamedOp(s)) => {
                let (lineno, col) = self.peek_tokt().map(|t| (t.lineno, t.col)).unwrap_or((1, 0));
                self.next();
                self.named_operator(&s, lineno, col)
            }
            _ => Err(self.parse_error()),
        }
    }

    fn named_operator(
        &mut self,
        name: &str,
        lineno: usize,
        col: usize,
    ) -> Result<Node, JsonPathError> {
        let unknown = || {
            JsonPathError::Parse(format!(
                "Unknown named operator `{}` at {}:{}",
                name, lineno, col
            ))
        };
        match name {
            "this" => Ok(Node::This),
            "parent" => Ok(Node::Parent),
            "len" => Ok(Node::Len),
            "keys" => Ok(Node::Keys),
            "path" => Ok(Node::Path),
            "sorted" => Ok(Node::SortedThis(Vec::new())),
            "str()" => Ok(Node::Str),
            s if s.starts_with("split(") => {
                let inner = &s[6..s.len().saturating_sub(1)];
                let parts: Vec<&str> = inner.splitn(3, ',').map(|p| p.trim()).collect();
                if parts.len() != 3 {
                    return Err(unknown());
                }
                let chars = parts[0]
                    .trim_matches(|c| c == '\'' || c == '"')
                    .to_string();
                let segment = parts[1].to_string();
                let max_split: i64 = parts[2].parse().map_err(|_| unknown())?;
                Ok(Node::Split {
                    chars,
                    segment,
                    max_split,
                    method: s.to_string(),
                })
            }
            s if s.starts_with("sub(") => {
                let re = fancy_regex::Regex::new(r"sub\(/(.*)/,\s+(.*)\)")
                    .map_err(|e| runtime_err("re.error", format!("{}", e)))?;
                match re.captures(s).map_err(|e| runtime_err("re.error", format!("{}", e)))? {
                    Some(caps) => Ok(Node::Sub {
                        expr: caps
                            .get(1)
                            .map(|m| m.as_str().trim().to_string())
                            .unwrap_or_default(),
                        repl: caps
                            .get(2)
                            .map(|m| m.as_str().trim().to_string())
                            .unwrap_or_default(),
                    }),
                    None => Err(unknown()),
                }
            }
            _ => Err(unknown()),
        }
    }

    /// `expressions : and_expressions ('||' and_expressions)*` with `&&`/`&`
    /// conjunctions (inside `[?...]`).
    fn parse_expressions(&mut self) -> Result<Vec<ExprNode>, JsonPathError> {
        let mut left = self.parse_and_expressions()?;
        while matches!(self.peek(), Some(Tok::OrOr)) {
            self.next();
            let right = self.parse_and_expressions()?;
            // Flat Or operands (upstream p_expressions_or).
            if left.len() == 1 {
                if let Some(ExprNode::BoolOp {
                    is_or: true,
                    operands,
                }) = left.first_mut()
                {
                    operands.extend(conjunction_to_node(right));
                    continue;
                }
            }
            left = vec![ExprNode::BoolOp {
                is_or: true,
                operands: conjunction_to_node(left)
                    .into_iter()
                    .chain(conjunction_to_node(right))
                    .collect(),
            }];
        }
        Ok(left)
    }

    /// A conjunction: flat operand list (`&&`, deprecated `&`).
    fn parse_and_expressions(&mut self) -> Result<Vec<ExprNode>, JsonPathError> {
        let mut ops = self.parse_filter_operand()?;
        loop {
            match self.peek() {
                Some(Tok::AndAnd) | Some(Tok::Amp) => {
                    self.next();
                    ops.extend(self.parse_filter_operand()?);
                }
                _ => break,
            }
        }
        Ok(ops)
    }

    /// `operand : '(' expressions ')' | expression` — groups flatten.
    fn parse_filter_operand(&mut self) -> Result<Vec<ExprNode>, JsonPathError> {
        if matches!(self.peek(), Some(Tok::LParen)) {
            self.next();
            let inner = self.parse_expressions()?;
            if !matches!(self.peek(), Some(Tok::RParen)) {
                return Err(self.parse_error());
            }
            self.next();
            Ok(inner)
        } else {
            Ok(vec![ExprNode::Expr(self.parse_expression()?)])
        }
    }

    /// `expression : '!' jsonpath | jsonpath [FILTER_OP rhs]`.
    fn parse_expression(&mut self) -> Result<Expression, JsonPathError> {
        if matches!(self.peek(), Some(Tok::Bang)) {
            self.next();
            let target = self.parse_jsonpath()?;
            return Ok(Expression {
                target,
                op: Some(FilterOp::Not),
                value: None,
            });
        }
        let target = self.parse_jsonpath()?;
        if let Some(Tok::FilterOp(op)) = self.peek().cloned() {
            self.next();
            // singular_query RHS: '@...' or '$...' chains.
            if matches!(self.peek(), Some(Tok::At) | Some(Tok::Dollar)) {
                if op == "=~" {
                    return Err(JsonPathError::Parse(
                        "The regex operator requires a literal pattern, not a query".to_string(),
                    ));
                }
                let query = self.parse_singular_query()?;
                return Ok(Expression {
                    target,
                    op: Some(FilterOp::parse(&op)),
                    value: Some(ExprValue::Query(query)),
                });
            }
            let value = match self.peek().cloned() {
                Some(Tok::Id(s)) => {
                    self.next();
                    ExprValue::Literal(Some(Value::String(s)))
                }
                Some(Tok::Float(f)) => {
                    self.next();
                    ExprValue::Literal(Some(Value::Number(
                        crate::utils::py_json::number_from_f64_py(f),
                    )))
                }
                Some(Tok::Number(n)) => {
                    self.next();
                    ExprValue::Literal(Some(Value::from(n)))
                }
                Some(Tok::Bool(b)) => {
                    self.next();
                    ExprValue::Literal(Some(Value::Bool(b)))
                }
                Some(Tok::NullTok) => {
                    self.next();
                    ExprValue::Literal(None)
                }
                _ => return Err(self.parse_error()),
            };
            Ok(Expression {
                target,
                op: Some(FilterOp::parse(&op)),
                value: Some(value),
            })
        } else {
            Ok(Expression {
                target,
                op: None,
                value: None,
            })
        }
    }

    /// `singular_query : '@' | '$' | singular_query '.' singular_name |
    ///                   singular_query '[' ID ']' | singular_query '[' NUMBER ']'`
    fn parse_singular_query(&mut self) -> Result<Node, JsonPathError> {
        let mut node = match self.next() {
            Some(Tok::At) => Node::This,
            Some(Tok::Dollar) => Node::Root,
            _ => return Err(self.parse_error()),
        };
        loop {
            match self.peek() {
                Some(Tok::Dot) => {
                    self.next();
                    let field = match self.next() {
                        Some(Tok::Id(s)) => s,
                        Some(Tok::NullTok) => "null".to_string(),
                        Some(Tok::Bool(b)) => {
                            if b { "true".to_string() } else { "false".to_string() }
                        }
                        _ => return Err(self.parse_error()),
                    };
                    node = Node::Child(
                        Box::new(node),
                        Box::new(Node::Fields(vec![field])),
                    );
                }
                Some(Tok::LBrack) => {
                    self.next();
                    let inner = match self.next() {
                        Some(Tok::Id(s)) => Node::Fields(vec![s]),
                        Some(Tok::Number(n)) => Node::Index(n),
                        Some(Tok::NullTok) => Node::Fields(vec!["null".to_string()]),
                        Some(Tok::Bool(b)) => Node::Fields(vec![
                            if b { "true" } else { "false" }.to_string()
                        ]),
                        _ => return Err(self.parse_error()),
                    };
                    match self.next() {
                        Some(Tok::RBrack) => {
                            node = Node::Child(Box::new(node), Box::new(inner));
                        }
                        _ => return Err(self.parse_error()),
                    }
                }
                _ => break,
            }
        }
        Ok(node)
    }
}

/// Upstream converts single-field `Fields` operands into their string value
/// inside arithmetic operations.
fn node_operand(node: Node) -> Operand {
    match &node {
        Node::Fields(fields) if fields.len() == 1 => {
            Operand::Scalar(Value::String(fields[0].clone()))
        }
        _ => Operand::Path(Box::new(node)),
    }
}

/// `_conjunction` — a single expression stays bare; several become a flat
/// boolean conjunction (And).
fn conjunction_to_node(exprs: Vec<ExprNode>) -> Vec<ExprNode> {
    if exprs.len() == 1 {
        exprs
    } else {
        vec![ExprNode::BoolOp {
            is_or: false,
            operands: exprs,
        }]
    }
}

fn parse_path(path: &str) -> Result<Node, JsonPathError> {
    let (toks, pending_lex) = lex(path)?;
    let mut parser = Parser {
        toks,
        pos: 0,
        pending_lex,
    };
    let node = parser.parse_jsonpath()?;
    parser.expect_eof()?;
    Ok(node)
}


/// jsonpath-find: `$.a`×992 ok (stdout empty on `{}`), ×993 → RecursionError.
const JSONPATH_FIND_RECURSION_STEP_LIMIT: usize = 993;
/// jsonpath-parent: `$.a`×993 ok (stdout `null` on `{}`), ×994 → RecursionError.
const JSONPATH_PARENT_RECURSION_STEP_LIMIT: usize = 994;
/// jsonpath-singular: `$.a`×995 ok (stdout `true`), ×996 → RecursionError.
const JSONPATH_SINGULAR_RECURSION_STEP_LIMIT: usize = 996;

/// The exact upstream `RecursionError` shape — stderr must stay byte-exact
/// (`RecursionError: maximum recursion depth exceeded`, no other prefix).
fn recursion_error() -> JsonPathError {
    runtime_err("RecursionError", "maximum recursion depth exceeded")
}

fn step_depth(node: &Node) -> usize {
    match node {
        Node::Child(l, r)
        | Node::Descendants(l, r)
        | Node::Union(l, r)
        | Node::Intersect(l, r) => 1 + step_depth(l).max(step_depth(r)),
        Node::Where { left, right, .. } => 1 + step_depth(left).max(step_depth(right)),
        Node::Operation { left, right, .. } => {
            let l = match left {
                Operand::Path(n) => step_depth(n),
                Operand::Scalar(_) => 0,
            };
            let r = match right {
                Operand::Path(n) => step_depth(n),
                Operand::Scalar(_) => 0,
            };
            1 + l.max(r)
        }
        Node::Filter(expressions) => {
            1 + expressions.iter().map(exprnode_step_depth).max().unwrap_or(0)
        }
        Node::SortedThis(expressions) => {
            1 + expressions.iter().map(|(n, _)| step_depth(n)).max().unwrap_or(0)
        }
        _ => 0,
    }
}

fn exprnode_step_depth(node: &ExprNode) -> usize {
    match node {
        ExprNode::Expr(e) => {
            let query = match &e.value {
                Some(ExprValue::Query(n)) => step_depth(n),
                _ => 0,
            };
            step_depth(&e.target).max(query)
        }
        ExprNode::BoolOp { operands, .. } => {
            operands.iter().map(exprnode_step_depth).max().unwrap_or(0)
        }
    }
}

fn guard_recursion_depth(expression: &Node, limit: usize) -> Result<(), JsonPathError> {
    if step_depth(expression) >= limit {
        return Err(recursion_error());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Public helper API (testzeus_hercules.utils.jsonpath_helper)
// ---------------------------------------------------------------------------

#[inline]
fn unwrap_datum_value(arc: Arc<Datum<'_>>) -> Value {
    match Arc::try_unwrap(arc) {
        Ok(mut inner) => inner.take_value(),
        Err(arc) => arc.value.as_value().clone(),
    }
}

/// `find_json_path(doc, path)` — evaluate the JSONPath and return the list
/// of matched values (possibly empty). Parse/evaluation errors propagate as
/// [`JsonPathError`].
pub fn find_json_path(doc: &Value, path: &str) -> Result<Vec<Value>, JsonPathError> {
    let expression = parse_path(path)?;
    guard_recursion_depth(&expression, JSONPATH_FIND_RECURSION_STEP_LIMIT)?;
    let datum = Arc::new(Datum::wrap_ref(doc));
    let matches = find_node(&expression, &datum)?;
    drop(datum);
    Ok(matches.into_iter().map(unwrap_datum_value).collect())
}

/// `closest_parent_keys(doc, path)` — describe the closest resolvable parent
/// of `path`: `Value::Null` when nothing resolves, otherwise
/// `{"location": str, "keys": [..] | null}`.
pub fn closest_parent_keys(doc: &Value, path: &str) -> Result<Value, JsonPathError> {
    let expression = parse_path(path)?;
    guard_recursion_depth(&expression, JSONPATH_PARENT_RECURSION_STEP_LIMIT)?;
    // Walk up the expression tree: each .left strips the right-most segment.
    let mut candidates: Vec<Operand> = Vec::new();
    let mut node = expression;
    loop {
        // Nodes with a .left attribute: Child/Descendants/Union/Intersect/
        // Where/WhereNot and Operation (whose left may be a literal).
        let next = match &node {
            Node::Child(l, _)
            | Node::Descendants(l, _)
            | Node::Union(l, _)
            | Node::Intersect(l, _) => Some(Either::Node((**l).clone())),
            Node::Where { left, .. } => Some(Either::Node((**left).clone())),
            Node::Operation { left, .. } => Some(Either::Operand(left.clone())),
            _ => None,
        };
        match next {
            Some(Either::Node(n)) => {
                candidates.push(Operand::Path(Box::new(n.clone())));
                node = n;
            }
            Some(Either::Operand(o)) => {
                candidates.push(o.clone());
                match o {
                    Operand::Path(n) => node = *n,
                    Operand::Scalar(_) => break,
                }
            }
            None => break,
        }
    }
    let root_datum = Arc::new(Datum::wrap_ref(doc));
    for (position, candidate) in candidates.iter().enumerate() {
        // The bare root is only a meaningful "closest parent" when it is the
        // immediate parent.
        if position > 0
            && position == candidates.len() - 1
            && matches!(candidate, Operand::Path(n) if matches!(**n, Node::Root))
        {
            continue;
        }
        let candidate_node: &Node = match candidate {
            Operand::Path(n) => n,
            // Literal candidates have no find(); upstream raises AttributeError.
            Operand::Scalar(v) => {
                return Err(runtime_err(
                    "AttributeError",
                    format!("'{}' object has no attribute 'find'", python_type_name(v)),
                ))
            }
        };
        let matches = find_node(candidate_node, &root_datum)?;
        if matches.is_empty() {
            continue;
        }
        let value = matches[0].value.as_value();
        // jsonpath_ng renders an index segment as ".[0]"; normalize to "[0]".
        let location = node_to_str(candidate_node).replace(".[", "[");
        let location = if !location.starts_with('$') {
            if location.is_empty() {
                "$".to_string()
            } else {
                format!("$.{}", location)
            }
        } else {
            location
        };
        let mut out = Map::new();
        out.insert("location".to_string(), Value::String(location));
        match value {
            Value::Object(map) => {
                let mut keys: Vec<String> = map.keys().cloned().collect();
                keys.sort();
                out.insert(
                    "keys".to_string(),
                    Value::Array(keys.into_iter().map(Value::String).collect()),
                );
            }
            Value::Array(items) => {
                let keys: Vec<Value> = (0..std::cmp::min(items.len(), 20))
                    .map(|i| Value::String(format!("[{}]", i)))
                    .collect();
                out.insert("keys".to_string(), Value::Array(keys));
            }
            _ => {
                out.insert("keys".to_string(), Value::Null);
            }
        }
        return Ok(Value::Object(out));
    }
    Ok(Value::Null)
}

enum Either {
    Node(Node),
    Operand(Operand),
}

/// `is_singular_path(path)` — true when the path can select at most one
/// value (root/this/index/single named field chains only).
pub fn is_singular_path(path: &str) -> Result<bool, JsonPathError> {
    let expression = parse_path(path)?;
    guard_recursion_depth(&expression, JSONPATH_SINGULAR_RECURSION_STEP_LIMIT)?;
    Ok(singular(&expression))
}

fn singular(node: &Node) -> bool {
    match node {
        Node::Child(l, r) => singular(l) && singular(r),
        Node::Root | Node::This | Node::Index(_) | Node::Indices(_) => true,
        Node::Fields(fields) => fields.len() == 1 && fields[0] != "*",
        _ => false,
    }
}

/// `path_leaf_name(path)` — the plain field name of the right-most segment,
/// or None when the leaf is not a named field.
pub fn path_leaf_name(path: &str) -> Result<Option<String>, JsonPathError> {
    let mut leaf = parse_path(path)?;
    loop {
        let next = match &leaf {
            Node::Child(_, r)
            | Node::Descendants(_, r)
            | Node::Union(_, r)
            | Node::Intersect(_, r) => Some((**r).clone()),
            Node::Where { right, .. } => Some((**right).clone()),
            Node::Operation { right, .. } => match right {
                Operand::Path(n) => Some((**n).clone()),
                Operand::Scalar(_) => None,
            },
            _ => None,
        };
        match next {
            Some(n) => leaf = n,
            None => break,
        }
    }
    if let Node::Fields(fields) = &leaf {
        if !fields.is_empty() {
            return Ok(Some(fields[0].clone()));
        }
    }
    Ok(None)
}


#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn doc() -> Value {
        json!({
            "store": {
                "book": [
                    {"category": "reference", "author": "Nigel Rees", "title": "Sayings of the Century", "price": 8.95},
                    {"category": "fiction", "author": "Evelyn Waugh", "title": "Sword of Honour", "price": 12.99},
                    {"category": "fiction", "author": "Herman Melville", "title": "Moby Dick", "isbn": "0-553-21311-3", "price": 8.99}
                ],
                "bicycle": {"color": "red", "price": 19.95}
            },
            "expensive": 10
        })
    }

    #[test]
    fn find_root_chain_index_and_wildcard() {
        let d = doc();
        assert_eq!(
            find_json_path(&d, "$.expensive").unwrap(),
            vec![json!(10)]
        );
        assert_eq!(
            find_json_path(&d, "$.store.book[0].title").unwrap(),
            vec![json!("Sayings of the Century")]
        );
        let titles = find_json_path(&d, "$.store.book[*].title").unwrap();
        assert_eq!(titles.len(), 3);
        assert_eq!(titles[0], json!("Sayings of the Century"));
        // Bare-field rooted paths work too.
        assert_eq!(
            find_json_path(&json!({"a": {"b": 5}}), "a.b").unwrap(),
            vec![json!(5)]
        );
    }

    #[test]
    fn find_recursive_descent_and_slices() {
        let d = doc();
        let prices = find_json_path(&d, "$..price").unwrap();
        assert_eq!(prices, vec![json!(8.95), json!(12.99), json!(8.99), json!(19.95)]);
        assert_eq!(
            find_json_path(&d, "$.store.book[0:2].author").unwrap(),
            vec![json!("Nigel Rees"), json!("Evelyn Waugh")]
        );
        assert_eq!(
            find_json_path(&d, "$.store.book[-1:].title").unwrap(),
            vec![json!("Moby Dick")]
        );
        assert_eq!(
            find_json_path(&d, "$.store.bicycle.*").unwrap(),
            vec![json!("red"), json!(19.95)]
        );
    }

    #[test]
    fn find_filters_and_no_match() {
        let d = doc();
        let cheap = find_json_path(&d, "$.store.book[?(@.price < 9)].title").unwrap();
        assert_eq!(cheap, vec![json!("Sayings of the Century"), json!("Moby Dick")]);
        assert_eq!(find_json_path(&d, "$.nonexistent.deep").unwrap(), Vec::<Value>::new());
        // 1.16 semantics: integer indices apply only to arrays.
        assert_eq!(find_json_path(&json!({"a": "xy"}), "$.a[0]").unwrap(), Vec::<Value>::new());
        assert_eq!(
            find_json_path(&json!({"a": {"b": 1}}), "$.a[0]").unwrap(),
            Vec::<Value>::new()
        );
        // Negative index wraps.
        assert_eq!(
            find_json_path(&d, "$.store.book[-1].title").unwrap(),
            vec![json!("Moby Dick")]
        );
    }

    #[test]
    fn parse_errors_surface_parser_class() {
        let err = find_json_path(&json!({}), "$.a[?").unwrap_err();
        assert!(matches!(err, JsonPathError::Parse(_)));
        assert!(err.to_string().starts_with("JsonPathParserError"));
        let err2 = find_json_path(&json!({}), "$a").unwrap_err();
        assert!(matches!(err2, JsonPathError::Parse(_)));
        // `$[0,1]` unions are now VALID (upstream idx ',' idx production);
        // mixed number/slice unions remain parse errors upstream.
        let err3 = find_json_path(&json!({}), "$.a[0,1:2]").unwrap_err();
        assert!(matches!(err3, JsonPathError::Parse(_)));
    }

    #[test]
    fn closest_parent_keys_shapes() {
        let d = doc();
        // Upstream PLY binds brackets to the ACCUMULATED chain, so the
        // closest resolvable parent of `$.store.book[1]` is the book array
        // itself (matches upstream test_closest_parent_keys_handles_list_parent).
        let out = closest_parent_keys(&d, "$.store.book[1]").unwrap();
        assert_eq!(out["location"], json!("$.store.book"));
        assert_eq!(
            out["keys"],
            json!(["[0]", "[1]", "[2]"])
        );
        // With a trailing field segment the compound bracket parent is on
        // the spine: the parent of `...book[1].title` is book[1] itself.
        let outb = closest_parent_keys(&d, "$.store.book[1].title").unwrap();
        assert_eq!(outb["location"], json!("$.store.book[1]"));
        assert_eq!(
            outb["keys"],
            json!(["author", "category", "price", "title"])
        );

        let out2 = closest_parent_keys(&d, "$.store.missing.key").unwrap();
        assert_eq!(out2["location"], json!("$.store"));
        let keys = out2["keys"].as_array().unwrap();
        assert!(keys.contains(&json!("bicycle")));
        assert!(keys.contains(&json!("book")));

        // Scalar parent → keys null; unresolvable → null.
        let out3 = closest_parent_keys(&d, "$.expensive.nope").unwrap();
        assert_eq!(out3["location"], json!("$.expensive"));
        assert_eq!(out3["keys"], Value::Null);
        let out4 = closest_parent_keys(&d, "$.zzz.yy").unwrap();
        assert_eq!(out4, Value::Null);
    }

    #[test]
    fn singular_and_leaf_names() {
        assert!(is_singular_path("$").unwrap());
        assert!(is_singular_path("$.a.b").unwrap());
        assert!(is_singular_path("$.a[0]").unwrap());
        assert!(!is_singular_path("$.store.book[*].title").unwrap());
        assert!(!is_singular_path("$..price").unwrap());
        assert!(!is_singular_path("$.a[0:2]").unwrap());

        assert_eq!(path_leaf_name("$.a.b").unwrap().as_deref(), Some("b"));
        assert_eq!(path_leaf_name("$.a[0]").unwrap(), None);
        assert_eq!(path_leaf_name("$.a[*]").unwrap(), None);
        assert_eq!(path_leaf_name("$").unwrap(), None);
    }


    #[test]
    fn where_and_union_and_arithmetic() {
        // where: keep items having an isbn field.
        let d = doc();
        let with_isbn = find_json_path(&d, "$.store.book[?(@.isbn)].title").unwrap();
        assert_eq!(with_isbn, vec![json!("Moby Dick")]);
        // Union via '|'. PLY precedence ('|' tighter than '.') makes this
        // group as Child(Child(Root, Union(expensive, Root)), store.color):
        // the expensive match has no .store.bicycle.color, so only "red"
        // survives — matching upstream jsonpath-ng exactly.
        let both = find_json_path(&d, "$.expensive | $.store.bicycle.color").unwrap();
        assert_eq!(both, vec![json!("red")]);
        // Arithmetic named operators.
        assert_eq!(
            find_json_path(&json!({"a": 3}), "$.a+2").unwrap(),
            vec![json!(5)]
        );
        let div_err = find_json_path(&json!({"a": 3}), "$.a/2").unwrap_err();
        assert_eq!(
            div_err.to_string(),
            "JsonPathParserError: Parse error at 1:3 near token / (SORT_DIRECTION)"
        );
        // len named operator.
        assert_eq!(
            find_json_path(&d, "$.store.book.`len`").unwrap(),
            vec![json!(3)]
        );
    }


    fn parse_err(path: &str) -> String {
        match find_json_path(&json!({}), path) {
            Err(e) => e.to_string(),
            Ok(v) => panic!("expected parse error for {path}, got {v:?}"),
        }
    }

    #[test]
    fn jsonpath_ext_bracket_after_dot_accepted() {
        let d = json!({"a": 1, "": "empty key"});
        assert_eq!(find_json_path(&d, "$.[a]").unwrap(), vec![json!(1)]);
        assert_eq!(find_json_path(&d, "$.['a']").unwrap(), vec![json!(1)]);
        assert_eq!(find_json_path(&d, "$.['']").unwrap(), vec![json!("empty key")]);
        let dn = json!({"a": {"b": 7}});
        assert_eq!(find_json_path(&dn, "$.[a][b]").unwrap(), vec![json!(7)]);
        assert_eq!(find_json_path(&dn, "$.['a']['b']").unwrap(), vec![json!(7)]);
        assert_eq!(find_json_path(&json!({"0": 5}), "$.[0]").unwrap(), Vec::<Value>::new());
        assert_eq!(find_json_path(&json!([1,2,3]), "$.[1:2]").unwrap(), vec![json!(2)]);
        let vals = find_json_path(&json!({"x":1,"y":2}), "$.[*]").unwrap();
        assert_eq!(vals.len(), 2);
        let p = closest_parent_keys(&json!({"a":1}), "$.[a]").unwrap();
        assert_eq!(p["location"], json!("$"));
        assert_eq!(p["keys"], json!(["a"]));
        assert_eq!(path_leaf_name("$.[a]").unwrap().as_deref(), Some("a"));
        assert!(is_singular_path("$.[a]").unwrap());
    }

    #[test]
    fn jsonpath_ext_grouping_paren_outside_filter_rejected() {
        assert_eq!(
            parse_err("$(a)"),
            "JsonPathParserError: Parse error at 1:1 near token ( (()"
        );
        assert_eq!(
            parse_err("$.a(0)"),
            "JsonPathParserError: Parse error at 1:3 near token ( (()"
        );
        assert_eq!(
            parse_err("$.a(0).b"),
            "JsonPathParserError: Parse error at 1:3 near token ( (()"
        );
        assert_eq!(
            parse_err("a(0)"),
            "JsonPathParserError: Parse error at 1:1 near token ( (()"
        );
        assert_eq!(
            parse_err("$.a[(0)]"),
            "JsonPathParserError: Parse error at 1:4 near token ( (()"
        );
        assert_eq!(
            parse_err("(a)(b)"),
            "JsonPathParserError: Parse error at 1:3 near token ( (()"
        );
        assert_eq!(find_json_path(&json!({"a":1}), "(a)").unwrap(), vec![json!(1)]);
        assert_eq!(find_json_path(&json!({"a":1}), "(($.a))").unwrap(), vec![json!(1)]);
        assert_eq!(
            find_json_path(&json!({"a":{"b":2}}), "(a).b").unwrap(),
            vec![json!(2)]
        );
        assert_eq!(
            find_json_path(&json!({"a":1,"b":2}), "(a)|b").unwrap(),
            vec![json!(1), json!(2)]
        );
        assert!(closest_parent_keys(&json!({"a":1}), "$(a)").is_err());
    }

    #[test]
    fn jsonpath_ext_pipe_union_after_bracket() {
        let d = json!({"a": [1], "b": 2});
        assert_eq!(
            find_json_path(&d, "$.a[0] | $.b").unwrap(),
            vec![json!(2)]
        );
        assert_eq!(
            find_json_path(&json!([1,2]), "$[0] | $[1]").unwrap(),
            vec![json!(2)]
        );
        assert_eq!(
            find_json_path(&json!({"a":[1],"b":2,"c":3}), "$.a[0] | $.b | $.c").unwrap(),
            vec![json!(3), json!(3)]
        );
        let p = closest_parent_keys(&d, "$.a[0] | $.b").unwrap();
        assert_eq!(p["location"], json!("$.a[0] | $"));
        assert_eq!(p["keys"], Value::Null);
        let p2 = closest_parent_keys(&json!({"a":[1],"b":{"c":2}}), "$.a[0] | $.b.c").unwrap();
        assert_eq!(p2["location"], json!("$.a[0] | $.b"));
        assert_eq!(p2["keys"], json!(["c"]));
        assert_eq!(path_leaf_name("$.a[0] | $.b").unwrap().as_deref(), Some("b"));
        assert_eq!(path_leaf_name("$.a[0] | $.c").unwrap().as_deref(), Some("c"));
        assert!(!is_singular_path("$.a[0] | $.b").unwrap());
        assert_eq!(
            find_json_path(&json!({"a":1,"b":2,"c":3}), "$.a | $.b | $.c").unwrap(),
            vec![json!(3), json!(3)]
        );
    }

    #[test]
    fn jsonpath_ext_naked_slice_on_dict_is_empty() {
        let d = json!({"a": {"x": 1, "y": 2}});
        assert_eq!(find_json_path(&d, "$.a[:]").unwrap(), Vec::<Value>::new());
        assert_eq!(find_json_path(&d, "$[:]").unwrap(), Vec::<Value>::new());
        // Arrays keep full slice behavior.
        assert_eq!(
            find_json_path(&json!({"a":[1,2]}), "$.a[:]").unwrap(),
            vec![json!(1), json!(2)]
        );
        assert_eq!(
            find_json_path(&json!({"a":[1,2,3]}), "$.a[::2]").unwrap(),
            vec![json!(1), json!(3)]
        );
    }

    #[test]
    fn jsonpath_ext_slash_is_sort_direction_not_division() {
        assert_eq!(
            parse_err("1/2"),
            "JsonPathParserError: Parse error at 1:1 near token / (SORT_DIRECTION)"
        );
        assert_eq!(
            parse_err("$.a / 2"),
            "JsonPathParserError: Parse error at 1:4 near token / (SORT_DIRECTION)"
        );
        assert_eq!(
            parse_err("1.5/2"),
            "JsonPathParserError: Parse error at 1:3 near token / (SORT_DIRECTION)"
        );
        assert_eq!(
            parse_err("$.items[?(@.v / 0)]"),
            "JsonPathParserError: Parse error at 1:14 near token / (SORT_DIRECTION)"
        );
        assert_eq!(
            parse_err("$.a[?(@.v / 2 == 1)]"),
            "JsonPathParserError: Parse error at 1:10 near token / (SORT_DIRECTION)"
        );
        // Bare FLOAT cannot stand alone; PLY errors AT the lookahead.
        assert_eq!(
            parse_err("1.5"),
            "JsonPathParserError: Parse error near the end of string!"
        );
        // Multiplication still works.
        assert_eq!(
            find_json_path(&json!({"a": 3}), "$.a*2").unwrap(),
            vec![json!(6)]
        );
    }

    #[test]
    fn jsonpath_ext_filter_error_positions_peek_first() {
        assert_eq!(
            parse_err("$.a[?(@.v > 1))"),
            "JsonPathParserError: Parse error at 1:14 near token ) ())"
        );
        // Paren directly after FILTER_OP errors AT the paren, not the rhs.
        assert_eq!(
            parse_err("$.a[?(@.x==(1))]"),
            "JsonPathParserError: Parse error at 1:11 near token ( (()"
        );
        // Regex operand bracket errors AT the bracket.
        assert_eq!(
            parse_err("$.a[?(@.name =~ [1])]"),
            "JsonPathParserError: Parse error at 1:16 near token [ ([)"
        );
    }

    #[test]
    fn jsonpath_ext_regex_pattern_errors_and_type_error() {
        let d = json!({"a": [{"name": "x"}]});
        let err = find_json_path(&d, "$.a[?(@.name =~ 5)]").unwrap_err();
        assert_eq!(
            err.to_string(),
            "TypeError: first argument must be string or compiled pattern"
        );
        let err = find_json_path(&d, "$.a[?(@.name =~ true)]").unwrap_err();
        assert_eq!(
            err.to_string(),
            "TypeError: first argument must be string or compiled pattern"
        );
        // Broken patterns → PatternError (Python 3.13+ renamed re.error).
        let cases: &[(&str, &str)] = &[
            ("[", "unterminated character set at position 0"),
            ("(", "missing ), unterminated subpattern at position 0"),
            ("a(b", "missing ), unterminated subpattern at position 1"),
            ("(a(b", "missing ), unterminated subpattern at position 2"),
            (")", "unbalanced parenthesis at position 0"),
            ("a)", "unbalanced parenthesis at position 1"),
            ("(a))", "unbalanced parenthesis at position 3"),
            ("*", "nothing to repeat at position 0"),
            ("^*", "nothing to repeat at position 1"),
            ("{2}", "nothing to repeat at position 0"),
            ("a**", "multiple repeat at position 2"),
            ("x{1,2}{3,4}", "multiple repeat at position 6"),
            ("[z-a]", "bad character range z-a at position 1"),
            ("x{2,1}", "min repeat greater than max repeat at position 2"),
            ("(?<name>x)", "unknown extension ?<n at position 1"),
            ("(?P<x", "missing >, unterminated name at position 4"),
            (
                "(?L)x",
                "bad inline flags: cannot use 'L' flag with a str pattern at position 3",
            ),
        ];
        for (pattern, msg) in cases {
            let err = find_json_path(&d, &format!("$.a[?(@.name =~ \"{pattern}\")]")).unwrap_err();
            assert_eq!(err.to_string(), format!("PatternError: {msg}"), "pattern {pattern}");
        }
        // Valid-but-tricky patterns still compile (no false positives).
        assert_eq!(
            find_json_path(&d, "$.a[?(@.name =~ \"[a-z]+)\")]").unwrap_err().to_string(),
            "PatternError: unbalanced parenthesis at position 6"
        );
        assert_eq!(
            find_json_path(&d, "$.a[?(@.name =~ \"x\")]").unwrap(),
            vec![json!({"name": "x"})]
        );
        assert_eq!(
            find_json_path(&d, "$.a[?(@.name =~ \"\\\\w\")]").unwrap(),
            vec![json!({"name": "x"})]
        );
    }

    #[test]
    fn jsonpath_ext_float_render_two_digit_exponent() {
        // Arithmetic float results render using Python repr
        // (2-digit exponent), not ryu shortest form. Compare via the JSON
        // text: arbitrary_precision keeps the exact repr string.
        let d = json!({"a": 1e-7});
        let v = find_json_path(&d, "$.a*3").unwrap().remove(0);
        assert_eq!(v.to_string(), "3e-07");
        let d2 = json!({"a": 1e-7, "b": 2e-7});
        let v2 = find_json_path(&d2, "$.a+$.b").unwrap().remove(0);
        assert_eq!(v2.to_string(), "3e-07");
        // Integral results stay integers (i64 fast path).
        assert_eq!(
            find_json_path(&json!({"a": 3}), "$.a*2").unwrap(),
            vec![json!(6)]
        );
    }

    #[test]
    fn lexer_surrogate_marker_message() {
        let expr = crate::utils::py_json::surrogateescape_decode(b"\xff$.a");
        let err = find_json_path(&json!({"a": 1}), &expr).unwrap_err();
        match err {
            JsonPathError::Lexer(m) => assert_eq!(
                m,
                "Error on line 1, col 0: Unexpected character: \u{0}udcff "
            ),
            other => panic!("expected lexer error, got {other:?}"),
        }
        // A marker inside a quoted string is string content (value keeps the
        // marker; comparison against marker keys from the doc works).
        let expr2 = format!(
            "$['{}']",
            crate::utils::py_json::surrogateescape_decode(b"\xff")
        );
        let doc_text = format!(
            "{{\"{}\": 1}}",
            crate::utils::py_json::surrogateescape_decode(b"\xff")
        );
        let doc = crate::utils::py_json::parse_argv_text(&doc_text).unwrap();
        assert_eq!(find_json_path(&doc, &expr2).unwrap(), vec![json!(1)]);
    }


    fn dot_chain(n: usize) -> String {
        format!("$.{}", vec!["a"; n].join("."))
    }

    fn bracket_chain(n: usize) -> String {
        format!("${}", vec!["['a']"; n].join(""))
    }

    fn with_big_stack<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
        std::thread::Builder::new()
            .stack_size(256 * 1024 * 1024)
            .spawn(f)
            .unwrap()
            .join()
            .unwrap()
    }

    fn assert_recursion_error(err: JsonPathError) {
        assert_eq!(
            err.to_string(),
            "RecursionError: maximum recursion depth exceeded"
        );
        match err {
            JsonPathError::Runtime { class, message } => {
                assert_eq!(class, "RecursionError");
                assert_eq!(message, "maximum recursion depth exceeded");
            }
            other => panic!("expected Runtime RecursionError, got {other:?}"),
        }
    }

    #[test]
    fn recursion_guard_find_dot_boundary_992_993() {
        with_big_stack(|| {
            let empty = json!({});
            assert_eq!(
                find_json_path(&empty, &dot_chain(992)).unwrap(),
                Vec::<Value>::new()
            );
            assert_recursion_error(find_json_path(&empty, &dot_chain(993)).unwrap_err());
            assert_eq!(
                find_json_path(&json!({"a": 1}), &dot_chain(992)).unwrap(),
                Vec::<Value>::new()
            );
            assert_recursion_error(
                find_json_path(&json!({"a": 1}), &dot_chain(993)).unwrap_err(),
            );
        });
    }

    #[test]
    fn recursion_guard_find_bracket_boundary_992_993() {
        with_big_stack(|| {
            let empty = json!({});
            assert_eq!(
                find_json_path(&empty, &bracket_chain(992)).unwrap(),
                Vec::<Value>::new()
            );
            assert_recursion_error(find_json_path(&empty, &bracket_chain(993)).unwrap_err());
        });
    }

    #[test]
    fn recursion_guard_parent_boundary_993_994() {
        with_big_stack(|| {
            assert_eq!(
                closest_parent_keys(&json!({}), &dot_chain(993)).unwrap(),
                Value::Null
            );
            assert_recursion_error(
                closest_parent_keys(&json!({}), &dot_chain(994)).unwrap_err(),
            );
        });
    }

    #[test]
    fn recursion_guard_singular_boundary_995_996() {
        assert_eq!(is_singular_path(&dot_chain(995)).unwrap(), true);
        assert_recursion_error(is_singular_path(&dot_chain(996)).unwrap_err());
    }

    #[test]
    fn recursion_guard_leaf_has_no_guard() {
        with_big_stack(|| {
            assert_eq!(path_leaf_name(&dot_chain(10000)).unwrap().as_deref(), Some("a"));
            assert_eq!(path_leaf_name(&bracket_chain(10000)).unwrap().as_deref(), Some("a"));
        });
    }

    #[test]
    fn recursion_guard_anti_over_trigger_samples() {
        with_big_stack(|| {
            let empty = json!({});
            // 1. find dot ×991 (N_max−1), doc {} → no match.
            assert_eq!(
                find_json_path(&empty, &dot_chain(991)).unwrap(),
                Vec::<Value>::new()
            );
            // 2. find dot ×990 (N_max−2), doc {"a":1} → single match then dead end.
            assert_eq!(
                find_json_path(&json!({"a": 1}), &dot_chain(990)).unwrap(),
                Vec::<Value>::new()
            );
            // 3. find ×300, doc nested ×300 with innermost "leaf" → real match.
            let mut deep = json!("leaf");
            for _ in 0..300 {
                deep = json!({ "a": deep });
            }
            assert_eq!(
                find_json_path(&deep, &dot_chain(300)).unwrap(),
                vec![json!("leaf")]
            );
            // 4. find bracket ×991 (bracket N_max−1), doc {} → no match.
            assert_eq!(
                find_json_path(&empty, &bracket_chain(991)).unwrap(),
                Vec::<Value>::new()
            );
            // 5. parent ×992 (N_max−1) → null.
            assert_eq!(
                closest_parent_keys(&empty, &dot_chain(992)).unwrap(),
                Value::Null
            );
            // 6. leaf ×499 → "a" (no guard below 65000).
            assert_eq!(path_leaf_name(&dot_chain(499)).unwrap().as_deref(), Some("a"));
            // 7. singular ×994 (N_max−1) → true.
            assert_eq!(is_singular_path(&dot_chain(994)).unwrap(), true);
        });
    }

    fn build_scenario3_dom() -> (Value, Vec<Value>) {
        let mut sections = Vec::with_capacity(10);
        let mut expected = Vec::with_capacity(250);
        let mut idx = 0usize;
        for s in 0..10 {
            let mut widgets = Vec::with_capacity(50);
            for w in 0..50 {
                let disabled = idx % 2 == 1;
                let price = (idx as f64) * 1.5 + 0.25;
                if !disabled {
                    expected.push(json!(price));
                }
                widgets.push(json!({
                    "id": format!("widget-{idx}"),
                    "type": if idx % 3 == 0 { "card" } else { "button" },
                    "attributes": {
                        "disabled": disabled,
                        "price": price,
                        "label": format!("Section {s} Widget {w}"),
                        "tags": ["ui", "dom", "widget"]
                    }
                }));
                idx += 1;
            }
            sections.push(json!({
                "id": format!("section-{s}"),
                "widgets": widgets
            }));
        }
        (
            json!({
                "page": {
                    "title": "Scenario 3 Catalog",
                    "sections": sections
                }
            }),
            expected,
        )
    }

    #[test]
    fn nested_filter_500_widgets_100_iters() {
        let (doc, expected) = build_scenario3_dom();
        assert_eq!(expected.len(), 250);
        let query = "$.page.sections[*].widgets[?(@.attributes.disabled == false)].attributes.price";
        let t0 = std::time::Instant::now();
        for _ in 0..100 {
            let out = find_json_path(&doc, query).unwrap();
            assert_eq!(out, expected);
        }
        let elapsed = t0.elapsed();
        eprintln!(
            "AFTER_100_ITERS_MS={:.3} ({:.3}s)",
            elapsed.as_secs_f64() * 1000.0,
            elapsed.as_secs_f64()
        );
        if !cfg!(debug_assertions) {
            assert!(
                elapsed.as_secs_f64() < 1.0,
                "Scenario 3 (100 iters) exceeded 1s in release mode: {:?}",
                elapsed
            );
        }
    }

    #[test]
    fn shared_datum_operators_and_edge_cases() {
        // 1. Insertion order preservation (`preserve_order`) across wildcard, `keys`, `str()`.
        let ordered = py_json::parse(r#"{"z":1,"a":2,"m":3}"#).unwrap();
        assert_eq!(
            find_json_path(&ordered, "$.*").unwrap(),
            vec![json!(1), json!(2), json!(3)]
        );
        assert_eq!(
            find_json_path(&ordered, "$.`keys`").unwrap(),
            vec![json!("z"), json!("a"), json!("m")]
        );
        assert_eq!(
            find_json_path(&ordered, "$.`str()`").unwrap(),
            vec![json!("{'z': 1, 'a': 2, 'm': 3}")]
        );
        assert_eq!(
            find_json_path(&ordered, "$.`sorted`").unwrap(),
            vec![json!(["a", "m", "z"])]
        );

        // 2. `arbitrary_precision` numbers, bigints, NaN/Infinity preserved verbatim.
        let nums = py_json::parse(
            r#"{"big":123456789012345678901234567890,"small":3e-07,"nan":NaN,"inf":Infinity}"#,
        )
        .unwrap();
        assert_eq!(
            py_json::dump(&find_json_path(&nums, "$.big").unwrap()[0]),
            "123456789012345678901234567890"
        );
        assert_eq!(
            py_json::dump(&find_json_path(&nums, "$.small").unwrap()[0]),
            "3e-07"
        );
        assert_eq!(
            py_json::dump(&find_json_path(&nums, "$.nan").unwrap()[0]),
            "NaN"
        );
        assert_eq!(
            py_json::dump(&find_json_path(&nums, "$.inf").unwrap()[0]),
            "Infinity"
        );

        // 3. Parent & Root climbing across filters and nested paths.
        let d = doc();
        assert_eq!(
            find_json_path(&d, "$.store.book[0].author.`parent`.title").unwrap(),
            vec![json!("Sayings of the Century")]
        );
        let parent_err = find_json_path(&d, "$.`parent`").unwrap_err();
        assert_eq!(
            parent_err.to_string(),
            "AssertionError: Parent.find requires a context datum"
        );
        let root_filter = json!({
            "target": 20,
            "items": [{"id": 1, "v": 10}, {"id": 2, "v": 20}, {"id": 3, "v": 30}]
        });
        assert_eq!(
            find_json_path(&root_filter, "$.items[?(@.v == $.target)].id").unwrap(),
            vec![json!(2)]
        );
        assert_eq!(
            find_json_path(&json!({"a": {"b": 1}}), "$.a.b.$.a.b").unwrap(),
            vec![json!(1)]
        );

        // 4. Path, Len, Split, Sub, Indices, Slice, Where.
        assert_eq!(
            find_json_path(&d, "$.store.book[0].`path`").unwrap(),
            vec![json!("[0]")]
        );
        assert_eq!(
            find_json_path(&d, "$.store.`path`").unwrap(),
            vec![json!("store")]
        );
        assert_eq!(
            find_json_path(&d, "$.`path`").unwrap(),
            vec![json!("$")]
        );
        assert_eq!(
            find_json_path(&json!({"with space": 1}), "$.['with space'].`path`").unwrap(),
            vec![json!("'with space'")]
        );
        assert_eq!(
            find_json_path(&d, "$.store.book[-1].`path`").unwrap(),
            vec![json!("[-1]")]
        );
        assert_eq!(
            find_json_path(&json!({"s": "a😀b"}), "$.s.`len`").unwrap(),
            vec![json!(3)]
        );
        assert_eq!(
            find_json_path(&json!({"s": "a-b-c"}), "$.s.`split(-, 1, -1)`").unwrap(),
            vec![json!("b")]
        );
        assert_eq!(
            find_json_path(&json!({"s": "a-b-c"}), "$.s.`split(-, *, -1)`").unwrap(),
            vec![json!(["a", "b", "c"])]
        );
        assert_eq!(
            find_json_path(&json!({"s": "aaab"}), "$.s.`sub(/a+/, X)`").unwrap(),
            vec![json!("Xb")]
        );
        assert_eq!(
            find_json_path(&root_filter, "$.items[2,0,2].id").unwrap(),
            vec![json!(3), json!(1), json!(3)]
        );
        assert_eq!(
            find_json_path(&root_filter, "$.items[::-1].id").unwrap(),
            vec![json!(3), json!(2), json!(1)]
        );
        assert_eq!(
            find_json_path(&d["store"]["book"], "(* wherenot isbn).title").unwrap(),
            vec![json!("Sayings of the Century"), json!("Sword of Honour")]
        );
        assert_eq!(
            find_json_path(&d["store"]["book"], "(* where isbn).title").unwrap(),
            vec![json!("Moby Dick")]
        );

        // 5. SortedThis (Owned Arc<Value> path) chained into Filter, Fields, and arithmetic.
        assert_eq!(
            find_json_path(&d, "$.store.book[/price][?(@.price < 10)].title").unwrap(),
            vec![json!("Sayings of the Century"), json!("Moby Dick")]
        );
        assert_eq!(
            find_json_path(&d, "$.store.book[\\price][0].title").unwrap(),
            vec![json!("Sword of Honour")]
        );
        assert_eq!(
            find_json_path(&json!({"a": 3, "b": 4}), "$.a + $.b * 2").unwrap(),
            vec![json!(11)]
        );
        assert_eq!(
            find_json_path(&json!({"items": [3, 1, 2]}), "$.items.`sorted`[0]").unwrap(),
            vec![json!(1)]
        );

        // 6. Descendants with filter & closest_parent_keys on nested DOM.
        let (s3_doc, s3_expected) = build_scenario3_dom();
        assert_eq!(
            find_json_path(&s3_doc, "$.page.sections[*].widgets[?(@.attributes.disabled == false)].attributes.price").unwrap(),
            s3_expected
        );
        assert_eq!(
            find_json_path(&s3_doc, "$..widgets[?(@.attributes.disabled == false)].attributes.price").unwrap(),
            s3_expected
        );
        let parent_info = closest_parent_keys(&s3_doc, "$.page.sections[0].widgets[0].missing").unwrap();
        assert_eq!(parent_info["location"], json!("$.page.sections[0].widgets[0]"));
        assert_eq!(parent_info["keys"], json!(["attributes", "id", "type"]));
    }
}
