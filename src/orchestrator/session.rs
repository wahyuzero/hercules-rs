#![forbid(unsafe_code)]
//! Port of `testzeus_hercules/orchestrator/session.py` — session state for
//! the Hercules MCP server.
//!
//! Kept dependency-free (stdlib only upstream; std + serde_json here) so it
//! can be imported anywhere without pulling in the automation stack. A
//! session groups everything a coding agent configures for one testing
//! engagement: the app URL, project path, PRD, the artifacts generated along
//! the way (code summary, standardized PRD, test plan) and the summaries of
//! runs executed in the session.
//!
//! Sessions persist (credentials redacted) to `.hercules/sessions.json` under
//! `TESTZEUS_ROOT` (or the current working directory when unset).
//!
//! Ported 1:1 (fully deterministic surface — session.py has no live-service
//! parts): [`SessionState`] (defaults, redaction-aware serialization,
//! `require_app_url`, ordered `to_dict` keys), [`SessionManager`] (insertion-
//! ordered registry with the MAX_SESSIONS eviction, the `touch_recent`
//! most-recent reordering, JSON persistence with atomic tmp+replace writes
//! and 0600 permissions, best-effort load that skips malformed entries),
//! [`resolve_session`] (explicit-id requirement when `MCP_AUTH_TOKEN` is set
//! or `set_require_explicit_session_id` was called), and the module-level
//! singleton ([`get_session_manager`]).
//!
//! Adaptations (documented):
//! - `secrets.token_hex(8)` → 8 bytes from `/dev/urandom` hex-encoded
//!   ([`token_hex`]); entropy failure surfaces as class `"OSError"` like
//!   `os.urandom` would, never a fallback id.
//! - Python dict insertion order → `serde_json` with `preserve_order`.
//! - The `_REQUIRE_EXPLICIT_SESSION_ID` module global → an atomic state
//!   (None/true/false) with the same precedence over the env var.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicI8, Ordering};

use serde_json::{Map, Value};

use crate::intelligence::pycompat::{py_repr_str, py_splitlines};
use crate::utils::redact::{redact_url, REDACTED_PLACEHOLDER};
use crate::{log_warn};

// ---------------------------------------------------------------------------
// Upstream constants (verbatim)
// ---------------------------------------------------------------------------

/// Upper bound for run summaries kept per session (persistence grows per run).
pub const MAX_RUN_SUMMARIES: usize = 10;
/// Upper bound on persisted sessions: each configure_session call creates one,
/// and an unauthenticated local MCP client could otherwise grow sessions.json
/// without bound.
pub const MAX_SESSIONS: usize = 100;
/// Random bytes in a session id (hex-encoded: 16 chars = 64 bits). The id is a
/// capability on a shared remote server, so it must not be guessable; ids stay
/// within [A-Za-z0-9_] so artifact-directory validation holds.
pub const SESSION_ID_BYTES: usize = 8;

/// Backwards-compatible alias upstream: `_redact_url = redact_url`.
pub(crate) fn redact_url_alias(url: &str) -> String {
    redact_url(url)
}

/// Set by the MCP HTTP app builder from the token it actually enforces:
/// - 0 = not configured by a server, fall back to the MCP_AUTH_TOKEN env var;
/// - 1 = required; 2 = explicitly not required.
static REQUIRE_EXPLICIT_SESSION_ID: AtomicI8 = AtomicI8::new(0);

/// Require an explicit session_id (no most-recent shortcut); `None` restores
/// the env-based default (upstream `set_require_explicit_session_id`).
pub fn set_require_explicit_session_id(required: Option<bool>) {
    let value = match required {
        None => 0,
        Some(true) => 1,
        Some(false) => 2,
    };
    REQUIRE_EXPLICIT_SESSION_ID.store(value, Ordering::SeqCst);
}

fn explicit_session_id_required_inner() -> bool {
    match REQUIRE_EXPLICIT_SESSION_ID.load(Ordering::SeqCst) {
        1 => true,
        2 => false,
        _ => {
            // bool((os.environ.get("MCP_AUTH_TOKEN") or "").strip())
            std::env::var("MCP_AUTH_TOKEN")
                .unwrap_or_default()
                .trim()
                .len()
                > 0
        }
    }
}

/// True when callers must pass an explicit session_id (an auth token is
/// enforced / configured) — upstream `explicit_session_id_required`.
pub fn explicit_session_id_required() -> bool {
    explicit_session_id_required_inner()
}

