#![forbid(unsafe_code)]

use crate::intelligence::pycompat::py_splitlines;

use std::cmp::max;

/// One round-trip node (the `yaml.nodes` subset the safe loader produces:
/// typed scalars, sequences, insertion-ordered mappings).
#[derive(Debug, Clone, PartialEq)]
pub enum RtNode {
    Scalar(RtScalar),
    Seq(Vec<RtNode>),
    Map(Vec<(RtScalar, RtNode)>),
}

/// A typed scalar: the resolver tag rides along (the emitter derives its
/// style and any explicit tag from it).
#[derive(Debug, Clone, PartialEq)]
pub enum RtScalar {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    /// Typed timestamp holding the dump text (pyyaml `isoformat` /
    /// `isoformat(' ')` of the constructed date/datetime).
    Ts(String),
}

impl RtScalar {
    /// Python object equality for dict keys (`1 == 1.0 == True`; timestamps
    /// compare by dump text; cross-kind unequal otherwise).
    pub fn py_eq(&self, other: &RtScalar) -> bool {
        match (self, other) {
            (RtScalar::Null, RtScalar::Null) => true,
            (RtScalar::Str(a), RtScalar::Str(b)) => a == b,
            (RtScalar::Ts(a), RtScalar::Ts(b)) => a == b,
            (a, b) => match (a.py_num(), b.py_num()) {
                (Some(x), Some(y)) => x == y,
                _ => false,
            },
        }
    }

    /// Python numeric value (`bool`/`int`/`float`; `None` = not a number).
    pub fn py_num(&self) -> Option<f64> {
        match self {
            RtScalar::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
            RtScalar::Int(i) => Some(*i as f64),
            RtScalar::Float(f) => Some(*f),
            _ => None,
        }
    }
}

fn is_non_printable_char(c: char) -> bool {
    let cp = c as u32;
    !(cp == 0x09
        || cp == 0x0A
        || cp == 0x0D
        || (0x20..=0x7E).contains(&cp)
        || cp == 0x85
        || (0xA0..=0xD7FF).contains(&cp)
        || (0xE000..=0xFFFD).contains(&cp)
        || (0x1_0000..=0x10_FFFF).contains(&cp))
}

/// Load a YAML document with pyyaml-6.0.3 `safe_load` semantics.
/// `Err` = the upstream loader would have raised (the caller keeps the raw
/// text).
pub fn yaml_safe_load_rt(text: &str) -> Result<RtNode, String> {
    if text.chars().any(is_non_printable_char) {
        return Err("unacceptable character: special characters are not allowed".to_string());
    }
    let mut lines = py_splitlines(text);
    // A tab cannot start any token (pyyaml ScannerError); check every line
    // up front (block-scalar content starting with a tab is therefore also
    // rejected — bounded subset edge).
    if lines.iter().any(|l| l.starts_with('\t')) {
        return Err("found character '\\t' that cannot start any token".to_string());
    }
    // Trailing blank lines from the split are inert.
    while lines.last().map(|l| l.trim().is_empty()).unwrap_or(false) {
        lines.pop();
    }
    let mut parser = RtParser { lines, pos: 0 };
    parser.parse_document()
}

struct RtParser {
    lines: Vec<String>,
    pos: usize,
}

impl RtParser {
    fn peek_line(&self) -> Option<&str> {
        self.lines.get(self.pos).map(|l| l.as_str())
    }

    fn take_line(&mut self) -> String {
        let line = self.lines[self.pos].clone();
        self.pos += 1;
        line
    }

    /// Skip blank and full-line-comment lines (the scanner eats both).
    fn skip_inert(&mut self) {
        while let Some(line) = self.peek_line() {
            if strip_comment(line).trim().is_empty() {
                self.pos += 1;
            } else {
                return;
            }
        }
    }

    /// `---` / `...` document markers at column 0 (optionally with a
    /// trailing comment).
    fn is_doc_marker(line: &str) -> bool {
        let raw = line.trim_end();
        raw == "---"
            || raw == "..."
            || raw.starts_with("--- ")
            || raw.starts_with("... ")
            || raw.starts_with("---\t")
            || raw.starts_with("...\t")
    }

    fn parse_document(&mut self) -> Result<RtNode, String> {
        self.skip_inert();
        if self.peek_line().map(RtParser::is_doc_marker).unwrap_or(false) {
            let line = self.take_line();
            if line.trim_end().starts_with("...") {
                // `...` before any content: an empty (null) document.
                return Ok(RtNode::Scalar(RtScalar::Null));
            }
            // Explicit document start; content follows (or the doc is empty).
            self.skip_inert();
            if self.peek_line().map(RtParser::is_doc_marker).unwrap_or(false) {
                return Ok(RtNode::Scalar(RtScalar::Null));
            }
            if self.pos >= self.lines.len() {
                return Ok(RtNode::Scalar(RtScalar::Null));
            }
        }
        self.parse_block(usize::MAX)
    }

    /// Parse the block starting at the current line whose content indent is
    /// the current line's indent; `boundary` is the enclosing block's indent
    /// (continuation lines must sit above it).
    fn parse_block(&mut self, boundary: usize) -> Result<RtNode, String> {
        self.skip_inert();
        let line = match self.peek_line() {
            None => return Ok(RtNode::Scalar(RtScalar::Null)),
            Some(line) => line,
        };
        let ind = indent_of(line);
        // `usize::MAX` boundary = the root block (any first-line indent is
        // valid, matching the scanner's first-token handling).
        if boundary != usize::MAX && ind <= boundary {
            return Ok(RtNode::Scalar(RtScalar::Null));
        }
        let content = strip_comment(line);
        let trimmed = content.trim();
        if trimmed == "-" || trimmed.starts_with("- ") {
            self.parse_seq(ind)
        } else if trimmed.starts_with('{') || trimmed.starts_with('[') {
            // A flow collection opening a block position (e.g. the root
            // `{ a: 1 }` document or the value of `k:` on the following
            // line); it must close on its line and end the document.
            let node = parse_flow_text(trimmed)?;
            self.pos += 1;
            self.skip_inert();
            if self.pos < self.lines.len() && !RtParser::is_doc_marker(self.lines[self.pos].as_str()) {
                return Err("unexpected content after the flow document".to_string());
            }
            Ok(node)
        } else if yaml_split_key(trimmed).is_some() {
            self.parse_map(ind)
        } else {
            self.parse_scalar_block(ind)
        }
    }

    // -- scalar blocks --------------------------------------------------------

    /// Root/child plain-or-quoted scalar block with continuation folding.
    fn parse_scalar_block(&mut self, indent: usize) -> Result<RtNode, String> {
        let line = strip_comment(&self.take_line());
        // Root/child scalars route through the shared inline-value reader so
        // quoted/flow/tag shapes unquote like safe_load would.
        let node = self.read_inline_value(line.trim(), indent)?;
        // Nothing may follow a scalar document but inert lines and the next
        // document's marker.
        self.skip_inert();
        if self.pos < self.lines.len() && !RtParser::is_doc_marker(self.lines[self.pos].as_str()) {
            return Err("unexpected content after the scalar document".to_string());
        }
        Ok(node)
    }

    /// Plain scalar text plus more-indented continuation lines, folded with
    /// single spaces (pyyaml plain-scalar folding).
    fn read_scalar_with_continuations(&mut self, first: &str, boundary: usize) -> Result<RtScalar, String> {
        if plain_scalar_value_breaks_at_colon(first) {
            return Err("mapping values are not allowed here".to_string());
        }
        let mut parts: Vec<String> = Vec::new();
        if !first.is_empty() {
            parts.push(first.to_string());
        }
        loop {
            match self.peek_line() {
                None => break,
                Some(line) => {
                    let ind = indent_of(line);
                    if ind <= boundary || (ind == 0 && RtParser::is_doc_marker(line)) {
                        break;
                    }
                    let content = strip_comment(line);
                    let trimmed = content.trim();
                    if trimmed.is_empty() {
                        return Err("blank line inside a multi-line plain scalar".to_string());
                    }
                    if trimmed == "-" || trimmed.starts_with("- ") || yaml_split_key(trimmed).is_some() {
                        // A sequence entry or `key:` shape inside a plain
                        // scalar continuation is a scanner error upstream.
                        return Err(format!("mapping values are not allowed at '{}'", trimmed));
                    }
                    self.pos += 1;
                    parts.push(trimmed.to_string());
                }
            }
        }
        if parts.is_empty() {
            return Ok(RtScalar::Null);
        }
        resolve_plain(&parts.join(" "))
    }

    // -- sequences ------------------------------------------------------------

    fn parse_seq(&mut self, indent: usize) -> Result<RtNode, String> {
        let mut items: Vec<RtNode> = Vec::new();
        loop {
            self.skip_inert();
            let line = match self.peek_line() {
                None => break,
                Some(line) => line,
            };
            let ind = indent_of(line);
            if ind < indent {
                break;
            }
            if ind > indent {
                return Err(format!("unexpected indentation at '{}'", line.trim()));
            }
            let content = strip_comment(line);
            let trimmed = content.trim();
            if !(trimmed == "-" || trimmed.starts_with("- ")) {
                break;
            }
            self.pos += 1;
            if trimmed == "-" {
                // Bare dash: nested block or a null item.
                self.skip_inert();
                let nested = match self.peek_line() {
                    None => None,
                    Some(next) => {
                        let next_ind = indent_of(next);
                        if next_ind > indent {
                            Some(self.parse_block(indent)?)
                        } else {
                            None
                        }
                    }
                };
                items.push(nested.unwrap_or(RtNode::Scalar(RtScalar::Null)));
                continue;
            }
            // Item content column: after the dash and its following spaces.
            let after_dash = &content[ind + 1..];
            let item_ws = after_dash.len() - after_dash.trim_start_matches(' ').len();
            let item_text = after_dash.trim_start();
            let item = self.parse_seq_item(item_text, indent + 1 + item_ws, indent)?;
            items.push(item);
        }
        Ok(RtNode::Seq(items))
    }

