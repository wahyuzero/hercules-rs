#![forbid(unsafe_code)]
//! Port of `testzeus_hercules/healing/selector_store.py`.
//!
//! Persistent cross-run selector memory: alternative element selectors
//! (`xpath`/`aria`/`css`) keyed by a canonical element name such as
//! `role=button|name=Submit`. The whole store is a single JSON file, written
//! atomically (tmp file + rename) with a bounded flush cadence:
//!
//! - stores with fewer than `_FLUSH_EVERY` (25) entries persist on EVERY
//!   mutation (a crash cannot lose recent heal data);
//! - larger stores defer the whole-store dump until `_FLUSH_EVERY` mutations
//!   piled up since the last flush, or the store grew by more than
//!   `_FLUSH_GROWTH_FRACTION` (0.10);
//! - `save()` flushes unconditionally and resets the cadence.
//!
//! Entries accumulate `hits` (counted in memory; `lookup` never writes to
//! disk) and `failures`; entries with `failures >= FAILURES_PRUNE_THRESHOLD`
//! (5) and `failures > hits` are pruned. Hand-edited stores with junk
//! counters (e.g. `"failures": "many"`) are coerced back to ints at load and
//! never crash healing (`_coerce_entry`).
//!
//! Default-path note: upstream resolves
//! `get_global_conf().get_project_source_root()` (config key
//! `PROJECT_SOURCE_ROOT`, default `./opt`) and falls back to `./opt` when
//! config is unavailable. `crate::config` is not a dependency of this layer,
//! so the `PROJECT_SOURCE_ROOT` environment variable is read directly with
//! the same `./opt` default (`get_default_store_note` documents this).
//! Timestamps use `datetime.now(timezone.utc).isoformat()` semantics:
//! `YYYY-MM-DDTHH:MM:SS[.ffffff]+00:00` (fraction omitted when exactly zero).
//!
//!
//! `self._entries` is a Python dict keyed by the RAW `canonical` value, so:
//!
//! - hash-equal values share one slot: `True == 1 == 1.0` (and `0 == False ==
//!   0.0 == -0.0`), including exact bigint-vs-float bridging (`10**20 ==
//!   1e20` merges, `10**30 != 1e30` does not); the FIRST key inserted keeps
//!   the slot and its rendering (`True` → `"true"`, `1` → `"1"`, `1.0` →
//!   `"1.0"`, `-0.0` → `"-0.0"`, `None` → `"null"`), while the entry value is
//!   last-writer-wins;
//! - strings never merge with numbers (`"1"` and `1` are two slots — which
//!   can even render as two identical `"1"` keys in the cycle output once the
//!   store exceeds the flush-cadence threshold and `sort_keys` never runs);
//! - dict/list canonicals are unhashable (`TypeError: unhashable type`);
//! - `save()` uses `json.dump(..., sort_keys=True)`, raising `TypeError` on
//!   incomparable mixed key families following CPython sort order.
//!
//! `source` is stored verbatim from `op.get("source", "observed")`.

use std::sync::{Arc, Mutex, OnceLock};

use serde_json::{Map, Value};

use crate::intelligence::pycompat;
use crate::intelligence::HerculesError;
use crate::utils::py_json::{self, big::Big, NumKind};

/// Keys of a store entry that are metadata rather than selector kinds.
pub const META_KEYS: [&str; 4] = ["last_seen", "hits", "failures", "source"];

/// An entry is forgotten once it accumulated at least this many failures ...
pub const FAILURES_PRUNE_THRESHOLD: i64 = 5;

const _FLUSH_EVERY: usize = 25;
const _FLUSH_GROWTH_FRACTION: f64 = 0.10;

/// Optional callback invoked with an event dict on every mutation.
pub type EventCallback = Arc<dyn Fn(&Value) + Send + Sync>;

/// `_default_store_path()`: `<project_source_root>/selector_store.json`.
fn _default_store_path() -> String {
    // Upstream wraps the config read in try/except and falls back to "./opt".
    let project_source_root =
        std::env::var("PROJECT_SOURCE_ROOT").unwrap_or_else(|_| "./opt".to_string());
    if project_source_root.is_empty() {
        return "selector_store.json".to_string();
    }
    if project_source_root.ends_with('/') {
        format!("{}selector_store.json", project_source_root)
    } else {
        format!("{}/selector_store.json", project_source_root)
    }
}

/// `datetime.now(timezone.utc).isoformat()` — `+00:00` suffix, 6-digit
/// microsecond fraction (omitted when exactly zero, like Python).
fn now_iso_utc() -> String {
    let now = chrono::Utc::now();
    let base = now.format("%Y-%m-%dT%H:%M:%S").to_string();
    let micros = now.timestamp_subsec_micros();
    if micros == 0 {
        format!("{}+00:00", base)
    } else {
        format!("{}.{:06}+00:00", base, micros)
    }
}

// ---------------------------------------------------------------------------
// Canonical dict-key slots (Python hash/eq semantics)
// ---------------------------------------------------------------------------

/// `json.dump(sort_keys=True)` family of a canonical key: strings, numbers
/// (bool/int/float are mutually comparable), and None. Mixed families raise
/// `TypeError` in the sorted() step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeyFamily {
    Str,
    Num,
    NoneType,
}

/// Exact numeric value of a Num key, for numeric ordering (all-num stores
/// sort numerically in the file) and exact int/float bridging.
#[derive(Clone, Debug)]
enum NumVal {
    /// Normalized exact decimal digits (`"0"`, `"10"`, `"1000000000000000019884624838656"`).
    Int(String),
    /// Finite f64 (may be non-integral).
    Float(f64),
    /// NaN or ±Infinity (never hash-eq to anything but its own marker group).
    Special(f64),
}

/// A canonical key's Python-dict slot identity: hash-eq group, JSON rendering
/// of the original key object, sort family, Python type name, and the exact
/// numeric value when numeric.
#[derive(Clone, Debug)]
struct KeySlot {
    group: String,
    render: String,
    family: KeyFamily,
    type_name: &'static str,
    num: Option<NumVal>,
}

impl KeySlot {
    fn string(s: &str) -> KeySlot {
        KeySlot {
            group: format!("s:{}", s),
            render: s.to_string(),
            family: KeyFamily::Str,
            type_name: "str",
            num: None,
        }
    }
}

/// Python type name of a JSON value — numbers classified by their stored
/// token so `NaN`/`Infinity` report `float` (serde `is_f64` alone misses the
/// special markers under `arbitrary_precision`).
fn py_value_type_name(v: &Value) -> &'static str {
    match v {
        Value::Number(n) => py_json::number_type_name(n),
        _ => pycompat::py_type_name(v),
    }
}