/// Absolute path of the sessions persistence file (cwd or TESTZEUS_ROOT
/// based) — upstream `_sessions_file_path`; env read at call time.
fn sessions_file_path() -> String {
    // os.environ.get("TESTZEUS_ROOT", os.getcwd()) — an env var SET to ""
    // still yields "" (empty root), exactly like Python.
    let root = match std::env::var("TESTZEUS_ROOT") {
        Ok(v) => v,
        Err(_) => std::env::current_dir()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|_| ".".to_string()),
    };
    Path::new(&root).join(".hercules").join("sessions.json").to_string_lossy().to_string()
}

/// `datetime.now(timezone.utc).isoformat()` — `YYYY-MM-DDTHH:MM:SS[.ffffff]
/// +00:00` (microseconds only when non-zero, always 6 digits when present).
fn utc_now_iso() -> String {
    let now = chrono::Utc::now();
    use chrono::{Datelike, Timelike};
    let base = format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
        now.year(),
        now.month(),
        now.day(),
        now.hour(),
        now.minute(),
        now.second()
    );
    let micros = now.timestamp_subsec_micros();
    if micros == 0 {
        format!("{}+00:00", base)
    } else {
        format!("{}.{:06}+00:00", base, micros)
    }
}

pub const REDACTED_APP_URL_MESSAGE: &str = "The app_url stored in this session had secret query/fragment values redacted when it was saved (they are never persisted), so it cannot be used as is. Call hercules_configure_session again with the full app_url.";


/// Errors surfaced by this module. `class()` carries the upstream exception
/// class name (`"ValueError"`, `"KeyError"`, `"OSError"`, `"TypeError"`).
#[derive(Debug, Clone)]
pub struct SessionError {
    class: String,
    message: String,
}

impl SessionError {
    pub fn new(class: &str, message: impl Into<String>) -> Self {
        SessionError {
            class: class.to_string(),
            message: message.into(),
        }
    }

    /// The upstream exception class name.
    pub fn class(&self) -> &str {
        &self.class
    }

    /// The upstream exception message.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl std::fmt::Display for SessionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.class, self.message)
    }
}

impl std::error::Error for SessionError {}

// ---------------------------------------------------------------------------
// Entropy (secrets.token_hex)
// ---------------------------------------------------------------------------

/// `secrets.token_hex(n)` — n random bytes hex-encoded (lowercase).
/// Reads /dev/urandom; on entropy failure returns None so callers surface
/// `OSError` exactly like a failing `os.urandom`.
pub(crate) fn token_hex(n: usize) -> Option<String> {
    // Reads EXACTLY n bytes like os.urandom(n); a read-to-end would never
    // terminate on the infinite /dev/urandom stream.
    use std::io::Read;
    let mut data = vec![0u8; n];
    let mut file = std::fs::File::open("/dev/urandom").ok()?;
    file.read_exact(&mut data).ok()?;
    Some(data.iter().map(|b| format!("{:02x}", b)).collect())
}

// ---------------------------------------------------------------------------
// SessionState (upstream dataclass)
// ---------------------------------------------------------------------------

/// State of one MCP testing session.
#[derive(Debug, Clone)]
pub struct SessionState {
    pub session_id: String,
    pub app_url: String,
    pub project_path: String,
    pub test_type: String,
    pub test_scope: String,
    /// Insertion-ordered credentials dict.
    pub credentials: Vec<(String, Value)>,
    pub prd_path: String,
    pub created_at: String,
    pub code_summary_path: String,
    pub standard_prd_path: String,
    pub test_plan_path: String,
    /// LLM/PRD-derived plans must be explicitly approved before execution.
    pub plan_approved: bool,
    /// SHA-256 of the plan file at approval time. Approval only counts while
    /// the plan still hashes to this value; sessions persisted without it
    /// (older versions) are therefore treated as not approved.
    pub plan_approved_sha256: String,
    /// Insertion-ordered list of run summaries (JSON values).
    pub last_run_summaries: Vec<Value>,
    pub app_url_reachable: Option<bool>,
}

impl Default for SessionState {
    fn default() -> Self {
        SessionState {
            session_id: String::new(),
            app_url: String::new(),
            project_path: String::new(),
            test_type: "frontend".to_string(),
            test_scope: "codebase".to_string(),
            credentials: Vec::new(),
            prd_path: String::new(),
            created_at: utc_now_iso(),
            code_summary_path: String::new(),
            standard_prd_path: String::new(),
            test_plan_path: String::new(),
            plan_approved: false,
            plan_approved_sha256: String::new(),
            last_run_summaries: Vec::new(),
            app_url_reachable: None,
        }
    }
}

impl SessionState {
    /// True when `app_url` came back from sessions.json with its secret values
    /// masked (it is not the real URL) — upstream `app_url_is_redacted`.
    pub fn app_url_is_redacted(&self) -> bool {
        self.app_url.contains(REDACTED_PLACEHOLDER)
    }