    fn parse_seq_item(&mut self, item_text: &str, content_indent: usize, seq_indent: usize) -> Result<RtNode, String> {
        if item_text.starts_with('{') || item_text.starts_with('[') {
            let node = parse_flow_text(item_text)?;
            return Ok(node);
        }
        if item_text.starts_with("- ") || item_text == "-" {
            // Nested sequence item (`- - x`): re-anchor the inner dash at its
            // own column so the recursive parse_seq consumes the following
            // items at that indent.
            let inner_offset = item_text.len() - item_text.trim_start_matches(' ').len();
            let inner_indent = content_indent + inner_offset;
            let rewritten = format!("{}{}", " ".repeat(inner_indent), item_text.trim_start_matches(' '));
            self.lines[self.pos - 1] = rewritten;
            self.pos -= 1;
            return self.parse_seq(inner_indent);
        }
        if let Some((key_raw, rest)) = yaml_split_key(item_text) {
            // Map-in-seq (`- b: 1`): a block map whose first entry lives on
            // the dash line; sibling entries sit at the content column.
            let mut map: Vec<(RtScalar, RtNode)> = Vec::new();
            self.read_map_entry(&mut map, &key_raw, &rest, content_indent)?;
            loop {
                self.skip_inert();
                let line = match self.peek_line() {
                    None => break,
                    Some(line) => line,
                };
                let ind = indent_of(line);
                if ind != content_indent {
                    break;
                }
                let content = strip_comment(line);
                let (key_raw, rest) = match yaml_split_key(content.trim()) {
                    Some(pair) => pair,
                    None => return Err(format!("mapping values are not allowed at '{}'", content.trim())),
                };
                self.pos += 1;
                self.read_map_entry(&mut map, &key_raw, &rest, content_indent)?;
            }
            return Ok(RtNode::Map(map));
        }
        self.read_inline_value(item_text, seq_indent)
    }

    // -- mappings -------------------------------------------------------------

    fn parse_map(&mut self, indent: usize) -> Result<RtNode, String> {
        let mut map: Vec<(RtScalar, RtNode)> = Vec::new();
        loop {
            self.skip_inert();
            let line = match self.peek_line() {
                None => break,
                Some(line) => line,
            };
            let ind = indent_of(line);
            if ind < indent {
                break;
            }
            if ind > indent {
                return Err(format!("unexpected indentation at '{}'", line.trim()));
            }
            let content = strip_comment(line);
            let trimmed = content.trim();
            if trimmed == "-" || trimmed.starts_with("- ") {
                // A block sequence at the mapping indent after mapping
                // entries is a parser error upstream (a null-valued key
                // consumes its same-indent sequence as its value instead).
                return Err(format!("block sequence entries are not allowed at '{}'", trimmed));
            }
            let (key_raw, rest) = match yaml_split_key(trimmed) {
                Some(pair) => pair,
                None => return Err(format!("could not find expected ':' at '{}'", trimmed)),
            };
            self.pos += 1;
            self.read_map_entry(&mut map, &key_raw, &rest, indent)?;
        }
        Ok(RtNode::Map(map))
    }

    /// One `key: value` mapping entry (shared by block maps and map-in-seq).
    fn read_map_entry(&mut self, map: &mut Vec<(RtScalar, RtNode)>, key_raw: &str, rest: &str, key_indent: usize) -> Result<(), String> {
        if is_merge_key(key_raw) {
            let value = self.read_inline_value(rest, key_indent)?;
            merge_into(map, &value)?;
            return Ok(());
        }
        let key = resolve_key(key_raw)?;
        let value = self.read_inline_value(rest, key_indent)?;
        map_insert(map, key, value);
        Ok(())
    }

    /// The value part of `key: rest` / `- rest`: flow collection, block
    /// scalar header, quoted scalar (possibly multi-line), explicit tag, or
    /// plain scalar with continuation folding. The cursor sits on the line
    /// after the key line.
    fn read_inline_value(&mut self, rest: &str, boundary: usize) -> Result<RtNode, String> {
        // pyyaml skips only spaces after `key:` — a tab cannot start any
        // token, and NBSP (U+00A0) is scalar content, never whitespace.
        let rest = rest.trim_start_matches(' ');
        if rest.starts_with('\t') {
            return Err("found character '\\t' that cannot start any token".to_string());
        }
        let rest = rest.trim_end_matches([' ', '\t']);
        if rest.is_empty() {
            // Null value, a child block, or a same-indent sequence.
            self.skip_inert();
            return match self.peek_line() {
                None => Ok(RtNode::Scalar(RtScalar::Null)),
                Some(next) => {
                    let ind = indent_of(next);
                    if ind > boundary {
                        self.parse_block(boundary)
                    } else {
                        let content = strip_comment(next);
                        let trimmed = content.trim();
                        if ind == boundary && (trimmed == "-" || trimmed.starts_with("- ")) {
                            self.parse_seq(boundary)
                        } else {
                            Ok(RtNode::Scalar(RtScalar::Null))
                        }
                    }
                }
            };
        }
        if rest.starts_with('{') || rest.starts_with('[') {
            return Ok(parse_flow_text(rest)?);
        }
        let head = rest.chars().next().unwrap_or('\0');
        if head == '|' || head == '>' {
            return self.read_block_scalar(rest, boundary);
        }
        if rest.starts_with("!!") {
            return self.read_tagged_value(rest, boundary);
        }
        if rest.starts_with('&') || rest.starts_with('*') || rest.starts_with('!') {
            return Err("anchors, aliases and custom tags are outside the round-trip subset".to_string());
        }
        if rest.starts_with('\'') || rest.starts_with('"') {
            let open_quote = rest.chars().next().unwrap_or('"');
            let (value, consumed, closed, pending_escape) = read_quoted_partial(rest)?;
            if closed {
                let tail = strip_comment(&rest[byte_offset(rest, consumed)..]);
                if !tail.trim().is_empty() {
                    return Err(format!("unexpected content after quoted scalar: '{}'", tail.trim()));
                }
                return Ok(RtNode::Scalar(RtScalar::Str(value)));
            }
            // Multi-line quoted scalar: fold each continuation line's break
            // to a space (pyyaml flow-scalar folding); the continuation line
            // is parsed against a synthetic re-opening of the same quote.
            let mut value = value;
            let mut pending_escape = pending_escape && open_quote == '"';
            loop {
                match self.peek_line() {
                    None => return Err("unterminated quoted scalar".to_string()),
                    Some(line) => {
                        let ind = indent_of(line);
                        if ind == 0 && RtParser::is_doc_marker(line) {
                            return Err("unterminated quoted scalar".to_string());
                        }
                        let folded = line.trim().to_string();
                        if folded.is_empty() {
                            return Err("blank line inside a quoted scalar".to_string());
                        }
                        self.pos += 1;
                        let (chunk, consumed, closed, pending) =
                            read_quoted_partial(&format!("{}{}", open_quote, folded))?;
                        if !pending_escape {
                            value.push(' ');
                        }
                        // A trailing backslash continues the scalar: the
                        // folded line joins without the fold space, and the
                        // consumed count spans the synthetic quote too.
                        value.push_str(&chunk);
                        pending_escape = pending && open_quote == '"';
                        if closed {
                            return self.finish_quoted_value(&folded, consumed - 1, value);
                        }
                    }
                }
            }
        }
        let scalar = self.read_scalar_with_continuations(rest, boundary)?;
        Ok(RtNode::Scalar(scalar))
    }

    fn finish_quoted_value(&self, line: &str, consumed: usize, value: String) -> Result<RtNode, String> {
        let tail = strip_comment(&line[byte_offset(line, consumed)..]);
        if !tail.trim().is_empty() {
            return Err(format!("unexpected content after quoted scalar: '{}'", tail.trim()));
        }
        Ok(RtNode::Scalar(RtScalar::Str(value)))
    }

    /// `!!tag <scalar>` (bounded to the standard scalar tags).
    fn read_tagged_value(&mut self, rest: &str, boundary: usize) -> Result<RtNode, String> {
        let body = rest.trim();
        let (tag, tail) = match body.split_once(' ') {
            Some((t, tail)) => (t, tail.trim()),
            None => (body, ""),
        };
        if tail.is_empty() {
            // The tagged scalar starts on the following line.
            self.skip_inert();
            let line = match self.peek_line() {
                None => return Err("tag without a value".to_string()),
                Some(line) => strip_comment(line).trim().to_string(),
            };
            self.pos += 1;
            let scalar = if line.starts_with('\'') || line.starts_with('"') {
                let (value, consumed, closed, _pending) = read_quoted_partial(&line)?;
                if !closed
                    || !strip_comment(&line[byte_offset(&line, consumed)..])
                        .trim()
                        .is_empty()
                {
                    return Err("tagged quoted scalar must end the line".to_string());
                }
                RtScalar::Str(value)
            } else {
                self.read_scalar_with_continuations(&line, boundary)?
            };
            return Ok(RtNode::Scalar(apply_tag(tag, scalar)?));
        }
        if tail.starts_with('{') || tail.starts_with('[') {
            let node = parse_flow_text(tail)?;
            return Ok(apply_tag_to_node(tag, node)?);
        }
        if tail.starts_with('\'') || tail.starts_with('"') {
            let (value, consumed, closed, _pending) = read_quoted_partial(tail)?;
            if !closed
                || !strip_comment(&tail[byte_offset(tail, consumed)..])
                    .trim()
                    .is_empty()
            {
                return Err("tagged quoted scalar must end the line".to_string());
            }
            return Ok(RtNode::Scalar(apply_tag(tag, RtScalar::Str(value))?));
        }
        let scalar = self.read_scalar_with_continuations(tail, boundary)?;
        Ok(RtNode::Scalar(apply_tag(tag, scalar)?))
    }