/// Compute the Python dict-key slot for a canonical value (`dict`/`list` raise
/// `TypeError`; hashable scalars group by Python hash/eq and render like
/// `json.dumps` key formatting).
fn canonical_key_slot(v: &Value) -> Result<KeySlot, HerculesError> {
    match v {
        Value::Object(_) => Err(HerculesError::new(
            "TypeError",
            "cannot use 'dict' as a dict key (unhashable type: 'dict')",
        )),
        Value::Array(_) => Err(HerculesError::new(
            "TypeError",
            "cannot use 'list' as a dict key (unhashable type: 'list')",
        )),
        Value::Null => Ok(KeySlot {
            group: "n:none".to_string(),
            render: "null".to_string(),
            family: KeyFamily::NoneType,
            type_name: "NoneType",
            num: None,
        }),
        Value::Bool(b) => Ok(KeySlot {
            group: format!("n:{}", if *b { 1 } else { 0 }),
            render: if *b { "true" } else { "false" }.to_string(),
            family: KeyFamily::Num,
            type_name: "bool",
            num: Some(NumVal::Int(if *b { "1" } else { "0" }.to_string())),
        }),
        Value::Number(n) => Ok(number_key_slot(n)),
        Value::String(s) => Ok(KeySlot::string(s)),
    }
}

/// Numeric key slot from a stored number token (arbitrary-precision raw text).
fn number_key_slot(n: &serde_json::Number) -> KeySlot {
    match py_json::number_kind(n) {
        NumKind::Int => {
            // Normalize the token the way Python normalizes int keys: int("-0")
            // IS 0, and json.dumps renders the key object via str(int) —
            // canonical decimal digits, no sign on zero.
            let digits = Big::parse_signed_digits(n.as_str())
                .map(|b| b.to_decimal_string())
                .unwrap_or_else(|| n.as_str().to_string());
            KeySlot {
                group: format!("n:{}", digits),
                render: digits.clone(),
                family: KeyFamily::Num,
                type_name: "int",
                num: Some(NumVal::Int(digits)),
            }
        }
        NumKind::Special => {
            let f = n.as_str().parse::<f64>().unwrap_or(f64::NAN);
            if f.is_nan() {
                // CPython reuses a single float('nan') singleton across identical literals in one parse.
                KeySlot {
                    group: "n:nan".to_string(),
                    render: "NaN".to_string(),
                    family: KeyFamily::Num,
                    type_name: "float",
                    num: Some(NumVal::Special(f)),
                }
            } else if f > 0.0 {
                KeySlot {
                    group: "n:inf:+".to_string(),
                    render: "Infinity".to_string(),
                    family: KeyFamily::Num,
                    type_name: "float",
                    num: Some(NumVal::Special(f)),
                }
            } else {
                KeySlot {
                    group: "n:inf:-".to_string(),
                    render: "-Infinity".to_string(),
                    family: KeyFamily::Num,
                    type_name: "float",
                    num: Some(NumVal::Special(f)),
                }
            }
        }
        NumKind::Float => {
            let f = n.as_str().parse::<f64>().unwrap_or(0.0);
            let render = py_json::py_repr_f64(f);
            if f == 0.0 {
                // 0.0 / -0.0 hash-eq to int 0 (0.0 == -0.0 == 0) — but the
                // FIRST key's rendering survives ("-0.0" vs "0.0" vs "0").
                KeySlot {
                    group: "n:0".to_string(),
                    render,
                    family: KeyFamily::Num,
                    type_name: "float",
                    num: Some(NumVal::Int("0".to_string())),
                }
            } else if f.fract() == 0.0 {
                // Integral float: exact integer value via the exact decimal
                // expansion — 1e20's digits equal int 10**20's digits (they
                // hash-eq upstream), while 1e30's exact f64 value differs
                let digits = format!("{:.0}", f);
                KeySlot {
                    group: format!("n:{}", digits),
                    render,
                    family: KeyFamily::Num,
                    type_name: "float",
                    num: Some(NumVal::Int(digits)),
                }
            } else {
                KeySlot {
                    group: format!("n:f:{}", render),
                    render,
                    family: KeyFamily::Num,
                    type_name: "float",
                    num: Some(NumVal::Float(f)),
                }
            }
        }
    }
}

/// Compare two normalized exact decimal strings (`"0"`, `"-123"`, `"42"`).
fn cmp_decimal(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let a_neg = a.starts_with('-');
    let b_neg = b.starts_with('-');
    let a_mag = a.trim_start_matches('-');
    let b_mag = b.trim_start_matches('-');
    let mag = a_mag
        .len()
        .cmp(&b_mag.len())
        .then_with(|| a_mag.cmp(b_mag));
    match (a_neg, b_neg) {
        (false, false) => mag,
        (true, true) => mag.reverse(),
        (true, false) => Ordering::Less,
        (false, true) => Ordering::Greater,
    }
}

/// Exact Python `int` vs `float` comparison: tie on the truncation point,
/// then the fractional part decides (`10**20 == 1e20`; `5 < 5.5`; `-2 >
/// -2.5`).
fn cmp_int_f64(digits: &str, f: f64) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let k = match Big::from_f64_trunc(f) {
        Some(k) => k.to_decimal_string(),
        None => return Ordering::Equal, // unreachable (Special handled apart)
    };
    let base = cmp_decimal(digits, &k);
    if base != Ordering::Equal {
        return base;
    }
    let frac = f - f.trunc();
    if frac > 0.0 {
        Ordering::Less
    } else if frac < 0.0 {
        Ordering::Greater
    } else {
        Ordering::Equal
    }
}

/// Numeric ordering of two Num keys (used only for the sort_keys file dump;
/// mixed families never reach it).
fn num_cmp(a: &NumVal, b: &NumVal) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    match (a, b) {
        (NumVal::Int(x), NumVal::Int(y)) => cmp_decimal(x, y),
        (NumVal::Float(x), NumVal::Float(y)) => x.partial_cmp(y).unwrap_or(Ordering::Equal),
        (NumVal::Int(x), NumVal::Float(f)) => cmp_int_f64(x, *f),
        (NumVal::Float(f), NumVal::Int(x)) => cmp_int_f64(x, *f).reverse(),
        (NumVal::Special(x), NumVal::Special(y)) => x.partial_cmp(y).unwrap_or(Ordering::Equal),
        (NumVal::Special(x), _) => {
            if x.is_nan() {
                Ordering::Equal
            } else if *x > 0.0 {
                Ordering::Greater
            } else {
                Ordering::Less
            }
        }
        (_, NumVal::Special(y)) => {
            if y.is_nan() {
                Ordering::Equal
            } else if *y > 0.0 {
                Ordering::Less
            } else {
                Ordering::Greater
            }
        }
    }
}