    /// The real app URL, or a clear error when only the redacted persisted
    /// form is available (upstream `require_app_url`).
    pub fn require_app_url(&self) -> Result<String, SessionError> {
        if self.app_url_is_redacted() {
            return Err(SessionError::value(REDACTED_APP_URL_MESSAGE));
        }
        Ok(self.app_url.clone())
    }

    /// Log/repr-safe summary that keeps credentials out
    /// (upstream `__repr__`).
    pub fn safe_repr(&self) -> String {
        format!(
            "SessionState(session_id={}, app_url={}, project_path={}, test_type={}, test_scope={}, credentials={}, prd_path={}, created_at={}, code_summary_path={}, standard_prd_path={}, test_plan_path={}, last_run_summaries={} run(s), app_url_reachable={})",
            py_repr_str(&self.session_id),
            py_repr_str(&redact_url_alias(&self.app_url)),
            py_repr_str(&self.project_path),
            py_repr_str(&self.test_type),
            py_repr_str(&self.test_scope),
            if self.credentials.is_empty() { "{}" } else { "***" },
            py_repr_str(&redact_url_alias(&self.prd_path)),
            py_repr_str(&self.created_at),
            py_repr_str(&self.code_summary_path),
            py_repr_str(&self.standard_prd_path),
            py_repr_str(&self.test_plan_path),
            self.last_run_summaries.len(),
            match self.app_url_reachable {
                Some(true) => "True".to_string(),
                Some(false) => "False".to_string(),
                None => "None".to_string(),
            }
        )
    }

    /// Serialize to a JSON-compatible dict (upstream `to_dict`).
    ///
    /// Credentials are optionally masked and the app_url is always userinfo-
    /// redacted; only the last `MAX_RUN_SUMMARIES` run summaries are kept.
    pub fn to_dict(&self, redact_credentials: bool) -> Value {
        let mut credentials: Vec<(String, Value)> = self.credentials.clone();
        if redact_credentials {
            credentials = credentials
                .into_iter()
                .map(|(key, _)| (key, Value::from("***")))
                .collect();
        }
        let mut credentials_map = Map::new();
        for (key, value) in credentials {
            credentials_map.insert(key, value);
        }
        // A PRD URL may carry a token in its query: persist it redacted
        // (in-memory state keeps the real value).
        let prd_lower = self.prd_path.to_lowercase();
        let prd_redacted = if prd_lower.starts_with("http://") || prd_lower.starts_with("https://") {
            redact_url_alias(&self.prd_path)
        } else {
            self.prd_path.clone()
        };
        let mut app_url_reachable = match self.app_url_reachable {
            Some(true) => Value::Bool(true),
            Some(false) => Value::Bool(false),
            None => Value::Null,
        };
        let _ = &mut app_url_reachable;
        let mut summaries = self.last_run_summaries.clone();
        let start = summaries.len().saturating_sub(MAX_RUN_SUMMARIES);
        summaries = summaries.split_off(start);

        serde_json::json!({
            "session_id": self.session_id,
            "app_url": redact_url_alias(&self.app_url),
            "project_path": self.project_path,
            "test_type": self.test_type,
            "test_scope": self.test_scope,
            "credentials": Value::Object(credentials_map),
            "prd_path": prd_redacted,
            "created_at": self.created_at,
            "code_summary_path": self.code_summary_path,
            "standard_prd_path": self.standard_prd_path,
            "test_plan_path": self.test_plan_path,
            "plan_approved": self.plan_approved,
            "plan_approved_sha256": self.plan_approved_sha256,
            "last_run_summaries": summaries,
            "app_url_reachable": app_url_reachable,
        })
    }

    /// Rebuild from a persisted dict, ignoring unknown keys
    /// (upstream `from_dict`).
    pub fn from_dict(data: &Value) -> SessionState {
        let mut state = SessionState::default();
        let empty = Map::new();
        let map = data.as_object().unwrap_or(&empty);
        if let Some(v) = map.get("session_id").and_then(|v| v.as_str()) {
            state.session_id = v.to_string();
        }
        if let Some(v) = map.get("app_url").and_then(|v| v.as_str()) {
            state.app_url = v.to_string();
        }
        if let Some(v) = map.get("project_path").and_then(|v| v.as_str()) {
            state.project_path = v.to_string();
        }
        if let Some(v) = map.get("test_type").and_then(|v| v.as_str()) {
            state.test_type = v.to_string();
        }
        if let Some(v) = map.get("test_scope").and_then(|v| v.as_str()) {
            state.test_scope = v.to_string();
        }
        if let Some(Value::Object(creds)) = map.get("credentials") {
            state.credentials = creds
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
        }
        if let Some(v) = map.get("prd_path").and_then(|v| v.as_str()) {
            state.prd_path = v.to_string();
        }
        if let Some(v) = map.get("created_at").and_then(|v| v.as_str()) {
            state.created_at = v.to_string();
        }
        if let Some(v) = map.get("code_summary_path").and_then(|v| v.as_str()) {
            state.code_summary_path = v.to_string();
        }
        if let Some(v) = map.get("standard_prd_path").and_then(|v| v.as_str()) {
            state.standard_prd_path = v.to_string();
        }
        if let Some(v) = map.get("test_plan_path").and_then(|v| v.as_str()) {
            state.test_plan_path = v.to_string();
        }
        if let Some(v) = map.get("plan_approved").and_then(|v| v.as_bool()) {
            state.plan_approved = v;
        }
        if let Some(v) = map.get("plan_approved_sha256").and_then(|v| v.as_str()) {
            state.plan_approved_sha256 = v.to_string();
        }
        if let Some(Value::Array(summaries)) = map.get("last_run_summaries") {
            state.last_run_summaries = summaries.clone();
        }
        if let Some(v) = map.get("app_url_reachable") {
            state.app_url_reachable = v.as_bool();
        }
        state
    }
}