    fn read_block_scalar(&mut self, header: &str, key_indent: usize) -> Result<RtNode, String> {
        let folded = header.starts_with('>');
        let (chomping, increment) = block_scalar_indicators(header)?;
        let min_indent = key_indent + 1;
        let mut line = self.pos;
        let mut col = 0usize;
        let (mut breaks, indent) = match increment {
            Some(n) => {
                let indent = min_indent + n - 1;
                let breaks = block_scalar_breaks(&self.lines, &mut line, &mut col, indent);
                (breaks, indent)
            }
            None => {
                let (breaks, max_indent) = block_scalar_indentation(&self.lines, &mut line, &mut col);
                (breaks, max(min_indent, max_indent))
            }
        };
        let mut chunks: Vec<String> = Vec::new();
        // The break after the last content line (pyyaml `line_break`).
        let mut line_break = String::new();
        loop {
            // `while self.column == indent and self.peek() != '\0'`
            if !(col == indent && block_peek(&self.lines, line, col) != '\0') {
                break;
            }
            // The pending breaks (blank lines) precede the content text.
            chunks.extend(breaks.drain(..));
            let first = block_peek(&self.lines, line, col);
            let leading_non_space = first != ' ' && first != '\t';
            let mut length = 0usize;
            loop {
                match block_peek(&self.lines, line, col + length) {
                    '\0' | '\n' => break,
                    _ => length += 1,
                }
            }
            chunks.push(block_slice(&self.lines, line, col, col + length));
            for _ in 0..length {
                block_forward(&self.lines, &mut line, &mut col);
            }
            // scan_line_break: '' at EOF, else the break consumed.
            line_break = match block_peek(&self.lines, line, col) {
                '\n' => {
                    block_forward(&self.lines, &mut line, &mut col);
                    "\n".to_string()
                }
                _ => String::new(),
            };
            breaks = block_scalar_breaks(&self.lines, &mut line, &mut col, indent);
            if col == indent && block_peek(&self.lines, line, col) != '\0' {
                // Folding rule (pyyaml): a folded break becomes a space only
                // when both neighbors are non-space and no blanks intervened.
                let next_first = block_peek(&self.lines, line, col);
                if folded
                    && line_break == "\n"
                    && leading_non_space
                    && next_first != ' '
                    && next_first != '\t'
                {
                    if breaks.is_empty() {
                        chunks.push(" ".to_string());
                    }
                } else {
                    chunks.push(line_break.clone());
                }
            } else {
                break;
            }
        }
        // Chomping the tail (pyyaml scan_block_scalar): clip/keep append the
        // last content line's break; keep also appends the trailing blanks.
        if chomping.unwrap_or(true) {
            chunks.push(line_break);
        }
        if chomping == Some(true) {
            chunks.extend(breaks);
        }
        // The cursor ends on the dedented line (or EOF); the parser continues
        // from the FULL line — the breaks scan consumed at most `indent`
        // leading columns, a prefix of that line's own indentation. At the
        // stripped document's end (peek `\0` on the last line) the line is
        // spent, so the line-based parser must release it too.
        if line < self.lines.len() && block_peek(&self.lines, line, col) == '\0' {
            self.pos = line + 1;
        } else {
            self.pos = line;
        }
        Ok(RtNode::Scalar(RtScalar::Str(chunks.concat())))
    }


    // -- flow -----------------------------------------------------------------
}

/// pyyaml `scan_block_scalar_indicators`: chomping (`+`/`-`) then increment
/// digit, or the reverse; a third indicator char is a ScannerError. The
/// header arrives comment-stripped and trimmed, so any leftover char is the
/// found-char error (unobservable wording — every path is a raw fallback).
fn block_scalar_indicators(header: &str) -> Result<(Option<bool>, Option<usize>), String> {
    let mut indicators = header[1..].chars().peekable();
    let mut chomping: Option<bool> = None; // None=clip, Some(true)=keep, Some(false)=strip
    let mut increment: Option<usize> = None;
    match indicators.peek().copied() {
        Some('+') | Some('-') => {
            chomping = Some(indicators.next() == Some('+'));
            if let Some(c) = indicators.peek().copied() {
                if c.is_ascii_digit() {
                    if c == '0' {
                        return Err(
                            "expected indentation indicator in the range 1-9, but found 0"
                                .to_string(),
                        );
                    }
                    increment = Some(c as usize - '0' as usize);
                    indicators.next();
                }
            }
        }
        Some(c) if c.is_ascii_digit() => {
            if c == '0' {
                return Err("expected indentation indicator in the range 1-9, but found 0".to_string());
            }
            increment = Some(c as usize - '0' as usize);
            indicators.next();
            if let Some(c) = indicators.peek().copied() {
                if c == '+' || c == '-' {
                    chomping = Some(c == '+');
                    indicators.next();
                }
            }
        }
        _ => {}
    }
    if let Some(c) = indicators.next() {
        return Err(format!(
            "expected chomping or indentation indicators, but found '{}'",
            c
        ));
    }
    Ok((chomping, increment))
}

/// pyyaml `self.peek()` at the block-scalar cursor: the char at (line, col);
/// the break between two lines reads as `\n`; after the stripped document's
/// last char the scanner sees `\0`.
fn block_peek(lines: &[String], line: usize, col: usize) -> char {
    if line >= lines.len() {
        return '\0';
    }
    let text = &lines[line];
    let mut idx = 0usize;
    for c in text.chars() {
        if idx == col {
            return c;
        }
        idx += 1;
    }
    if line + 1 < lines.len() {
        '\n'
    } else {
        '\0'
    }
}

/// pyyaml `self.forward()` at the cursor (one char; a virtual break moves to
/// the next line's column 0).
fn block_forward(lines: &[String], line: &mut usize, col: &mut usize) {
    if *line < lines.len() && *col < lines[*line].chars().count() {
        *col += 1;
    } else {
        *line += 1;
        *col = 0;
    }
}

/// Char-indexed slice of `lines[line]` (the cursor counts chars, not bytes).
fn block_slice(lines: &[String], line: usize, start: usize, end: usize) -> String {
    lines[line].chars().skip(start).take(end - start).collect()
}

/// pyyaml `scan_block_scalar_breaks(indent)`: consume spaces up to `indent`
/// columns, then every break + (≤ indent spaces) prefix cycle; the consumed
/// break chars are the scalar's blank-line chunks.
fn block_scalar_breaks(
    lines: &[String],
    line: &mut usize,
    col: &mut usize,
    indent: usize,
) -> Vec<String> {
    let mut chunks = Vec::new();
    while *col < indent && block_peek(lines, *line, *col) == ' ' {
        block_forward(lines, line, col);
    }
    loop {
        if block_peek(lines, *line, *col) == '\n' {
            chunks.push("\n".to_string());
            block_forward(lines, line, col);
            while *col < indent && block_peek(lines, *line, *col) == ' ' {
                block_forward(lines, line, col);
            }
        } else {
            break;
        }
    }
    chunks
}

/// Auto-detect block-scalar indentation from leading whitespace, rejecting
/// blank lines deeper than the first content line.
fn block_scalar_indentation(
    lines: &[String],
    line: &mut usize,
    col: &mut usize,
) -> (Vec<String>, usize) {
    let mut chunks = Vec::new();
    let mut max_indent = 0usize;
    loop {
        match block_peek(lines, *line, *col) {
            ' ' => {
                block_forward(lines, line, col);
                if *col > max_indent {
                    max_indent = *col;
                }
            }
            '\n' => {
                chunks.push("\n".to_string());
                block_forward(lines, line, col);
            }
            _ => break,
        }
    }
    (chunks, max_indent)
}

fn plain_scalar_value_breaks_at_colon(text: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();
    for (i, c) in chars.iter().enumerate() {
        if *c == ':' && (i + 1 == chars.len() || chars[i + 1] == ' ' || chars[i + 1] == '\t') {
            return true;
        }
    }
    false
}

/// Mapping insertion with Python dict semantics: equal keys replace the
/// value in place (insertion position kept).
fn map_insert(map: &mut Vec<(RtScalar, RtNode)>, key: RtScalar, value: RtNode) {
    if let Some(slot) = map.iter_mut().find(|(k, _)| k.py_eq(&key)) {
        slot.1 = value;
    } else {
        map.push((key, value));
    }
}

/// `<<` merge key (unquoted only; a quoted `"<<"` is a literal key).
fn is_merge_key(key_raw: &str) -> bool {
    key_raw.trim() == "<<"
}

fn merge_into(map: &mut Vec<(RtScalar, RtNode)>, value: &RtNode) -> Result<(), String> {
    let mut entries: Vec<(RtScalar, RtNode)> = Vec::new();
    match value {
        RtNode::Map(pairs) => entries = pairs.clone(),
        RtNode::Seq(items) => {
            for item in items {
                match item {
                    RtNode::Map(pairs) => {
                        // Earlier maps win (pyyaml merges in reverse order).
                        for (k, v) in pairs {
                            if !entries.iter().any(|(ek, _)| ek.py_eq(k)) {
                                entries.push((k.clone(), v.clone()));
                            }
                        }
                    }
                    _ => return Err("merge sequence items must be mappings".to_string()),
                }
            }
        }
        _ => return Err("merge value must be a mapping or a sequence of mappings".to_string()),
    }
    for (k, v) in entries.into_iter().rev() {
        // Prepend, keeping pyyaml's `merge + node.value` order; explicit
        // entries already in the map win over merged ones.
        if !map.iter().any(|(ek, _)| ek.py_eq(&k)) {
            map.insert(0, (k, v));
        }
    }
    Ok(())
}

/// Column of the first non-space character.
fn indent_of(line: &str) -> usize {
    line.len() - line.trim_start_matches(' ').len()
}

/// pyyaml comment stripping for non-block-scalar lines: `#` starts a comment
/// at line start or when preceded by whitespace, never inside quotes.
fn strip_comment(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut in_single = false;
    let mut in_double = false;
    let mut prev_space = true;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if in_double => {
                out.push(c);
                if let Some(n) = chars.next() {
                    out.push(n);
                }
                prev_space = false;
                continue;
            }
            '\'' if !in_double => {
                in_single = !in_single;
            }
            '"' if !in_single => {
                in_double = !in_double;
            }
            '#' if !in_single && !in_double && prev_space => {
                break;
            }
            _ => {}
        }
        out.push(c);
        prev_space = c == ' ' || c == '\t';
    }
    out.trim_end().to_string()
}