/// Sort `(key, value)` pairs with CPython binary insertion sort semantics,
/// raising `TypeError` when key families are incomparable.
fn check_sort_keys(keys: &[&KeySlot]) -> Result<(), HerculesError> {
    for i in 1..keys.len() {
        let mut lo = 0usize;
        let mut hi = i;
        while lo < hi {
            let mid = lo + ((hi - lo) >> 1);
            let pivot = keys[i];
            let against = keys[mid];
            if pivot.family != against.family {
                return Err(HerculesError::new(
                    "TypeError",
                    format!(
                        "'<' not supported between instances of '{}' and '{}'",
                        pivot.type_name, against.type_name
                    ),
                ));
            }
            let pivot_lt = match (&pivot.num, &against.num) {
                (Some(x), Some(y)) => num_cmp(x, y) == std::cmp::Ordering::Less,
                _ => pivot.render < against.render,
            };
            if pivot_lt {
                hi = mid;
            } else {
                lo = mid + 1;
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// SelectorStore
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct SelectorStore {
    pub store_path: String,
    on_event: Option<EventCallback>,
    slots: Vec<(KeySlot, Map<String, Value>)>,
    mutations_since_flush: usize,
    size_at_flush: usize,
}

impl std::fmt::Debug for SelectorStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The on_event callback is not Debug-able; report it as a marker.
        f.debug_struct("SelectorStore")
            .field("store_path", &self.store_path)
            .field(
                "keys",
                &self.slots.iter().map(|(k, _)| k.render.clone()).collect::<Vec<_>>(),
            )
            .field("mutations_since_flush", &self.mutations_since_flush)
            .field("size_at_flush", &self.size_at_flush)
            .field("on_event", &if self.on_event.is_some() { "<callback>" } else { "None" })
            .finish()
    }
}

impl SelectorStore {
    /// `SelectorStore(store_path=None, on_event=None)`. An empty/missing
    /// `store_path` selects the default path (see module docs).
    pub fn new(store_path: Option<&str>, on_event: Option<EventCallback>) -> SelectorStore {
        let path = match store_path {
            Some(p) if !p.is_empty() => pycompat::py_abspath(p),
            _ => _default_store_path(),
        };
        let mut store = SelectorStore {
            store_path: path,
            on_event,
            slots: Vec::new(),
            mutations_since_flush: 0,
            size_at_flush: 0,
        };
        store._load();
        store.size_at_flush = store.slots.len();
        store
    }

    fn find_slot(&self, group: &str) -> Option<usize> {
        self.slots.iter().position(|(k, _)| k.group == group)
    }

    /// Add or merge selectors for a canonical element name, then autosave.
    ///
    /// `selectors` is the raw JSON object (`None`/falsy selectors contribute
    /// nothing; a truthy non-object raises `AttributeError` like upstream's
    /// `(selectors or {}).items()`).
    pub fn record(&mut self, canonical_name: &str, selectors: &Value, source: &str) -> Result<(), HerculesError> {
        self.record_value(
            &Value::String(canonical_name.to_string()),
            selectors,
            &Value::String(source.to_string()),
        )
    }

    pub fn record_value(
        &mut self,
        canonical: &Value,
        selectors: &Value,
        source: &Value,
    ) -> Result<(), HerculesError> {
        let slot = canonical_key_slot(canonical)?;
        let selectors_obj = match selectors {
            Value::Object(map) => Some(map.clone()),
            v if !pycompat::py_truthy(v) => None,
            other => {
                return Err(HerculesError::attribute_error(format!(
                    "'{}' object has no attribute 'items'",
                    py_value_type_name(other)
                )));
            }
        };
        let idx = match self.find_slot(&slot.group) {
            Some(idx) => idx,
            None => {
                self.slots.push((slot, Map::new()));
                self.slots.len() - 1
            }
        };
        {
            let entry = &mut self.slots[idx].1;
            if let Some(selectors) = selectors_obj {
                for (kind, value) in selectors {
                    if META_KEYS.contains(&kind.as_str()) {
                        continue;
                    }
                    let Value::String(s) = &value else {
                        continue;
                    };
                    if pycompat::py_trim(s).is_empty() {
                        continue;
                    }
                    entry.insert(kind, value);
                }
            }
            entry.insert("last_seen".to_string(), Value::String(now_iso_utc()));
            entry.insert("source".to_string(), source.clone());
            entry
                .entry("hits".to_string())
                .or_insert(Value::from(0));
            entry
                .entry("failures".to_string())
                .or_insert(Value::from(0));
        }
        self._maybe_save()?;
        let kinds_str = {
            let entry = &self.slots[idx].1;
            let mut sorted_kinds: Vec<&str> = entry
                .keys()
                .filter(|k| !META_KEYS.contains(&k.as_str()))
                .map(String::as_str)
                .collect();
            sorted_kinds.sort_unstable();
            if sorted_kinds.is_empty() {
                "(none)".to_string()
            } else {
                sorted_kinds.join(", ")
            }
        };
        let mut event = Map::new();
        event.insert("kind".to_string(), Value::String("selector_recorded".to_string()));
        event.insert("canonical_name".to_string(), canonical.clone());
        event.insert(
            "detail".to_string(),
            Value::String(format!(
                "selectors: {}, source={}",
                kinds_str,
                pycompat::py_str(source)
            )),
        );
        event.insert("status".to_string(), Value::String("ok".to_string()));
        self._emit(&Value::Object(event));
        Ok(())
    }

    /// Return a copy of the entry for `canonical_name` (incrementing hits).
    /// Hits are counted in memory only; lookup never writes to disk.
    pub fn lookup(&mut self, canonical_name: &str) -> Option<Value> {
        self.lookup_value(&Value::String(canonical_name.to_string()))
            .ok()
            .flatten()
    }

    /// `lookup(op["canonical"])` with the raw canonical value.
    pub fn lookup_value(&mut self, canonical: &Value) -> Result<Option<Value>, HerculesError> {
        let slot = canonical_key_slot(canonical)?;
        let idx = match self.find_slot(&slot.group) {
            Some(idx) => idx,
            None => return Ok(None),
        };
        let entry = &mut self.slots[idx].1;
        let hits = entry
            .get("hits")
            .map(pycompat::py_int_coerce)
            .unwrap_or(0)
            + 1;
        entry.insert("hits".to_string(), Value::from(hits));
        Ok(Some(Value::Object(entry.clone())))
    }

    /// Count a failed lookup; prune entries that are stale
    /// (failures >= 5 and failures > hits). Unknown names are ignored (no
    /// save, no event).
    pub fn record_failure(&mut self, canonical_name: &str) {
        let _ = self.record_failure_value(&Value::String(canonical_name.to_string()));
    }

    /// `record_failure(op["canonical"])` with the raw canonical value.
    pub fn record_failure_value(&mut self, canonical: &Value) -> Result<(), HerculesError> {
        let slot = canonical_key_slot(canonical)?;
        let idx = match self.find_slot(&slot.group) {
            Some(idx) => idx,
            None => return Ok(()),
        };
        let (failures, hits) = {
            let entry = &self.slots[idx].1;
            (
                entry
                    .get("failures")
                    .map(pycompat::py_int_coerce)
                    .unwrap_or(0)
                    + 1,
                entry.get("hits").map(pycompat::py_int_coerce).unwrap_or(0),
            )
        };
        let failures_raw = Value::from(failures);
        let hits_raw = self.slots[idx].1.get("hits").cloned().unwrap_or(Value::from(0));
        {
            let entry = &mut self.slots[idx].1;
            entry.insert("failures".to_string(), Value::from(failures));
        }
        let mut status = "ok";
        if failures >= FAILURES_PRUNE_THRESHOLD && failures > hits {
            let render = slot.render.clone();
            self.slots.remove(idx);
            status = "pruned";
            crate::log_info!(
                "Forgot stale selector entry {} from {}",
                render,
                self.store_path
            );
        }
        self._maybe_save()?;
        let mut event = Map::new();
        event.insert("kind".to_string(), Value::String("selector_failed".to_string()));
        event.insert("canonical_name".to_string(), canonical.clone());
        event.insert(
            "detail".to_string(),
            Value::String(format!(
                "failures={}, hits={}",
                pycompat::py_str(&failures_raw),
                pycompat::py_str(&hits_raw)
            )),
        );
        event.insert("status".to_string(), Value::String(status.to_string()));
        self._emit(&Value::Object(event));
        Ok(())
    }

    fn _maybe_save(&mut self) -> Result<(), HerculesError> {
        self.mutations_since_flush += 1;
        if self.slots.len() < _FLUSH_EVERY {
            return self.save();
        }
        let grew_beyond_cadence = (self.slots.len() as f64)
            > self.size_at_flush as f64 * (1.0 + _FLUSH_GROWTH_FRACTION) + 1.0;
        if self.mutations_since_flush >= _FLUSH_EVERY || grew_beyond_cadence {
            return self.save();
        }
        Ok(())
    }

    /// Persist the store atomically (tmp file + rename). Explicit `save()` is
    /// an unconditional flush that also resets the cadence. The file payload
    /// matches upstream `json.dump(self._entries, indent=2, sort_keys=True)`
    /// (sorted keys, `ensure_ascii` escaping); mixed key families raise
    /// `TypeError` exactly like the sorted() step upstream.
    pub fn save(&mut self) -> Result<(), HerculesError> {
        self.mutations_since_flush = 0;
        self.size_at_flush = self.slots.len();
        let keys: Vec<&KeySlot> = self.slots.iter().map(|(k, _)| k).collect();
        check_sort_keys(&keys)?;
        // Top-level key order: all-str lexicographic, all-numeric numeric
        // (mixed families already raised above).
        let mut order: Vec<usize> = (0..self.slots.len()).collect();
        let all_num = self.slots.iter().all(|(k, _)| k.family == KeyFamily::Num);
        if all_num {
            order.sort_by(|&a, &b| {
                let (ka, kb) = (&self.slots[a].0, &self.slots[b].0);
                match (&ka.num, &kb.num) {
                    (Some(x), Some(y)) => num_cmp(x, y),
                    _ => ka.render.cmp(&kb.render),
                }
            });
        } else {
            order.sort_by(|&a, &b| self.slots[a].0.render.cmp(&self.slots[b].0.render));
        }
        let mut sorted = Map::new();
        for idx in order {
            let (slot, entry) = &self.slots[idx];
            sorted.insert(slot.render.clone(), Value::Object(entry.clone()));
        }
        let parent = std::path::Path::new(&self.store_path).parent();
        if let Some(parent) = parent {
            if !parent.as_os_str().is_empty() {
                let _ = std::fs::create_dir_all(parent);
            }
        }
        let tmp_path = format!("{}.tmp", self.store_path);
        let payload = pycompat::py_json_dumps(&Value::Object(sorted), Some(2), true, true);
        let write_result = std::fs::write(&tmp_path, payload).and_then(|()| {
            std::fs::rename(&tmp_path, &self.store_path)
        });
        if let Err(err) = write_result {
            crate::log_warn!(
                "Could not persist selector store {}: {}",
                self.store_path,
                err
            );
        }
        Ok(())
    }

    /// Return a shallow copy of all entries keyed by canonical name
    /// (insertion order preserved). Render-key collisions (int 1 + str "1")
    /// collapse here — the cycle surface assembles its output from the slots
    /// directly to keep the duplicate JSON keys.
    pub fn entries(&self) -> Map<String, Value> {
        let mut out = Map::new();
        for (slot, entry) in &self.slots {
            out.insert(slot.render.clone(), Value::Object(entry.clone()));
        }
        out
    }

    /// `_load`: load entries from disk; a corrupt or non-object file starts
    /// fresh (with a warning, like upstream's catch-all).
    fn _load(&mut self) {
        let path = std::path::Path::new(&self.store_path);
        if !path.is_file() {
            return;
        }
        let loaded = (|| -> Result<Vec<(KeySlot, Map<String, Value>)>, HerculesError> {
            let text = std::fs::read_to_string(path)
                .map_err(|err| HerculesError::new("OSError", err.to_string()))?;
            let data: Value = crate::utils::py_json::parse(&text).map_err(|err| {
                HerculesError::new(
                    "JSONDecodeError",
                    crate::utils::py_json::decode_error_text(&err, &text),
                )
            })?;
            let obj = match data {
                Value::Object(map) => map,
                _ => {
                    return Err(HerculesError::value_error("store root must be a JSON object"));
                }
            };
            // File keys are JSON strings; insertion order = file order.
            let mut slots = Vec::new();
            for (name, value) in obj {
                if let Value::Object(entry) = value {
                    slots.push((KeySlot::string(&name), _coerce_entry(entry)));
                }
            }
            Ok(slots)
        })();
        match loaded {
            Ok(slots) => self.slots = slots,
            Err(exc) => {
                crate::log_warn!(
                    "Selector store {} is corrupt ({}); starting fresh.",
                    self.store_path,
                    exc
                );
                self.slots = Vec::new();
            }
        }
    }

    fn _emit(&self, event: &Value) {
        if let Some(on_event) = &self.on_event {
            // Upstream swallows callback exceptions with a warning; the Rust
            // closure signature cannot throw, so nothing to catch here.
            on_event(event);
        }
    }
}

/// `_coerce_entry`: force numeric counters back to ints; junk in the file
/// (e.g. `"failures": "many"`) must not crash healing.
fn _coerce_entry(mut entry: Map<String, Value>) -> Map<String, Value> {
    for key in ["hits", "failures"] {
        let coerced = entry
            .get(key)
            .map(pycompat::py_int_coerce)
            .unwrap_or(0);
        entry.insert(key.to_string(), Value::from(coerced));
    }
    entry
}

static DEFAULT_STORE: OnceLock<Mutex<Option<SelectorStore>>> = OnceLock::new();

/// `get_default_store()` port: run `f` against the module-level cached default
/// store (created on first use with the default path). Rust ownership turns
/// the global-singleton access into a scoped closure.
pub fn with_default_store<R>(f: impl FnOnce(&mut SelectorStore) -> R) -> R {
    let cell = DEFAULT_STORE.get_or_init(|| Mutex::new(None));
    let mut guard = match cell.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    let store = guard.get_or_insert_with(|| SelectorStore::new(None, None));
    f(store)
}

/// Note documenting the default-store path resolution deviation (config layer
/// is not a dependency of the healing layer; the same env key/default apply).
pub fn get_default_store_note() -> &'static str {
    "get_default_store() caches a SelectorStore at \
     <PROJECT_SOURCE_ROOT>/selector_store.json (env PROJECT_SOURCE_ROOT, \
     default ./opt). Upstream reads the same key through \
     testzeus_hercules.config.get_global_conf().get_project_source_root()."
}

/// Replay a sequence of store operations against `store_path` and return a
/// JSON object line `{"results": [...], "entries": {...}}`.
pub fn selector_store_cycle(store_path: &str, ops: &Value) -> Result<String, HerculesError> {
    let ops_list = match ops {
        Value::Array(items) => items,
        _ => return Err(HerculesError::new("TypeError", "ops must be a list")),
    };
    let mut store = SelectorStore::new(Some(store_path), None);
    let mut results: Vec<Value> = Vec::new();
    for op in ops_list {
        let obj = match op {
            Value::Object(map) => map,
            other => {
                return Err(HerculesError::attribute_error(format!(
                    "'{}' object has no attribute 'get'",
                    py_value_type_name(other)
                )));
            }
        };
        let kind = match obj.get("op") {
            Some(Value::String(s)) => s.clone(),
            other => {
                return Err(HerculesError::value_error(format!(
                    "unknown selector-store op: {}",
                    pycompat::py_repr(other.unwrap_or(&Value::Null))
                )));
            }
        };
        match kind.as_str() {
            "record" => {
                let canonical = obj.get("canonical").ok_or_else(|| {
                    HerculesError::new("KeyError", "'canonical'")
                })?;
                let selectors = obj.get("selectors").ok_or_else(|| {
                    HerculesError::new("KeyError", "'selectors'")
                })?;
                let source = obj
                    .get("source")
                    .cloned()
                    .unwrap_or_else(|| Value::String("observed".to_string()));
                store.record_value(canonical, selectors, &source)?;
                results.push(Value::Null);
            }
            "lookup" => {
                let canonical = obj.get("canonical").ok_or_else(|| {
                    HerculesError::new("KeyError", "'canonical'")
                })?;
                results.push(store.lookup_value(canonical)?.unwrap_or(Value::Null));
            }
            "failure" => {
                let canonical = obj.get("canonical").ok_or_else(|| {
                    HerculesError::new("KeyError", "'canonical'")
                })?;
                store.record_failure_value(canonical)?;
                results.push(Value::Null);
            }
            other => {
                return Err(HerculesError::value_error(format!(
                    "unknown selector-store op: {}",
                    pycompat::py_repr_str(other)
                )));
            }
        }
    }
    let mut out = String::from("{\"results\":");
    out.push_str(&py_json::dump(&Value::Array(results)));
    out.push_str(",\"entries\":{");
    for (i, (slot, entry)) in store.slots.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&py_json::dump(&Value::String(slot.render.clone())));
        out.push(':');
        out.push_str(&py_json::dump(&Value::Object(entry.clone())));
    }
    out.push_str("}}");
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tmp_path(name: &str) -> String {
        let dir = std::env::temp_dir().join("hercules_selector_store_tests");
        let _ = std::fs::create_dir_all(&dir);
        dir.join(name).to_string_lossy().to_string()
    }

    #[test]
    fn test_record_lookup_merge_and_persistence() {
        let path = tmp_path("cycle_store.json");
        let _ = std::fs::remove_file(&path);
        let mut store = SelectorStore::new(Some(&path), None);

        store
            .record("role=button|name=Submit", &json!({"xpath": "//button[1]"}), "observed")
            .unwrap();
        store
            .record(
                "role=button|name=Submit",
                &json!({"aria": "Submit", "xpath": "//button[@id='submit']"}),
                "healed",
            )
            .unwrap();

        let entry = store.lookup("role=button|name=Submit").unwrap();
        assert_eq!(entry["xpath"], "//button[@id='submit']"); // merged, later wins
        assert_eq!(entry["aria"], "Submit");
        assert_eq!(entry["source"], "healed");
        assert_eq!(entry["hits"], 1);
        assert_eq!(entry["failures"], 0);
        assert!(entry.get("last_seen").and_then(Value::as_str).unwrap_or("").contains('T'));
        // Entry key order: the first record's kinds then metadata; a NEW
        // selector kind from the second record is appended after them
        // (Python dict insertion semantics).
        let keys: Vec<&String> = entry.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["xpath", "last_seen", "source", "hits", "failures", "aria"]);

        assert_eq!(store.lookup("role=button|name=Submit").unwrap()["hits"], 2);
        assert!(store.lookup("role=button|name=Missing").is_none());

        // Second instance sees the persisted selectors.
        let mut second = SelectorStore::new(Some(&path), None);
        assert!(second.lookup("role=button|name=Submit").is_some());

        // Pruning: 5 failures with 0 hits forgets the entry.
        for _ in 0..5 {
            store.record_failure("role=button|name=Submit");
        }
        assert!(store.entries().get("role=button|name=Submit").is_none());
        // Unknown failure: no-op.
        store.record_failure("role=button|name=Nobody");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_meta_keys_and_empty_values_are_skipped() {
        let path = tmp_path("meta_store.json");
        let _ = std::fs::remove_file(&path);
        let mut store = SelectorStore::new(Some(&path), None);
        store
            .record(
                "role=link|name=Docs",
                &json!({"aria": "  ", "css": "#docs", "hits": 99, "xpath": 7}),
                "observed",
            )
            .unwrap();
        let entry = store.entries().get("role=link|name=Docs").unwrap().clone();
        assert!(entry.get("aria").is_none()); // blank value skipped
        assert!(entry.get("xpath").is_none()); // non-string skipped
        assert_eq!(entry["css"], "#docs");
        assert_eq!(entry["hits"], 0); // META_KEYS never become selectors
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_non_int_counters_and_corrupt_store() {
        let path = tmp_path("junk_store.json");
        std::fs::write(
            &path,
            r##"{"role=button|name=Broken": {"css": "#broken", "hits": "many", "failures": "many"},
                 "role=button|name=Numeric": {"aria": "Numeric", "hits": "3", "failures": null},
                 "role=button|name=NotDict": 42}"##,
        )
        .unwrap();
        let mut store = SelectorStore::new(Some(&path), None);
        // "many" coerced to 0 at load; the in-memory hit brings it to 1.
        let entry = store.lookup("role=button|name=Broken").unwrap();
        assert_eq!(entry["hits"], 1);
        assert_eq!(entry["failures"], 0);
        store.record_failure("role=button|name=Broken");
        assert_eq!(store.entries()["role=button|name=Broken"]["failures"], 1);
        // "3" -> 3; null failures -> 0.
        let entries = store.entries();
        let numeric = entries.get("role=button|name=Numeric").unwrap();
        assert_eq!(numeric["hits"], 3);
        assert_eq!(numeric["failures"], 0);
        // Non-dict values are dropped.
        assert!(store.entries().get("role=button|name=NotDict").is_none());

        // Corrupt JSON starts fresh.
        let bad = tmp_path("corrupt_store.json");
        std::fs::write(&bad, "{not json at all").unwrap();
        let store2 = SelectorStore::new(Some(&bad), None);
        assert!(store2.entries().is_empty());
        // Non-object root starts fresh too.
        let arr = tmp_path("array_store.json");
        std::fs::write(&arr, "[1, 2, 3]").unwrap();
        assert!(SelectorStore::new(Some(&arr), None).entries().is_empty());
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&bad);
        let _ = std::fs::remove_file(&arr);
    }

    #[test]
    fn test_events_emitted_and_lookup_never_saves() {
        let path = tmp_path("events_store.json");
        let _ = std::fs::remove_file(&path);
        let events: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = events.clone();
        let mut store = SelectorStore::new(
            Some(&path),
            Some(Arc::new(move |event: &Value| {
                sink.lock().map(|mut list| list.push(event.clone())).ok();
            })),
        );
        store.record("role=button|name=Ok", &json!({"aria": "Ok"}), "observed").unwrap();
        store.record_failure("role=button|name=Ok");
        store.record_failure("role=button|name=Unknown"); // unknown name: no event
        let list = events.lock().map(|l| l.clone()).unwrap_or_default();
        let kinds: Vec<&str> = list
            .iter()
            .filter_map(|e| e.get("kind").and_then(Value::as_str))
            .collect();
        assert_eq!(kinds, vec!["selector_recorded", "selector_failed"]);
        assert_eq!(list[0]["canonical_name"], "role=button|name=Ok");
        assert_eq!(list[1]["status"], "ok");
        let _ = std::fs::remove_file(&path);

        // Lookup-only usage does not change the flushed file content.
        let path2 = tmp_path("hits_store.json");
        let _ = std::fs::remove_file(&path2);
        let mut store2 = SelectorStore::new(Some(&path2), None);
        store2.record("c", &json!({"css": "#x"}), "observed").unwrap();
        let before = std::fs::read_to_string(&path2).unwrap();
        let _ = store2.lookup("c");
        let _ = store2.lookup("c");
        let after = std::fs::read_to_string(&path2).unwrap();
        assert_eq!(before, after); // hits stay in memory until the next flush

        // A second instance counts its own hit in memory; an explicit save
        // flushes it so a third instance sees the accumulated count.
        let mut second = SelectorStore::new(Some(&path2), None);
        let _ = second.lookup("c");
        second.save().unwrap();
        let mut third = SelectorStore::new(Some(&path2), None);
        assert_eq!(third.lookup("c").unwrap()["hits"], 2);
        let _ = std::fs::remove_file(&path2);
    }

    #[test]
    fn test_selector_store_cycle_surface() {
        let path = tmp_path("surface_store.json");
        let _ = std::fs::remove_file(&path);
        let ops = json!([
            {"op": "record", "canonical": "role=button|name=Go", "selectors": {"aria": "Go"}, "source": "healed"},
            {"op": "lookup", "canonical": "role=button|name=Go"},
            {"op": "failure", "canonical": "role=button|name=Go"},
            {"op": "lookup", "canonical": "role=button|name=Missing"}
        ]);
        let out = fresh_cycle(&path, &ops).unwrap();
        let out: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(out["results"][1]["aria"], "Go");
        assert_eq!(out["results"][1]["hits"], 1);
        assert_eq!(out["results"][3], Value::Null);
        let entries = out["entries"].as_object().unwrap();
        let entry = entries.get("role=button|name=Go").unwrap();
        assert_eq!(entry["failures"], 1);
        assert_eq!(entry["hits"], 1);

        // Error paths.
        assert_eq!(
            fresh_cycle(&path, &json!("not-an-array")).unwrap_err().class(),
            "TypeError"
        );
        assert_eq!(
            fresh_cycle(&path, &json!("not-an-array")).unwrap_err().message(),
            "ops must be a list"
        );
        let bad_ops = json!([{"op": "explode", "canonical": "x"}]);
        assert!(fresh_cycle(&path, &bad_ops).unwrap_err().message().contains("unknown selector-store op"));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_selector_store_cycle_missing_and_unhashable_keys() {
        let path = tmp_path("edge_store.json");
        let _ = std::fs::remove_file(&path);
        let err = fresh_cycle(&path, &json!([{"op": "lookup"}])).unwrap_err();
        assert_eq!(err.class(), "KeyError");
        assert_eq!(err.message(), "'canonical'");
        let err = fresh_cycle(&path, &json!([{"op": "record", "canonical": "x"}])).unwrap_err();
        assert_eq!(err.class(), "KeyError");
        assert_eq!(err.message(), "'selectors'");
        let err = fresh_cycle(&path, &json!([{"op": "record", "canonical": {"a": 1}}])).unwrap_err();
        assert_eq!(err.class(), "KeyError");
        assert_eq!(err.message(), "'selectors'");
        let err = fresh_cycle(
            &path,
            &json!([{"op": "record", "canonical": {"a": 1}, "selectors": {}}]),
        )
        .unwrap_err();
        assert_eq!(err.class(), "TypeError");
        assert_eq!(
            err.message(),
            "cannot use 'dict' as a dict key (unhashable type: 'dict')"
        );
        let err = fresh_cycle(&path, &json!([{"op": "lookup", "canonical": [1]}])).unwrap_err();
        assert_eq!(err.class(), "TypeError");
        assert_eq!(
            err.message(),
            "cannot use 'list' as a dict key (unhashable type: 'list')"
        );
        let err = fresh_cycle(
            &path,
            &json!([{"op": "explode", "canonical": {"a": 1}}]),
        )
        .unwrap_err();
        assert_eq!(err.class(), "ValueError");
        // Missing op key renders repr(None) in the unknown-op error.
        let err = fresh_cycle(&path, &json!([{"canonical": "x"}])).unwrap_err();
        assert!(err.message().contains("unknown selector-store op: None"));
        // Null canonical: hashable upstream (None key) — recorded and looked
        // up under its JSON rendering "null" (json.dumps of the None key).
        let out = fresh_cycle(
            &path,
            &json!([
                {"op": "record", "canonical": null, "selectors": {"css": "#b"}},
                {"op": "lookup", "canonical": null}
            ]),
        )
        .unwrap();
        let out: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(out["results"][1]["css"], "#b");
        assert!(out["entries"].get("null").is_some());
        // Non-dict ops raise AttributeError with the Python type name
        for (op, type_name) in [
            (json!(5), "int"),
            (json!("abc"), "str"),
            (json!(null), "NoneType"),
            (json!([1]), "list"),
            (json!(true), "bool"),
            (json!(1.5), "float"),
        ] {
            let err = fresh_cycle(&path, &json!([op])).unwrap_err();
            assert_eq!(err.class(), "AttributeError", "{type_name}");
            assert_eq!(
                err.message(),
                format!("'{}' object has no attribute 'get'", type_name),
                "{type_name}"
            );
        }
        let _ = std::fs::remove_file(&path);
    }


    fn cycle_entries(path: &str, ops: &Value) -> String {
        let _ = std::fs::remove_file(path);
        let out = selector_store_cycle(path, ops).unwrap();
        let idx = out.find("\"entries\":").unwrap();
        out[idx + "\"entries\":".len()..].to_string()
    }

    fn fresh_cycle(path: &str, ops: &Value) -> Result<String, HerculesError> {
        let _ = std::fs::remove_file(path);
        selector_store_cycle(path, ops)
    }

    #[test]
    fn ss09_no_kind_alias() {
        let path = tmp_path("ss09.json");
        let _ = std::fs::remove_file(&path);
        let err = fresh_cycle(
            &path,
            &json!([{"kind": "record", "canonical": "alias", "selectors": {"css": "#alias"}}]),
        )
        .unwrap_err();
        assert_eq!(err.class(), "ValueError");
        assert_eq!(err.message(), "unknown selector-store op: None");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn ss16_true_and_one_share_a_slot() {
        let path = tmp_path("ss16.json");
        let _ = std::fs::remove_file(&path);
        // True first keeps the "true" rendering; 1 last-writer-wins on css.
        let entries = cycle_entries(
            &path,
            &json!([
                {"op": "record", "canonical": true, "selectors": {"css": "#a"}},
                {"op": "record", "canonical": 1, "selectors": {"css": "#b"}}
            ]),
        );
        assert!(entries.starts_with("{\"true\":{\"css\":\"#b\""), "{entries}");
        assert!(!entries.contains("\"1\":"));
        let entries = cycle_entries(
            &path,
            &json!([
                {"op": "record", "canonical": 1.0, "selectors": {"css": "#a"}},
                {"op": "record", "canonical": true, "selectors": {"css": "#b"}}
            ]),
        );
        assert!(entries.starts_with("{\"1.0\":{\"css\":\"#b\""), "{entries}");
        let entries = cycle_entries(
            &path,
            &json!([
                {"op": "record", "canonical": true, "selectors": {"css": "#a"}},
                {"op": "record", "canonical": false, "selectors": {"css": "#b"}}
            ]),
        );
        assert!(entries.contains("\"true\":{\"css\":\"#a\""), "{entries}");
        assert!(entries.contains("\"false\":{\"css\":\"#b\""), "{entries}");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn ss17_int_and_float_share_a_slot() {
        let path = tmp_path("ss17.json");
        let _ = std::fs::remove_file(&path);
        let entries = cycle_entries(
            &path,
            &json!([
                {"op": "record", "canonical": 1, "selectors": {"css": "#a"}},
                {"op": "record", "canonical": 1.0, "selectors": {"css": "#b"}}
            ]),
        );
        assert!(entries.starts_with("{\"1\":{\"css\":\"#b\""), "{entries}");
        assert!(!entries.contains("\"1.0\":"));
        let big20 = Value::Number(py_json::number_from_raw("100000000000000000000".to_string()));
        let entries = cycle_entries(
            &path,
            &json!([
                {"op": "record", "canonical": big20, "selectors": {"css": "#a"}},
                {"op": "record", "canonical": 1e20, "selectors": {"css": "#b"}}
            ]),
        );
        assert!(entries.starts_with("{\"100000000000000000000\":{\"css\":\"#b\""), "{entries}");
        let big20 = Value::Number(py_json::number_from_raw("100000000000000000000".to_string()));
        let entries = cycle_entries(
            &path,
            &json!([
                {"op": "record", "canonical": 1e20, "selectors": {"css": "#a"}},
                {"op": "record", "canonical": big20, "selectors": {"css": "#b"}}
            ]),
        );
        assert!(entries.starts_with("{\"1e+20\":{\"css\":\"#b\""), "{entries}");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn ss18_zero_and_false_share_a_slot() {
        let path = tmp_path("ss18.json");
        let _ = std::fs::remove_file(&path);
        let entries = cycle_entries(
            &path,
            &json!([
                {"op": "record", "canonical": 0, "selectors": {"css": "#a"}},
                {"op": "record", "canonical": false, "selectors": {"css": "#b"}}
            ]),
        );
        assert!(entries.starts_with("{\"0\":{\"css\":\"#b\""), "{entries}");
        let entries = cycle_entries(
            &path,
            &json!([
                {"op": "record", "canonical": -0.0, "selectors": {"css": "#a"}},
                {"op": "record", "canonical": 0, "selectors": {"css": "#b"}}
            ]),
        );
        assert!(entries.starts_with("{\"-0.0\":{\"css\":\"#b\""), "{entries}");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn ss23_ss24_source_passthrough() {
        let path = tmp_path("ss23.json");
        let _ = std::fs::remove_file(&path);
        for (source, rendered) in [
            (json!(null), "null"),
            (json!(5), "5"),
            (json!(true), "true"),
            (json!(false), "false"),
            (json!(2.5), "2.5"),
            (json!([1, "a"]), "[1,\"a\"]"),
            (json!({"k": null}), "{\"k\":null}"),
        ] {
            let out = fresh_cycle(
                &path,
                &json!([{"op": "record", "canonical": "src", "selectors": {}, "source": source}]),
            )
            .unwrap();
            let marker = format!("\"source\":{},", rendered);
            assert!(out.contains(&marker), "{rendered} -> {out}");
        }
        // Missing source key defaults to "observed".
        let out = fresh_cycle(
            &path,
            &json!([{"op": "record", "canonical": "src", "selectors": {}}]),
        )
        .unwrap();
        assert!(out.contains("\"source\":\"observed\""), "{out}");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn ss32_ss33_ops_must_be_a_list() {
        let path = tmp_path("ss32.json");
        let _ = std::fs::remove_file(&path);
        for ops in [json!({"op": "record", "canonical": "x"}), json!(5)] {
            let err = fresh_cycle(&path, &ops).unwrap_err();
            assert_eq!(err.class(), "TypeError");
            assert_eq!(err.message(), "ops must be a list");
        }
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn lookup_failure_prune_on_hash_eq_keys() {
        let path = tmp_path("hashq.json");
        let _ = std::fs::remove_file(&path);
        let out = fresh_cycle(
            &path,
            &json!([
                {"op": "record", "canonical": true, "selectors": {"css": "#a"}},
                {"op": "lookup", "canonical": 1}
            ]),
        )
        .unwrap();
        let out: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(out["results"][1]["hits"], 1);
        let out = fresh_cycle(
            &path,
            &json!([
                {"op": "record", "canonical": true, "selectors": {"css": "#a"}},
                {"op": "failure", "canonical": 1},
                {"op": "failure", "canonical": 1.0},
                {"op": "failure", "canonical": 1},
                {"op": "failure", "canonical": true},
                {"op": "failure", "canonical": 1},
                {"op": "lookup", "canonical": true}
            ]),
        )
        .unwrap();
        let out: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(out["results"][6], Value::Null);
        assert_eq!(out["entries"].as_object().unwrap().len(), 0);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn mixed_key_families_raise_sort_keys_type_error() {
        let path = tmp_path("sortfam.json");
        let _ = std::fs::remove_file(&path);
        let err = fresh_cycle(
            &path,
            &json!([
                {"op": "record", "canonical": "1", "selectors": {"css": "#a"}},
                {"op": "record", "canonical": 1, "selectors": {"css": "#b"}}
            ]),
        )
        .unwrap_err();
        assert_eq!(err.class(), "TypeError");
        assert_eq!(err.message(), "'<' not supported between instances of 'int' and 'str'");
        let err = fresh_cycle(
            &path,
            &json!([
                {"op": "record", "canonical": 1, "selectors": {"css": "#a"}},
                {"op": "record", "canonical": "1", "selectors": {"css": "#b"}}
            ]),
        )
        .unwrap_err();
        assert_eq!(err.message(), "'<' not supported between instances of 'str' and 'int'");
        let err = fresh_cycle(
            &path,
            &json!([
                {"op": "record", "canonical": true, "selectors": {"css": "#a"}},
                {"op": "record", "canonical": "true", "selectors": {"css": "#b"}}
            ]),
        )
        .unwrap_err();
        assert_eq!(err.message(), "'<' not supported between instances of 'str' and 'bool'");
        let err = fresh_cycle(
            &path,
            &json!([
                {"op": "record", "canonical": "x", "selectors": {"css": "#a"}},
                {"op": "record", "canonical": null, "selectors": {"css": "#b"}}
            ]),
        )
        .unwrap_err();
        assert_eq!(err.message(), "'<' not supported between instances of 'NoneType' and 'str'");
        let mut ops = vec![];
        for i in 0..5 {
            ops.push(json!({"op": "record", "canonical": format!("k{i}"), "selectors": {"css": format!("#k{i}")}}));
        }
        ops.push(json!({"op": "record", "canonical": true, "selectors": {"css": "#t"}}));
        let err = fresh_cycle(&path, &Value::Array(ops)).unwrap_err();
        assert_eq!(err.message(), "'<' not supported between instances of 'bool' and 'str'");
        let err = fresh_cycle(
            &path,
            &json!([
                {"op": "record", "canonical": null, "selectors": {"css": "#a"}},
                {"op": "record", "canonical": 1, "selectors": {"css": "#b"}}
            ]),
        )
        .unwrap_err();
        assert_eq!(err.message(), "'<' not supported between instances of 'int' and 'NoneType'");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn flush_cadence_defers_the_sort_error_and_allows_duplicate_keys() {
        let path = tmp_path("dupkey.json");
        let _ = std::fs::remove_file(&path);
        let mut ops = vec![json!({"op": "record", "canonical": "x0", "selectors": {"css": "#x0"}})];
        ops.push(json!({"op": "record", "canonical": "1", "selectors": {"css": "#str1"}}));
        for i in 2..24 {
            ops.push(json!({"op": "record", "canonical": format!("x{i}"), "selectors": {"css": format!("#x{i}")}}));
        }
        ops.push(json!({"op": "record", "canonical": 1, "selectors": {"css": "#int1"}}));
        let out = fresh_cycle(&path, &Value::Array(ops)).unwrap();
        let marker_a = "\"1\":{\"css\":\"#str1\"";
        let marker_b = "\"1\":{\"css\":\"#int1\"";
        assert!(out.contains(marker_a), "{out}");
        assert!(out.contains(marker_b), "{out}");
        let first = out.find(marker_a).unwrap();
        let second = out.find(marker_b).unwrap();
        assert!(first < second, "str entry precedes int entry");
        let mut ops = vec![json!({"op": "record", "canonical": "x0", "selectors": {"css": "#x0"}})];
        ops.push(json!({"op": "record", "canonical": "1", "selectors": {"css": "#str1"}}));
        for i in 2..23 {
            ops.push(json!({"op": "record", "canonical": format!("x{i}"), "selectors": {"css": format!("#x{i}")}}));
        }
        ops.push(json!({"op": "record", "canonical": 1, "selectors": {"css": "#int1"}}));
        let err = fresh_cycle(&path, &Value::Array(ops)).unwrap_err();
        assert_eq!(err.class(), "TypeError");
        assert_eq!(err.message(), "'<' not supported between instances of 'int' and 'str'");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn numeric_only_and_string_only_stores_sort_and_persist() {
        let path = tmp_path("numsort.json");
        let _ = std::fs::remove_file(&path);
        let out = fresh_cycle(
            &path,
            &json!([
                {"op": "record", "canonical": 1, "selectors": {"css": "#a"}},
                {"op": "record", "canonical": 2.0, "selectors": {"css": "#b"}},
                {"op": "record", "canonical": true, "selectors": {"css": "#c"}},
                {"op": "record", "canonical": 1.5, "selectors": {"css": "#d"}}
            ]),
        )
        .unwrap();
        let out: Value = serde_json::from_str(&out).unwrap();
        let entries = out["entries"].as_object().unwrap();
        assert_eq!(entries.len(), 3);
        // true merged into the int-1 slot (first key "1" rendering wins).
        assert_eq!(entries["1"]["css"], "#c");
        assert_eq!(entries["2.0"]["css"], "#b");
        assert_eq!(entries["1.5"]["css"], "#d");
        // The store file is still persisted and reloadable.
        assert!(std::path::Path::new(&path).is_file());
        let mut reloaded = SelectorStore::new(Some(&path), None);
        assert!(reloaded.lookup("1.5").is_some());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn record_with_falsy_and_truthy_nonobject_selectors() {
        let path = tmp_path("selsel.json");
        let _ = std::fs::remove_file(&path);
        // Falsy selectors still create the entry (setdefault semantics).
        for falsy in [json!(null), json!(0), json!(""), json!([]), json!({})] {
            let out = fresh_cycle(
                &path,
                &json!([{"op": "record", "canonical": "f", "selectors": falsy}]),
            )
            .unwrap();
            let out: Value = serde_json::from_str(&out).unwrap();
            let entry = out["entries"]["f"].as_object().unwrap();
            assert_eq!(entry["hits"], 0);
            assert_eq!(entry["failures"], 0);
            assert!(entry.get("last_seen").is_some());
        }
        // Truthy non-object selectors -> AttributeError items.
        for (bad, type_name) in [(json!([1]), "list"), (json!("abc"), "str"), (json!(5), "int")] {
            let err = fresh_cycle(
                &path,
                &json!([{"op": "record", "canonical": "x", "selectors": bad}]),
            )
            .unwrap_err();
            assert_eq!(err.class(), "AttributeError", "{type_name}");
            assert_eq!(
                err.message(),
                format!("'{}' object has no attribute 'items'", type_name),
                "{type_name}"
            );
        }
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn unknown_op_reprs() {
        let path = tmp_path("oprepr.json");
        let _ = std::fs::remove_file(&path);
        for (kind, repr) in [
            (json!("BOGUS"), "'BOGUS'"),
            (json!(5), "5"),
            (json!(true), "True"),
            (json!(null), "None"),
            (json!(2.5), "2.5"),
            (json!(["record"]), "['record']"),
            (json!({"k": 1}), "{'k': 1}"),
        ] {
            let err = fresh_cycle(&path, &json!([{"op": kind, "canonical": "x"}])).unwrap_err();
            assert_eq!(err.class(), "ValueError", "{repr}");
            assert_eq!(err.message(), format!("unknown selector-store op: {}", repr), "{repr}");
        }
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn nan_and_infinity_canonicals() {
        let path = tmp_path("naninf.json");
        let _ = std::fs::remove_file(&path);
        let out = fresh_cycle(
            &path,
            &py_json::parse(
                "[{\"op\":\"record\",\"canonical\":NaN,\"selectors\":{\"css\":\"#a\"}},{\"op\":\"record\",\"canonical\":NaN,\"selectors\":{\"css\":\"#b\"}},{\"op\":\"lookup\",\"canonical\":NaN}]",
            )
            .unwrap(),
        )
        .unwrap();
        assert!(out.contains("\"NaN\":{\"css\":\"#b\""), "{out}");
        assert!(out.contains("\"hits\":1"), "{out}");
        let out = fresh_cycle(
            &path,
            &py_json::parse(
                "[{\"op\":\"record\",\"canonical\":1e999,\"selectors\":{\"css\":\"#a\"}},{\"op\":\"record\",\"canonical\":Infinity,\"selectors\":{\"css\":\"#b\"}},{\"op\":\"lookup\",\"canonical\":1e999}]",
            )
            .unwrap(),
        )
        .unwrap();
        assert!(out.contains("\"Infinity\":{\"css\":\"#b\""), "{out}");
        let out = fresh_cycle(
            &path,
            &py_json::parse("[{\"op\":\"record\",\"canonical\":-Infinity,\"selectors\":{\"css\":\"#a\"}}]")
                .unwrap(),
        )
        .unwrap();
        assert!(out.contains("\"-Infinity\":{\"css\":\"#a\""), "{out}");
        let _ = std::fs::remove_file(&path);
    }
}