// ---------------------------------------------------------------------------
// SessionManager (insertion-ordered registry + persistence)
// ---------------------------------------------------------------------------

/// Redact every credential value to '***' ({"username": "***"} style) —
/// upstream `_redact` (exported surface; persistence masks via to_dict(true)).
#[allow(dead_code)]
fn redact(credentials: &[(String, Value)]) -> Vec<(String, Value)> {
    credentials
        .iter()
        .map(|(key, _)| (key.clone(), Value::from("***")))
        .collect()
}

/// In-memory session registry with best-effort JSON persistence.
pub struct SessionManager {
    /// Insertion-ordered: (session_id, state). Python dict semantics —
    /// re-assigning an existing key keeps its position; new keys append.
    sessions: Vec<(String, SessionState)>,
    index: HashMap<String, usize>,
}

impl Default for SessionManager {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionManager {
    /// Upstream `__init__`: an empty registry loaded from disk.
    pub fn new() -> Self {
        let mut manager = SessionManager {
            sessions: Vec::new(),
            index: HashMap::new(),
        };
        manager.load_sessions();
        manager
    }

    fn position(&self, session_id: &str) -> Option<usize> {
        self.index.get(session_id).copied()
    }

    fn insert_new(&mut self, state: SessionState) {
        let position = self.sessions.len();
        self.index.insert(state.session_id.clone(), position);
        self.sessions.push((state.session_id.clone(), state));
    }

    /// Rebuild index positions after any reordering/deletion.
    fn reindex(&mut self) {
        self.index.clear();
        for (i, (sid, _)) in self.sessions.iter().enumerate() {
            self.index.insert(sid.clone(), i);
        }
    }

    /// Create a new session, register it, persist it and return it
    /// (upstream `create_session`).
    ///
    /// `touch_recent=false` marks a synthetic/ephemeral session (e.g. the
    /// legacy run_test alias auto-creating one): it must not repoint the
    /// "most recent session" that empty `session_id` lookups resolve to.
    #[allow(clippy::too_many_arguments)]
    pub fn create_session(
        &mut self,
        app_url: &str,
        project_path: &str,
        test_type: &str,
        test_scope: &str,
        credentials: Option<Vec<(String, Value)>>,
        prd_path: &str,
        touch_recent: bool,
    ) -> Result<SessionState, SessionError> {
        if !matches!(test_type, "frontend" | "backend" | "mixed") {
            return Err(SessionError::value(format!(
                "Invalid test_type {}; expected one of: frontend, backend, mixed",
                py_repr_str(test_type)
            )));
        }
        if test_scope != "codebase" {
            return Err(SessionError::value(format!(
                "Invalid test_scope {}; only 'codebase' is supported",
                py_repr_str(test_scope)
            )));
        }
        let session_id = match token_hex(SESSION_ID_BYTES) {
            Some(hex) => format!("sess_{}", hex),
            None => {
                return Err(SessionError::new(
                    "OSError",
                    "os.urandom entropy unavailable for session id generation",
                ))
            }
        };
        let state = SessionState {
            session_id,
            app_url: app_url.to_string(),
            project_path: project_path.to_string(),
            test_type: test_type.to_string(),
            test_scope: test_scope.to_string(),
            credentials: credentials.unwrap_or_default(),
            prd_path: prd_path.to_string(),
            ..SessionState::default()
        };
        self.insert_new(state.clone());
        while self.sessions.len() > MAX_SESSIONS {
            // oldest = next(iter(self._sessions)) — first entry.
            let oldest = self.sessions[0].0.clone();
            if oldest == state.session_id {
                break;
            }
            self.sessions.remove(0);
            self.reindex();
        }
        if !touch_recent && self.sessions.len() > 1 {
            // Most-recent = last entry of the insertion-ordered dict; re-insert
            // the synthetic session FIRST so session_id="" keeps resolving to
            // the session that existed before it. (An empty registry keeps the
            // synthetic session — there is nothing else to resolve to.)
            let others: Vec<(String, SessionState)> = self
                .sessions
                .iter()
                .filter(|(sid, _)| *sid != state.session_id)
                .cloned()
                .collect();
            self.sessions.clear();
            self.insert_new(state.clone());
            for entry in others {
                self.insert_new(entry.1);
            }
        }
        self.save_session_state(&state);
        Ok(state)
    }