/// Split `key: value` / `key:` respecting quoted keys (pyyaml rules: `:`
/// ends a key when followed by whitespace or end-of-line).
fn yaml_split_key(content: &str) -> Option<(String, String)> {
    let chars: Vec<char> = content.chars().collect();
    if chars.is_empty() {
        return None;
    }
    if chars[0] == '\'' || chars[0] == '"' {
        let quote = chars[0];
        let mut i = 1usize;
        while i < chars.len() && chars[i] != quote {
            i += 1;
        }
        if i >= chars.len() {
            return None;
        }
        i += 1;
        let key: String = chars[1..i - 1].iter().collect();
        let key = if quote == '"' {
            unescape_yaml_double(&key)?
        } else {
            key.replace("''", "'")
        };
        let rest: String = chars[i..].iter().collect();
        let rest = rest.trim_start();
        let rest = rest.strip_prefix(':')?;
        return Some((key, rest.trim().to_string()));
    }
    let mut depth = 0i32;
    let mut i = 0usize;
    while i < chars.len() {
        let c = chars[i];
        match c {
            '{' | '[' => depth += 1,
            '}' | ']' => depth -= 1,
            ':' if depth == 0 => {
                let next_ws = i + 1 >= chars.len() || chars[i + 1] == ' ' || chars[i + 1] == '\t';
                if next_ws {
                    let key: String = chars[..i].iter().collect();
                    let rest: String = chars[i + 1..].iter().collect();
                    return Some((
                        key.trim_matches(' ').to_string(),
                        rest.trim_matches(' ').to_string(),
                    ));
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// Parse a quoted YAML scalar, returning `(value, chars_consumed, closed, pending_backslash)`.
fn read_quoted_partial(text: &str) -> Result<(String, usize, bool, bool), String> {
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() {
        return Err("empty scalar".to_string());
    }
    let quote = chars[0];
    if quote != '\'' && quote != '"' {
        return Err("not a quoted scalar".to_string());
    }
    let mut out = String::new();
    let mut i = 1usize;
    while i < chars.len() {
        let c = chars[i];
        if quote == '\'' {
            if c == '\'' {
                if i + 1 < chars.len() && chars[i + 1] == '\'' {
                    out.push('\'');
                    i += 2;
                    continue;
                }
                return Ok((out, i + 1, true, false));
            }
            out.push(c);
            i += 1;
        } else {
            if c == '"' {
                return Ok((out, i + 1, true, false));
            }
            if c == '\\' {
                i += 1;
                if i >= chars.len() {
                    // A trailing backslash escapes the line break: the
                    // scalar continues on the next line without a fold.
                    return Ok((out, i - 1, false, true));
                }
                push_double_escape(&chars, &mut i, &mut out)?;
                continue;
            }
            out.push(c);
            i += 1;
        }
    }
    Ok((out, chars.len(), false, false))
}

/// Byte offset of the `n`-th char (read_quoted_partial returns char counts).
fn byte_offset(text: &str, n_chars: usize) -> usize {
    text.chars().take(n_chars).map(char::len_utf8).sum()
}

/// Fully-quoted single-token form (keys and flow scalars).
fn read_quoted(text: &str) -> Result<(String, usize), String> {
    let (value, consumed, closed, _pending) = read_quoted_partial(text)?;
    if !closed {
        return Err("unterminated quoted scalar".to_string());
    }
    Ok((value, consumed))
}

/// pyyaml ESCAPE_REPLACEMENTS + `\x`/`\u`/`\U` hex escapes for double-quoted
/// scalars; an unknown escape is a ScannerError upstream → `Err`.
fn push_double_escape(chars: &[char], i: &mut usize, out: &mut String) -> Result<(), String> {
    let c = chars[*i];
    *i += 1;
    let replacement: Option<String> = match c {
        '0' => Some("\0".to_string()),
        'a' => Some("\u{7}".to_string()),
        'b' => Some("\u{8}".to_string()),
        't' | '\t' => Some("\t".to_string()),
        'n' => Some("\n".to_string()),
        'v' => Some("\u{b}".to_string()),
        'f' => Some("\u{c}".to_string()),
        'r' => Some("\r".to_string()),
        'e' => Some("\u{1b}".to_string()),
        ' ' => Some(" ".to_string()),
        '"' => Some("\"".to_string()),
        '/' => Some("/".to_string()),
        '\\' => Some("\\".to_string()),
        'N' => Some("\u{85}".to_string()),
        '_' => Some("\u{a0}".to_string()),
        'L' => Some("\u{2028}".to_string()),
        'P' => Some("\u{2029}".to_string()),
        'x' => Some(read_hex_escape(chars, i, 2)?),
        'u' => Some(read_hex_escape(chars, i, 4)?),
        'U' => Some(read_hex_escape(chars, i, 8)?),
        _ => None,
    };
    match replacement {
        Some(text) => {
            out.push_str(&text);
            Ok(())
        }
        None => Err(format!("found unknown escape character '{}'", c)),
    }
}

fn read_hex_escape(chars: &[char], i: &mut usize, digits: usize) -> Result<String, String> {
    let mut value: u32 = 0;
    for _ in 0..digits {
        if *i >= chars.len() {
            return Err("incomplete escape sequence".to_string());
        }
        let d = chars[*i]
            .to_digit(16)
            .ok_or_else(|| "invalid hex escape".to_string())?;
        value = value * 16 + d;
        *i += 1;
    }
    char::from_u32(value)
        .map(|c| c.to_string())
        .ok_or_else(|| "invalid escape code point".to_string())
}

fn unescape_yaml_double(inner: &str) -> Option<String> {
    let chars: Vec<char> = inner.chars().collect();
    let mut out = String::with_capacity(inner.len());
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
            return None;
        }
        if push_double_escape(&chars, &mut i, &mut out).is_err() {
            return None;
        }
    }
    Some(out)
}

/// Apply `!!tag` to a scalar (bounded to the standard scalar tags).
fn apply_tag(tag: &str, scalar: RtScalar) -> Result<RtScalar, String> {
    match tag {
        "!!str" => Ok(RtScalar::Str(scalar_text(&scalar))),
        "!!int" => match scalar {
            RtScalar::Int(i) => Ok(RtScalar::Int(i)),
            RtScalar::Str(ref s) => construct_int(s).map(RtScalar::Int),
            _ => Err(format!("could not determine a constructor for the tag {}", tag)),
        },
        "!!float" => match scalar {
            RtScalar::Float(f) => Ok(RtScalar::Float(f)),
            RtScalar::Str(ref s) => resolve_float_text(s)
                .ok_or_else(|| format!("could not determine a constructor for the tag {}", tag)),
            _ => Err(format!("could not determine a constructor for the tag {}", tag)),
        },
        "!!bool" => match scalar {
            RtScalar::Bool(b) => Ok(RtScalar::Bool(b)),
            RtScalar::Str(ref s) => bool_value(s)
                .map(RtScalar::Bool)
                .ok_or_else(|| format!("could not determine a constructor for the tag {}", tag)),
            _ => Err(format!("could not determine a constructor for the tag {}", tag)),
        },
        "!!null" => Ok(RtScalar::Null),
        "!!timestamp" => match scalar {
            RtScalar::Ts(t) => Ok(RtScalar::Ts(t)),
            RtScalar::Str(ref s) => match construct_timestamp(s)? {
                Some(t) => Ok(RtScalar::Ts(t)),
                None => Err(format!("could not determine a constructor for the tag {}", tag)),
            },
            _ => Err(format!("could not determine a constructor for the tag {}", tag)),
        },
        _ => Err(format!("could not determine a constructor for the tag '{}'", tag)),
    }
}

fn apply_tag_to_node(tag: &str, node: RtNode) -> Result<RtNode, String> {
    match (tag, node) {
        ("!!str", RtNode::Scalar(s)) => Ok(RtNode::Scalar(RtScalar::Str(scalar_text(&s)))),
        _ => Err(format!("could not determine a constructor for the tag '{}'", tag)),
    }
}

fn scalar_text(s: &RtScalar) -> String {
    match s {
        RtScalar::Null => "null".to_string(),
        RtScalar::Bool(b) => if *b { "true" } else { "false" }.to_string(),
        RtScalar::Int(i) => i.to_string(),
        RtScalar::Float(f) => crate::core::memory::static_data_loader::py_yaml_float_repr(*f),
        RtScalar::Str(s) => s.clone(),
        RtScalar::Ts(t) => t.clone(),
    }
}

/// Resolve a mapping key (plain scalars resolve per the resolver; quoted
/// scalars are literal strings).
fn resolve_key(key_raw: &str) -> Result<RtScalar, String> {
    let raw = key_raw.trim_matches(' ');
    if raw == "<<" {
        // Unreachable via read_map_entry (checked first); keep the literal
        // form for safety.
        return Ok(RtScalar::Str("<<".to_string()));
    }
    let chars: Vec<char> = raw.chars().collect();
    if chars.first() == Some(&'\'') || chars.first() == Some(&'"') {
        let (value, _consumed) = read_quoted(raw)?;
        return Ok(RtScalar::Str(value));
    }
    resolve_plain(raw)
}

/// pyyaml resolver + constructor for a plain scalar. Resolver first-char
/// order: bool, float, int, merge, null, timestamp, value.
fn resolve_plain(raw: &str) -> Result<RtScalar, String> {
    let s = raw.trim_matches([' ', '\t']);
    if s.chars().next().map(is_bool_head).unwrap_or(false) {
        if let Some(b) = bool_value(s) {
            return Ok(RtScalar::Bool(b));
        }
    }
    if s.chars().next().map(is_float_head).unwrap_or(false) {
        if let Some(f) = resolve_float_text(s) {
            return Ok(f);
        }
    }
    if s.chars().next().map(is_int_head).unwrap_or(false) && is_int_text(s) {
        return construct_int(s).map(RtScalar::Int);
    }
    if s == "<<" {
        return Err("merge tags are only valid as mapping keys".to_string());
    }
    if s.is_empty() || matches!(s, "~" | "null" | "Null" | "NULL") {
        return Ok(RtScalar::Null);
    }
    if s.chars().next().map(|c| c.is_ascii_digit()).unwrap_or(false) {
        if let Some(t) = construct_timestamp(s)? {
            return Ok(RtScalar::Ts(t));
        }
    }
    if s == "=" {
        return Err(
            "could not determine a constructor for the tag 'tag:yaml.org,2002:value'".to_string(),
        );
    }
    Ok(RtScalar::Str(s.to_string()))
}

fn is_bool_head(c: char) -> bool {
    matches!(c, 'y' | 'Y' | 'n' | 'N' | 't' | 'T' | 'f' | 'F' | 'o' | 'O')
}

fn is_float_head(c: char) -> bool {
    matches!(c, '-' | '+' | '0'..='9' | '.')
}

fn is_int_head(c: char) -> bool {
    matches!(c, '-' | '+' | '0'..='9')
}

fn bool_value(s: &str) -> Option<bool> {
    match s {
        "yes" | "Yes" | "YES" | "true" | "True" | "TRUE" | "on" | "On" | "ON" => Some(true),
        "no" | "No" | "NO" | "false" | "False" | "FALSE" | "off" | "Off" | "OFF" => Some(false),
        _ => None,
    }
}

/// pyyaml int resolver regex, alternatives (fullmatch).
fn is_int_text(v: &str) -> bool {
    let body = match v.strip_prefix('-').or_else(|| v.strip_prefix('+')) {
        Some(rest) => rest,
        None => v,
    };
    if let Some(rest) = body.strip_prefix("0b") {
        return !rest.is_empty() && rest.chars().all(|c| c == '0' || c == '1' || c == '_');
    }
    if let Some(rest) = body.strip_prefix("0x") {
        return !rest.is_empty() && rest.chars().all(|c| c.is_ascii_hexdigit() || c == '_');
    }
    // [-+]?0[0-7_]+
    if body.len() > 1
        && body.starts_with('0')
        && body.chars().all(|c| ('0'..='7').contains(&c) || c == '_')
    {
        return true;
    }
    // [-+]?[1-9][0-9_]*(?::[0-5]?[0-9])+
    if is_sexagesimal_body(body) {
        return true;
    }
    // [-+]?(?:0|[1-9][0-9_]*)
    if body == "0" {
        return true;
    }
    match body.chars().next() {
        Some(c) if c.is_ascii_digit() && c != '0' => {}
        _ => return false,
    }
    body.chars().all(|c| c.is_ascii_digit() || c == '_')
}

/// `[1-9][0-9_]*(:[0-5]?[0-9])+` (int resolver sexagesimal alternative).
fn is_sexagesimal_body(body: &str) -> bool {
    let mut parts = body.split(':');
    let first = match parts.next() {
        Some(p) => p,
        None => return false,
    };
    match first.chars().next() {
        Some(c) if c.is_ascii_digit() && c != '0' => {}
        _ => return false,
    }
    if !first.chars().all(|c| c.is_ascii_digit() || c == '_') {
        return false;
    }
    let mut count = 0;
    for part in parts {
        count += 1;
        if part.is_empty() || part.len() > 2 || !part.chars().all(|c| c.is_ascii_digit()) {
            return false;
        }
        if part.len() == 2 && part.chars().next().map(|c| c > '5').unwrap_or(false) {
            return false;
        }
    }
    count > 0
}

/// `construct_yaml_int`: underscores stripped, sign, 0b/0x/0-octal/
/// sexagesimal/decimal; i64 overflow fails (bounded subset edge).
fn construct_int(v: &str) -> Result<i64, String> {
    let cleaned = v.replace('_', "");
    let (neg, body) = match cleaned.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, cleaned.strip_prefix('+').unwrap_or(cleaned.as_str())),
    };
    if body == "0" {
        return Ok(0);
    }
    let (radix, digits) = if let Some(rest) = body.strip_prefix("0b") {
        (2u32, rest)
    } else if let Some(rest) = body.strip_prefix("0x") {
        (16u32, rest)
    } else if body.starts_with('0') {
        (8u32, body)
    } else if body.contains(':') {
        // Sexagesimal: digits reversed, base 60.
        let mut value: i64 = 0;
        let mut base: i64 = 1;
        for part in body.split(':').rev() {
            let digit: i64 = part.parse().map_err(|_| format!("invalid integer '{}'", v))?;
            value = value
                .checked_add(digit.checked_mul(base).ok_or_else(|| "integer overflow".to_string())?)
                .ok_or_else(|| "integer overflow".to_string())?;
            base = base
                .checked_mul(60)
                .ok_or_else(|| "integer overflow".to_string())?;
        }
        return Ok(if neg { -value } else { value });
    } else {
        (10u32, body)
    };
    let value = i64::from_str_radix(digits, radix).map_err(|_| format!("invalid integer '{}'", v))?;
    Ok(if neg { -value } else { value })
}

/// pyyaml float resolver regex, alternatives (fullmatch); `Some` on match.
fn resolve_float_text(v: &str) -> Option<RtScalar> {
    let neg = v.starts_with('-');
    let body = match v.strip_prefix('-').or_else(|| v.strip_prefix('+')) {
        Some(rest) => rest,
        None => v,
    };
    match body {
        ".inf" | ".Inf" | ".INF" => {
            return Some(RtScalar::Float(if neg { f64::NEG_INFINITY } else { f64::INFINITY }))
        }
        ".nan" | ".NaN" | ".NAN" => return Some(RtScalar::Float(f64::NAN)),
        _ => {}
    }
    // Every float alternative needs a '.', and a present exponent must be
    // signed (`[eE][-+][0-9]+` — `1e5` / `1.5e3` stay strings).
    let (mantissa, _exponent) = split_float_exponent(body)?;
    if mantissa.contains(':') {
        // [-+]?[0-9][0-9_]*(?::[0-5]?[0-9])+\.[0-9_]*  (sexagesimal float)
        let (int_part, frac) = split_at_last_dot(mantissa)?;
        if is_sexagesimal_body(int_part) && is_underscore_digits(frac) {
            return Some(construct_float_sexagesimal(v));
        }
        return None;
    }
    if let Some((int_part, frac)) = split_at_last_dot(mantissa) {
        // [-+]?(?:[0-9][0-9_]*)\.[0-9_]*(...)?
        if !int_part.is_empty()
            && int_part.chars().next().map(|c| c.is_ascii_digit()).unwrap_or(false)
            && int_part.chars().all(|c| c.is_ascii_digit() || c == '_')
            && is_underscore_digits(frac)
        {
            return Some(construct_float(v));
        }
        // Fall through to the leading-dot alternative (`.5`).
    }
    if mantissa.len() > 1 && mantissa.starts_with('.') {
        // \.[0-9][0-9_]*(...)?
        let frac = &mantissa[1..];
        if frac.chars().next().map(|c| c.is_ascii_digit()).unwrap_or(false)
            && is_underscore_digits(frac)
        {
            return Some(construct_float(v));
        }
    }
    None
}

/// Split off a trailing `[eE][-+][0-9]+`; `None` when an `e`/`E` appears
/// without a valid exponent (the fullmatch then always fails).
fn split_float_exponent(body: &str) -> Option<(&str, &str)> {
    if let Some(pos) = body.rfind(['e', 'E']) {
        let exp = &body[pos + 1..];
        let valid = matches!(exp.chars().next(), Some('+') | Some('-'))
            && exp.len() > 1
            && exp[1..].chars().all(|c| c.is_ascii_digit());
        if valid {
            return Some((&body[..pos], exp));
        }
        return None;
    }
    Some((body, ""))
}

fn split_at_last_dot(body: &str) -> Option<(&str, &str)> {
    body.rfind('.').map(|i| (&body[..i], &body[i + 1..]))
}

fn is_underscore_digits(part: &str) -> bool {
    part.chars().all(|c| c.is_ascii_digit() || c == '_')
}

/// `construct_yaml_float` (underscore strip; Rust f64 parse ≙ Python
/// float() for resolver-approved shapes; overflow to ±inf like CPython).
fn construct_float(v: &str) -> RtScalar {
    let cleaned = v.replace('_', "");
    let f: f64 = cleaned.parse().unwrap_or(if cleaned.starts_with('-') {
        f64::NEG_INFINITY
    } else {
        f64::INFINITY
    });
    RtScalar::Float(f)
}

fn construct_float_sexagesimal(v: &str) -> RtScalar {
    let cleaned = v.replace('_', "");
    let (neg, body) = match cleaned.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, cleaned.strip_prefix('+').unwrap_or(cleaned.as_str())),
    };
    let mut value: f64 = 0.0;
    let mut base: f64 = 1.0;
    for part in body.split(':').rev() {
        let digit: f64 = part.parse().unwrap_or(0.0);
        value += digit * base;
        base *= 60.0;
    }
    RtScalar::Float(if neg { -value } else { value })
}

fn construct_timestamp(v: &str) -> Result<Option<String>, String> {
    let chars: Vec<char> = v.chars().collect();
    // Strict date-only alternative.
    if chars.len() == 10
        && (0..4).all(|i| chars[i].is_ascii_digit())
        && chars[4] == '-'
        && (5..7).all(|i| chars[i].is_ascii_digit())
        && chars[7] == '-'
        && (8..10).all(|i| chars[i].is_ascii_digit())
    {
        let year: i32 = v[..4].parse().map_err(|_| "invalid timestamp".to_string())?;
        let month: u32 = v[5..7].parse().map_err(|_| "invalid timestamp".to_string())?;
        let day: u32 = v[8..10].parse().map_err(|_| "invalid timestamp".to_string())?;
        if year < 1 || !valid_date(year, month, day) {
            return Err(format!("invalid timestamp '{}'", v));
        }
        return Ok(Some(format!("{:04}-{:02}-{:02}", year, month, day)));
    }
    construct_timestamp_datetime(v)
}

fn construct_timestamp_datetime(v: &str) -> Result<Option<String>, String> {
    let chars: Vec<char> = v.chars().collect();
    let n = chars.len();
    let mut i = 0usize;
    // [0-9]{4}
    if i + 4 > n || !(0..4).all(|k| chars[i + k].is_ascii_digit()) {
        return Ok(None);
    }
    let year: i32 = chars[..4].iter().collect::<String>().parse().map_err(|_| "invalid timestamp".to_string())?;
    if year < 1 {
        return Err(format!("invalid timestamp '{}'", v));
    }
    i += 4;
    if i >= n || chars[i] != '-' {
        return Ok(None);
    }
    i += 1;
    let month = match read_digits(&chars, &mut i, 1, 2) {
        Some(m) => m,
        None => return Ok(None),
    };
    if i >= n || chars[i] != '-' {
        return Ok(None);
    }
    i += 1;
    let day = match read_digits(&chars, &mut i, 1, 2) {
        Some(d) => d,
        None => return Ok(None),
    };
    if !valid_date(year, month, day) {
        return Err(format!("invalid timestamp '{}'", v));
    }
    // (?:[Tt]|[ \t]+)
    if i >= n {
        return Ok(None);
    }
    if chars[i] == 'T' || chars[i] == 't' {
        i += 1;
    } else {
        let mut spaces = 0usize;
        while i < n && (chars[i] == ' ' || chars[i] == '\t') {
            i += 1;
            spaces += 1;
        }
        if spaces == 0 {
            return Ok(None);
        }
    }
    let hour = match read_digits(&chars, &mut i, 1, 2) {
        Some(h) => h,
        None => return Ok(None),
    };
    if i >= n || chars[i] != ':' {
        return Ok(None);
    }
    i += 1;
    let minute = match read_digits(&chars, &mut i, 2, 2) {
        Some(m) => m,
        None => return Ok(None),
    };
    if i >= n || chars[i] != ':' {
        return Ok(None);
    }
    i += 1;
    let second = match read_digits(&chars, &mut i, 2, 2) {
        Some(s) => s,
        None => return Ok(None),
    };
    if hour > 23 || minute > 59 || second > 59 {
        // datetime() ValueError — the regex matched, so this is fatal.
        return Err(format!("invalid timestamp '{}'", v));
    }
    // (?:\.[0-9]*)?
    let mut micro: u32 = 0;
    if i < n && chars[i] == '.' {
        i += 1;
        let frac: String = chars[i..].iter().take_while(|c| c.is_ascii_digit()).collect();
        i += frac.chars().count();
        if !frac.is_empty() {
            // fraction[:6].ljust(6, '0')
            let six: String = frac.chars().take(6).collect();
            let padded = format!("{:0<6}", six);
            micro = match padded.parse() {
                Ok(m) => m,
                Err(_) => return Ok(None),
            };
        }
    }
    // (?:[ \t]*(?:Z|[-+][0-9]{1,2}(?::[0-9]{2})?))?
    let mut offset: Option<i32> = None; // minutes east of UTC
    let mut j = i;
    while j < n && (chars[j] == ' ' || chars[j] == '\t') {
        j += 1;
    }
    if j < n && chars[j] == 'Z' {
        offset = Some(0);
        j += 1;
    } else if j < n && (chars[j] == '+' || chars[j] == '-') {
        let sign = if chars[j] == '-' { -1i32 } else { 1i32 };
        j += 1;
        let tz_hour = match read_digits(&chars, &mut j, 1, 2) {
            Some(h) => h,
            None => return Ok(None),
        };
        let tz_minute = if j < n && chars[j] == ':' {
            j += 1;
            match read_digits(&chars, &mut j, 2, 2) {
                Some(m) => m,
                None => return Ok(None),
            }
        } else {
            0u32
        };
        // timedelta(hours, minutes) normalizes; datetime.timezone requires a
        // strictly less-than-24h offset (`+01:99` → +02:39, `+23:99` raises).
        let total = tz_hour as i32 * 60 + tz_minute as i32;
        if total >= 24 * 60 {
            return Err(format!("invalid timestamp '{}'", v));
        }
        offset = Some(sign * total);
    } else if j != n {
        return Ok(None);
    }
    if j != n {
        return Ok(None);
    }
    // isoformat(' '): microseconds only when non-zero; the offset is always
    // present for tz-aware values, `+00:00` for Z.
    let mut out = format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        year, month, day, hour, minute, second
    );
    if micro != 0 {
        out.push_str(&format!(".{:06}", micro));
    }
    if let Some(minutes) = offset {
        out.push_str(&format_offset(minutes));
    }
    Ok(Some(out))
}