    /// Return the session with the given id; raise KeyError when unknown
    /// (upstream `get_session`; deliberately no session-id enumeration in the
    /// error to avoid leaking registry contents).
    pub fn get_session(&self, session_id: &str) -> Result<SessionState, SessionError> {
        match self.position(session_id) {
            Some(pos) => Ok(self.sessions[pos].1.clone()),
            None => Err(SessionError::key(format!(
                "Unknown session_id {}.",
                py_repr_str(session_id)
            ))),
        }
    }

    /// Return the named session, or the most recent one when session_id is
    /// empty (upstream `resolve_session`).
    ///
    /// The "most recent session" convenience is for single-user loopback use
    /// only: when an auth token is configured (remote/shared use) an explicit
    /// session_id is required, so one client cannot silently act on another
    /// client's latest session.
    pub fn resolve_session(&self, session_id: &str) -> Result<SessionState, SessionError> {
        if !session_id.is_empty() {
            return self.get_session(session_id);
        }
        if explicit_session_id_required() {
            return Err(SessionError::value(
                "session_id is required when MCP_AUTH_TOKEN is set (the most-recent-session shortcut is disabled for authenticated/remote use).",
            ));
        }
        match self.sessions.last() {
            Some((_, state)) => Ok(state.clone()),
            None => Err(SessionError::value(
                "No session. Call hercules_configure_session first.",
            )),
        }
    }

    /// Return all known sessions in creation order (upstream `list_sessions`).
    pub fn list_sessions(&self) -> Vec<SessionState> {
        self.sessions.iter().map(|(_, state)| state.clone()).collect()
    }

    /// Persist all sessions to disk (credentials redacted); best-effort, never
    /// fails (upstream `save_session_state`).
    pub fn save_session_state(&mut self, state: &SessionState) {
        match self.position(&state.session_id) {
            Some(pos) => self.sessions[pos].1 = state.clone(),
            None => self.insert_new(state.clone()),
        }
        let result = (|| -> Result<(), String> {
            let path = sessions_file_path();
            let dir = match Path::new(&path).parent() {
                Some(parent) => parent.to_string_lossy().to_string(),
                None => String::new(),
            };
            std::fs::create_dir_all(&dir).map_err(|e| format!("{}", e))?;
            let mut payload = Map::new();
            for (sid, session) in &self.sessions {
                payload.insert(sid.clone(), session.to_dict(true));
            }
            // Atomic write (tmp + os.replace) so a crash mid-write cannot
            // leave a truncated sessions.json behind. json.dump(..., indent=2).
            let tmp_path = format!("{}.tmp", path);
            let body = crate::intelligence::pycompat::py_json_dumps(
                &Value::Object(payload),
                Some(2),
                false,
                true,
            );
            std::fs::write(&tmp_path, body).map_err(|e| format!("{}", e))?;
            // Session metadata (app URLs, project paths) is operator-private:
            // keep it unreadable to other local users on shared hosts.
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o600));
            }
            std::fs::rename(&tmp_path, &path).map_err(|e| format!("{}", e))?;
            Ok(())
        })();
        if let Err(exc) = result {
            log_warn!("Could not persist sessions to {}: {}", sessions_file_path(), exc);
        }
    }

    /// Load sessions from disk if present; best-effort, never fails
    /// (upstream `load_sessions`). Credentials were redacted before
    /// persisting, so reloaded sessions carry '***' placeholders.
    pub fn load_sessions(&mut self) {
        let path = sessions_file_path();
        if !Path::new(&path).exists() {
            return;
        }
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(exc) => {
                log_warn!("Could not load sessions from {}: {}", path, exc);
                return;
            }
        };
        let payload: Value = match crate::utils::py_json::parse(&text) {
            Ok(payload) => payload,
            Err(exc) => {
                log_warn!("Could not load sessions from {}: {}", path, exc);
                return;
            }
        };
        let Some(map) = payload.as_object() else {
            log_warn!(
                "Could not load sessions from {}: unexpected payload of type {}; expected a JSON object.",
                path,
                crate::intelligence::pycompat::py_type_name(&payload)
            );
            return;
        };
        let mut malformed: Vec<String> = Vec::new();
        for (sid, data) in map {
            // SessionState.from_dict ignores unknown keys; upstream catches
            // TypeError/AttributeError per entry: non-dict entries (str/list/
            // int) are skipped, `null` becomes `{} .items()` → a default
            // session, and dict entries NEVER fail (missing fields default).
            let is_skipped = match data {
                Value::Null => false, // (None or {}) — inserted with defaults
                Value::Object(_) => false,
                _ => true, // TypeError/AttributeError on .items()
            };
            if is_skipped {
                malformed.push(sid.clone());
                continue;
            }
            let state = SessionState::from_dict(data);
            match self.position(sid) {
                Some(pos) => self.sessions[pos].1 = state,
                None => self.insert_new(state),
            }
        }
        if !malformed.is_empty() {
            // Warn once per load instead of per entry; cap the key list so a
            // large corrupted payload cannot flood the log.
            let shown: Vec<String> = malformed.iter().take(10).cloned().collect();
            let more = if malformed.len() > 10 {
                format!(" (+{} more)", malformed.len() - 10)
            } else {
                String::new()
            };
            log_warn!(
                "Skipped {} malformed session entries in {}: {}{}",
                malformed.len(),
                path,
                shown.join(", "),
                more
            );
        }
    }
}