fn format_offset(minutes: i32) -> String {
    let sign = if minutes < 0 { '-' } else { '+' };
    let abs = minutes.abs();
    format!("{}{:02}:{:02}", sign, abs / 60, abs % 60)
}

fn read_digits(chars: &[char], i: &mut usize, min: usize, max: usize) -> Option<u32> {
    let mut len = 0usize;
    while *i + len < chars.len() && len < max && chars[*i + len].is_ascii_digit() {
        len += 1;
    }
    if len < min {
        return None;
    }
    let text: String = chars[*i..*i + len].iter().collect();
    *i += len;
    text.parse().ok()
}

fn valid_date(year: i32, month: u32, day: u32) -> bool {
    if !(1..=12).contains(&month) {
        return false;
    }
    let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    let days = [
        31,
        if leap { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    (1..=days[(month - 1) as usize]).contains(&day)
}

/// Single-line flow parser (`{...}` / `[...]`, nested allowed, no line
/// spans — a flow collection must close on its line).
fn parse_flow_text(text: &str) -> Result<RtNode, String> {
    let chars: Vec<char> = text.chars().collect();
    let mut pos = 0usize;
    skip_flow_ws(&chars, &mut pos);
    let node = parse_flow_node(&chars, &mut pos)?;
    skip_flow_ws(&chars, &mut pos);
    if pos != chars.len() {
        return Err("unexpected content after the flow collection".to_string());
    }
    Ok(node)
}

fn skip_flow_ws(chars: &[char], pos: &mut usize) {
    while *pos < chars.len() && (chars[*pos] == ' ' || chars[*pos] == '\t') {
        *pos += 1;
    }
}

fn parse_flow_node(chars: &[char], pos: &mut usize) -> Result<RtNode, String> {
    if *pos >= chars.len() {
        return Err("unexpected end of flow collection".to_string());
    }
    match chars[*pos] {
        '{' => parse_flow_map(chars, pos),
        '[' => parse_flow_seq(chars, pos),
        _ => parse_flow_scalar(chars, pos).map(RtNode::Scalar),
    }
}

fn parse_flow_map(chars: &[char], pos: &mut usize) -> Result<RtNode, String> {
    *pos += 1; // '{'
    let mut map: Vec<(RtScalar, RtNode)> = Vec::new();
    loop {
        skip_flow_ws(chars, pos);
        if *pos >= chars.len() {
            return Err("unterminated flow mapping".to_string());
        }
        if chars[*pos] == '}' {
            *pos += 1;
            return Ok(RtNode::Map(map));
        }
        let key = parse_flow_scalar(chars, pos)?;
        skip_flow_ws(chars, pos);
        let value = if *pos < chars.len() && chars[*pos] == ':' {
            *pos += 1;
            skip_flow_ws(chars, pos);
            if *pos < chars.len() && chars[*pos] == ',' {
                // `{a: , b: 1}` — null value.
                RtNode::Scalar(RtScalar::Null)
            } else {
                parse_flow_node(chars, pos)?
            }
        } else {
            RtNode::Scalar(RtScalar::Null)
        };
        map_insert(&mut map, key, value);
        skip_flow_ws(chars, pos);
        if *pos < chars.len() && chars[*pos] == ',' {
            *pos += 1;
            continue;
        }
        if *pos < chars.len() && chars[*pos] == '}' {
            *pos += 1;
            return Ok(RtNode::Map(map));
        }
        return Err(format!(
            "expected ',' or '}}' in a flow mapping near '{}'",
            remaining_text(chars, *pos)
        ));
    }
}

fn parse_flow_seq(chars: &[char], pos: &mut usize) -> Result<RtNode, String> {
    *pos += 1; // '['
    let mut items: Vec<RtNode> = Vec::new();
    loop {
        skip_flow_ws(chars, pos);
        if *pos >= chars.len() {
            return Err("unterminated flow sequence".to_string());
        }
        if chars[*pos] == ']' {
            *pos += 1;
            return Ok(RtNode::Seq(items));
        }
        // A single-pair map in a sequence (`[a: 1]`) is a subset gap.
        if flow_key_probe(chars, *pos) {
            return Err("single-pair maps in flow sequences are outside the subset".to_string());
        }
        let item = parse_flow_node(chars, pos)?;
        items.push(item);
        skip_flow_ws(chars, pos);
        if *pos < chars.len() && chars[*pos] == ',' {
            *pos += 1;
            continue;
        }
        if *pos < chars.len() && chars[*pos] == ']' {
            *pos += 1;
            return Ok(RtNode::Seq(items));
        }
        return Err(format!(
            "expected ',' or ']' in a flow sequence near '{}'",
            remaining_text(chars, *pos)
        ));
    }
}

/// Detect `scalar: value` inside a flow sequence (`:` followed by
/// whitespace/`,`/`]` before a `,` or `]`).
fn flow_key_probe(chars: &[char], start: usize) -> bool {
    let mut pos = start;
    while pos < chars.len() {
        match chars[pos] {
            ',' | ']' => return false,
            ':'
                if pos + 1 >= chars.len()
                    || chars[pos + 1] == ' '
                    || chars[pos + 1] == ','
                    || chars[pos + 1] == ']' =>
            {
                return true
            }
            _ => {}
        }
        pos += 1;
    }
    false
}

fn parse_flow_scalar(chars: &[char], pos: &mut usize) -> Result<RtScalar, String> {
    if *pos >= chars.len() {
        return Err("unexpected end of flow scalar".to_string());
    }
    match chars[*pos] {
        '\'' | '"' => {
            let text: String = chars[*pos..].iter().collect();
            let (value, consumed) = read_quoted(&text)?;
            *pos += text.chars().take(consumed).count();
            Ok(RtScalar::Str(value))
        }
        '&' | '*' | '!' => {
            Err("anchors, aliases and tags inside flow collections are outside the subset".to_string())
        }
        _ => {
            let start = *pos;
            while *pos < chars.len() {
                let c = chars[*pos];
                if c == ',' || c == ']' || c == '}' {
                    break;
                }
                if c == ':'
                    && (*pos + 1 >= chars.len()
                        || chars[*pos + 1] == ' '
                        || chars[*pos + 1] == ','
                        || chars[*pos + 1] == ']'
                        || chars[*pos + 1] == '}')
                {
                    break;
                }
                *pos += 1;
            }
            let raw: String = chars[start..*pos].iter().collect();
            resolve_plain(raw.trim())
        }
    }
}

fn remaining_text(chars: &[char], pos: usize) -> String {
    chars[pos..].iter().take(24).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load(text: &str) -> RtNode {
        yaml_safe_load_rt(text).expect("load")
    }

    /// One-entry string-valued map (`k: value`).
    fn map1(k: &str, v: &str) -> RtNode {
        RtNode::Map(vec![(
            RtScalar::Str(k.to_string()),
            RtNode::Scalar(RtScalar::Str(v.to_string())),
        )])
    }

    /// One-entry null-valued map (`k: null`).
    fn map1_null(k: &str) -> RtNode {
        RtNode::Map(vec![(
            RtScalar::Str(k.to_string()),
            RtNode::Scalar(RtScalar::Null),
        )])
    }

    // -- resolver (pyyaml resolver.py + constructor.py semantics) ------------

    #[test]
    fn resolver_single_letter_y_n_are_strings() {
        // PyYAML 1.1 boolean resolver does not match single-letter `y`/`n`.
        assert_eq!(resolve_plain("y").unwrap(), RtScalar::Str("y".to_string()));
        assert_eq!(resolve_plain("n").unwrap(), RtScalar::Str("n".to_string()));
        assert_eq!(resolve_plain("yes").unwrap(), RtScalar::Bool(true));
        assert_eq!(resolve_plain("No").unwrap(), RtScalar::Bool(false));
        assert_eq!(resolve_plain("OFF").unwrap(), RtScalar::Bool(false));
    }

    #[test]
    fn resolver_yaml_1_1_int_forms() {
        // YAML 1.1 integer forms: leading-zero octal, hex, underscores, and sexagesimal.
        assert_eq!(resolve_plain("017").unwrap(), RtScalar::Int(15));
        // YAML 1.1 has no `0o` alternative — `0o17` stays a string.
        assert_eq!(resolve_plain("0o17").unwrap(), RtScalar::Str("0o17".to_string()));
        assert_eq!(resolve_plain("0x1f").unwrap(), RtScalar::Int(31));
        assert_eq!(resolve_plain("-017").unwrap(), RtScalar::Int(-15));
        assert_eq!(resolve_plain("1_000").unwrap(), RtScalar::Int(1000));
        assert_eq!(resolve_plain("1:30").unwrap(), RtScalar::Int(90));
        assert_eq!(resolve_plain("12:30:45").unwrap(), RtScalar::Int(45045));
    }

    #[test]
    fn resolver_float_needs_dot_and_signed_exponent() {
        // PyYAML float resolution requires a decimal point and signed exponent.
        assert_eq!(resolve_plain("1e5").unwrap(), RtScalar::Str("1e5".to_string()));
        assert_eq!(resolve_plain("1.5e3").unwrap(), RtScalar::Str("1.5e3".to_string()));
        assert!(matches!(resolve_plain("1.5e+3").unwrap(), RtScalar::Float(_)));
        assert!(matches!(resolve_plain(".5").unwrap(), RtScalar::Float(_)));
        assert!(matches!(resolve_plain("-.inf").unwrap(), RtScalar::Float(_)));
        assert_eq!(resolve_plain("1_000.5_5").unwrap(), RtScalar::Float(1000.55));
    }

    #[test]
    fn resolver_timestamps_are_typed() {
        // Resolve YAML 1.1 dates and normalized timestamps.
        assert_eq!(resolve_plain("2001-01-01").unwrap(), RtScalar::Ts("2001-01-01".to_string()));
        assert_eq!(
            resolve_plain("2001-01-01 10:00:00").unwrap(),
            RtScalar::Ts("2001-01-01 10:00:00".to_string())
        );
        assert_eq!(
            resolve_plain("2001-01-01T10:00:00+05:30").unwrap(),
            RtScalar::Ts("2001-01-01 10:00:00+05:30".to_string())
        );
        assert_eq!(
            resolve_plain("2001-01-01T10:00:00Z").unwrap(),
            RtScalar::Ts("2001-01-01 10:00:00+00:00".to_string())
        );
        assert_eq!(
            resolve_plain("2001-01-01 10:00:00.1234567").unwrap(),
            RtScalar::Ts("2001-01-01 10:00:00.123456".to_string())
        );
        assert_eq!(resolve_plain("2001-1-1").unwrap(), RtScalar::Str("2001-1-1".to_string()));
        assert!(resolve_plain("2001-13-45").is_err());
    }

    #[test]
    fn invalid_timestamp_fields_are_document_fatal() {
        for v in [
            "2001-13-45",
            "2001-01-32",
            "2001-02-30",
            "2001-00-15",
            "2001-01-00",
            "2001-01-01 25:00:00",
            "2001-01-01 10:00:60",
            "2001-13-01T10:00:00",
            "0000-01-01",
            "2001-01-01T10:00:00+23:99", // 24h39m — timezone() raises
            "2001-01-01T10:00:00+24:00",
        ] {
            assert!(resolve_plain(v).is_err(), "expected fatal: {}", v);
            assert!(yaml_safe_load_rt(&format!("k: {}", v)).is_err(), "doc: {}", v);
        }
    }

    #[test]
    fn timestamp_tz_minutes_normalize_like_timedelta() {
        // pyyaml builds timedelta(hours=tz_hour, minutes=tz_minute): minute
        // offset raises. The dump text keeps isoformat(' ') semantics.
        assert_eq!(
            resolve_plain("2001-01-01T10:00:00+01:99").unwrap(),
            RtScalar::Ts("2001-01-01 10:00:00+02:39".to_string())
        );
        assert_eq!(
            resolve_plain("2001-01-01T10:00:00-00:30").unwrap(),
            RtScalar::Ts("2001-01-01 10:00:00-00:30".to_string())
        );
        assert!(matches!(
            resolve_plain("2001-01-01T10:00:00+23:59").unwrap(),
            RtScalar::Ts(_)
        ));
    }

    #[test]
    fn block_scalar_indent_indicator_is_absolute() {
        assert_eq!(
            load("k: |2\n   a\n    b"),
            map1("k", " a\n  b")
        );
        assert_eq!(load("k: |2\n  a\n  b"), map1("k", "a\nb"));
        assert_eq!(load("k: |3\n   a\n    b"), map1("k", "a\n b"));
        assert_eq!(load("k: |4\n     a\n      b"), map1("k", " a\n  b"));
        // Folded with the same indicator; the indented continuation keeps
        // the literal break.
        assert_eq!(load("k: >2\n   a\n    b"), map1("k", " a\n  b"));
        // Chomping + indent indicators combine in both orders.
        assert_eq!(load("k: |2-\n   a\n    b"), map1("k", " a\n  b"));
        assert_eq!(load("k: |-2\n   a\n    b"), map1("k", " a\n  b"));
        // A sibling key at indent 0 ends the block; the value keeps the
        // clip break.
        assert_eq!(
            yaml_safe_load_rt("k: |2\n   a\nj: 1").unwrap(),
            RtNode::Map(vec![
                (RtScalar::Str("k".into()), RtNode::Scalar(RtScalar::Str(" a\n".into()))),
                (RtScalar::Str("j".into()), RtNode::Scalar(RtScalar::Int(1))),
            ])
        );
        // Content dedented below the indicator ends an empty block; the
        // leftover line then breaks the mapping (raw fallback upstream).
        assert!(yaml_safe_load_rt("k: |2\n a\nj: 1").is_err());
        // Blank lines ≤ indent are breaks; a deeper 'blank' line contributes
        // its extra spaces as content (pyyaml scan_block_scalar_breaks).
        assert_eq!(load("k: |2\n   a\n\n    b"), map1("k", " a\n\n  b"));
        assert_eq!(load("k: |2\n   a\n     \n   b"), map1("k", " a\n   \n b"));
        assert_eq!(load("k: |2\n   \n   a"), map1("k", " \n a"));
        // Leading blanks before the first content line stay in the value.
        assert_eq!(load("k: |2\n\n     a"), map1("k", "\n   a"));
        assert_eq!(load("k: |2\n\n   a"), map1("k", "\n a"));
        // Nested: the indicator is relative to the parent mapping indent.
        assert_eq!(
            yaml_safe_load_rt("z:\n  k: |3\n     a\n      b").unwrap(),
            RtNode::Map(vec![(
                RtScalar::Str("z".into()),
                RtNode::Map(vec![(RtScalar::Str("k".into()), RtNode::Scalar(RtScalar::Str("a\n b".into())))])
            )])
        );
        assert_eq!(load("k: |\n  line1\n  line2"), map1("k", "line1\nline2"));
        assert_eq!(load("k: |\n  line1\n\n  line2"), map1("k", "line1\n\nline2"));
        assert_eq!(load("k: >\n  line1\n  line2"), map1("k", "line1 line2"));
        assert!(yaml_safe_load_rt("k: |\n      a\n   b").is_err());
        // Header diagnostics keep the pyyaml wording (raw fallback either
        // way): a second indicator char / a glued comment are errors.
        assert!(yaml_safe_load_rt("k: |22\n   a").is_err());
        assert!(yaml_safe_load_rt("k: |2x\n  a").is_err());
        assert!(yaml_safe_load_rt("k: |0\n  a").is_err());
        assert!(yaml_safe_load_rt("k: |2# x\n   a").is_err());
    }

    #[test]
    fn plain_value_colon_indicator_is_document_fatal() {
        assert!(yaml_safe_load_rt("k: v:").is_err());
        assert!(yaml_safe_load_rt("k: v: ").is_err());
        assert!(yaml_safe_load_rt("k: a: b").is_err());
        assert!(yaml_safe_load_rt("k: v1: v2").is_err());
        assert!(yaml_safe_load_rt("k: v:\tmore").is_err());
        assert!(yaml_safe_load_rt("k: a:b:").is_err());
        assert!(yaml_safe_load_rt("k: : x").is_err());
        assert!(yaml_safe_load_rt("k: v:\n  cont").is_err());
        assert!(yaml_safe_load_rt("k: v:\nj: v#w").is_err());
        assert!(yaml_safe_load_rt("k:\n  a: b:").is_err());
        assert!(yaml_safe_load_rt("k: v1\n  v2:").is_err());
        assert!(yaml_safe_load_rt("k: !!str v:").is_err());
        assert!(yaml_safe_load_rt("k: !!str v: x").is_err());
        assert!(yaml_safe_load_rt("- a: b: c").is_err());
        assert!(yaml_safe_load_rt("foo\nbar:").is_err());
        // A colon with a non-space successor stays INSIDE the scalar.
        assert_eq!(load("k: a:b"), map1("k", "a:b"));
        assert_eq!(load("k: a:b c"), map1("k", "a:b c"));
        assert_eq!(load("k: a:b:c"), map1("k", "a:b:c"));
        assert_eq!(load("k: http://x"), map1("k", "http://x"));
        // A quoted/tagged value containing ':' is untouched.
        assert_eq!(load("k: \"v:\""), map1("k", "v:"));
        // `v:` shapes that ARE keys keep parsing (simple-key context).
        assert_eq!(load("v:"), map1_null("v"));
        assert_eq!(load("k::"), map1_null("k:"));
        assert_eq!(
            load("- v:"),
            RtNode::Seq(vec![RtNode::Map(vec![(
                RtScalar::Str("v".into()),
                RtNode::Scalar(RtScalar::Null),
            )])])
        );
        assert_eq!(
            load("k:\n  v:\nj: 2"),
            RtNode::Map(vec![
                (RtScalar::Str("k".into()), RtNode::Map(vec![(
                    RtScalar::Str("v".into()),
                    RtNode::Scalar(RtScalar::Null),
                )])),
                (RtScalar::Str("j".into()), RtNode::Scalar(RtScalar::Int(2))),
            ])
        );
    }

    // -- document shapes (bounded subset) -------------------------------------

    #[test]
    fn scalar_documents_unquote_like_safe_load() {
        assert_eq!(
            load("'quoted'"),
            RtNode::Scalar(RtScalar::Str("quoted".to_string()))
        );
        assert_eq!(load("~"), RtNode::Scalar(RtScalar::Null));
        assert_eq!(load("007"), RtNode::Scalar(RtScalar::Int(7)));
        assert_eq!(load("# only a comment"), RtNode::Scalar(RtScalar::Null));
        assert_eq!(load("---"), RtNode::Scalar(RtScalar::Null));
    }

    #[test]
    fn flow_documents_and_nesting_parse() {
        assert_eq!(
            load("{ a: 1 }"),
            RtNode::Map(vec![(
                RtScalar::Str("a".to_string()),
                RtNode::Scalar(RtScalar::Int(1))
            )])
        );
        assert_eq!(
            load("[1, 2]"),
            RtNode::Seq(vec![
                RtNode::Scalar(RtScalar::Int(1)),
                RtNode::Scalar(RtScalar::Int(2))
            ])
        );
        assert_eq!(
            load("k: {b: {c: [1, 2]}}"),
            RtNode::Map(vec![(
                RtScalar::Str("k".to_string()),
                RtNode::Map(vec![(
                    RtScalar::Str("b".to_string()),
                    RtNode::Map(vec![(
                        RtScalar::Str("c".to_string()),
                        RtNode::Seq(vec![
                            RtNode::Scalar(RtScalar::Int(1)),
                            RtNode::Scalar(RtScalar::Int(2))
                        ])
                    )])
                )])
            )])
        );
    }

    #[test]
    fn block_scalars_chomp_and_fold() {
        // Literal clip at EOF (no trailing break in the stripped text).
        assert_eq!(
            load("k: |\n  line1\n  line2"),
            RtNode::Map(vec![(
                RtScalar::Str("k".to_string()),
                RtNode::Scalar(RtScalar::Str("line1\nline2".to_string()))
            )])
        );
        // Strip chomping keeps the same body.
        assert_eq!(
            load("k: |-\n  line1\n  line2"),
            RtNode::Map(vec![(
                RtScalar::Str("k".to_string()),
                RtNode::Scalar(RtScalar::Str("line1\nline2".to_string()))
            )])
        );
        // An interior blank line stays a break; folded `>` joins with spaces.
        assert_eq!(
            load("k: |\n  line1\n\n  line2"),
            RtNode::Map(vec![(
                RtScalar::Str("k".to_string()),
                RtNode::Scalar(RtScalar::Str("line1\n\nline2".to_string()))
            )])
        );
        assert_eq!(
            load("k: >\n  line1\n  line2"),
            RtNode::Map(vec![(
                RtScalar::Str("k".to_string()),
                RtNode::Scalar(RtScalar::Str("line1 line2".to_string()))
            )])
        );
    }

    #[test]
    fn seq_items_maps_and_continuations() {
        // Map-in-seq, nested seqs, plain continuation, same-indent seq.
        assert_eq!(
            load("- b: 1\n- c: 2"),
            RtNode::Seq(vec![
                RtNode::Map(vec![(RtScalar::Str("b".to_string()), RtNode::Scalar(RtScalar::Int(1)))]),
                RtNode::Map(vec![(RtScalar::Str("c".to_string()), RtNode::Scalar(RtScalar::Int(2)))])
            ])
        );
        assert_eq!(
            load("- - x"),
            RtNode::Seq(vec![RtNode::Seq(vec![RtNode::Scalar(RtScalar::Str("x".to_string()))])])
        );
        assert_eq!(
            load("a: one\n  two"),
            RtNode::Map(vec![(
                RtScalar::Str("a".to_string()),
                RtNode::Scalar(RtScalar::Str("one two".to_string()))
            )])
        );
        assert_eq!(
            load("k:\n- x\nj: 2"),
            RtNode::Map(vec![
                (RtScalar::Str("k".to_string()), RtNode::Seq(vec![RtNode::Scalar(RtScalar::Str("x".to_string()))])),
                (RtScalar::Str("j".to_string()), RtNode::Scalar(RtScalar::Int(2)))
            ])
        );
        // A block sequence at the mapping indent after entries is an error
        // upstream ("mapping values are not allowed here").
        assert!(yaml_safe_load_rt("k: 1\n- x").is_err());
    }

    #[test]
    fn merge_keys_flatten_before_explicit_entries() {
        assert_eq!(
            load("<<: {a: 1}\nb: 2"),
            RtNode::Map(vec![
                (RtScalar::Str("a".to_string()), RtNode::Scalar(RtScalar::Int(1))),
                (RtScalar::Str("b".to_string()), RtNode::Scalar(RtScalar::Int(2)))
            ])
        );
        // Merge as a value raises upstream (construct_yaml_merge on a scalar).
        assert!(yaml_safe_load_rt("k: <<").is_err());
    }

    #[test]
    fn duplicate_keys_collapse_by_python_equality() {
        // 1 == 1.0 == True: the value updates in place, the first key object
        // (and its position) stays.
        assert_eq!(
            load("1: a\n1.0: b"),
            RtNode::Map(vec![(RtScalar::Int(1), RtNode::Scalar(RtScalar::Str("b".to_string())))])
        );
        // Untyped duplicates collapse too.
        assert_eq!(
            load("k: 1\nk: 2"),
            RtNode::Map(vec![(RtScalar::Str("k".to_string()), RtNode::Scalar(RtScalar::Int(2)))])
        );
    }

    #[test]
    fn non_printable_set_matches_pyyaml_reader_regex() {
        for c in [
            '\u{9}', '\u{a}', '\u{d}', '\u{20}', '\u{7e}', '\u{85}', '\u{a0}',
            '\u{d7ff}', '\u{e000}', '\u{fffd}', '\u{10000}', '\u{10ffff}',
        ] {
            assert!(!is_non_printable_char(c), "must be printable: {:#x}", c as u32);
        }
        for c in [
            '\u{0}', '\u{8}', '\u{b}', '\u{c}', '\u{e}', '\u{1f}', '\u{7f}',
            '\u{84}', '\u{86}', '\u{9f}', '\u{fffe}', '\u{ffff}',
        ] {
            assert!(is_non_printable_char(c), "must be non-printable: {:#x}", c as u32);
        }
    }

    #[test]
    fn reader_non_printable_stream_is_document_fatal() {
        for b in [
            '\u{0}', '\u{7}', '\u{b}', '\u{c}', '\u{e}', '\u{1b}', '\u{1f}',
            '\u{7f}', '\u{80}', '\u{84}', '\u{9f}', '\u{fffe}', '\u{ffff}',
        ] {
            for (label, doc) in [
                ("plain key", format!("a{}b: v\n", b)),
                ("plain value", format!("k: a{}b\n", b)),
                ("dq value", format!("k: \"a{}b\"\n", b)),
                ("key start", format!("{}k: a\n", b)),
            ] {
                assert!(
                    yaml_safe_load_rt(&doc).is_err(),
                    "expected reader-fatal: {} {:#x} in {:?}",
                    label,
                    b as u32,
                    doc
                );
            }
        }
    }

    #[test]
    fn reader_printable_set_and_escape_forms_stay_parseable() {
        // ASCII in the stream (the parsed DEL/NUL still render via the
        // emitter); raw NEL is allowed by reader.py:137 and breaks the
        // document like the scanner does; raw astral stays in the set.
        assert_eq!(load("k: \"a\\u007fb\""), map1("k", "a\u{7f}b"));
        assert_eq!(load("k: \"\\u0000\""), map1("k", "\u{0}"));
        assert_eq!(
            load("k: 1\u{85}j: 2"),
            RtNode::Map(vec![
                (RtScalar::Str("k".to_string()), RtNode::Scalar(RtScalar::Int(1))),
                (RtScalar::Str("j".to_string()), RtNode::Scalar(RtScalar::Int(2))),
            ])
        );
        assert_eq!(load("k: \"\u{1F600}\""), map1("k", "\u{1F600}"));
    }

    #[test]
    fn unsupported_shapes_fall_back_like_upstream() {
        // Anchors/aliases/custom tags/`=`/merge-as-value: safe_load raises or
        // the parser stays bounded — either way the caller keeps the raw
        // text, matching the upstream `except Exception`.
        assert!(yaml_safe_load_rt("k: !!binary aGk=").is_err());
        assert!(yaml_safe_load_rt("a: &x 1\nb: *x").is_err());
        assert!(yaml_safe_load_rt("k: =").is_err());
        assert!(yaml_safe_load_rt("k:\n\t- x").is_err());
    }

    #[test]
    fn quoted_scalars_unescape_per_pyyaml() {
        assert_eq!(
            load("k: \"a\\nb\\t\\x41\""),
            RtNode::Map(vec![(
                RtScalar::Str("k".to_string()),
                RtNode::Scalar(RtScalar::Str("a\nb\tA".to_string()))
            )])
        );
        // Unknown escapes raise upstream.
        assert!(yaml_safe_load_rt("k: \"a\\qb\"").is_err());
        // Multi-line folding.
        assert_eq!(
            load("k: \"multi\n  line\""),
            RtNode::Map(vec![(
                RtScalar::Str("k".to_string()),
                RtNode::Scalar(RtScalar::Str("multi line".to_string()))
            )])
        );
    }
}