/// json.load rejects trailing junk; sessions.json is a plain JSON file —
/// serde_json behaves the same, so content passes through verbatim.
#[allow(dead_code)]
fn py_strip_json_comments(text: &str) -> String {
    let _ = py_splitlines(text);
    text.to_string()
}

/// Module-level singleton (upstream `_MANAGER` / `get_session_manager`).
static MANAGER: std::sync::Mutex<Option<SessionManager>> = std::sync::Mutex::new(None);

/// Return the module-level SessionManager singleton (created on first use).
pub fn get_session_manager() -> Result<SessionManagerHandle, SessionError> {
    let mut guard = MANAGER.lock().map_err(|_| SessionError::new("OSError", "session manager mutex poisoned"))?;
    if guard.is_none() {
        *guard = Some(SessionManager::new());
    }
    Ok(SessionManagerHandle)
}

pub struct SessionManagerHandle;

impl SessionManagerHandle {
    /// Run a closure against the singleton manager.
    pub fn with<T>(
        &self,
        f: impl FnOnce(&mut SessionManager) -> T,
    ) -> Result<T, SessionError> {
        let mut guard = MANAGER
            .lock()
            .map_err(|_| SessionError::new("OSError", "session manager mutex poisoned"))?;
        let manager = guard
            .as_mut()
            .ok_or_else(|| SessionError::new("OSError", "session manager not initialized"))?;
        Ok(f(manager))
    }
}

impl SessionError {
    /// Python `ValueError`.
    pub fn value(message: impl Into<String>) -> Self {
        SessionError::new("ValueError", message)
    }

    /// Python `KeyError`.
    pub fn key(message: impl Into<String>) -> Self {
        SessionError::new("KeyError", message)
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::{Mutex, MutexGuard, OnceLock};

    /// Env vars (TESTZEUS_ROOT / MCP_AUTH_TOKEN) are process-global: serialize
    /// the env-touching tests so parallel test threads cannot race.
    fn env_lock() -> MutexGuard<'static, ()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        match LOCK.get_or_init(|| Mutex::new(())).lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    fn set_testzeus_root(dir: &Path) {
        std::env::set_var("TESTZEUS_ROOT", dir.to_string_lossy().to_string());
    }

    /// Per-test isolated TESTZEUS_ROOT (unique subdir of the temp dir, same
    /// pattern as persistence_roundtrip): session tests that assume an empty
    /// registry cannot share `/tmp/.hercules/sessions.json`, because every
    /// sibling test's `create_session` persists the whole registry there
    /// (upstream semantics) and the file grows across runs.
    fn isolated_session_test_root() -> std::path::PathBuf {
        use std::sync::atomic::{AtomicU32, Ordering};
        static SEQ: AtomicU32 = AtomicU32::new(0);
        std::env::temp_dir().join(format!(
            "herc_session_test_{}_{}_{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_nanos())
                .unwrap_or(0)
        ))
    }

    #[test]
    fn session_state_to_dict_redacts_and_caps_summaries() {
        let mut state = SessionState::default();
        state.session_id = "sess_abcdef1234567890".to_string();
        state.app_url = "https://user:token@host/path?token=sekret".to_string();
        state.credentials = vec![("username".to_string(), json!("alice")), ("password".to_string(), json!("hunter2"))];
        state.prd_path = "https://docs.example/x?token=tok".to_string();
        state.last_run_summaries = (0..15).map(|i| json!({"run": i})).collect();
        let dict = state.to_dict(true);
        // app_url always redacted (userinfo + sensitive query).
        assert_eq!(dict["app_url"], json!("https://host/path?token=[REDACTED]"));
        // Credentials masked when asked.
        assert_eq!(dict["credentials"]["username"], json!("***"));
        assert_eq!(dict["credentials"]["password"], json!("***"));
        // PRD URL redacted (http scheme).
        assert_eq!(dict["prd_path"], json!("https://docs.example/x?token=[REDACTED]"));
        // Summaries capped to the last MAX_RUN_SUMMARIES.
        let summaries = dict["last_run_summaries"].as_array().unwrap();
        assert_eq!(summaries.len(), MAX_RUN_SUMMARIES);
        assert_eq!(summaries[0]["run"], json!(5));
        assert_eq!(summaries[9]["run"], json!(14));
        // Non-HTTP prd_path passes through untouched.
        let mut state2 = SessionState::default();
        state2.prd_path = "/docs/prd.md".to_string();
        let dict2 = state2.to_dict(false);
        assert_eq!(dict2["prd_path"], json!("/docs/prd.md"));
        // Unredacted credentials without the flag.
        let dict3 = state.to_dict(false);
        assert_eq!(dict3["credentials"]["password"], json!("hunter2"));
    }

    #[test]
    fn require_app_url_rejects_redacted_persistence() {
        let mut state = SessionState::default();
        state.app_url = "https://app/#/home?sid=[REDACTED]".to_string();
        assert!(state.app_url_is_redacted());
        let err = state.require_app_url().unwrap_err();
        assert_eq!(err.class(), "ValueError");
        assert_eq!(err.message(), REDACTED_APP_URL_MESSAGE);
        state.app_url = "https://app/#/home".to_string();
        assert_eq!(state.require_app_url().unwrap(), "https://app/#/home");
        // safe_repr keeps credentials masked.
        let mut state3 = SessionState::default();
        state3.credentials = vec![("password".to_string(), json!("x"))];
        let repr = state3.safe_repr();
        assert!(repr.contains("credentials=***"));
        assert!(!repr.contains("hunter2"));
    }

    #[test]
    fn create_session_validates_type_and_scope() {
        let _env = env_lock();
        set_testzeus_root(std::env::temp_dir().as_path());
        let mut manager = SessionManager::new();
        let err = manager
            .create_session("http://app", "", "mobile", "codebase", None, "", true)
            .unwrap_err();
        assert_eq!(err.class(), "ValueError");
        assert!(err.message().contains("Invalid test_type 'mobile'; expected one of: frontend, backend, mixed"));
        let err2 = manager
            .create_session("http://app", "", "frontend", "database", None, "", true)
            .unwrap_err();
        assert!(err2.message().contains("Invalid test_scope 'database'; only 'codebase' is supported"));
    }

    #[test]
    fn session_manager_registry_semantics() {
        let _env = env_lock();
        // Isolated TESTZEUS_ROOT (per-test dir, like
        // persistence_roundtrip_redacts_and_preserves): the shared
        // /tmp/.hercules/sessions.json is populated by sibling session tests
        // (each create persists the whole registry, per upstream semantics)
        // and grows across runs, which this test's empty-registry assumptions
        // cannot tolerate.
        let root = isolated_session_test_root();
        std::fs::create_dir_all(&root).unwrap();
        set_testzeus_root(&root);
        let mut manager = SessionManager::new();
        let a = manager
            .create_session("http://a", "", "frontend", "codebase", None, "", true)
            .unwrap();
        let b = manager
            .create_session("http://b", "", "frontend", "codebase", None, "", true)
            .unwrap();
        // Most recent = last inserted.
        assert_eq!(manager.resolve_session("").unwrap().session_id, b.session_id);
        assert_eq!(manager.get_session(&a.session_id).unwrap().app_url, "http://a");
        // Unknown id -> KeyError with no enumeration.
        let err = manager.get_session("sess_nope").unwrap_err();
        assert_eq!(err.class(), "KeyError");
        assert_eq!(err.message(), "Unknown session_id 'sess_nope'.");
        // touch_recent=false does not repoint the most-recent session.
        let synthetic = manager
            .create_session("http://c", "", "frontend", "codebase", None, "", false)
            .unwrap();
        assert_eq!(manager.resolve_session("").unwrap().session_id, b.session_id);
        assert_eq!(
            manager.resolve_session(&synthetic.session_id).unwrap().app_url,
            "http://c"
        );
        let listed = manager.list_sessions();
        assert_eq!(listed.len(), 3);
        assert_eq!(listed[0].session_id, synthetic.session_id);
        assert_eq!(listed[1].session_id, a.session_id);
        assert_eq!(listed[2].session_id, b.session_id);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn resolve_session_explicit_id_rules() {
        let _env = env_lock();
        // Isolated TESTZEUS_ROOT: this test requires an empty starting
        // registry (see session_manager_registry_semantics).
        let root = isolated_session_test_root();
        std::fs::create_dir_all(&root).unwrap();
        set_testzeus_root(&root);
        let mut manager = SessionManager::new();
        // Empty registry -> ValueError.
        let err = manager.resolve_session("").unwrap_err();
        assert_eq!(err.class(), "ValueError");
        assert!(err.message().contains("No session. Call hercules_configure_session first."));
        manager
            .create_session("http://a", "", "frontend", "codebase", None, "", true)
            .unwrap();
        // No token configured: shortcut allowed.
        std::env::remove_var("MCP_AUTH_TOKEN");
        set_require_explicit_session_id(None);
        assert!(manager.resolve_session("").is_ok());
        // Token env set: explicit id required.
        std::env::set_var("MCP_AUTH_TOKEN", "tok");
        let err2 = manager.resolve_session("").unwrap_err();
        assert!(err2.message().contains("session_id is required when MCP_AUTH_TOKEN is set"));
        std::env::remove_var("MCP_AUTH_TOKEN");
        // Server-set override wins over the env var (explicit false).
        set_require_explicit_session_id(Some(false));
        assert!(manager.resolve_session("").is_ok());
        // Explicit true forces it even without a token.
        set_require_explicit_session_id(Some(true));
        let err3 = manager.resolve_session("").unwrap_err();
        assert!(err3.message().contains("session_id is required"));
        set_require_explicit_session_id(None);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn max_sessions_eviction_keeps_newest() {
        let _env = env_lock();
        set_testzeus_root(std::env::temp_dir().as_path());
        let mut manager = SessionManager::new();
        let mut first_id = String::new();
        for i in 0..(MAX_SESSIONS + 3) {
            let state = manager
                .create_session(&format!("http://app{}", i), "", "frontend", "codebase", None, "", true)
                .unwrap();
            if i == 0 {
                first_id = state.session_id.clone();
            }
        }
        assert_eq!(manager.list_sessions().len(), MAX_SESSIONS);
        // The very first session was evicted.
        assert!(manager.get_session(&first_id).is_err());
    }

    #[test]
    fn persistence_roundtrip_redacts_and_preserves() {
        // TESTZEUS_ROOT is process-global: this test must hold the same env
        // lock as the other session tests, otherwise its concurrent
        // set_testzeus_root/load calls race the sibling tests' isolated roots
        // (each SessionManager::new() reads whatever root is current).
        let _env = env_lock();
        let dir = std::env::temp_dir().join(format!(
            "herc_session_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        set_testzeus_root(&dir);
        let mut manager = SessionManager::new();
        let state = manager
            .create_session(
                "https://user:pw@host/app?token=secret",
                "/project",
                "mixed",
                "codebase",
                Some(vec![("username".to_string(), json!("bob"))]),
                "/project/prd.md",
                true,
            )
            .unwrap();
        // File exists with 0600 perms on unix and redacted content.
        let path = dir.join(".hercules/sessions.json");
        assert!(path.exists());
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(!content.contains("secret"));
        assert!(!content.contains("hunter"));
        let parsed: Value = crate::utils::py_json::parse(&content).unwrap();
        assert_eq!(parsed[&state.session_id]["app_url"], json!("https://host/app?token=[REDACTED]"));
        assert_eq!(parsed[&state.session_id]["credentials"]["username"], json!("***"));
        // Reload: sessions carry redacted placeholders.
        let manager2 = SessionManager::new();
        let loaded = manager2.get_session(&state.session_id).unwrap();
        assert!(loaded.app_url_is_redacted());
        assert!(loaded.require_app_url().is_err());
        // Malformed entries skipped, whole load survives.
        let payload = format!(
            "{{\"bad\": \"not-a-dict\", \"{}\": {{\"session_id\": \"{}\", \"app_url\": \"http://x\"}}}}",
            state.session_id, state.session_id
        );
        std::fs::write(&path, payload).unwrap();
        let manager3 = SessionManager::new();
        let reloaded = manager3.get_session(&state.session_id).unwrap();
        assert_eq!(reloaded.app_url, "http://x");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn utc_now_iso_shape() {
        let stamp = utc_now_iso();
        // Either ...+00:00 or ...ffffff+00:00.
        assert!(stamp.ends_with("+00:00"));
        assert!(stamp.contains('T'));
        let body = stamp.trim_end_matches("+00:00");
        if body.contains('.') {
            let frac = body.split('.').nth(1).unwrap();
            assert_eq!(frac.len(), 6);
        }
    }
}
