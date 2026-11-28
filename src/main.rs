#![forbid(unsafe_code)]
//! Command-line interface for `oxidized_hercules` deterministic subcommands.

use oxidized_hercules::utils;
use oxidized_hercules::utils::py_json;

fn die_usage(msg: &str) -> ! {
    eprintln!("oxidized_hercules: {}", py_json::backslashreplace_stderr(msg));
    eprintln!("Usage: oxidized_hercules <command> [args...]");
    std::process::exit(1);
}

struct DomainError {
    class: String,
    message: String,
}

impl DomainError {
    fn new(class: impl Into<String>, message: impl Into<String>) -> Self {
        Self { class: class.into(), message: message.into() }
    }
}

impl std::fmt::Debug for DomainError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.class, self.message)
    }
}

type CmdResult = Result<Vec<String>, DomainError>;

enum GendescMode {
    Canned(String),
    Prompt,
    Raise(String),
}

struct GendescCannedLlm {
    mode: GendescMode,
}

impl oxidized_hercules::utils::test_builder::GherkinLlm for GendescCannedLlm {
    fn ainvoke(
        &self,
        prompt: &str,
    ) -> Result<String, oxidized_hercules::utils::test_builder::TestBuilderError> {
        use oxidized_hercules::utils::test_builder::TestBuilderError;
        match &self.mode {
            GendescMode::Raise(text) => Err(TestBuilderError::Llm(text.clone())),
            GendescMode::Prompt => Ok(prompt.to_string()),
            GendescMode::Canned(canned) => Ok(canned.clone()),
        }
    }
}

fn main() {
    let work_root = "/tmp/hercules_workspace";
    let _ = std::fs::create_dir_all(work_root);
    for (k, v) in [
        ("IS_TEST_ENV", "true"),
        ("HERCULES_DISABLE_CLI_PARSE", "true"),
        ("HOME", work_root),
        ("PROJECT_SOURCE_ROOT", work_root),
        ("LOG_FILE_PATH", ""),
        ("LOG_MESSAGES_FORMAT", "text"),
        ("HERCULES_TMP_PATH", work_root),
        ("ENABLE_TELEMETRY", "0"), // sentry off: stderr carries exceptions only
    ] {
        std::env::set_var(k, v);
    }
    {
        use std::os::unix::ffi::OsStringExt;
        for k in oxidized_hercules::core::mobile::settings::MOBILE_ENV_KEYS {
            let k = std::ffi::OsString::from_vec(py_json::surrogateescape_encode(k));
            std::env::remove_var(&k);
        }
    }
    let _ = oxidized_hercules::utils::logger::configure_logger("CRITICAL");
    let files_tmp = std::env::temp_dir().join(format!("herc_tmp_files_{}", std::process::id()));
    let _ = std::fs::create_dir_all(&files_tmp);
    // Best-effort cleanup of stale temporary workspace directories.
    if let Ok(rd) = std::fs::read_dir(std::env::temp_dir()) {
        let cutoff = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        for e in rd.flatten() {
            let name = e.file_name();
            if name.to_string_lossy().starts_with("herc_tmp_files_") {
                if let Ok(md) = e.metadata() {
                    if let Ok(modified) = md.modified() {
                        if modified < cutoff {
                            let _ = std::fs::remove_dir_all(e.path());
                        }
                    }
                }
            }
        }
    }
    let _ = oxidized_hercules::config::get_global_conf();
    // Decode raw OS argv bytes using UTF-8 with surrogateescape markers (`\0uXXXX`).
    use std::os::unix::ffi::OsStringExt;
    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|a| py_json::surrogateescape_decode(&a.into_vec()))
        .collect();
    if args.is_empty() {
        die_usage("missing command");
    }
    let cmd = args[0].clone();
    let rest: Vec<String> = args[1..].to_vec();
    let worker = std::thread::Builder::new()
        .stack_size(1024 * 1024 * 1024) // 1 GiB
        .spawn(move || {
            let code = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(&cmd, &rest)))
                .unwrap_or_else(|_| {
                    eprintln!("HerculesError: unexpected panic");
                    2
                });
            let _ = std::fs::remove_dir_all(&files_tmp);
            code
        });
    let code = match worker {
        Ok(handle) => handle.join().unwrap_or_else(|_| {
            eprintln!("HerculesError: unexpected panic");
            2
        }),
        Err(_) => {
            eprintln!("HerculesError: cannot spawn worker");
            2
        }
    };
    std::process::exit(code);
}

fn run(cmd: &str, args: &[String]) -> i32 {
    if oxidized_hercules::cli_scripts::is_script_command(cmd) {
        return match oxidized_hercules::cli_scripts::run_command(cmd, args) {
            Ok(result) => {
                let mut out = std::io::stdout().lock();
                use std::io::Write;
                for item in &result.items {
                    let _ = out.write_all(&py_json::stdout_encode(item));
                    let _ = out.write_all(b"\n");
                }
                result.rc
            }
            Err(oxidized_hercules::cli_scripts::ScriptError::Usage(msg)) => die_usage(&msg),
            Err(oxidized_hercules::cli_scripts::ScriptError::Exit(rc, msg)) => {
                eprintln!("{}", py_json::backslashreplace_stderr(&msg));
                rc
            }
            Err(oxidized_hercules::cli_scripts::ScriptError::Domain(class, message)) => {
                eprintln!("{}: {}", class, py_json::backslashreplace_stderr(&message));
                2
            }
        };
    }
    if cmd == "oi-gen" {
        return run_oi_gen(args);
    }
    if cmd == "--help-commands" || cmd == "help-commands" {
        for c in command_list() {
            println!("{c}");
        }
        return 0;
    }
    let res: CmdResult = match cmd {
        // ---- ui_messagetype -------------------------------------------------
        "msgtype-from-value" => {
            let v = need1(args, "msgtype-from-value <value>");
            match utils::ui_messagetype::from_value(v) {
                Some(m) => Ok(vec![m.value().to_string()]),
                None => Err(DomainError::new(
                    "ValueError",
                    format!("{} is not a valid MessageType", utils::model_utils::python_repr_str(v)),
                )),
            }
        }
        // ---- env_flags -------------------------------------------------------
        "env-flag" => (|| -> CmdResult {
            if args.len() < 2 {
                die_usage("env-flag <name> <mode> [default]");
            }
            let name = &args[0];
            let mode = &args[1];
            let default = match args.get(2) {
                Some(raw) => {
                    match oxidized_hercules::orchestrator::scheduler::python_int_from_str_checked(raw)
                    {
                        Ok(big) => !big.is_zero(),
                        Err(err) => return Err(DomainError::new(err.class(), err.message())),
                    }
                }
                None => false,
            };
            // Encode markers back into raw bytes so surrogate-named environment
            // variables round-trip using Python fsencode/surrogateescape semantics.
            use std::os::unix::ffi::{OsStrExt, OsStringExt};
            let name_os = std::ffi::OsString::from_vec(py_json::surrogateescape_encode(name));
            match mode.as_str() {
                "unset" => std::env::remove_var(&name_os),
                "empty" => std::env::set_var(&name_os, std::ffi::OsStr::from_bytes(b"")),
                v => std::env::set_var(&name_os, std::ffi::OsString::from_vec(py_json::surrogateescape_encode(v))),
            }
            let seen = {
                let mut found = None;
                for (k, v) in std::env::vars_os() {
                    if py_json::surrogateescape_decode(&k.into_vec()).as_str() == name {
                        found = Some(py_json::surrogateescape_decode(&v.into_vec()));
                        break;
                    }
                }
                found
            };
            let res = match seen {
                None => default,
                Some(raw) => {
                    let t = raw.trim();
                    if t.is_empty() {
                        default
                    } else {
                        matches!(t.to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on")
                    }
                }
            };
            Ok(vec![bool_str(res).to_string()])
        })(),
        "strict-exit-code" => {
            let mode = need1(args, "strict-exit-code <mode>");
            use std::os::unix::ffi::{OsStrExt, OsStringExt};
            match mode {
                "unset" => std::env::remove_var("EXIT_CODE_COMPAT"),
                "empty" => std::env::set_var("EXIT_CODE_COMPAT", std::ffi::OsStr::from_bytes(b"")),
                v => std::env::set_var(
                    "EXIT_CODE_COMPAT",
                    std::ffi::OsString::from_vec(py_json::surrogateescape_encode(v)),
                ),
            }
            std::env::remove_var("STRICT_EXIT_CODE");
            Ok(vec![bool_str(utils::env_flags::strict_exit_code_enabled()).to_string()])
        }
        // ---- model_utils ------------------------------------------------------
        "adapt-llm-params" => (|| -> CmdResult {
            if args.len() < 2 {
                die_usage("adapt-llm-params <model> <json>");
            }
            let cfg: serde_json::Value = match py_json::parse_argv_text(&args[1]) {
                Ok(v) => v,
                Err(err) => return Err(DomainError::new("ValueError", format!("invalid llm_config json: {}", py_json::decode_error_text(&err, &args[1])))),
            };
            let map = match &cfg {
                serde_json::Value::Object(m) => Some(m.clone()),
                _ => return Err(DomainError::new("TypeError", "llm_config must be an object")),
            };
            let res = utils::model_utils::adapt_llm_params_for_model(&args[0], map.as_ref());
            json_compact(&serde_json::Value::Object(res)).map(|s| vec![s])
        })(),
        // ---- detect_llm_loops -------------------------------------------------
        "detect-llm-loop" => (|| -> CmdResult {
            let raw = need1(args, "detect-llm-loop <json-messages>");
            let msgs: serde_json::Value = match py_json::parse_argv_text(raw) {
                Ok(v) => v,
                Err(err) => return Err(DomainError::new("ValueError", format!("invalid messages json: {}", py_json::decode_error_text(&err, raw)))),
            };
            let list = match msgs {
                serde_json::Value::Array(a) => a,
                _ => return Err(DomainError::new("TypeError", "messages must be a list")),
            };
            match utils::detect_llm_loops::is_agent_stuck_in_loop(&list) {
                Ok(stuck) => Ok(vec![bool_str(stuck).to_string()]),
                Err(e) => Err(DomainError::new(e.class(), e.message())),
            }
        })(),
        // ---- cleanup_helper ---------------------------------------------------
        "cleanup-cancelled" => (|| -> CmdResult {
            let spec = need1(args, "cleanup-cancelled <kinds>");
            let kinds: Vec<&str> = spec.split(',').map(|s| s.trim()).filter(|s| !s.is_empty()).collect();
            for k in &kinds {
                if !matches!(*k, "cancelled" | "value" | "runtime") {
                    // upstream f-string `{k!r}` → Python repr of the kind
                    return Err(DomainError::new(
                        "ValueError",
                        format!("unknown error kind {}", utils::model_utils::python_repr_str(k)),
                    ));
                }
            }
            let res = utils::cleanup_helper::raise_if_cancelled(&kinds, |k| *k == "cancelled");
            match res {
                Ok(()) => Ok(vec!["no-raise".to_string()]),
                Err(_group) => Err(DomainError::new("CancelledError", "")),
            }
        })(),
        // ---- cli_helper ---------------------------------------------------------
        "cli-answers" => (|| -> CmdResult {
            if args.is_empty() {
                die_usage("cli-answers <question...> (answers on stdin)");
            }
            let questions: Vec<String> = args.to_vec();
            match utils::cli_helper::answer_questions_over_cli(&questions) {
                Ok(answers) => {
                    let obj: serde_json::Map<String, serde_json::Value> = answers
                        .into_iter()
                        .collect();
                    json_compact(&serde_json::Value::Object(obj)).map(|s| vec![s])
                }
                Err(e) => {
                    let (cls, msg) = split_class_prefix(&format!("{e}"));
                    Err(DomainError::new(cls, msg))
                }
            }
        })(),
        // ---- jsonpath_helper --------------------------------------------------
        "jsonpath-find" => (|| -> CmdResult {
            if args.len() < 2 {
                die_usage("jsonpath-find <expr> <json>");
            }
            let doc: serde_json::Value = match py_json::parse_argv_text(&args[1]) {
                Ok(v) => v,
                Err(err) => return Err(DomainError::new("ValueError", format!("invalid document json: {}", py_json::decode_error_text(&err, &args[1])))),
            };
            match utils::jsonpath_helper::find_json_path(&doc, &args[0]) {
                Ok(vals) => {
                    let mut out = Vec::new();
                    for v in vals {
                        out.push(json_compact(&v)?);
                    }
                    Ok(out)
                }
                Err(e) => {
                    let (cls, msg) = split_class_prefix(&format!("{e}"));
                    Err(DomainError::new(cls, msg))
                }
            }
        })(),
        "jsonpath-parent" => (|| -> CmdResult {
            if args.len() < 2 {
                die_usage("jsonpath-parent <expr> <json>");
            }
            let doc: serde_json::Value = match py_json::parse_argv_text(&args[1]) {
                Ok(v) => v,
                Err(err) => return Err(DomainError::new("ValueError", format!("invalid document json: {}", py_json::decode_error_text(&err, &args[1])))),
            };
            match utils::jsonpath_helper::closest_parent_keys(&doc, &args[0]) {
                Ok(v) => json_compact(&v).map(|s| vec![s]),
                Err(e) => {
                    let (cls, msg) = split_class_prefix(&format!("{e}"));
                    Err(DomainError::new(cls, msg))
                }
            }
        })(),
        "jsonpath-singular" => (|| -> CmdResult {
            let expr = need1(args, "jsonpath-singular <expr>");
            match utils::jsonpath_helper::is_singular_path(expr) {
                Ok(b) => Ok(vec![bool_str(b).to_string()]),
                Err(e) => {
                    let (cls, msg) = split_class_prefix(&format!("{e}"));
                    Err(DomainError::new(cls, msg))
                }
            }
        })(),
        "jsonpath-leaf" => (|| -> CmdResult {
            let expr = need1(args, "jsonpath-leaf <expr>");
            match utils::jsonpath_helper::path_leaf_name(expr) {
                Ok(Some(name)) => Ok(vec![name]),
                Ok(None) => Ok(vec!["null".to_string()]),
                Err(e) => {
                    let (cls, msg) = split_class_prefix(&format!("{e}"));
                    Err(DomainError::new(cls, msg))
                }
            }
        })(),
        // ---- response_parser --------------------------------------------------
        "response-parse" => (|| -> CmdResult {
            let msg = need1(args, "response-parse <message>");
            let res = utils::response_parser::parse_response(msg);
            json_compact(&res).map(|s| vec![s])
        })(),
        // ---- url_guard ----------------------------------------------------------
        "url-validate" => (|| -> CmdResult {
            if args.is_empty() {
                die_usage("url-validate <url> [resolver|-] [allow_private]");
            }
            let url = args[0].as_str();
            let allow_private = args.len() > 2 && args[2] == "1";
            let table: Option<TableResolver> = if args.len() > 1 && args[1] != "-" {
                let spec: serde_json::Value = match py_json::parse_argv_text(&args[1]) {
                    Ok(v) => v,
                    Err(err) => return Err(DomainError::new("ValueError", format!("invalid resolver spec: {}", py_json::decode_error_text(&err, &args[1])))),
                };
                Some(TableResolver::from_spec(&spec)
                    .map_err(|e| DomainError::new("TypeError", e))?)
            } else {
                None
            };
            let resolver: Option<&dyn utils::url_guard::Resolver> =
                table.as_ref().map(|t| t as &dyn utils::url_guard::Resolver);
            match utils::url_guard::validate_url(url, resolver, allow_private) {
                Ok((scheme, host, port, pinned)) => {
                    let arr = serde_json::json!([scheme, host, port, pinned]);
                    json_compact(&arr).map(|s| vec![s])
                }
                Err(e) => Err(DomainError::new(e.class, e.message)),
            }
        })(),
        "url-is-public" => (|| -> CmdResult {
            let addr = need1(args, "url-is-public <address>");
            match utils::url_guard::is_public_address(addr) {
                Ok(b) => Ok(vec![bool_str(b).to_string()]),
                Err(e) => {
                    let (cls, msg) = split_class_prefix(&format!("{e}"));
                    Err(DomainError::new(cls, msg))
                }
            }
        })(),
        // ---- config -------------------------------------------------------------
        "config-getter" => (|| -> CmdResult {
            if args.is_empty() {
                die_usage("config-getter <getter> [json] [ignore_env]");
            }
            let name = args[0].as_str();
            if !is_config_getter(name) {
                return Err(DomainError::new(
                    "ValueError",
                    format!("unknown getter {}", utils::model_utils::python_repr_str(name)),
                ));
            }
            let base: serde_json::Value = if args.len() > 1 {
                match py_json::parse_argv_text(&args[1]) {
                    Ok(v) => v,
                    Err(err) => return Err(DomainError::new("ValueError", format!("invalid config json: {}", py_json::decode_error_text(&err, &args[1])))),
                }
            } else {
                serde_json::Value::Object(serde_json::Map::new())
            };
            let base_dict = match base {
                serde_json::Value::Object(m) => m,
                _ => return Err(DomainError::new("TypeError", "config must be an object")),
            };
            let ignore_env = args.len() > 2 && args[2] == "1";
            if let Err(e) = oxidized_hercules::config::set_global_conf(Some(base_dict), ignore_env, true) {
                return Err(DomainError::new(e.class(), e.message().to_string()));
            }
            let global = oxidized_hercules::config::get_global_conf();
            let mut guard = global.lock().unwrap_or_else(|p| p.into_inner());
            config_getter_value(&mut guard, name)
        })(),
        "config-set-keys" => (|| -> CmdResult {
            if args.len() < 2 {
                die_usage("config-set-keys <json> <getter>");
            }
            if !is_config_getter(&args[1]) {
                return Err(DomainError::new(
                    "ValueError",
                    format!("unknown getter {}", utils::model_utils::python_repr_str(&args[1])),
                ));
            }
            let keys: serde_json::Value = match py_json::parse_argv_text(&args[0]) {
                Ok(v) => v,
                Err(err) => return Err(DomainError::new("ValueError", format!("invalid keys json: {}", py_json::decode_error_text(&err, &args[0])))),
            };
            let dict = match keys {
                serde_json::Value::Object(m) => m,
                _ => return Err(DomainError::new("TypeError", "keys must be an object")),
            };
            if let Err(e) = oxidized_hercules::config::set_global_conf_keys(&dict) {
                return Err(DomainError::new(e.class(), e.message().to_string()));
            }
            let global = oxidized_hercules::config::get_global_conf();
            let mut guard = global.lock().unwrap_or_else(|p| p.into_inner());
            config_getter_value(&mut guard, &args[1])
        })(),
        "config-version" => (|| -> CmdResult {
            let before = oxidized_hercules::config::get_config_version();
            let after = oxidized_hercules::config::bump_config_version();
            Ok(vec![format!("[{},{}]", before, after)])
        })(),
        "config-from-json-file" => (|| -> CmdResult {
            if args.len() < 2 {
                die_usage("config-from-json-file <json> <getter>");
            }
            if !is_config_getter(&args[1]) {
                return Err(DomainError::new(
                    "ValueError",
                    format!("unknown getter {}", utils::model_utils::python_repr_str(&args[1])),
                ));
            }
            let path = format!("{}/herc_tmp_files_{}/cfg_input.json", std::env::temp_dir().display(), std::process::id());
            if let Some(spot) = py_json::find_surrogate_mark(&args[0]) {
                return Err(DomainError::new(
                    "UnicodeEncodeError",
                    py_json::unicode_encode_error_text(spot),
                ));
            }
            if std::fs::write(&path, args[0].as_str()).is_err() {
                return Err(DomainError::new("OSError", "cannot write cfg_input.json"));
            }
            match oxidized_hercules::config::NonSingletonConfigManager::from_json(&path, true) {
                Ok(mgr) => {
                    let mut inner = mgr;
                    config_getter_value(&mut inner, &args[1])
                }
                // json_loads_py already renders the full CPython decode text.
                Err(e) => Err(DomainError::new(e.class(), e.message().to_string())),
            }
        })(),
        // ---- agents_llm_config ----------------------------------------------------
        "llmc-load" => (|| -> CmdResult {
            if args.is_empty() {
                die_usage("llmc-load <json> [provider|-]");
            }
            let path = format!("{}/herc_tmp_files_{}/agents_llm_config.json", std::env::temp_dir().display(), std::process::id());
            if let Some(spot) = py_json::find_surrogate_mark(&args[0]) {
                return Err(DomainError::new(
                    "UnicodeEncodeError",
                    py_json::unicode_encode_error_text(spot),
                ));
            }
            if std::fs::write(&path, args[0].as_str()).is_err() {
                return Err(DomainError::new("OSError", "cannot write agents_llm_config.json"));
            }
            let provider = if args.len() > 1 && args[1] != "-" { Some(args[1].as_str()) } else { None };
            let mut cfg = oxidized_hercules::core::agents_llm_config::AgentsLLMConfig::new();
            match cfg.load_from_file(&path, provider) {
                Ok(()) => {
                    let providers = cfg.list_providers();
                    let active = cfg.get_active_provider();
                    match cfg.list_available_agents(None) {
                        Ok(agents) => Ok(vec![
                            json_compact(&serde_json::Value::Array(providers.into_iter().map(serde_json::Value::String).collect()))?,
                            active.map(|p| serde_json::Value::String(p)).unwrap_or(serde_json::Value::Null).to_string(),
                            json_compact(&serde_json::Value::Array(agents.into_iter().map(serde_json::Value::String).collect()))?,
                        ]),
                        Err(e) => Err(DomainError::new(e.class(), e.message().to_string())),
                    }
                }
                // json_loads_py already renders the full CPython decode text.
                Err(e) => Err(DomainError::new(e.class(), e.message().to_string())),
            }
        })(),
        "llmc-agent-config" => (|| -> CmdResult {
            if args.len() < 3 {
                die_usage("llmc-agent-config <json> <provider> <agent>");
            }
            let parsed: serde_json::Value = match py_json::parse_argv_text(&args[0]) {
                Ok(v) => v,
                Err(err) => return Err(DomainError::new("ValueError", format!("invalid config json: {}", py_json::decode_error_text(&err, &args[0])))),
            };
            let dict = match parsed {
                serde_json::Value::Object(m) => m,
                _ => return Err(DomainError::new("TypeError", "config must be an object")),
            };
            let mut cfg = oxidized_hercules::core::agents_llm_config::AgentsLLMConfig::new();
            if let Err(e) = cfg.register_provider(&args[1], &dict) {
                return Err(DomainError::new(e.class(), e.message().to_string()));
            }
            match cfg.get_agent_config(&args[2], Some(&args[1])) {
                Ok(Some(ac)) => {
                    let v = oxidized_hercules::core::agent_config_types::agent_config_to_value(&ac);
                    Ok(vec![json_compact(&v)?])
                }
                Ok(None) => Ok(vec!["null".to_string()]),
                Err(e) => Err(DomainError::new(e.class(), e.message().to_string())),
            }
        })(),
        "llmc-normalize" => (|| -> CmdResult {
            let raw = need1(args, "llmc-normalize <raw-agent-config-json>");
            let parsed: serde_json::Value = match py_json::parse_argv_text(raw) {
                Ok(v) => v,
                Err(err) => return Err(DomainError::new("ValueError", format!("invalid raw config json: {}", py_json::decode_error_text(&err, raw)))),
            };
            let dict = match parsed {
                serde_json::Value::Object(m) => m,
                _ => return Err(DomainError::new("TypeError", "raw config must be an object")),
            };
            let cfg = oxidized_hercules::core::agents_llm_config::AgentsLLMConfig::new();
            let ac = match cfg.normalize_agent_config(&dict) {
                Ok(ac) => ac,
                Err(e) => return Err(DomainError::new(e.class(), e.message().to_string())),
            };
            let v = oxidized_hercules::core::agent_config_types::agent_config_to_value(&ac);
            Ok(vec![json_compact(&v)?])
        })(),
        "agent-types-standard" => (|| -> CmdResult {
            let list: Vec<serde_json::Value> = oxidized_hercules::core::agent_config_types::STANDARD_AGENT_TYPES
                .iter()
                .map(|s| serde_json::Value::String((*s).to_string()))
                .collect();
            Ok(vec![json_compact(&serde_json::Value::Array(list))?])
        })(),
        // ---- invariants / post_process_responses --------------------------------
        "invariant-classify" => (|| -> CmdResult {
            if args.len() < 2 {
                die_usage("invariant-classify <kind> <entry-json>");
            }
            let entry: serde_json::Value = match py_json::parse_argv_text(&args[1]) {
                Ok(v) => v,
                Err(err) => return Err(DomainError::new("ValueError", format!("invalid entry json: {}", py_json::decode_error_text(&err, &args[1])))),
            };
            let dict = match entry {
                serde_json::Value::Object(m) => m,
                _ => return Err(DomainError::new("TypeError", "entry must be an object")),
            };
            let res = match args[0].as_str() {
                "network" => oxidized_hercules::core::invariants::classify_network_entry(&dict),
                "console" => oxidized_hercules::core::invariants::classify_console_entry(&dict),
                other => return Err(DomainError::new("ValueError", format!("unknown kind {}", utils::model_utils::python_repr_str(other)))),
            };
            match res {
                Some(d) => Ok(vec![json_compact(&serde_json::Value::Object(d))?]),
                None => Ok(vec!["null".to_string()]),
            }
        })(),
        "post-process-user-proxy" => (|| -> CmdResult {
            let raw = need1(args, "post-process-user-proxy <messages-json>");
            let msgs: serde_json::Value = match py_json::parse_argv_text(raw) {
                Ok(v) => v,
                Err(err) => return Err(DomainError::new("ValueError", format!("invalid messages json: {}", py_json::decode_error_text(&err, raw)))),
            };
            let list = match msgs {
                serde_json::Value::Array(a) => a,
                _ => return Err(DomainError::new("TypeError", "messages must be a list")),
            };
            match oxidized_hercules::core::post_process_responses::final_reply_callback_user_proxy(&list) {
                Ok((terminated, response)) => Ok(vec![
                    bool_str(terminated).to_string(),
                    response.unwrap_or_else(|| "null".to_string()),
                ]),
                Err(e) => Err(DomainError::new(e.class(), e.message().to_string())),
            }
        })(),
        // ---- redact --------------------------------------------------------------
        "redact-url" => (|| -> CmdResult {
            Ok(vec![utils::redact::redact_url(need1(args, "redact-url <url>"))])
        })(),
        "redact-webhook-url" => (|| -> CmdResult {
            Ok(vec![utils::redact::redact_webhook_url(need1(args, "redact-webhook-url <url>"))])
        })(),
        "redact-webhook-text" => (|| -> CmdResult {
            if args.is_empty() {
                die_usage("redact-webhook-text <text> [url]");
            }
            Ok(vec![utils::redact::redact_webhook_text(&args[0], args.get(1).map(|s| s.as_str()).unwrap_or(""))])
        })(),
        "redact-text-urls" => (|| -> CmdResult {
            Ok(vec![utils::redact::redact_text_urls(need1(args, "redact-text-urls <text>"))])
        })(),
        "redact-sensitive-name" => (|| -> CmdResult {
            Ok(vec![bool_str(utils::redact::is_sensitive_name(need1(args, "redact-sensitive-name <name>"))).to_string()])
        })(),
        "redact-scrub" => (|| -> CmdResult {
            if args.len() < 2 {
                die_usage("redact-scrub <text> <secrets-csv>");
            }
            let secrets: Vec<String> = args[1].split('\u{1f}').filter(|s| !s.is_empty()).map(|s| s.to_string()).collect();
            Ok(vec![utils::redact::scrub_secret_values(&args[0], &secrets)])
        })(),
        "redact-value" => (|| -> CmdResult {
            if args.is_empty() {
                die_usage("redact-value <json> [key_hint] [secrets]");
            }
            let v: serde_json::Value = match py_json::parse_argv_text(&args[0]) {
                Ok(v) => v,
                Err(err) => return Err(DomainError::new("ValueError", format!("invalid value json: {}", py_json::decode_error_text(&err, &args[0])))),
            };
            let key_hint = args.get(1).cloned().unwrap_or_default();
            let secrets: Vec<String> = args.get(2).map(|s| s.split('\u{1f}').filter(|s| !s.is_empty()).map(|s| s.to_string()).collect()).unwrap_or_default();
            let out = utils::redact::redact_value(&v, &key_hint, &secrets);
            Ok(vec![json_compact(&out)?])
        })(),
        // ---- http_security -----------------------------------------------------
        "httpsec-loopback" => (|| -> CmdResult {
            Ok(vec![bool_str(utils::http_security::is_loopback_host(need1(args, "httpsec-loopback <host>"))).to_string()])
        })(),
        "httpsec-wildcard" => (|| -> CmdResult {
            Ok(vec![bool_str(utils::http_security::is_wildcard_host(need1(args, "httpsec-wildcard <host>"))).to_string()])
        })(),
        "httpsec-token" => (|| -> CmdResult {
            let raw = need1(args, "httpsec-token <raw|->");
            let res = utils::http_security::normalize_token(if raw == "-" { None } else { Some(raw) });
            Ok(vec![res.unwrap_or_else(|| "null".to_string())])
        })(),
        "httpsec-bind" => (|| -> CmdResult {
            if args.len() < 4 {
                die_usage("httpsec-bind <service> <host> <token|-> <token_env|unset>");
            }
            if args[3] == "unset" {
                std::env::remove_var("HERC_TEST_TOKEN");
            } else {
                std::env::set_var("HERC_TEST_TOKEN", &args[3]);
            }
            let token = if args[2] == "-" { None } else { Some(args[2].as_str()) };
            match utils::http_security::enforce_bind_policy(&args[0], &args[1], token, "HERC_TEST_TOKEN") {
                Ok(()) => Ok(vec!["ok".to_string()]),
                Err(e) => Err(DomainError::new("InsecureBindError", e.message.clone())),
            }
        })(),
        "httpsec-csv" => (|| -> CmdResult {
            let raw = need1(args, "httpsec-csv <raw|->");
            let items = utils::http_security::parse_csv(if raw == "-" { None } else { Some(raw) });
            Ok(vec![json_compact(&serde_json::Value::Array(items.into_iter().map(serde_json::Value::String).collect()))?])
        })(),
        "httpsec-allowlist" => (|| -> CmdResult {
            if args.is_empty() {
                die_usage("httpsec-allowlist <bind> [extras...]");
            }
            let extras: Vec<String> = args[1..].to_vec();
            match utils::http_security::build_host_allowlist(&args[0], &extras) {
                Some(set) => {
                    let mut items: Vec<String> = set.into_iter().collect();
                    items.sort();
                    Ok(vec![json_compact(&serde_json::Value::Array(items.into_iter().map(serde_json::Value::String).collect()))?])
                }
                None => Ok(vec!["null".to_string()]),
            }
        })(),
        // ---- error_evidence ------------------------------------------------------
        "errtext-redact" => (|| -> CmdResult {
            Ok(vec![utils::error_evidence::redact_error_text(need1(args, "errtext-redact <text>"))])
        })(),
        "errargs-redact" => (|| -> CmdResult {
            let raw = need1(args, "errargs-redact <json>");
            let v: serde_json::Value = match py_json::parse_argv_text(raw) {
                Ok(v) => v,
                Err(err) => return Err(DomainError::new("ValueError", format!("invalid tool args json: {}", py_json::decode_error_text(&err, raw)))),
            };
            let out = match utils::error_evidence::safe_tool_args(&v) {
                Ok(v) => v,
                Err(e) => return Err(DomainError::new(e.class(), e.message())),
            };
            Ok(vec![json_compact(&out)?])
        })(),
        // ---- intelligence --------------------------------------------------------
        "prd-normalize" => (|| -> CmdResult {
            let raw = need1(args, "prd-normalize <prd-json>");
            let v: serde_json::Value = match py_json::parse_argv_text(raw) {
                Ok(v) => v,
                Err(err) => return Err(DomainError::new("ValueError", format!("invalid prd json: {}", py_json::decode_error_text(&err, raw)))),
            };
            match oxidized_hercules::intelligence::normalized_prd::prd_validate(&v) {
                Ok(out) => Ok(vec![json_compact_pydantic(&out)?]),
                Err(e) => Err(DomainError::new(e.class(), e.message().to_string())),
            }
        })(),
        "prd-roundtrip" => (|| -> CmdResult {
            let raw = need1(args, "prd-roundtrip <prd-json>");
            let v: serde_json::Value = match py_json::parse_argv_text(raw) {
                Ok(v) => v,
                Err(err) => return Err(DomainError::new("ValueError", format!("invalid prd json: {}", py_json::decode_error_text(&err, raw)))),
            };
            match oxidized_hercules::intelligence::normalized_prd::prd_validate(&v) {
                Ok(out) => Ok(vec![json_compact_pydantic(&out)?]),
                Err(e) => Err(DomainError::new(e.class(), e.message().to_string())),
            }
        })(),
        "plan-normalize" => (|| -> CmdResult {
            let raw = need1(args, "plan-normalize <plan-json>");
            let v: serde_json::Value = match py_json::parse_argv_text(raw) {
                Ok(v) => v,
                Err(err) => return Err(DomainError::new("ValueError", format!("invalid plan json: {}", py_json::decode_error_text(&err, raw)))),
            };
            match oxidized_hercules::intelligence::test_plan::plan_validate(&v) {
                Ok(out) => Ok(vec![json_compact_pydantic(&out)?]),
                Err(e) => Err(DomainError::new(e.class(), e.message().to_string())),
            }
        })(),
        "coverage-matrix" => (|| -> CmdResult {
            let raw = need1(args, "coverage-matrix <plan-json>");
            let v: serde_json::Value = match py_json::parse_argv_text(raw) {
                Ok(v) => v,
                Err(err) => return Err(DomainError::new("ValueError", format!("invalid plan json: {}", py_json::decode_error_text(&err, raw)))),
            };
            match oxidized_hercules::intelligence::coverage::coverage_matrix(&v) {
                Ok(out) => Ok(vec![json_compact_pydantic(&out)?]),
                Err(e) => Err(DomainError::new(e.class(), e.message().to_string())),
            }
        })(),
        // ---- healing ----------------------------------------------------------------
        "selector-store-cycle" => (|| -> CmdResult {
            let raw = need1(args, "selector-store-cycle <ops-json>");
            let v: serde_json::Value = match py_json::parse_argv_text(raw) {
                Ok(v) => v,
                Err(err) => return Err(DomainError::new("ValueError", format!("invalid ops json: {}", py_json::decode_error_text(&err, raw)))),
            };
            let store_path = format!("{}/herc_tmp_files_{}/selector_store.json", std::env::temp_dir().display(), std::process::id());
            let _ = std::fs::remove_file(&store_path);
            match oxidized_hercules::healing::selector_store::selector_store_cycle(&store_path, &v) {
                Ok(out) => Ok(vec![out]),
                Err(e) => Err(DomainError::new(e.class(), e.message().to_string())),
            }
        })(),
        "failure-classify" => (|| -> CmdResult {
            let raw = need1(args, "failure-classify <case-json>");
            let v: serde_json::Value = match py_json::parse_argv_text(raw) {
                Ok(v) => v,
                Err(err) => return Err(DomainError::new("ValueError", format!("invalid case json: {}", py_json::decode_error_text(&err, raw)))),
            };
            // JSON raises TypeError before classify_case runs — no silent
            // coercion of scalars/arrays/null into a classification.
            if !v.is_object() {
                return Err(DomainError::new("TypeError", "case must be an object"));
            }
            match oxidized_hercules::healing::failure_classifier::classify_case_value(&v) {
                Ok((out, md)) => Ok(vec![json_compact(&out)?, md]),
                Err(e) => Err(DomainError::new(e.class(), e.message().to_string())),
            }
        })(),
        "heal-propose-alternatives" => (|| -> CmdResult {
            if args.len() < 2 {
                die_usage("heal-propose-alternatives <canonical> <json>");
            }
            let v: serde_json::Value = match py_json::parse_argv_text(&args[1]) {
                Ok(v) => v,
                Err(err) => return Err(DomainError::new("ValueError", format!("invalid alternatives json: {}", py_json::decode_error_text(&err, &args[1])))),
            };
            // alternatives JSON raises TypeError before the proposal runs.
            if !v.is_object() {
                return Err(DomainError::new("TypeError", "alternatives must be an object"));
            }
            match oxidized_hercules::healing::heal_proposer::propose_from_alternatives_value(&args[0], &v) {
                Ok(out) => Ok(vec![json_compact(&out)?]),
                Err(e) => Err(DomainError::new(e.class(), e.message().to_string())),
            }
        })(),
        "heal-locator" => (|| -> CmdResult {
            if args.len() < 2 {
                die_usage("heal-locator <kind> <value>");
            }
            Ok(vec![
                oxidized_hercules::healing::heal_proposer::locator_string(&args[0], &args[1]),
                bool_str(oxidized_hercules::healing::heal_proposer::has_suspect_selector_syntax(&args[0], &args[1])).to_string(),
            ])
        })(),
        "heal-parse-selectors" => (|| -> CmdResult {
            let content = need1(args, "heal-parse-selectors <content>");
            let out = oxidized_hercules::healing::heal_proposer::parse_llm_selectors(Some(content));
            Ok(vec![json_compact(&out)?])
        })(),
        // ---- reporting ----------------------------------------------------------
        "md-parse" => (|| -> CmdResult {
            let arg = need1(args, "md-parse <fixture|dash>");
            let path = if arg == "-" {
                let p = format!("{}/herc_tmp_files_{}/fixture_result.xml", std::env::temp_dir().display(), std::process::id());
                let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<testsuites name="hercules" tests="3" failures="1" errors="0" time="12.345">
  <testsuite name="feature_login" tests="3" failures="1" errors="0" time="12.345" timestamp="2026-01-02T03:04:05">
    <properties>
      <property name="total_cost" value="0.123"/>
      <property name="total_tokens" value="4200"/>
    </properties>
    <testcase name="login happy" classname="feature_login" time="4.0">
      <properties>
        <property name="cost" value="0.05"/>
        <property name="tokens" value="1200"/>
        <property name="feature_file" value="login.feature"/>
        <property name="verdict" value="PASS: verified"/>
      </properties>
      <system-out>ok</system-out>
    </testcase>
    <testcase name="login bad password" classname="feature_login" time="5.3">
      <properties>
        <property name="cost" value="0.073"/>
        <property name="tokens" value="3000"/>
        <property name="feature_file" value="login.feature"/>
      </properties>
      <failure message="expected title" type="AssertionError">title mismatch details</failure>
    </testcase>
    <testcase name="logout" classname="feature_login" time="3.045">
      <properties>
        <property name="cost" value="0.0"/>
        <property name="tokens" value="0"/>
      </properties>
    </testcase>
  </testsuite>
</testsuites>
"#;
                if std::fs::write(&p, xml).is_err() {
                    return Err(DomainError::new("OSError", "cannot write fixture"));
                }
                p
            } else {
                arg.to_string()
            };
            match oxidized_hercules::reporting::markdown_report::parse_run_results_value(&path) {
                Ok(v) => Ok(vec![json_compact(&v)?]),
                Err(e) => Err(DomainError::new(e.class(), e.message().to_string())),
            }
        })(),
        "md-report" => (|| -> CmdResult {
            let run_meta: Option<serde_json::Value> = if args.is_empty() {
                None
            } else {
                match py_json::parse_argv_text(&args[0]) {
                    Ok(v) => Some(v),
                    Err(err) => return Err(DomainError::new("ValueError", format!("invalid run meta json: {}", py_json::decode_error_text(&err, &args[0])))),
                }
            };
            if let Err(e) = oxidized_hercules::reporting::markdown_report::ensure_run_meta_object(run_meta.as_ref()) {
                return Err(DomainError::new(e.class(), e.message().to_string()));
            }
            let path = format!("{}/herc_tmp_files_{}/fixture_result.xml", std::env::temp_dir().display(), std::process::id());
            let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<testsuites name="hercules" tests="3" failures="1" errors="0" time="12.345">
  <testsuite name="feature_login" tests="3" failures="1" errors="0" time="12.345" timestamp="2026-01-02T03:04:05">
    <properties>
      <property name="total_cost" value="0.123"/>
      <property name="total_tokens" value="4200"/>
    </properties>
    <testcase name="login happy" classname="feature_login" time="4.0">
      <properties>
        <property name="cost" value="0.05"/>
        <property name="tokens" value="1200"/>
        <property name="feature_file" value="login.feature"/>
        <property name="verdict" value="PASS: verified"/>
      </properties>
      <system-out>ok</system-out>
    </testcase>
    <testcase name="login bad password" classname="feature_login" time="5.3">
      <properties>
        <property name="cost" value="0.073"/>
        <property name="tokens" value="3000"/>
        <property name="feature_file" value="login.feature"/>
      </properties>
      <failure message="expected title" type="AssertionError">title mismatch details</failure>
    </testcase>
    <testcase name="logout" classname="feature_login" time="3.045">
      <properties>
        <property name="cost" value="0.0"/>
        <property name="tokens" value="0"/>
      </properties>
    </testcase>
  </testsuite>
</testsuites>
"#;
            if std::fs::write(&path, xml).is_err() {
                return Err(DomainError::new("OSError", "cannot write fixture"));
            }
            match oxidized_hercules::reporting::markdown_report::generate_markdown_report_value(&path, run_meta.as_ref()) {
                Ok(md) => Ok(vec![md]),
                Err(e) => Err(DomainError::new(e.class(), e.message().to_string())),
            }
        })(),
        // ---- scheduler ---------------------------------------------------------
        "sched-passrate" => (|| -> CmdResult {
            let raw = need1(args, "sched-passrate <summary-json>");
            let v: serde_json::Value = match py_json::parse_argv_text(raw) {
                Ok(v) => v,
                Err(err) => return Err(DomainError::new("ValueError", format!("invalid summary json: {}", py_json::decode_error_text(&err, raw)))),
            };
            let vopt = if v.is_null() { None } else { Some(&v) };
            match oxidized_hercules::orchestrator::scheduler::pass_rate_checked(vopt) {
                // Format floating-point pass rate with Python `repr(float)` rules.
                Ok(f) => Ok(vec![py_json::py_repr_f64(f)]),
                Err(e) => Err(DomainError::new(e.class(), e.message().to_string())),
            }
        })(),
        "sched-regression" => (|| -> CmdResult {
            if args.len() < 2 {
                die_usage("sched-regression <current-json> <baseline-json|->");
            }
            let cur: serde_json::Value = match py_json::parse_argv_text(&args[0]) {
                Ok(v) => v,
                Err(err) => return Err(DomainError::new("ValueError", format!("invalid current json: {}", py_json::decode_error_text(&err, &args[0])))),
            };
            let base: Option<serde_json::Value> = if args[1] == "-" {
                None
            } else {
                match py_json::parse_argv_text(&args[1]) {
                    Ok(v) => Some(v),
                    Err(err) => return Err(DomainError::new("ValueError", format!("invalid baseline json: {}", py_json::decode_error_text(&err, &args[1])))),
                }
            };
            let out = match oxidized_hercules::orchestrator::scheduler::evaluate_regression_checked(&cur, base.as_ref()) {
                Ok(v) => v,
                Err(e) => return Err(DomainError::new(e.class(), e.message().to_string())),
            };
            Ok(vec![json_compact(&out)?])
        })(),
        "sched-scenario-map" => (|| -> CmdResult {
            let raw = need1(args, "sched-scenario-map <summary-json>");
            let v: serde_json::Value = match py_json::parse_argv_text(raw) {
                Ok(v) => v,
                Err(err) => return Err(DomainError::new("ValueError", format!("invalid summary json: {}", py_json::decode_error_text(&err, raw)))),
            };
            let vopt = if v.is_null() { None } else { Some(&v) };
            let out = match oxidized_hercules::orchestrator::scheduler::scenario_map_checked(vopt) {
                Ok(v) => v,
                Err(e) => return Err(DomainError::new(e.class(), e.message().to_string())),
            };
            Ok(vec![json_compact(&out)?])
        })(),
        "suite-load" => (|| -> CmdResult {
            if args.is_empty() {
                die_usage("suite-load <suites-yaml-content>");
            }
            let path = format!("{}/herc_tmp_files_{}/suites.yaml", std::env::temp_dir().display(), std::process::id());
            if std::fs::write(&path, &args[0]).is_err() {
                return Err(DomainError::new("OSError", "cannot write suites.yaml"));
            }
            match oxidized_hercules::orchestrator::suites::load_suites(&path) {
                Ok(map) => Ok(vec![json_compact(&serde_json::Value::Object(map))?]),
                Err(e) => Err(DomainError::new(e.class(), e.message().to_string())),
            }
        })(),
        "suite-check" => (|| -> CmdResult {
            if args.len() < 2 {
                die_usage("suite-check <suites-yaml-content> <suite-name> [dirs-json]");
            }
            let tmp_dir = format!("{}/herc_tmp_files_{}", std::env::temp_dir().display(), std::process::id());
            let _ = std::fs::create_dir_all(&tmp_dir);
            let _ = std::env::set_current_dir(&tmp_dir);
            if args.len() > 2 && !args[2].trim().is_empty() {
                let dirs: serde_json::Value = serde_json::from_str(&args[2]).unwrap_or(serde_json::Value::Null);
                if let Some(obj) = dirs.as_object() {
                    for (d, files) in obj {
                        let _ = std::fs::create_dir_all(d);
                        if let Some(list) = files.as_array() {
                            for f in list {
                                if let Some(name) = f.as_str() {
                                    let _ = std::fs::write(format!("{}/{}", d, name), "Feature: x\n");
                                }
                            }
                        }
                    }
                }
            }
            let path = format!("{}/suites.yaml", tmp_dir);
            if std::fs::write(&path, &args[0]).is_err() {
                return Err(DomainError::new("OSError", "cannot write suites.yaml"));
            }
            let result = oxidized_hercules::orchestrator::suites::check_suite_config(&args[1], &path);
            let _ = std::env::set_current_dir("/");
            match result {
                Ok(()) => Ok(vec!["ok".to_string()]),
                Err(e) => Err(DomainError::new(e.class(), e.message().to_string())),
            }
        })(),
        "suite-resolve" => (|| -> CmdResult {
            if args.len() < 2 {
                die_usage("suite-resolve <suites-yaml-content> <suite-name> [include-deps 0|1] [dirs-json]");
            }
            let include_deps = !(args.len() > 2 && args[2] == "0");
            let tmp_dir = format!("{}/herc_tmp_files_{}", std::env::temp_dir().display(), std::process::id());
            let _ = std::fs::create_dir_all(&tmp_dir);
            let _ = std::env::set_current_dir(&tmp_dir);
            if args.len() > 3 {
                let dirs: serde_json::Value = serde_json::from_str(&args[3]).unwrap_or(serde_json::Value::Null);
                if let Some(obj) = dirs.as_object() {
                    for (d, files) in obj {
                        let _ = std::fs::create_dir_all(d);
                        if let Some(list) = files.as_array() {
                            for f in list {
                                if let Some(name) = f.as_str() {
                                    let _ = std::fs::write(format!("{}/{}", d, name), "Feature: x\n");
                                }
                            }
                        }
                    }
                }
            }
            let path = format!("{}/suites.yaml", tmp_dir);
            if std::fs::write(&path, &args[0]).is_err() {
                return Err(DomainError::new("OSError", "cannot write suites.yaml"));
            }
            let suites = match oxidized_hercules::orchestrator::suites::load_suites(&path) {
                Ok(map) => map,
                Err(e) => return Err(DomainError::new(e.class(), e.message().to_string())),
            };
            match oxidized_hercules::orchestrator::suites::resolve_suite(
                &args[1],
                &suites,
                &std::collections::HashSet::<String>::new(),
                &mut Vec::<String>::new(),
                include_deps,
                &mut std::collections::HashMap::<String, Vec<String>>::new(),
                None,
            ) {
                Ok(list) => {
                    let items: Vec<serde_json::Value> = list.into_iter().map(serde_json::Value::from).collect();
                    Ok(vec![json_compact(&serde_json::Value::Array(items))?])
                }
                Err(e) => Err(DomainError::new(e.class(), e.message().to_string())),
            }
        })(),
        "suite-exit" => (|| -> CmdResult {
            let raw = need1(args, "suite-exit <summary-json>");
            let v: serde_json::Value = match py_json::parse_argv_text(raw) {
                Ok(v) => v,
                Err(err) => return Err(DomainError::new("ValueError", format!("invalid summary json: {}", py_json::decode_error_text(&err, raw)))),
            };
            let empty = serde_json::Map::new();
            let obj = v.as_object().unwrap_or(&empty);
            Ok(vec![oxidized_hercules::orchestrator::suites::exit_code_for_summary(obj).to_string()])
        })(),
        "run-exit" => (|| -> CmdResult {
            let raw = need1(args, "run-exit <totals-json>");
            let v: serde_json::Value = match py_json::parse_argv_text(raw) {
                Ok(v) => v,
                Err(err) => return Err(DomainError::new("ValueError", format!("invalid totals json: {}", py_json::decode_error_text(&err, raw)))),
            };
            let empty = serde_json::Map::new();
            let obj = v.as_object().unwrap_or(&empty);
            Ok(vec![oxidized_hercules::orchestrator::run_manager::exit_code_for(obj).to_string()])
        })(),
        "run-fold" => (|| -> CmdResult {
            if args.len() < 2 {
                die_usage("run-fold <results-json> <merged-json>");
            }
            let raw: serde_json::Value = match py_json::parse_argv_text(&args[0]) {
                Ok(v) => v,
                Err(err) => return Err(DomainError::new("ValueError", format!("invalid results json: {}", py_json::decode_error_text(&err, &args[0])))),
            };
            let mut results = Vec::new();
            if let Some(items) = raw.as_array() {
                for item in items {
                    results.push(oxidized_hercules::orchestrator::run_manager::FeatureResult {
                        scenario: item.get("scenario").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                        feature_path: item.get("feature_path").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                        workspace: item.get("workspace").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                        ok: item.get("ok").and_then(|x| x.as_bool()).unwrap_or(false),
                        exit_code: item.get("exit_code").and_then(|x| x.as_i64()).map(|c| c as i32),
                        duration_s: item.get("duration_s").and_then(|x| x.as_f64()).unwrap_or(0.0),
                        junit_xml: item.get("junit_xml").and_then(|x| x.as_str()).map(|s| s.to_string()),
                        stdout_tail: item.get("stdout_tail").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                        error: item.get("error").and_then(|x| x.as_str()).map(|s| s.to_string()),
                    });
                }
            }
            let merged_v: serde_json::Value = match py_json::parse_argv_text(&args[1]) {
                Ok(v) => v,
                Err(err) => return Err(DomainError::new("ValueError", format!("invalid merged json: {}", py_json::decode_error_text(&err, &args[1])))),
            };
            let empty = serde_json::Map::new();
            let merged = merged_v.as_object().unwrap_or(&empty);
            let out = oxidized_hercules::orchestrator::run_manager::fold_missing_results_into_totals(&results, merged);
            Ok(vec![json_compact(&serde_json::Value::Object(out))?])
        })(),
        "run-tail" => (|| -> CmdResult {
            if args.len() < 2 {
                die_usage("run-tail <stdout-json> <stderr-json>");
            }
            let out: String = serde_json::from_str(&args[0]).unwrap_or_default();
            let err: String = serde_json::from_str(&args[1]).unwrap_or_default();
            Ok(vec![oxidized_hercules::orchestrator::run_manager::stdout_tail(out.as_bytes(), err.as_bytes())])
        })(),
        "sched-load-config" => (|| -> CmdResult {
            if args.is_empty() {
                die_usage("sched-load-config <monitor-yaml-content>");
            }
            let path = format!("{}/herc_tmp_files_{}/monitor.yaml", std::env::temp_dir().display(), std::process::id());
            if std::fs::write(&path, &args[0]).is_err() {
                return Err(DomainError::new("OSError", "cannot write monitor.yaml"));
            }
            match oxidized_hercules::orchestrator::scheduler::load_monitor_config(&path) {
                Ok(v) => Ok(vec![json_compact(&v)?]),
                Err(e) => Err(DomainError::new(e.class(), e.message().to_string())),
            }
        })(),
        "sched-state-file" => (|| -> CmdResult {
            if args.len() < 2 {
                die_usage("sched-state-file <data-json> <config-dir>");
            }
            let v: serde_json::Value = match py_json::parse_argv_text(&args[0]) {
                Ok(v) => v,
                Err(err) => return Err(DomainError::new("ValueError", format!("invalid data json: {}", py_json::decode_error_text(&err, &args[0])))),
            };
            Ok(vec![oxidized_hercules::orchestrator::scheduler::_resolve_state_file(&v, &args[1])])
        })(),
        "sched-notify" => (|| -> CmdResult {
            if args.len() < 2 {
                die_usage("sched-notify <cfg-json> <summary-json>");
            }
            let cfg: serde_json::Value = match py_json::parse_argv_text(&args[0]) {
                Ok(v) => v,
                Err(err) => return Err(DomainError::new("ValueError", format!("invalid cfg json: {}", py_json::decode_error_text(&err, &args[0])))),
            };
            let sum: serde_json::Value = match py_json::parse_argv_text(&args[1]) {
                Ok(v) => v,
                Err(err) => return Err(DomainError::new("ValueError", format!("invalid summary json: {}", py_json::decode_error_text(&err, &args[1])))),
            };
            Ok(vec![json_compact(&serde_json::Value::from(oxidized_hercules::orchestrator::scheduler::_should_notify(&cfg, &sum)))?])
        })(),
        // ---- gherkin_helper ------------------------------------------------------
        "gherkin-sanitize" => (|| -> CmdResult {
            Ok(vec![oxidized_hercules::utils::gherkin_helper::sanitize_scenario_filename(need1(args, "gherkin-sanitize <title>"))])
        })(),
        "gherkin-split" => (|| -> CmdResult {
            if args.is_empty() {
                die_usage("gherkin-split <content> [noheader]");
            }
            let noheader = args.len() > 1 && args[1] == "1";
            let src = format!("{}/herc_tmp_files_{}/input.feature", std::env::temp_dir().display(), std::process::id());
            let out_dir = format!("{}/herc_tmp_files_{}/scenarios", std::env::temp_dir().display(), std::process::id());
            let _ = std::fs::remove_dir_all(&out_dir);
            if let Some(spot) = py_json::find_surrogate_mark(&args[0]) {
                return Err(DomainError::new(
                    "UnicodeEncodeError",
                    py_json::unicode_encode_error_text(spot),
                ));
            }
            if std::fs::write(&src, &args[0]).is_err() {
                return Err(DomainError::new("OSError", "cannot write input.feature"));
            }
            match oxidized_hercules::utils::gherkin_helper::split_feature_file(&src, &out_dir, noheader) {
                Ok(v) => Ok(vec![json_compact(&v)?]),
                Err(e) => Err(DomainError::new(e.class(), e.message().to_string())),
            }
        })(),
        // ---- gherkin_generator ------------------------------------------------------
        "gherkin-clean" => (|| -> CmdResult {
            let raw = need1(args, "gherkin-clean <raw>");
            Ok(vec![oxidized_hercules::utils::gherkin_generator::clean_gherkin_output(raw)])
        })(),
        "gherkin-gendesc" => (|| -> CmdResult {
            if args.len() < 2 {
                die_usage("gherkin-gendesc <description> <canned>");
            }
            let mode = match args[1].as_str() {
                "@prompt" => GendescMode::Prompt,
                "@raise" => GendescMode::Raise("@raise".to_string()),
                other => GendescMode::Canned(other.to_string()),
            };
            let llm = GendescCannedLlm { mode };
            match oxidized_hercules::utils::gherkin_generator::generate_gherkin_from_description(&args[0], &llm) {
                Ok(feature) => Ok(vec![feature]),
                Err(e) => Err(DomainError::new("ValueError", match e {
                    oxidized_hercules::utils::test_builder::TestBuilderError::Llm(msg) => msg,
                    other => other.to_string(),
                })),
            }
        })(),
        "oi-read" => (|| -> CmdResult {
            if args.len() < 2 {
                die_usage("oi-read <content> <ext>");
            }
            // Reject lone surrogates during UTF-8 file write before invoking `read_spec`.
            let src = format!(
                "{}/herc_tmp_files_{}/oi/spec.{}",
                std::env::temp_dir().display(),
                std::process::id(),
                args[1]
            );
            let _ = std::fs::create_dir_all(std::path::Path::new(&src).parent().unwrap_or(std::path::Path::new(".")));
            if let Some(spot) = py_json::find_surrogate_mark(&args[0]) {
                return Err(DomainError::new("UnicodeEncodeError", py_json::unicode_encode_error_text(spot)));
            }
            if std::fs::write(&src, &args[0]).is_err() {
                return Err(DomainError::new("OSError", "cannot write spec file"));
            }
            match oxidized_hercules::intelligence::openapi_importer::read_spec(&src) {
                Ok(v) => Ok(vec![json_compact(&v)?]),
                Err(e) => Err(DomainError::new(e.class(), e.message().to_string())),
            }
        })(),
        "oi-summarize" => (|| -> CmdResult {
            let raw = need1(args, "oi-summarize <spec-json>");
            let v: serde_json::Value = match py_json::parse(raw) {
                Ok(v) => v,
                Err(err) => return Err(DomainError::new("ValueError", format!("invalid spec json: {}", py_json::decode_error_text(&err, raw)))),
            };
            match oxidized_hercules::intelligence::openapi_importer::summarize_spec(&v) {
                Ok(out) => Ok(vec![json_compact(&out)?]),
                Err(e) => Err(DomainError::new(e.class(), e.message().to_string())),
            }
        })(),
        "oi-prompt" => (|| -> CmdResult {
            if args.len() < 2 {
                die_usage("oi-prompt <summary-json> <number_of_testcase>");
            }
            let v: serde_json::Value = match py_json::parse(&args[0]) {
                Ok(v) => v,
                Err(err) => return Err(DomainError::new("ValueError", format!("invalid spec summary json: {}", py_json::decode_error_text(&err, &args[0])))),
            };
            let n = match oxidized_hercules::orchestrator::scheduler::python_int_from_str_checked(&args[1]) {
                Ok(big) => big.to_decimal_string(),
                Err(e) => return Err(DomainError::new(e.class(), e.message().to_string())),
            };
            match oxidized_hercules::intelligence::openapi_importer::build_prompt(&v, &n) {
                Ok(prompt) => Ok(vec![prompt]),
                Err(e) => Err(DomainError::new(e.class(), e.message().to_string())),
            }
        })(),
        // ---- core/memory -----------------------------------------------------------
        "state-store" => (|| -> CmdResult {
            if args.len() < 2 {
                die_usage("state-store <test_id> <text> [text...]");
            }
            memory_set_test_id(&args[0]);
            let mut out = Vec::new();
            for text in &args[1..] {
                out.push(json_compact(&oxidized_hercules::core::memory::state_handler::store_data(text))?);
            }
            Ok(out)
        })(),
        "state-store-run" => (|| -> CmdResult {
            if args.len() < 2 {
                die_usage("state-store-run <test_id> <text> [text...]");
            }
            memory_set_test_id(&args[0]);
            let mut out = Vec::new();
            for text in &args[1..] {
                out.push(json_compact(&oxidized_hercules::core::memory::state_handler::store_run_data(text))?);
            }
            Ok(out)
        })(),
        "state-get" => (|| -> CmdResult {
            if args.is_empty() {
                die_usage("state-get <test_id> [text...]");
            }
            memory_set_test_id(&args[0]);
            for text in &args[1..] {
                oxidized_hercules::core::memory::state_handler::store_data(text);
            }
            Ok(vec![render_state_value(oxidized_hercules::core::memory::state_handler::get_stored_data())])
        })(),
        "state-run-get" => (|| -> CmdResult {
            if args.is_empty() {
                die_usage("state-run-get <test_id> [text...]");
            }
            memory_set_test_id(&args[0]);
            for text in &args[1..] {
                oxidized_hercules::core::memory::state_handler::store_run_data(text);
            }
            Ok(vec![render_state_value(oxidized_hercules::core::memory::state_handler::get_run_data())])
        })(),
        "state-clear" => (|| -> CmdResult {
            if args.len() < 3 {
                die_usage("state-clear <test_id> <store|-> <run|->");
            }
            memory_set_test_id(&args[0]);
            if args[1] != "-" {
                oxidized_hercules::core::memory::state_handler::store_data(&args[1]);
            }
            if args[2] != "-" {
                oxidized_hercules::core::memory::state_handler::store_run_data(&args[2]);
            }
            oxidized_hercules::core::memory::state_handler::clear_runtime_state();
            Ok(vec![
                render_state_value(oxidized_hercules::core::memory::state_handler::get_stored_data()),
                render_state_value(oxidized_hercules::core::memory::state_handler::get_run_data()),
            ])
        })(),
        "ltm-get-user" => (|| -> CmdResult {
            if args.is_empty() {
                die_usage("ltm-get-user <files-json|-> [store|-> [run|-> [store2|->]]]");
            }
            let root = memory_prepare_test_data(&args[0])?;
            let resolved = memory_set_test_data(&root)?;
            let store = args.get(1).map(String::as_str).unwrap_or("-");
            let run = args.get(2).map(String::as_str).unwrap_or("-");
            let store2 = args.get(3).map(String::as_str).unwrap_or("-");
            if store != "-" {
                oxidized_hercules::core::memory::state_handler::store_data(store);
            }
            if run != "-" {
                oxidized_hercules::core::memory::state_handler::store_run_data(run);
            }
            let first = oxidized_hercules::core::memory::static_ltm::get_user_ltm(&resolved).map_err(mem_err)?;
            let mut out = vec![first];
            if store2 != "-" {
                oxidized_hercules::core::memory::state_handler::store_data(store2);
                out.push(oxidized_hercules::core::memory::static_ltm::get_user_ltm(&resolved).map_err(mem_err)?);
            }
            Ok(out)
        })(),
        "data-load" => (|| -> CmdResult {
            if args.is_empty() {
                die_usage("data-load <files-json|-> [subpath|-]");
            }
            let root = memory_prepare_test_data(&args[0])?;
            let target = if args.len() > 1 && args[1] != "-" {
                mem_py_join(&root, &args[1])
            } else {
                root
            };
            let resolved = memory_set_test_data(&target)?;
            Ok(vec![oxidized_hercules::core::memory::static_data_loader::load_data(&resolved).map_err(mem_err)?])
        })(),
        "data-list" => (|| -> CmdResult {
            if args.is_empty() {
                die_usage("data-list <files-json|-> [subpath|-]");
            }
            let root = memory_prepare_test_data(&args[0])?;
            let target = if args.len() > 1 && args[1] != "-" {
                mem_py_join(&root, &args[1])
            } else {
                root
            };
            let resolved = memory_set_test_data(&target)?;
            let rows = oxidized_hercules::core::memory::static_data_loader::list_load_data(&resolved).map_err(mem_err)?;
            let mut out = Vec::new();
            for (rel, data) in rows {
                out.push(json_compact(&serde_json::Value::Array(vec![
                    serde_json::Value::String(rel),
                    serde_json::Value::String(data),
                ]))?);
            }
            Ok(out)
        })(),
        "data-read-file" => (|| -> CmdResult {
            if args.len() < 2 {
                die_usage("data-read-file <name> <content>");
            }
            let base = format!("{}/herc_read", scratch_files_base());
            let path = mem_py_join(&base, &args[0]);
            let parent = mem_py_dirname(&path);
            if !parent.is_empty() {
                if let Some(spot) = py_json::find_surrogate_mark(&parent) {
                    return Err(DomainError::new("UnicodeEncodeError", py_json::unicode_encode_error_text(spot)));
                }
                py_makedirs(&parent)?;
            }
            if let Some(spot) = py_json::find_surrogate_mark(&path) {
                return Err(DomainError::new("UnicodeEncodeError", py_json::unicode_encode_error_text(spot)));
            }
            if let Some(spot) = py_json::find_surrogate_mark(&args[1]) {
                return Err(DomainError::new("UnicodeEncodeError", py_json::unicode_encode_error_text(spot)));
            }
            if path.contains('\0') {
                return Err(DomainError::new("ValueError", "embedded null byte"));
            }
            if let Err(err) = std::fs::write(&path, args[1].as_str()) {
                return Err(py_os_error_for(&err, &path));
            }
            Ok(vec![oxidized_hercules::core::memory::static_data_loader::read_and_process_file(&path, &args[0]).map_err(mem_err)?])
        })(),
        "data-file-paths" => (|| -> CmdResult {
            if args.is_empty() {
                die_usage("data-file-paths <files-json|-> [subpath|-]");
            }
            let root = memory_prepare_test_data(&args[0])?;
            let target = if args.len() > 1 && args[1] != "-" {
                mem_py_join(&root, &args[1])
            } else {
                root
            };
            let resolved = memory_set_test_data(&target)?;
            oxidized_hercules::core::memory::static_data_loader::get_test_data_file_paths(&resolved).map_err(mem_err)
        })(),
        // ---- core/extra_tools -----------------------------------------------------
        "file-persist" => (|| -> CmdResult {
            if args.len() < 3 {
                die_usage("file-persist <seed-json|-> <path> <data>");
            }
            fh_seed(&args[0])?;
            Ok(vec![oxidized_hercules::core::extra_tools::file_handler_tool::persist_findings(
                &args[1], &args[2],
            )])
        })(),
        "file-recall" => (|| -> CmdResult {
            if args.len() < 2 {
                die_usage("file-recall <seed-json|-> <path>");
            }
            fh_seed(&args[0])?;
            // recall_findings returns `dict | list | str` — render_state_value
            Ok(vec![render_state_value(
                oxidized_hercules::core::extra_tools::file_handler_tool::recall_findings(&args[1]),
            )])
        })(),
        "file-augment" => (|| -> CmdResult {
            if args.len() < 3 {
                die_usage("file-augment <seed-json|-> <path> <data>");
            }
            fh_seed(&args[0])?;
            Ok(vec![oxidized_hercules::core::extra_tools::file_handler_tool::augment_findings(
                &args[1], &args[2],
            )])
        })(),
        "clipboard-route" => (|| -> CmdResult {
            let arg = need1(args, "clipboard-route <type>");
            match oxidized_hercules::core::extra_tools::clipboard_tools::clipboard_route(arg) {
                Ok(oxidized_hercules::core::extra_tools::clipboard_tools::ClipboardBranch::Text) => Ok(vec!["text".to_string()]),
                Ok(oxidized_hercules::core::extra_tools::clipboard_tools::ClipboardBranch::Binary) => Ok(vec!["binary".to_string()]),
                Err(e) => Err(DomainError::new(e.class, e.message)),
            }
        })(),
        "clipboard-read-offline" => (|| -> CmdResult {
            let arg = need1(args, "clipboard-read-offline <type>");
            match oxidized_hercules::core::extra_tools::clipboard_tools::read_clipboard_offline(arg) {
                Ok(oxidized_hercules::core::extra_tools::clipboard_tools::ClipboardBranch::Text) => Ok(vec!["text".to_string()]),
                Ok(oxidized_hercules::core::extra_tools::clipboard_tools::ClipboardBranch::Binary) => Ok(vec!["binary".to_string()]),
                Err(e) => Err(DomainError::new(e.class, e.message)),
            }
        })(),
        "geo-sdk-params" => (|| -> CmdResult {
            if args.len() < 3 {
                die_usage("geo-sdk-params <provider> <direction> <input> [api-key|-]");
            }
            let provider = &args[0];
            let api_key = if args.len() > 3 && args[3] != "-" { args[3].clone() } else { String::new() };
            oxidized_hercules::core::extra_tools::geo_tools::sdk_validate_provider(provider)
                .map_err(|e| DomainError::new(e.class, e.message))?;
            let req = match args[1].as_str() {
                "reverse" => {
                    let geo: serde_json::Value = match py_json::parse_argv_text(&args[2]) {
                        Ok(v) => v,
                        Err(err) => return Err(DomainError::new("ValueError", format!("invalid geo input json: {}", py_json::decode_error_text(&err, &args[2])))),
                    };
                    // geo_location['lat'] / ['lng'] — the CPython subscript table.
                    let lat = py_dict_get_required(&geo, "lat")?;
                    let lng = py_dict_get_required(&geo, "lng")?;
                    oxidized_hercules::core::extra_tools::geo_tools::sdk_reverse_request(provider, lat, lng, &api_key)
                        .map_err(|e| DomainError::new(e.class, e.message))?
                }
                "forward" => {
                    oxidized_hercules::core::extra_tools::geo_tools::sdk_forward_request(provider, &args[2], &api_key)
                        .map_err(|e| DomainError::new(e.class, e.message))?
                }
                other => {
                    return Err(DomainError::new(
                        "ValueError",
                        format!("unknown direction {}", utils::model_utils::python_repr_str(other)),
                    ))
                }
            };
            let mut req_obj = serde_json::Map::new();
            req_obj.insert("url".to_string(), serde_json::Value::String(req.url));
            req_obj.insert("params".to_string(), req.params);
            Ok(vec![json_compact(&serde_json::Value::Object(req_obj))?])
        })(),
        "geo-response-filter" => (|| -> CmdResult {
            if args.len() < 3 {
                die_usage("geo-response-filter <provider> <direction> <body-json> [hint|-]");
            }
            let provider = &args[0];
            oxidized_hercules::core::extra_tools::geo_tools::sdk_validate_provider(provider)
                .map_err(|e| DomainError::new(e.class, e.message))?;
            let body: serde_json::Value = match py_json::parse_argv_text(&args[2]) {
                Ok(v) => v,
                Err(err) => return Err(DomainError::new("ValueError", format!("invalid geo body json: {}", py_json::decode_error_text(&err, &args[2])))),
            };
            let hint = if args.len() > 3 && args[3] != "-" { Some(args[3].as_str()) } else { None };
            match args[1].as_str() {
                "reverse" => match oxidized_hercules::core::extra_tools::geo_tools::sdk_filter_reverse(provider, &body, hint) {
                    Ok(Some(addr)) => match addr {
                        serde_json::Value::String(s) => Ok(vec![s]),
                        raw => {
                            eprint!(
                                "Traceback (most recent call last):\n  \
File \"testzeus_hercules/cli.py\", line 1492, in <module>\n    \
main()\n    ~~~~^^\n  \
File \"testzeus_hercules/cli.py\", line 1487, in main\n    \
out.write(format_line(line) + \"\\n\")\n              ~~~~~~~~~~~^^^^^^\nAttributeError: '{}' object has no attribute 'replace'\n",
                                oxidized_hercules::core::extra_tools::geo_tools::py_type_name(&raw)
                            );
                            std::process::exit(1);
                        }
                    },
                    Ok(None) => Ok(vec!["null".to_string()]),
                    Err(e) => Err(DomainError::new(e.class, e.message)),
                },
                "forward" => match oxidized_hercules::core::extra_tools::geo_tools::sdk_filter_forward(provider, &body, hint) {
                    Ok(v) => Ok(vec![json_compact(&v)?]),
                    Err(e) => Err(DomainError::new(e.class, e.message)),
                },
                other => Err(DomainError::new(
                    "ValueError",
                    format!("unknown direction {}", utils::model_utils::python_repr_str(other)),
                )),
            }
        })(),
        "geo-current-no-geo" => (|| -> CmdResult {
            if args.len() < 2 {
                die_usage("geo-current-no-geo <provider> <api-key>");
            }
            let mut keys = serde_json::Map::new();
            keys.insert("GEO_PROVIDER".to_string(), serde_json::Value::String(args[0].clone()));
            keys.insert("GEO_API_KEY".to_string(), serde_json::Value::String(args[1].clone()));
            oxidized_hercules::config::set_global_conf_keys(&keys).map_err(cerr)?;
            Ok(vec![json_compact(&oxidized_hercules::core::extra_tools::geo_tools::get_current_geo_location_offline())?])
        })(),
        "geo-missing-conf" => (|| -> CmdResult {
            // With GEO_PROVIDER/GEO_API_KEY unset, return the missing-config error dict.
            Ok(vec![json_compact(&oxidized_hercules::core::extra_tools::geo_tools::get_current_geo_location_offline())?])
        })(),
        "geo-set-success" => (|| -> CmdResult {
            if args.len() < 5 {
                die_usage("geo-set-success <provider> <api-key> <address> <lat-json> <lng-json>");
            }
            let mut keys = serde_json::Map::new();
            keys.insert("GEO_PROVIDER".to_string(), serde_json::Value::String(args[0].clone()));
            keys.insert("GEO_API_KEY".to_string(), serde_json::Value::String(args[1].clone()));
            oxidized_hercules::config::set_global_conf_keys(&keys).map_err(cerr)?;
            let lat: serde_json::Value = match py_json::parse_argv_text(&args[3]) {
                Ok(v) => v,
                Err(err) => return Err(DomainError::new("ValueError", format!("invalid lat json: {}", py_json::decode_error_text(&err, &args[3])))),
            };
            let lng: serde_json::Value = match py_json::parse_argv_text(&args[4]) {
                Ok(v) => v,
                Err(err) => return Err(DomainError::new("ValueError", format!("invalid lng json: {}", py_json::decode_error_text(&err, &args[4])))),
            };
            let mut geo_map = serde_json::Map::new();
            geo_map.insert("lat".to_string(), lat);
            geo_map.insert("lng".to_string(), lng);
            let geo = serde_json::Value::Object(geo_map);
            let latitude = match oxidized_hercules::core::extra_tools::geo_tools::py_float_of(&geo["lat"]) {
                Ok(f) => f,
                Err(e) => return Ok(vec![json_compact(&serde_json::json!({"error": e.message}))?]),
            };
            let longitude = match oxidized_hercules::core::extra_tools::geo_tools::py_float_of(&geo["lng"]) {
                Ok(f) => f,
                Err(e) => return Ok(vec![json_compact(&serde_json::json!({"error": e.message}))?]),
            };
            Ok(vec![format!(
                "Set browser geolocation to '{}' (lat={}, lng={}).",
                args[2],
                oxidized_hercules::utils::py_json::py_repr_f64(latitude),
                oxidized_hercules::utils::py_json::py_repr_f64(longitude)
            )])
        })(),
        "geo-set-nolatlng" => (|| -> CmdResult {
            if args.len() < 3 {
                die_usage("geo-set-nolatlng <provider> <api-key> <address>");
            }
            let mut keys = serde_json::Map::new();
            keys.insert("GEO_PROVIDER".to_string(), serde_json::Value::String(args[0].clone()));
            keys.insert("GEO_API_KEY".to_string(), serde_json::Value::String(args[1].clone()));
            oxidized_hercules::config::set_global_conf_keys(&keys).map_err(cerr)?;
            Ok(vec![json_compact(&serde_json::json!({
                "error": format!("Could not find lat/lng for address: '{}'", args[2])
            }))?])
        })(),
        "pdf-extract-offline" => (|| -> CmdResult {
            let url = need1(args, "pdf-extract-offline <url>");
            Ok(vec![oxidized_hercules::core::extra_tools::pdf_text_extractor::extract_text_offline(url)])
        })(),
        "pdf-size-cap" => (|| -> CmdResult {
            let raw = need1(args, "pdf-size-cap <bytes>");
            let big = match oxidized_hercules::orchestrator::scheduler::python_int_from_str_checked(raw) {
                Ok(big) => big,
                Err(err) => return Err(DomainError::new(err.class(), err.message())),
            };
            // `if bytes_written > MAX_DOWNLOAD_BYTES:` (strict `>`).
            let over = if big.is_negative() {
                false
            } else if big.to_i64().map(|v| v > oxidized_hercules::core::extra_tools::pdf_text_extractor::MAX_DOWNLOAD_BYTES as i64).unwrap_or(true) {
                true
            } else {
                false
            };
            if over {
                return Err(DomainError::new(
                    "ValueError",
                    format!(
                        "Downloaded PDF exceeds the maximum supported size of {} bytes.",
                        oxidized_hercules::core::extra_tools::pdf_text_extractor::MAX_DOWNLOAD_BYTES
                    ),
                ));
            }
            Ok(vec!["ok".to_string()])
        })(),
        "pdf-text-assembly" => (|| -> CmdResult {
            let raw = need1(args, "pdf-text-assembly <elements-json>");
            let elements: serde_json::Value = match py_json::parse_argv_text(raw) {
                Ok(v) => v,
                Err(err) => return Err(DomainError::new("ValueError", format!("invalid elements json: {}", py_json::decode_error_text(&err, raw)))),
            };
            let list = match elements {
                serde_json::Value::Array(items) => items,
                other => {
                    return Err(DomainError::new(
                        "TypeError",
                        format!("'{}' object is not iterable", py_type_name(&other)),
                    ))
                }
            };
            // `str(e) for e in elements` — strings verbatim, everything else
            // via repr (str == repr for non-str types).
            let elems: Vec<String> = list
                .iter()
                .map(|v| match v {
                    serde_json::Value::String(s) => s.clone(),
                    other => utils::model_utils::python_repr(other),
                })
                .collect();
            Ok(vec![oxidized_hercules::core::extra_tools::pdf_text_extractor::extract_text_assembly(&elems)])
        })(),
        "pdf-cleanup" => (|| -> CmdResult {
            if args.is_empty() {
                die_usage("pdf-cleanup <seed-json|-> <name> [name...]");
            }
            let base = format!("{}/cleanup", scratch_files_base());
            pdf_cleanup_seed(&args[0])?;
            let paths: Vec<String> = args[1..]
                .iter()
                .map(|p| {
                    if p.starts_with('/') {
                        p.clone()
                    } else {
                        mem_py_join(&base, p)
                    }
                })
                .collect();
            let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
            oxidized_hercules::core::extra_tools::pdf_text_extractor::cleanup_temp_files(&refs);
            Ok(vec!["ok".to_string()])
        })(),
        "cap-build" => (|| -> CmdResult {
            if args.len() < 2 {
                die_usage("cap-build <platform> <json-opts>");
            }
            let opts: serde_json::Value = match py_json::parse_argv_text(&args[1]) {
                Ok(v) => v,
                Err(err) => return Err(DomainError::new("ValueError", format!("invalid capabilities opts json: {}", py_json::decode_error_text(&err, &args[1])))),
            };
            let obj = match opts {
                serde_json::Value::Object(m) => m,
                _ => return Err(DomainError::new("TypeError", "opts must be an object")),
            };
            let device_name = match obj.get("device_name") {
                Some(v) => v.clone(),
                None => return Err(DomainError::new("TypeError", "device_name is required")),
            };
            let extra = match obj.get("extra") {
                None | Some(serde_json::Value::Null) => None,
                Some(serde_json::Value::Object(m)) => Some(m.clone()),
                Some(_) => return Err(DomainError::new("TypeError", "extra must be an object")),
            };
            let caps = oxidized_hercules::core::mobile::capabilities::build_capabilities_for(
                &args[0],
                &device_name,
                obj.get("automation_name"),
                obj.get("app"),
                obj.get("platform_version"),
                obj.get("udid"),
                extra.as_ref(),
            );
            Ok(vec![py_json::dump(&serde_json::Value::Object(caps))])
        })(),
        "keymap-android" => (|| -> CmdResult {
            let name = need1(args, "keymap-android <name>");
            match oxidized_hercules::core::mobile::keymaps::android_keycode(name) {
                Ok(code) => Ok(vec![code.to_string()]),
                Err(e) => Err(DomainError::new(e.class, e.message)),
            }
        })(),
        "keymap-hardware" => (|| -> CmdResult {
            let name = need1(args, "keymap-hardware <name>");
            match oxidized_hercules::core::mobile::keymaps::android_hardware_keycode(name) {
                Ok(code) => Ok(vec![code.to_string()]),
                Err(e) => Err(DomainError::new(e.class, e.message)),
            }
        })(),
        "keymap-ios" => (|| -> CmdResult {
            let name = need1(args, "keymap-ios <name>");
            match oxidized_hercules::core::mobile::keymaps::ios_unicode_key(name) {
                Ok(ch) => Ok(vec![ch]),
                Err(e) => Err(DomainError::new(e.class, e.message)),
            }
        })(),
        "keymap-meta" => (|| -> CmdResult {
            let raw = need1(args, "keymap-meta <codes-csv>");
            let mut codes: Vec<py_json::big::Big> = Vec::new();
            if !raw.is_empty() {
                for tok in raw.split(',') {
                    match oxidized_hercules::orchestrator::scheduler::python_int_from_str_checked(tok) {
                        Ok(big) => codes.push(big),
                        Err(err) => return Err(DomainError::new(err.class(), err.message())),
                    }
                }
            }
            match oxidized_hercules::core::mobile::keymaps::android_metastate(&codes) {
                Ok(state) => Ok(vec![state.to_string()]),
                Err(e) => Err(DomainError::new(e.class, e.message)),
            }
        })(),
        "keymap-char" => (|| -> CmdResult {
            let arg = need1(args, "keymap-char <char>");
            match oxidized_hercules::core::mobile::keymaps::single_char_keycode(arg) {
                Ok(code) => Ok(vec![code.to_string()]),
                Err(e) => Err(DomainError::new(e.class, e.message)),
            }
        })(),
        "keyseq-expand" => (|| -> CmdResult {
            let seq = need1(args, "keyseq-expand <seq>");
            let expanded = match oxidized_hercules::core::mobile::keymaps::expand_key_sequence(seq) {
                Ok(v) => v,
                Err(e) => return Err(DomainError::new(e.class, e.message)),
            };
            let arr: Vec<serde_json::Value> = expanded
                .into_iter()
                .map(|(mods, code)| {
                    serde_json::Value::Array(vec![
                        serde_json::Value::Array(mods.into_iter().map(serde_json::Value::from).collect()),
                        serde_json::Value::from(code),
                    ])
                })
                .collect();
            Ok(vec![py_json::dump(&serde_json::Value::Array(arr))])
        })(),
        "keymap-table" => (|| -> CmdResult {
            let which = need1(args, "keymap-table <which>");
            use oxidized_hercules::core::mobile::keymaps as km;
            let table: serde_json::Map<String, serde_json::Value> = match which {
                "android" => km::ANDROID_KEYCODES.iter().map(|(k, v)| (k.to_string(), serde_json::Value::from(*v))).collect(),
                "hardware" => km::ANDROID_HARDWARE_KEYCODES.iter().map(|(k, v)| (k.to_string(), serde_json::Value::from(*v))).collect(),
                "modifiers" => km::ANDROID_MODIFIER_KEYCODES.iter().map(|(k, v)| (k.to_string(), serde_json::Value::from(*v))).collect(),
                // int dict keys stringify through jdump ("113": 12288, …).
                "metastates" => km::ANDROID_MODIFIER_METASTATES.iter().map(|(k, v)| (k.to_string(), serde_json::Value::from(*v))).collect(),
                "ios" => km::IOS_UNICODE_KEYS.iter().map(|(k, v)| (k.to_string(), serde_json::Value::String(v.to_string()))).collect(),
                other => {
                    return Err(DomainError::new(
                        "ValueError",
                        format!("unknown kind {}", utils::model_utils::python_repr_str(other)),
                    ))
                }
            };
            Ok(vec![py_json::dump(&serde_json::Value::Object(table))])
        })(),
        "mobile-setting" => (|| -> CmdResult {
            if args.is_empty() {
                die_usage("mobile-setting <getter> [env...]");
            }
            if !is_mobile_getter(&args[0]) {
                return Err(DomainError::new(
                    "ValueError",
                    format!("unknown getter {}", utils::model_utils::python_repr_str(&args[0])),
                ));
            }
            mobile_apply_env(&args[1..])?;
            mobile_getter_value(&args[0])
        })(),
        "mobile-setting-keys" => (|| -> CmdResult {
            if args.len() < 2 {
                die_usage("mobile-setting-keys <keys-json> <getter> [env...]");
            }
            if !is_mobile_getter(&args[1]) {
                return Err(DomainError::new(
                    "ValueError",
                    format!("unknown getter {}", utils::model_utils::python_repr_str(&args[1])),
                ));
            }
            let keys: serde_json::Value = match py_json::parse_argv_text(&args[0]) {
                Ok(v) => v,
                Err(err) => return Err(DomainError::new("ValueError", format!("invalid keys json: {}", py_json::decode_error_text(&err, &args[0])))),
            };
            let dict = match keys {
                serde_json::Value::Object(m) => m,
                _ => return Err(DomainError::new("TypeError", "keys must be an object")),
            };
            mobile_scrub_env();
            if let Err(e) = oxidized_hercules::config::set_global_conf_keys(&dict) {
                return Err(DomainError::new(e.class(), e.message().to_string()));
            }
            mobile_apply_env(&args[2..])?;
            mobile_getter_value(&args[1])
        })(),
        "mobile-validate" => (|| -> CmdResult {
            mobile_apply_env(args)?;
            let problems = oxidized_hercules::core::mobile::settings::validate_mobile_settings();
            let arr: Vec<serde_json::Value> = problems.into_iter().map(serde_json::Value::String).collect();
            Ok(vec![py_json::dump(&serde_json::Value::Array(arr))])
        })(),
        "mobile-reconcile" => (|| -> CmdResult {
            if args.is_empty() {
                die_usage("mobile-reconcile <caps-json> [env...]");
            }
            let caps: serde_json::Value = match py_json::parse_argv_text(&args[0]) {
                Ok(v) => v,
                Err(err) => return Err(DomainError::new("ValueError", format!("invalid caps json: {}", py_json::decode_error_text(&err, &args[0])))),
            };
            let dict = match caps {
                serde_json::Value::Object(m) => m,
                _ => return Err(DomainError::new("TypeError", "caps must be an object")),
            };
            mobile_apply_env(&args[1..])?;
            let out = oxidized_hercules::core::mobile::settings::reconcile_platform_name(&dict);
            Ok(vec![py_json::dump(&serde_json::Value::Object(out))])
        })(),
        "mobile-warnings" => (|| -> CmdResult {
            if args.is_empty() {
                die_usage("mobile-warnings <scenario> [env...]");
            }
            let scenario = args[0].as_str();
            if !matches!(
                scenario,
                "device-os-invalid" | "port-invalid" | "url-noscheme" | "timeout-invalid"
                    | "session-timeout-invalid" | "url-default-port" | "warnplatform"
                    | "reconcile-conflict" | "caps-parse-error" | "caps-not-dict"
            ) {
                return Err(DomainError::new(
                    "ValueError",
                    format!("unknown scenario {}", utils::model_utils::python_repr_str(scenario)),
                ));
            }
            use oxidized_hercules::core::mobile::settings;
            mobile_apply_env(&args[1..])?;
            settings::begin_warning_capture();
            match scenario {
                "device-os-invalid" => {
                    let _ = settings::get_device_os();
                    let _ = settings::get_device_os();
                }
                "port-invalid" => {
                    let _ = settings::get_appium_server_port();
                    let _ = settings::get_appium_server_port();
                }
                "url-noscheme" | "url-default-port" => {
                    let _ = settings::get_appium_server_url();
                    let _ = settings::get_appium_server_url();
                }
                "timeout-invalid" => {
                    let _ = settings::get_command_timeout_seconds();
                    let _ = settings::get_command_timeout_seconds();
                }
                "session-timeout-invalid" => {
                    let _ = settings::get_session_start_timeout_seconds();
                    let _ = settings::get_session_start_timeout_seconds();
                }
                "warnplatform" => {
                    settings::warn_if_platform_name_set();
                    settings::warn_if_platform_name_set();
                }
                "reconcile-conflict" => {
                    let mut caps = serde_json::Map::new();
                    caps.insert("platformName".to_string(), serde_json::Value::String("iOS".to_string()));
                    let _ = settings::reconcile_platform_name(&caps);
                    let _ = settings::reconcile_platform_name(&caps);
                }
                "caps-parse-error" | "caps-not-dict" => {
                    let _ = settings::get_appium_capabilities();
                    let _ = settings::get_appium_capabilities();
                }
                _ => {}
            }
            let msgs: Vec<serde_json::Value> = settings::end_warning_capture()
                .into_iter()
                .map(serde_json::Value::String)
                .collect();
            Ok(vec![py_json::dump(&serde_json::Value::Array(msgs))])
        })(),
        "prompt-get" => (|| -> CmdResult {
            let name = need1(args, "prompt-get <name>");
            match oxidized_hercules::prompts::llm_prompt(name) {
                Some(value) => Ok(vec![value.to_string()]),
                // Upstream dict access raises KeyError whose str() wraps the
                // repr'd key (`KeyError: 'NOPE'`).
                None => Err(DomainError::new(
                    "KeyError",
                    utils::model_utils::python_repr_str(name),
                )),
            }
        })(),
        "prompt-table" => (|| -> CmdResult {
            // preserve_order keeps the upstream dict insertion order.
            let table: serde_json::Map<String, serde_json::Value> = oxidized_hercules::prompts::LLM_PROMPTS
                .iter()
                .map(|(k, v)| (k.to_string(), serde_json::Value::String(v.to_string())))
                .collect();
            Ok(vec![py_json::dump(&serde_json::Value::Object(table))])
        })(),
        "core-attr" => (|| -> CmdResult {
            let name = need1(args, "core-attr <name>");
            const CORE_EXPORTS: [&str; 7] = [
                "LLM_PROMPTS",
                "PlaywrightManager",
                "SimpleHercules",
                "agents",
                "final_reply_callback_user_proxy",
                "memory",
                "tools",
            ];
            if !CORE_EXPORTS.contains(&name) {
                // Byte-exact upstream message (core/__init__.py __getattr__):
                // f"module {__name__!r} has no attribute {name!r}".
                return Err(DomainError::new(
                    "AttributeError",
                    format!(
                        "module 'testzeus_hercules.core' has no attribute {}",
                        utils::model_utils::python_repr_str(name)
                    ),
                ));
            }
            match name {
                "LLM_PROMPTS" => Ok(vec![format!(
                    "dict:{}",
                    oxidized_hercules::prompts::LLM_PROMPTS.len()
                )]),
                "PlaywrightManager" => Ok(vec!["class:PlaywrightManager".to_string()]),
                "final_reply_callback_user_proxy" => Ok(vec!["callable".to_string()]),
                "SimpleHercules" => Err(DomainError::new(
                    "ModuleNotFoundError",
                    "No module named 'nest_asyncio'",
                )),
                // Remaining whitelist entries are the lazy submodule exports.
                _ => Ok(vec![format!("module:{name}")]),
            }
        })(),
        // ---- core/mobile/prompts.py ------------------------------------------
        "mprompt-get" => (|| -> CmdResult {
            if args.is_empty() {
                die_usage("mprompt-get <name> [env...]");
            }
            use oxidized_hercules::core::mobile::prompts as mp;
            if !matches!(
                args[0].as_str(),
                "MOBILE_HELPER_CAPABILITY_LINE"
                    | "MOBILE_NAV_SYSTEM_PROMPT"
                    | "MOBILE_UI_ASSERTION_GUIDANCE"
                    | "get_mobile_nav_system_prompt"
            ) {
                return Err(DomainError::new(
                    "ValueError",
                    format!(
                        "unknown mobile prompt name {}",
                        utils::model_utils::python_repr_str(&args[0])
                    ),
                ));
            }
            mobile_apply_env(&args[1..])?;
            let value = match args[0].as_str() {
                "MOBILE_HELPER_CAPABILITY_LINE" => mp::MOBILE_HELPER_CAPABILITY_LINE.to_string(),
                "MOBILE_NAV_SYSTEM_PROMPT" => mp::MOBILE_NAV_SYSTEM_PROMPT.to_string(),
                "MOBILE_UI_ASSERTION_GUIDANCE" => mp::MOBILE_UI_ASSERTION_GUIDANCE.to_string(),
                _ => mp::get_mobile_nav_system_prompt(),
            };
            Ok(vec![value])
        })(),
        "mprompt-table" => (|| -> CmdResult {
            use oxidized_hercules::core::mobile::prompts as mp;
            let mut table = serde_json::Map::new();
            table.insert(
                "MOBILE_HELPER_CAPABILITY_LINE".to_string(),
                serde_json::Value::String(mp::MOBILE_HELPER_CAPABILITY_LINE.to_string()),
            );
            table.insert(
                "MOBILE_NAV_SYSTEM_PROMPT".to_string(),
                serde_json::Value::String(mp::MOBILE_NAV_SYSTEM_PROMPT.to_string()),
            );
            table.insert(
                "MOBILE_UI_ASSERTION_GUIDANCE".to_string(),
                serde_json::Value::String(mp::MOBILE_UI_ASSERTION_GUIDANCE.to_string()),
            );
            Ok(vec![py_json::dump(&serde_json::Value::Object(table))])
        })(),
        "core-init-check" => (|| -> CmdResult {
            if args.is_empty() {
                die_usage("core-init-check <scenario> [mode] [env...]");
            }
            let scenario = args[0].as_str();
            if !matches!(scenario, "gate" | "spec") {
                return Err(DomainError::new(
                    "ValueError",
                    format!(
                        "unknown scenario {}",
                        utils::model_utils::python_repr_str(scenario)
                    ),
                ));
            }
            let mode = args.get(1).map(|s| s.as_str()).unwrap_or("present");
            if !matches!(mode, "present" | "absent" | "spec-none" | "nomodule-spec") {
                return Err(DomainError::new(
                    "ValueError",
                    format!("unknown mode {}", utils::model_utils::python_repr_str(mode)),
                ));
            }
            let envs: &[String] = if args.len() > 2 { &args[2..] } else { &[] };
            mobile_apply_env(envs)?;
            let appium_importable = mode == "present";
            if scenario == "spec" {
                return match mode {
                    "present" => Ok(vec!["ModuleSpec".to_string()]),
                    "absent" => Ok(vec!["None".to_string()]),
                    // Both invalid-module modes raise ValueError ("appium.__spec__ is None").
                    _ => Err(DomainError::new("ValueError", "appium.__spec__ is None")),
                };
            }
            let device_manager = oxidized_hercules::core::mobile::settings::get_device_manager();
            let mobile_enabled = device_manager == "appium" && appium_importable;
            let mut out = serde_json::Map::new();
            out.insert(
                "device_manager".to_string(),
                serde_json::Value::String(device_manager),
            );
            out.insert(
                "appium_importable".to_string(),
                serde_json::Value::Bool(appium_importable),
            );
            out.insert(
                "mobile_enabled".to_string(),
                serde_json::Value::Bool(mobile_enabled),
            );
            Ok(vec![py_json::dump(&serde_json::Value::Object(out))])
        })(),
        "browser-shot" => (|| -> CmdResult {
            if args.is_empty() {
                die_usage("browser-shot <title> <stream> [ts]");
            }
            let title = &args[0];
            let stream = args.get(1).map(|s| s.as_str()).unwrap_or("none");
            let ts = mobile_extra_ts_arg(args.get(2).map(String::as_str))?;
            mobile_extra_apply_envs(&[])?;
            use oxidized_hercules::core::extra_tools::browser_assist_tools as bat;
            let mut source = match stream {
                "none" => bat::OfflineScreens { stream: None },
                "png" => bat::OfflineScreens { stream: Some(mobile_extra_png_fixture()) },
                other => {
                    return Err(DomainError::new(
                        "ValueError",
                        format!("unknown stream {}", utils::model_utils::python_repr_str(other)),
                    ))
                }
            };
            let out = bat::take_browser_screenshot(title, ts, &mut source);
            match out {
                bat::ToolOutput::Raise(class, message) => Err(DomainError::new(class, message)),
                rendered => Ok(vec![rendered.render()]),
            }
        })(),
        "browser-capture" => (|| -> CmdResult {
            let stream = args.get(0).map(|s| s.as_str()).unwrap_or("none");
            mobile_extra_apply_envs(&[])?;
            use oxidized_hercules::core::extra_tools::browser_assist_tools as bat;
            let mut source = match stream {
                "none" => bat::OfflineScreens { stream: None },
                "png" => bat::OfflineScreens { stream: Some(mobile_extra_png_fixture()) },
                other => {
                    return Err(DomainError::new(
                        "ValueError",
                        format!("unknown stream {}", utils::model_utils::python_repr_str(other)),
                    ))
                }
            };
            let cwd_base = format!(
                "{}/herc_log_{}",
                std::env::temp_dir().display(),
                std::process::id()
            );
            let out = bat::capture_the_screen(&cwd_base, &mut source);
            match out {
                bat::ToolOutput::Raise(class, message) => Err(DomainError::new(class, message)),
                rendered => Ok(vec![rendered.render()]),
            }
        })(),
        "drag-drop" => (|| -> CmdResult {
            if args.len() < 3 {
                die_usage("drag-drop <source> <target> <scenario> [wait]");
            }
            let source = &args[0];
            let target = &args[1];
            let scenario = args[2].as_str();
            let wait = match args.get(3) {
                Some(raw) => mobile_extra_py_float(raw)?,
                None => 0.0,
            };
            mobile_extra_apply_envs(&[])?;
            use oxidized_hercules::core::extra_tools::drag_and_drop_tool as dd;
            let src_box = dd::ElementBox { x: 1.0, y: 2.0, width: 3.0, height: 4.0 };
            let tgt_box = dd::ElementBox { x: 10.0, y: 20.0, width: 30.0, height: 40.0 };
            let (source_el, page_target, page_present) = match scenario {
                "page_none" => (None, Err("timed out".to_string()), false),
                "no_source" => (
                    None,
                    Ok(dd::DragElement { bounding_box: Some(tgt_box) }),
                    true,
                ),
                "no_target" => (
                    Some(dd::DragElement { bounding_box: Some(src_box) }),
                    Err("timed out".to_string()),
                    true,
                ),
                "nobox" => (
                    Some(dd::DragElement { bounding_box: None }),
                    Ok(dd::DragElement { bounding_box: None }),
                    true,
                ),
                "ok" => (
                    Some(dd::DragElement { bounding_box: Some(src_box) }),
                    Ok(dd::DragElement { bounding_box: Some(tgt_box) }),
                    true,
                ),
                other => {
                    return Err(DomainError::new(
                        "ValueError",
                        format!("unknown scenario {}", utils::model_utils::python_repr_str(other)),
                    ))
                }
            };
            let mut pg = dd::OfflineDragPage { trace: dd::DragTrace::default(), target: page_target };
            let delay = {
                let conf = oxidized_hercules::config::get_global_conf();
                let guard = conf.lock().unwrap_or_else(|p| p.into_inner());
                guard.get_delay_time().unwrap_or(0.0)
            };
            let page_arg = if page_present { Some(&mut pg as &mut dyn dd::DragPage) } else { None };
            match dd::drag_and_drop(source, target, wait, delay, source_el, page_arg) {
                Ok(msg) => {
                    let trace = dd::trace_value(&pg.trace);
                    Ok(vec![msg, format!("trace={}", py_json::dump(&trace))])
                }
                Err(()) => Err(DomainError::new("ValueError", dd::NO_ACTIVE_PAGE_MSG)),
            }
        })(),
        "visual-compare" => (|| -> CmdResult {
            if args.len() < 4 {
                die_usage("visual-compare <ref> <stream> <agent> <title> [ts]");
            }
            let ref_kind = args[0].as_str();
            let stream_kind = args[1].as_str();
            let agent_kind = args[2].as_str();
            let title = &args[3];
            let ts = mobile_extra_ts_arg(args.get(4).map(String::as_str))?;
            mobile_extra_apply_envs(&[])?;
            use oxidized_hercules::core::extra_tools::visual_skill as vs;
            let reference = match ref_kind {
                "ref" => {
                    let _ = std::fs::write(DEFAULT_EXTRA_REF_PATH, mobile_extra_png_fixture());
                    DEFAULT_EXTRA_REF_PATH.to_string()
                }
                "none" => "/nonexistent/ref.png".to_string(),
                other => {
                    return Err(DomainError::new(
                        "ValueError",
                        format!("unknown ref {}", utils::model_utils::python_repr_str(other)),
                    ))
                }
            };
            let mut screens = match stream_kind {
                "none" => oxidized_hercules::core::extra_tools::browser_assist_tools::OfflineScreens { stream: None },
                "png" => oxidized_hercules::core::extra_tools::browser_assist_tools::OfflineScreens {
                    stream: Some(mobile_extra_png_fixture()),
                },
                other => {
                    return Err(DomainError::new(
                        "ValueError",
                        format!("unknown stream {}", utils::model_utils::python_repr_str(other)),
                    ))
                }
            };
            let (mut factory, prompt_cell) = mobile_extra_visual_factory(agent_kind, vs::COMPARE_AGENT_CONTENT)?;
            let out = vs::compare_visual_screenshot(&reference, title, ts, &mut screens, factory.as_mut());
            mobile_extra_visual_output(out, "visual_comparisons", title, ts, Some(&prompt_cell))
        })(),
        "visual-validate" => (|| -> CmdResult {
            if args.len() < 3 {
                die_usage("visual-validate <stream> <agent> <title> [desc] [ts]");
            }
            let stream_kind = args[0].as_str();
            let agent_kind = args[1].as_str();
            let title = &args[2];
            let desc = args.get(3).cloned().unwrap_or_else(|| "Login button and search bar".to_string());
            let ts = mobile_extra_ts_arg(args.get(4).map(String::as_str))?;
            mobile_extra_apply_envs(&[])?;
            use oxidized_hercules::core::extra_tools::visual_skill as vs;
            let mut screens = match stream_kind {
                "none" => oxidized_hercules::core::extra_tools::browser_assist_tools::OfflineScreens { stream: None },
                "png" => oxidized_hercules::core::extra_tools::browser_assist_tools::OfflineScreens {
                    stream: Some(mobile_extra_png_fixture()),
                },
                other => {
                    return Err(DomainError::new(
                        "ValueError",
                        format!("unknown stream {}", utils::model_utils::python_repr_str(other)),
                    ))
                }
            };
            let (mut factory, prompt_cell) = mobile_extra_visual_factory(agent_kind, vs::VALIDATE_AGENT_CONTENT)?;
            let out = vs::validate_visual_feature(&desc, title, ts, &mut screens, factory.as_mut());
            mobile_extra_visual_output(out, "visual_validations", title, ts, Some(&prompt_cell))
        })(),
        "mobile-tool" => (|| -> CmdResult {
            if args.len() < 2 {
                die_usage("mobile-tool <tool> <args-json> [env...]");
            }
            let tool = args[0].as_str();
            let kwargs_raw = &args[1];
            mobile_extra_apply_envs(&args[2..].to_vec())?;
            if !oxidized_hercules::core::mobile::tools::MOBILE_TOOLS.contains(&tool) {
                return Err(DomainError::new(
                    "ValueError",
                    format!("unknown tool {}", utils::model_utils::python_repr_str(tool)),
                ));
            }
            let kwargs: serde_json::Value = match py_json::parse_argv_text(kwargs_raw) {
                Ok(v) => v,
                Err(err) => return Err(DomainError::new("ValueError", format!("invalid args json: {}", py_json::decode_error_text(&err, kwargs_raw)))),
            };
            let dict = match kwargs {
                serde_json::Value::Object(m) => m,
                _ => return Err(DomainError::new("TypeError", "args must be an object")),
            };
            let mut mgr = oxidized_hercules::core::mobile::appium_manager::AppiumManager::new(
                Some(&mobile_extra_default_test_id()),
                1234567890,
            );
            Ok(vec![mobile_extra_mobile_op(&mut mgr, tool, &dict)?])
        })(),
        "mobile-coerce" => (|| -> CmdResult {
            if args.len() < 3 {
                die_usage("mobile-coerce <to_int|to_non_negative|check_identifier> <name> <value-json>");
            }
            let which = args[0].as_str();
            let name = &args[1];
            let value_raw = &args[2];
            let value: serde_json::Value = match py_json::parse_argv_text(value_raw) {
                Ok(v) => v,
                Err(err) => return Err(DomainError::new("ValueError", format!("invalid value json: {}", py_json::decode_error_text(&err, value_raw)))),
            };
            use oxidized_hercules::core::mobile::tools::{check_identifier, to_int, to_non_negative, CoerceError};
            match which {
                "to_int" => match to_int(name, &value) {
                    Ok(v) => Ok(vec![v.to_string()]),
                    Err(CoerceError::Message(m)) => Ok(vec![m]),
                    Err(CoerceError::Raise(e)) => Err(DomainError::new(e.class, e.message)),
                },
                "to_non_negative" => match to_non_negative(name, &value) {
                    Ok(v) => Ok(vec![py_json::py_repr_f64(v)]),
                    Err(CoerceError::Message(m)) => Ok(vec![m]),
                    Err(CoerceError::Raise(e)) => Err(DomainError::new(e.class, e.message)),
                },
                "check_identifier" => Ok(vec![match check_identifier(&value) {
                    Some(msg) => msg,
                    None => "null".to_string(),
                }]),
                other => Err(DomainError::new(
                    "ValueError",
                    format!("unknown helper {}", utils::model_utils::python_repr_str(other)),
                )),
            }
        })(),
        "mobile-clean-error" => (|| -> CmdResult {
            let text = need1(args, "mobile-clean-error <text>");
            Ok(vec![oxidized_hercules::core::mobile::tools::clean_error_message(text, "Exception")])
        })(),
        "mobile-format-error" => (|| -> CmdResult {
            if args.len() < 2 {
                die_usage("mobile-format-error <action> <text>");
            }
            let err = oxidized_hercules::core::mobile::appium_manager::MobileError::new("Exception", args[1].clone());
            Ok(vec![oxidized_hercules::core::mobile::tools::format_error(&args[0], &err)])
        })(),
        "mobile-coords" => (|| -> CmdResult {
            if args.len() < 3 {
                die_usage("mobile-coords <w> <h> <coords-json>");
            }
            let w = mobile_extra_ts_arg(Some(args[0].as_str()))?;
            let h = mobile_extra_ts_arg(Some(args[1].as_str()))?;
            let coords_raw = &args[2];
            let coords: serde_json::Value = match py_json::parse_argv_text(coords_raw) {
                Ok(v) => v,
                Err(err) => return Err(DomainError::new("ValueError", format!("invalid coords json: {}", py_json::decode_error_text(&err, coords_raw)))),
            };
            let dict = match coords {
                serde_json::Value::Object(m) => m,
                _ => return Err(DomainError::new("TypeError", "coords must be an object")),
            };
            match oxidized_hercules::core::mobile::tools::validate_coordinates((w, h), &dict) {
                Some(msg) => Ok(vec![msg]),
                None => Ok(vec!["ok".to_string()]),
            }
        })(),
        "mobile-session" => (|| -> CmdResult {
            if args.is_empty() {
                die_usage("mobile-session <ops-json> [env...]");
            }
            let ops_raw = &args[0];
            mobile_extra_apply_envs(&args[1..].to_vec())?;
            let ops: serde_json::Value = match py_json::parse_argv_text(ops_raw) {
                Ok(v) => v,
                Err(err) => return Err(DomainError::new("ValueError", format!("invalid ops json: {}", py_json::decode_error_text(&err, ops_raw)))),
            };
            let list = match ops {
                serde_json::Value::Array(items) => items,
                _ => return Err(DomainError::new("TypeError", "ops must be an array")),
            };
            let mut mgr = mobile_extra_session_manager("sess-42");
            let calls: Vec<serde_json::Value> = {
                // The factory-owned driver is the trace recorder; after the
                // session is adopted the manager owns it, so keep a live
                // handle via the driver trait object stored in the manager.
                Vec::new()
            };
            let _ = calls;
            let mut lines: Vec<String> = Vec::new();
            for op in &list {
                let dict = match op {
                    serde_json::Value::Object(m) => m,
                    _ => return Err(DomainError::new("TypeError", "each op must be an object")),
                };
                let tool = match dict.get("tool").and_then(serde_json::Value::as_str) {
                    Some(t) => t,
                    None => return Err(DomainError::new("TypeError", "each op must have a tool name")),
                };
                let kwargs = match dict.get("args") {
                    None | Some(serde_json::Value::Null) => serde_json::Map::new(),
                    Some(serde_json::Value::Object(m)) => m.clone(),
                    Some(_) => return Err(DomainError::new("TypeError", "op args must be an object")),
                };
                lines.push(mobile_extra_mobile_op(&mut mgr, tool, &kwargs)?);
            }
            let caps = py_json::dump(&serde_json::Value::Object(mgr.session_capabilities.clone()));
            let trace = mgr.driver_calls_value();
            lines.push(format!("caps={caps}"));
            lines.push(format!("trace={}", py_json::dump(&trace)));
            Ok(lines)
        })(),
        "appium-locators" => (|| -> CmdResult {
            if args.len() < 2 {
                die_usage("appium-locators <platform> <identifier>");
            }
            use oxidized_hercules::core::mobile::appium_manager::element_locators;
            let locs = element_locators(&args[1], &args[0]);
            let arr: Vec<serde_json::Value> = locs
                .into_iter()
                .map(|(s, sel)| serde_json::Value::Array(vec![serde_json::Value::String(s), serde_json::Value::String(sel)]))
                .collect();
            Ok(vec![py_json::dump(&serde_json::Value::Array(arr))])
        })(),
        "appium-tree" => (|| -> CmdResult {
            if args.len() < 2 {
                die_usage("appium-tree <platform> <fixture>");
            }
            use oxidized_hercules::core::mobile::appium_manager::{parse_accessibility_tree, render_screen_legend};
            let platform = &args[0];
            let source: Option<String> = match args[1].as_str() {
                "android" => Some(MOBILE_EXTRA_TREE_ANDROID.to_string()),
                "android_real" => Some(MOBILE_EXTRA_TREE_ANDROID_REAL.to_string()),
                "ios" => Some(MOBILE_EXTRA_TREE_IOS.to_string()),
                "ios_real" => Some(MOBILE_EXTRA_TREE_IOS_REAL.to_string()),
                "entities" => Some(MOBILE_EXTRA_TREE_ENTITIES.to_string()),
                "dtd" => Some("<!DOCTYPE foo [<!ENTITY x 'y'>]><hierarchy/>".to_string()),
                "mismatch" => Some("<hierarchy><node></other>".to_string()),
                "empty" => Some(String::new()),
                "toobig" => Some("x".repeat(oxidized_hercules::core::mobile::appium_manager::MAX_PAGE_SOURCE_CHARS + 1)),
                "none" => None,
                "hierempty" => Some("<hierarchy/>".to_string()),
                other => {
                    return Err(DomainError::new(
                        "ValueError",
                        format!("unknown fixture {}", utils::model_utils::python_repr_str(other)),
                    ))
                }
            };
            let tree = parse_accessibility_tree(source.as_deref(), platform);
            let legend = render_screen_legend(&tree);
            Ok(vec![py_json::dump(&tree), legend])
        })(),
        "appium-scroll-geom" => (|| -> CmdResult {
            if args.len() < 3 {
                die_usage("appium-scroll-geom <w> <h> <up|down> [percent]");
            }
            let w = mobile_extra_ts_arg(Some(args[0].as_str()))?;
            let h = mobile_extra_ts_arg(Some(args[1].as_str()))?;
            let direction = args[2].as_str();
            if !matches!(direction, "up" | "down") {
                return Err(DomainError::new(
                    "ValueError",
                    format!("unknown direction {}", utils::model_utils::python_repr_str(direction)),
                ));
            }
            let percent = match args.get(3) {
                Some(raw) => mobile_extra_py_float(raw)?,
                None => 0.4,
            };
            let (cx, sy, ex, ey, ms) =
                oxidized_hercules::core::mobile::appium_manager::scroll_geometry(w, h, direction, percent, 800);
            Ok(vec![py_json::dump(&serde_json::Value::Array(vec![
                serde_json::Value::from(cx),
                serde_json::Value::from(sy),
                serde_json::Value::from(ex),
                serde_json::Value::from(ey),
                serde_json::Value::from(ms),
            ]))])
        })(),
        "appium-keyhelper" => (|| -> CmdResult {
            let raw = need1(args, "appium-keyhelper <keycode>");
            let code = mobile_extra_ts_arg(Some(raw))?;
            use oxidized_hercules::core::mobile::appium_manager::{keycode_display_name, keycode_to_unicode_char};
            Ok(vec![py_json::dump(&serde_json::Value::Array(vec![
                serde_json::Value::String(keycode_display_name(code)),
                serde_json::Value::String(keycode_to_unicode_char(code)),
            ]))])
        })(),
        "appium-caps" => (|| -> CmdResult {
            mobile_extra_apply_envs(args)?;
            let caps = oxidized_hercules::core::mobile::appium_manager::build_default_capabilities();
            Ok(vec![py_json::dump(&serde_json::Value::Object(caps))])
        })(),
        "appium-session" => (|| -> CmdResult {
            if args.is_empty() {
                die_usage("appium-session <scenario> [env...]");
            }
            let scenario = args[0].as_str();
            mobile_extra_apply_envs(&args[1..].to_vec())?;
            use oxidized_hercules::core::mobile::appium_manager::FactoryMode;
            use oxidized_hercules::core::mobile::tools::start_mobile_session;
            let mut lines: Vec<String> = Vec::new();
            let mut mgr = if let Some(message) = scenario.strip_prefix("factory_error:") {
                let mut m = mobile_extra_session_manager("sess-42");
                m.factory_mode = Some(FactoryMode::Error("RuntimeError".to_string(), message.to_string()));
                m
            } else {
                match scenario {
                    "ok" | "reuse" | "invalid_settings" => mobile_extra_session_manager("sess-42"),
                    "no_session_id" => mobile_extra_session_manager(""),
                    "hang" => {
                        let mut m = mobile_extra_session_manager("sess-42");
                        m.factory_mode = Some(FactoryMode::Hang);
                        m
                    }
                    other => {
                        return Err(DomainError::new(
                            "ValueError",
                            format!("unknown scenario {}", utils::model_utils::python_repr_str(other)),
                        ))
                    }
                }
            };
            let runs = if scenario == "reuse" { 2 } else { 1 };
            for _ in 0..runs {
                lines.push(start_mobile_session(&mut mgr, true));
            }
            let caps = py_json::dump(&serde_json::Value::Object(mgr.session_capabilities.clone()));
            let trace = mgr.driver_calls_value();
            lines.push(format!("caps={caps}"));
            lines.push(format!("trace={}", py_json::dump(&trace)));
            Ok(lines)
        })(),
        "junit-flatten" => (|| -> CmdResult {
            if args.is_empty() {
                die_usage("junit-flatten <json> [sep]");
            }
            let sep = if args.len() > 1 { args[1].as_str() } else { "." };
            let v: serde_json::Value = match py_json::parse_argv_text(&args[0]) {
                Ok(v) => v,
                Err(err) => return Err(DomainError::new("ValueError", format!("invalid json: {}", py_json::decode_error_text(&err, &args[0])))),
            };
            match oxidized_hercules::utils::junit_helper::flatten_dict_checked(&v, "", sep) {
                Ok(pairs) => Ok(vec![json_compact(&oxidized_hercules::utils::junit_helper::flatten_pairs_to_object(pairs))?]),
                Err(e) => Err(DomainError::new(e.class(), e.message().to_string())),
            }
        })(),
        "junit-respath" => (|| -> CmdResult {
            if args.len() < 3 {
                die_usage("junit-respath <base> <feature> <scenario>");
            }
            Ok(vec![oxidized_hercules::utils::junit_helper::results_file_path(&args[0], &args[1], &args[2])])
        })(),
        "junit-addcase" => (|| -> CmdResult {
            if args.is_empty() {
                die_usage("junit-addcase <opts-json>");
            }
            let opts = junit_opts_json(&args[0])?;
            junit_strict_apply(&opts);
            let base = junit_tmp_base();
            let proofs_path = junit_ledger_prepare(&opts, &base)?;
            let json_data = opts.get("json_data").cloned().unwrap_or(serde_json::Value::Null);
            if !json_data.is_object() {
                return Err(DomainError::new("AttributeError", format!("'{}' object has no attribute 'get'", oxidized_hercules::intelligence::pycompat::py_type_name(&json_data))));
            }
            let ff_path = opts.get("feature_file_path").and_then(|v| v.as_str()).map(String::from);
            let pv_path = opts.get("proofs_video_path").and_then(|v| v.as_str()).map(String::from);
            let ps_path = opts.get("proofs_screenshot_path").and_then(|v| v.as_str()).map(String::from);
            let nl_path = opts.get("network_logs_path").and_then(|v| v.as_str()).map(String::from);
            let lg_path = opts.get("logs_path").and_then(|v| v.as_str()).map(String::from);
            let pt_path = opts.get("planner_thoughts_path").and_then(|v| v.as_str()).map(String::from);
            let pp_path = proofs_path.clone().or_else(|| opts.get("proofs_path").and_then(|v| v.as_str()).map(String::from));
            let out = junit_out_path(&opts, &base, "addcase_results.xml");
            let mut generator = oxidized_hercules::utils::junit_helper::JUnitXmlGenerator::new(
                opts.get("suite_name").and_then(|v| v.as_str()).unwrap_or(""),
                ff_path.as_deref(),
                Some(&out),
                pp_path.as_deref(),
                pv_path.as_deref(),
                ps_path.as_deref(),
                nl_path.as_deref(),
                lg_path.as_deref(),
                pt_path.as_deref(),
            );
            generator.add_test_case(
                opts.get("scenario").and_then(|v| v.as_str()).unwrap_or(""),
                opts.get("feature").and_then(|v| v.as_str()).unwrap_or(""),
                &json_data,
                &opts.get("execution_time").cloned().unwrap_or(serde_json::Value::Null),
                &opts.get("cost_metric").cloned().unwrap_or(serde_json::json!({})),
            );
            generator.write_xml(&out).map_err(|e| DomainError::new(e.class(), e.message().to_string()))?;
            junit_emit(&out)
        })(),
        "junit-buildxml" => (|| -> CmdResult {
            if args.is_empty() {
                die_usage("junit-buildxml <opts-json>");
            }
            let opts = junit_opts_json(&args[0])?;
            junit_strict_apply(&opts);
            let base = junit_tmp_base();
            let proofs_path = junit_ledger_prepare(&opts, &base)?;
            let ff_path = opts.get("feature_file_path").and_then(|v| v.as_str()).map(String::from);
            let of_path = opts.get("output_file_path").and_then(|v| v.as_str()).map(String::from);
            let pv_path = opts.get("proofs_video_path").and_then(|v| v.as_str()).map(String::from);
            let ps_path = opts.get("proofs_screenshot_path").and_then(|v| v.as_str()).map(String::from);
            let lg_path = opts.get("logs_path").and_then(|v| v.as_str()).map(String::from);
            let nl_path = opts.get("network_logs_path").and_then(|v| v.as_str()).map(String::from);
            let pt_path = opts.get("planner_thoughts_path").and_then(|v| v.as_str()).map(String::from);
            let pp_path = proofs_path.or_else(|| opts.get("proofs_path").and_then(|v| v.as_str()).map(String::from));
            let opts_struct = oxidized_hercules::utils::junit_helper::BuildJunitOpts {
                feature_file_path: ff_path.as_deref(),
                output_file_path: of_path.as_deref(),
                proofs_path: pp_path.as_deref(),
                proofs_video_path: pv_path.as_deref(),
                proofs_screenshot_path: ps_path.as_deref(),
                logs_path: lg_path.as_deref(),
                network_logs_path: nl_path.as_deref(),
                planner_thoughts_path: pt_path.as_deref(),
                junit_base_path: Some(&base),
            };
            let path = oxidized_hercules::utils::junit_helper::build_junit_xml(
                &opts.get("json_data").cloned().unwrap_or(serde_json::Value::Null),
                &opts.get("execution_time").cloned().unwrap_or(serde_json::Value::Null),
                &opts.get("cost_metric").cloned().unwrap_or(serde_json::json!({})),
                opts.get("feature").and_then(|v| v.as_str()).unwrap_or(""),
                opts.get("scenario").and_then(|v| v.as_str()).unwrap_or(""),
                &opts_struct,
            )
            .map_err(|e| DomainError::new(e.class(), e.message().to_string()))?;
            junit_emit(&path)
        })(),
        "junit-fallback" => (|| -> CmdResult {
            if args.len() < 4 {
                die_usage("junit-fallback <feature> <scenario> <errtype> <errmsg>");
            }
            let base = junit_tmp_base();
            let path = oxidized_hercules::utils::junit_helper::build_fallback_junit_xml(&args[0], &args[1], &args[2], &args[3], Some(&base))
                .map_err(|e| DomainError::new(e.class(), e.message().to_string()))?;
            junit_emit(&path)
        })(),
        "exit-code" => (|| -> CmdResult {
            let raw = need1(args, "exit-code <summaries-json>");
            let summaries: serde_json::Value = match py_json::parse_argv_text(raw) {
                Ok(v) => v,
                Err(err) => return Err(DomainError::new("ValueError", format!("invalid summaries json: {}", py_json::decode_error_text(&err, raw)))),
            };
            let code = utils::mcp_helpers::compute_exit_code(&summaries)
                .map_err(|e| DomainError::new(e.class(), e.message().to_string()))?;
            Ok(vec![code.to_string()])
        })(),
        "bundle-classify" => (|| -> CmdResult {
            let raw = need1(args, "bundle-classify <opts-json>");
            let opts: serde_json::Value = match py_json::parse_argv_text(raw) {
                Ok(v) => v,
                Err(err) => return Err(DomainError::new("ValueError", format!("invalid opts json: {}", py_json::decode_error_text(&err, raw)))),
            };
            let obj = match opts {
                serde_json::Value::Object(m) => m,
                _ => return Err(DomainError::new("TypeError", "opts must be an object")),
            };
            let bundle = match obj.get("bundle") {
                Some(serde_json::Value::String(s)) => s.clone(),
                _ => return Err(DomainError::new("TypeError", "bundle must be a string")),
            };
            let classification = match obj.get("classification") {
                None | Some(serde_json::Value::Null) => String::new(),
                Some(serde_json::Value::String(s)) => s.clone(),
                Some(_) => return Err(DomainError::new("TypeError", "classification must be a string")),
            };
            let path = format!("/tmp/mcp_helpers_bundle_{}.md", std::process::id());
            let _ = std::fs::remove_file(&path);
            std::fs::write(&path, &bundle).map_err(|e| DomainError::new("OSError", format!("{}: '{}'", e, path)))?;
            utils::mcp_helpers::write_classification_into_bundle(&path, &classification);
            let out = match std::fs::read_to_string(&path) {
                Ok(content) => py_json::dump(&serde_json::Value::String(content)),
                // Missing bundles remain missing because writes are best-effort.
                Err(_) => "missing".to_string(),
            };
            let _ = std::fs::remove_file(&path);
            Ok(vec![out])
        })(),
        "main-banner" => (|| -> CmdResult {
            need0(args, "main-banner");
            // Upstream _print_banner() prints the raw banner to stdout before
            // any result line; emit the same bytes inline.
            print!("{}", utils::mcp_helpers::print_banner());
            Ok(vec![])
        })(),
        "mcp-confine" => (|| -> CmdResult {
            let raw = need1(args, "mcp-confine <opts-json>");
            let obj = parse_opts_object(raw, "opts")?;
            mcp_apply_env(&obj)?;
            let mode = opt_mode(&obj)?;
            match mode.as_str() {
                "allowed_roots" => {
                    let roots = utils::mcp_helpers::allowed_roots();
                    Ok(vec![py_json::dump(&serde_json::Value::Array(
                        roots.into_iter().map(serde_json::Value::String).collect(),
                    ))])
                }
                "confine" => {
                    let path = opt_string(&obj, "path")?;
                    let label = match obj.get("label") {
                        None | Some(serde_json::Value::Null) => "project_path".to_string(),
                        Some(serde_json::Value::String(s)) => s.clone(),
                        Some(_) => return Err(DomainError::new("TypeError", "label must be a string")),
                    };
                    let extra = opt_string_list(&obj, "extra_roots")?;
                    utils::mcp_helpers::confine_path(&path, &label, &extra)
                        .map(|resolved| vec![resolved])
                        .map_err(|e| DomainError::new(e.class(), e.message().to_string()))
                }
                "prd" => {
                    let path = opt_string(&obj, "path")?;
                    let extra = opt_string_list(&obj, "extra_roots")?;
                    utils::mcp_helpers::confine_prd_path(&path, &extra)
                        .map(|resolved| vec![resolved])
                        .map_err(|e| DomainError::new(e.class(), e.message().to_string()))
                }
                other => Err(DomainError::new("ValueError", format!("unknown mode {:?}", other))),
            }
        })(),
        "mcp-prd-url" => (|| -> CmdResult {
            let raw = need1(args, "mcp-prd-url <opts-json>");
            let obj = parse_opts_object(raw, "opts")?;
            mcp_apply_env(&obj)?;
            match opt_mode(&obj)?.as_str() {
                "normalize" => {
                    let value = opt_optional_string(&obj, "value")?;
                    Ok(vec![utils::mcp_helpers::normalize_prd_source(value.as_deref())])
                }
                "is_url" => {
                    let value = opt_string(&obj, "value")?;
                    Ok(vec![bool_str(utils::mcp_helpers::is_prd_url(&value)).to_string()])
                }
                "credentials" => {
                    let value = opt_string(&obj, "value")?;
                    Ok(vec![py_json::dump(&match utils::mcp_helpers::prd_url_credentials_error(&value) {
                        Some(msg) => serde_json::Value::String(msg),
                        None => serde_json::Value::Null,
                    })])
                }
                "display" => {
                    let value = opt_string(&obj, "value")?;
                    Ok(vec![utils::mcp_helpers::display_prd(&value)])
                }
                other => Err(DomainError::new("ValueError", format!("unknown mode {:?}", other))),
            }
        })(),
        "mcp-scrub" => (|| -> CmdResult {
            let raw = need1(args, "mcp-scrub <opts-json>");
            let obj = parse_opts_object(raw, "opts")?;
            mcp_apply_env(&obj)?;
            match opt_mode(&obj)?.as_str() {
                "scrub" => {
                    let text = opt_string(&obj, "text")?;
                    Ok(vec![utils::mcp_helpers::scrub_paths(&text)])
                }
                "replace" => {
                    let text = opt_string(&obj, "text")?;
                    let prefix = opt_string(&obj, "prefix")?;
                    let replacement = match obj.get("replacement") {
                        None | Some(serde_json::Value::Null) => String::new(),
                        Some(serde_json::Value::String(s)) => s.clone(),
                        Some(_) => return Err(DomainError::new("TypeError", "replacement must be a string")),
                    };
                    let keep_sep = match obj.get("keep_sep") {
                        None | Some(serde_json::Value::Null) => true,
                        Some(serde_json::Value::Bool(b)) => *b,
                        Some(_) => return Err(DomainError::new("TypeError", "keep_sep must be a boolean")),
                    };
                    Ok(vec![utils::mcp_helpers::replace_path_prefix(&text, &prefix, &replacement, keep_sep)])
                }
                other => Err(DomainError::new("ValueError", format!("unknown mode {:?}", other))),
            }
        })(),
        "mcp-display" => (|| -> CmdResult {
            let raw = need1(args, "mcp-display <opts-json>");
            let obj = parse_opts_object(raw, "opts")?;
            mcp_apply_env(&obj)?;
            match opt_mode(&obj)?.as_str() {
                "path" => {
                    let value = opt_string(&obj, "value")?;
                    Ok(vec![utils::mcp_helpers::display_path(&value)])
                }
                "optional" => {
                    let value = opt_optional_string(&obj, "value")?;
                    Ok(vec![py_json::dump(&match utils::mcp_helpers::display_optional(value.as_deref()) {
                        Some(shown) => serde_json::Value::String(shown),
                        None => serde_json::Value::Null,
                    })])
                }
                "summary" => {
                    let value = match obj.get("value") {
                        Some(v) => v.clone(),
                        None => serde_json::Value::Null,
                    };
                    let shown = utils::mcp_helpers::display_summary(&value)
                        .map_err(|e| DomainError::new(e.class(), e.message().to_string()))?;
                    Ok(vec![py_json::dump(&shown)])
                }
                other => Err(DomainError::new("ValueError", format!("unknown mode {:?}", other))),
            }
        })(),
        "mcp-config" => (|| -> CmdResult {
            let raw = need1(args, "mcp-config <opts-json>");
            let obj = parse_opts_object(raw, "opts")?;
            mcp_apply_env(&obj)?;
            match opt_mode(&obj)?.as_str() {
                "host" => Ok(vec![utils::mcp_helpers::mcp_host()]),
                "port" => Ok(vec![utils::mcp_helpers::mcp_port()
                    .map_err(|e| DomainError::new(e.class(), e.message().to_string()))?
                    .to_string()]),
                "path" => Ok(vec![utils::mcp_helpers::mcp_path()]),
                "env_flag" => {
                    let name = opt_string(&obj, "name")?;
                    Ok(vec![bool_str(utils::mcp_helpers::env_flag(&name)).to_string()])
                }
                other => Err(DomainError::new("ValueError", format!("unknown mode {:?}", other))),
            }
        })(),
        "rb-plan-feature" => (|| -> CmdResult {
            if args.len() < 3 {
                die_usage("rb-plan-feature <plan-json> <test-ids-json> <out-path>");
            }
            let plan_v: serde_json::Value = match py_json::parse_argv_text(&args[0]) {
                Ok(v) => v,
                Err(err) => return Err(DomainError::new("ValueError", format!("invalid plan: {}", py_json::decode_error_text(&err, &args[0])))),
            };
            let plan = oxidized_hercules::intelligence::test_plan::TestPlan::validate(&plan_v)
                .map_err(|e| DomainError::new(e.class(), e.message().to_string()))?;
            let test_ids: serde_json::Value = match py_json::parse_argv_text(&args[1]) {
                Ok(v) => v,
                Err(err) => return Err(DomainError::new("ValueError", format!("invalid test_ids: {}", py_json::decode_error_text(&err, &args[1])))),
            };
            let path = oxidized_hercules::orchestrator::runner_bridge::write_plan_scenarios_feature(&plan, &test_ids, &args[2])
                .map_err(|e| DomainError::new(e.class(), e.message().to_string()))?;
            let content = std::fs::read_to_string(&path)
                .map_err(|e| DomainError::new("OSError", format!("{}: '{}'", e, path)))?;
            Ok(vec![path, py_json::dump(&serde_json::Value::String(content))])
        })(),
        "rb-describe-run" => (|| -> CmdResult {
            let raw = need1(args, "rb-describe-run <summaries-json>");
            let summaries: serde_json::Value = match py_json::parse_argv_text(raw) {
                Ok(v) => v,
                Err(err) => return Err(DomainError::new("ValueError", format!("invalid summaries: {}", py_json::decode_error_text(&err, raw)))),
            };
            let out = oxidized_hercules::orchestrator::runner_bridge::describe_run(&summaries)
                .map_err(|e| DomainError::new(e.class(), e.message().to_string()))?;
            Ok(vec![py_json::dump(&out)])
        })(),
        "llm-parse-resp" => (|| -> CmdResult {
            let content = need1(args, "llm-parse-resp <content>");
            let out = oxidized_hercules::intelligence::llm_helper::parse_agent_response(content);
            Ok(vec![py_json::dump(&out)])
        })(),
        "llm-planner-sum" => (|| -> CmdResult {
            let raw = need1(args, "llm-planner-sum <messages-json>");
            let messages: serde_json::Value = match py_json::parse_argv_text(raw) {
                Ok(v) => v,
                Err(err) => return Err(DomainError::new("ValueError", format!("invalid messages: {}", py_json::decode_error_text(&err, raw)))),
            };
            llm_validate_messages(&messages)?;
            let out = oxidized_hercules::intelligence::llm_helper::extract_planner_summary(&messages);
            Ok(vec![py_json::dump(&serde_json::Value::String(out))])
        })(),
        "llm-provider-settings" => (|| -> CmdResult {
            if args.len() < 2 {
                die_usage("llm-provider-settings <config-json> <model-name> [env...]");
            }
            let config_raw = &args[0];
            let config: serde_json::Value = match py_json::parse_argv_text(config_raw) {
                Ok(v) => v,
                Err(err) => return Err(DomainError::new("ValueError", format!("invalid config: {}", py_json::decode_error_text(&err, config_raw)))),
            };
            // both keys scrubbed first, then KEY=VALUE sets / KEY unsets.
            for key in ["OPENAI_BASE_URL", "OPENAI_API_BASE"] {
                std::env::remove_var(key);
            }
            for env_kv in &args[2..] {
                if let Some((key, value)) = env_kv.split_once('=') {
                    std::env::set_var(key, value);
                } else {
                    std::env::remove_var(env_kv);
                }
            }
            let out = oxidized_hercules::intelligence::llm_helper::resolve_provider_settings(&config, &args[1]);
            Ok(vec![py_json::dump(&out)])
        })(),
        "llm-graph-summary" => (|| -> CmdResult {
            if args.len() < 2 {
                die_usage("llm-graph-summary <messages-json> <terminate> [last-helper-response]");
            }
            let raw = &args[0];
            let messages: serde_json::Value = match py_json::parse_argv_text(raw) {
                Ok(v) => v,
                Err(err) => return Err(DomainError::new("ValueError", format!("invalid messages: {}", py_json::decode_error_text(&err, raw)))),
            };
            llm_validate_messages(&messages)?;
            let result = oxidized_hercules::intelligence::llm_helper::GraphChatResult {
                messages,
                terminate: args[1].clone(),
                last_helper_response: args.get(2).cloned().unwrap_or_default(),
            };
            let summary = result.summary().map_err(|e| DomainError::new(e.class(), e.message().to_string()))?;
            Ok(vec![py_json::dump(&serde_json::Value::String(summary))])
        })(),
        _ => die_usage(&format!("unknown command: {cmd}")),
    };
    match res {
        Ok(lines) => {
            let mut out = std::io::stdout().lock();
            // Both literals always compile; keep the substitutions optional
            // instead of unwrapping the (unreachable) fallback.
            for line in &lines {
                use std::io::Write;
                let rendered = line.clone();
                if let Some(detail) = py_json::stdout_encode_error(&rendered) {
                    eprint!(
                        "Traceback (most recent call last):\n  \
File \"testzeus_hercules/cli.py\", line 1780, in <module>\n    \
main()\n    ~~~~^^\n  \
File \"testzeus_hercules/cli.py\", line 1775, in main\n    \
out.write(format_line(line) + \"\\n\")\n    ~~~~~~~~~~^^^^^^^^^^^^^^^^^^^^^^^^^\n{detail}\n"
                    );
                    return 1;
                }
                let _ = out.write_all(&py_json::stdout_encode(&rendered));
                let _ = out.write_all(b"\n");
            }
            0
        }
        Err(e) => {
            eprintln!(
                "{}: {}",
                e.class,
                py_json::backslashreplace_stderr(&e.message)
            );
            2
        }
    }
}

fn run_oi_gen(args: &[String]) -> i32 {
    use oxidized_hercules::intelligence::pycompat::{py_truthy, py_type_name};
    if args.len() < 2 {
        die_usage("oi-gen <seed-json> <opts-json>");
    }
    let opts: serde_json::Value = match py_json::parse(&args[1]) {
        Ok(v) => v,
        Err(err) => {
            eprintln!("ValueError: invalid opts json: {}", py_json::decode_error_text(&err, &args[1]));
            return 2;
        }
    };
    if !opts.is_object() {
        eprintln!("TypeError: opts must be an object");
        return 2;
    }
    let canned = match opts.get("canned") {
        None => String::new(),
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(other) => {
            eprintln!("TypeError: canned must be a string, not {}", py_type_name(other));
            return 2;
        }
    };
    let seed: serde_json::Value = match py_json::parse(&args[0]) {
        Ok(v) => v,
        Err(err) => {
            eprintln!("ValueError: invalid seed json: {}", py_json::decode_error_text(&err, &args[0]));
            return 2;
        }
    };
    let root = "/tmp/hercules_workspace/oi_work";
    let _ = std::fs::remove_dir_all(root);
    if std::fs::create_dir_all(root).is_err() {
        eprintln!("OSError: cannot create fixture root {}", root);
        return 2;
    }
    if let Err(e) = oi_seed_tree(root, &seed) {
        eprintln!("{}: {}", e.class, py_json::backslashreplace_stderr(&e.message));
        return 2;
    }
    if std::env::set_current_dir(root).is_err() {
        eprintln!("OSError: cannot chdir fixture root");
        return 2;
    }
    let llm = GendescCannedLlm {
        mode: match canned.as_str() {
            "@prompt" => GendescMode::Prompt,
            "@raise" => GendescMode::Raise("@raise".to_string()),
            other => GendescMode::Canned(other.to_string()),
        },
    };
    let mode = opts.get("mode").and_then(|v| v.as_str()).unwrap_or("pipeline");
    if mode == "main" {
        let argv: Vec<String> = match opts.get("argv") {
            Some(serde_json::Value::Array(items)) => {
                let mut out = Vec::new();
                for v in items {
                    match v.as_str() {
                        Some(s) => out.push(s.to_string()),
                        None => {
                            eprintln!("TypeError: argv must be a list of strings");
                            return 2;
                        }
                    }
                }
                out
            }
            _ => {
                eprintln!("TypeError: argv must be a list of strings");
                return 2;
            }
        };
        let (items, rc) = oxidized_hercules::intelligence::openapi_importer::main_entry(&argv, &llm);
        emit_oi_items(&items);
        return rc;
    }
    let specs: Vec<String> = match opts.get("specs").filter(|v| py_truthy(v)) {
        None => Vec::new(),
        Some(serde_json::Value::Array(items)) => {
            let mut out = Vec::new();
            for v in items {
                match v.as_str() {
                    Some(s) => out.push(s.to_string()),
                    None => {
                        eprintln!("TypeError: specs must be a list of strings");
                        return 2;
                    }
                }
            }
            out
        }
        Some(_) => {
            eprintln!("TypeError: specs must be a list of strings");
            return 2;
        }
    };
    let output = match opts.get("output") {
        None => "out".to_string(),
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(other) => {
            eprintln!("TypeError: output must be a string, not {}", py_type_name(other));
            return 2;
        }
    };
    let n = match opts.get("number_of_testcase").unwrap_or(&serde_json::Value::Number(serde_json::Number::from(20))) {
        serde_json::Value::Number(num) => {
            if let Some(i) = num.as_i64() {
                i.to_string()
            } else if let Some(u) = num.as_u64() {
                u.to_string()
            } else {
                let f = num.as_f64().unwrap_or(0.0);
                if f.is_nan() {
                    eprintln!("ValueError: cannot convert float NaN to integer");
                    return 2;
                }
                if f.is_infinite() {
                    eprintln!("OverflowError: cannot convert float infinity to integer");
                    return 2;
                }
                format!("{}", f.trunc())
            }
        }
        serde_json::Value::Bool(b) => {
            if *b {
                "1".to_string()
            } else {
                "0".to_string()
            }
        }
        serde_json::Value::String(raw) => {
            match oxidized_hercules::orchestrator::scheduler::python_int_from_str_checked(raw) {
                Ok(big) => big.to_decimal_string(),
                Err(e) => {
                    eprintln!("{}: {}", e.class(), py_json::backslashreplace_stderr(e.message()));
                    return 2;
                }
            }
        }
        other => {
            eprintln!(
                "TypeError: int() argument must be a string, a bytes-like object or a real number, not '{}'",
                py_type_name(other)
            );
            return 2;
        }
    };
    match oxidized_hercules::intelligence::openapi_importer::generate_api_tests(&specs, &output, &n, &llm) {
        Ok(written) => {
            let mut items = written;
            items.extend(oi_walk_readback(root, &output));
            emit_oi_items(&items);
            0
        }
        Err(e) => {
            eprintln!("{}: {}", e.class(), py_json::backslashreplace_stderr(e.message()));
            2
        }
    }
}

fn oi_seed_tree(root: &str, seed: &serde_json::Value) -> Result<(), DomainError> {
    use oxidized_hercules::intelligence::pycompat::py_type_name;
    let seed = match seed {
        serde_json::Value::Object(m) => m,
        _ => return Err(DomainError::new("TypeError", "seed must be an object")),
    };
    if let Some(files) = seed.get("files") {
        let files = match files {
            serde_json::Value::Object(m) => m,
            _ => return Err(DomainError::new("TypeError", "seed files must be an object")),
        };
        for (rel, content) in files {
            let content = match content {
                serde_json::Value::String(s) => s,
                _ => return Err(DomainError::new("TypeError", "seed file content must be a string")),
            };
            let path = mem_py_join(root, rel);
            // fails the write before anything else runs (same gate as oi-read).
            if let Some(spot) = py_json::find_surrogate_mark(content) {
                return Err(DomainError::new("UnicodeEncodeError", py_json::unicode_encode_error_text(spot)));
            }
            if let Some(parent) = std::path::Path::new(&path).parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if std::fs::write(&path, content.as_bytes()).is_err() {
                return Err(DomainError::new("OSError", format!("cannot write {}", path)));
            }
        }
    }
    if let Some(dirs) = seed.get("dirs") {
        let dirs = match dirs {
            serde_json::Value::Array(items) => items,
            _ => return Err(DomainError::new("TypeError", "seed dirs must be a list")),
        };
        for rel in dirs {
            let rel = match rel {
                serde_json::Value::String(s) => s,
                _ => return Err(DomainError::new("TypeError", "seed dirs entries must be strings")),
            };
            if std::fs::create_dir_all(mem_py_join(root, rel)).is_err() {
                return Err(DomainError::new("OSError", format!("cannot mkdir {}", rel)));
            }
        }
    }
    if let Some(links) = seed.get("links") {
        let links = match links {
            serde_json::Value::Object(m) => m,
            _ => return Err(DomainError::new("TypeError", "seed links must be an object")),
        };
        for (rel, target) in links {
            let target = match target {
                serde_json::Value::String(s) => s,
                other => {
                    return Err(DomainError::new(
                        "TypeError",
                        format!(
                            "argument should be a str or an os.PathLike object where __fspath__ returns a str, not <class '{}'>",
                            py_type_name(other)
                        ),
                    ))
                }
            };
            let link_path = mem_py_join(root, rel);
            if let Some(parent) = std::path::Path::new(&link_path).parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if std::os::unix::fs::symlink(mem_py_join(root, target), &link_path).is_err() {
                return Err(DomainError::new("OSError", format!("cannot symlink {}", rel)));
            }
        }
    }
    Ok(())
}

fn oi_walk_readback(root: &str, rel: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    if !std::path::Path::new(&mem_py_join(root, rel)).is_dir() {
        return out;
    }
    let mut stack = vec![rel.to_string()];
    while let Some(cur) = stack.pop() {
        let mut names: Vec<String> = match std::fs::read_dir(mem_py_join(root, &cur)) {
            Ok(rd) => rd
                .filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().to_string())
                .collect(),
            Err(_) => continue,
        };
        names.sort();
        for name in names {
            let child = if cur.is_empty() { name.clone() } else { format!("{}/{}", cur, name) };
            let child_full = mem_py_join(root, &child);
            let is_link = std::fs::symlink_metadata(&child_full)
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(false);
            let meta = std::fs::metadata(&child_full);
            if let Ok(m) = meta {
                if m.is_dir() && !is_link {
                    stack.push(child);
                } else if m.is_file() {
                    out.push(child);
                }
            }
        }
    }
    out.sort();
    out.iter()
        .filter_map(|r| std::fs::read_to_string(mem_py_join(root, r)).ok().map(|c| format!("{}\u{1f}{}", r, c)))
        .collect()
}

/// Emit helper for `run_oi_gen`, reusing stdout surrogateescape handling.
fn emit_oi_items(items: &[String]) {
    let ts_re = regex::Regex::new(r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:\d{2})?").ok();
    let tmpbase_re = regex::Regex::new(r"herc_tmp_files_[A-Za-z0-9_]+").ok();
    let files_tmp_prefix = format!(
        "{}/herc_tmp_files_{}",
        std::env::temp_dir().display(),
        std::process::id()
    );
    let mut out = std::io::stdout().lock();
    use std::io::Write;
    for line in items {
        let mut rendered = line.clone();
        if rendered.contains(&files_tmp_prefix) {
            rendered = rendered.replace(&files_tmp_prefix, "/tmp");
        }
        if let Some(re) = &tmpbase_re {
            rendered = re.replace_all(&rendered, "herc_files").to_string();
        }
        if let Some(re) = &ts_re {
            rendered = re.replace_all(&rendered, "<TS>").to_string();
        }
        let _ = out.write_all(&py_json::stdout_encode(&rendered));
        let _ = out.write_all(b"\n");
    }
}

struct TableResolver {
    table: serde_json::Map<String, serde_json::Value>,
}

impl TableResolver {
    fn from_spec(spec: &serde_json::Value) -> Result<Self, String> {
        match spec {
            serde_json::Value::Object(m) => Ok(Self { table: m.clone() }),
            _ => Err("resolver spec must be an object".to_string()),
        }
    }
}

fn py_str_value(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::String(s) => s.clone(),
        other => utils::model_utils::python_repr(other),
    }
}

fn py_type_name(v: &serde_json::Value) -> &'static str {
    match v {
        serde_json::Value::Null => "NoneType",
        serde_json::Value::Bool(_) => "bool",
        serde_json::Value::Number(n) if n.is_f64() => "float",
        serde_json::Value::Number(_) => "int",
        serde_json::Value::String(_) => "str",
        serde_json::Value::Array(_) => "list",
        serde_json::Value::Object(_) => "dict",
    }
}

impl utils::url_guard::Resolver for TableResolver {
    fn resolve(&self, host: &str, _port: u16) -> Result<Vec<String>, utils::url_guard::ResolveFailure> {
        match self.table.get(host) {
            None | Some(serde_json::Value::Null) => {
                Err(utils::url_guard::ResolveFailure::Os(format!(
                    "[Errno -2] offline resolver: no entry for {host:?}"
                )))
            }
            Some(serde_json::Value::Array(addrs)) => {
                Ok(addrs.iter().map(py_str_value).collect())
            }
            Some(serde_json::Value::String(s)) => {
                Ok(s.chars().map(|c| c.to_string()).collect())
            }
            Some(serde_json::Value::Object(m)) => Ok(m.keys().cloned().collect()),
            Some(other) => Err(utils::url_guard::ResolveFailure::Type(format!(
                "'{}' object is not iterable",
                py_type_name(other)
            ))),
        }
    }
}


fn split_class_prefix(display: &str) -> (&'static str, String) {
    for cls in [
        "JsonPathParserError",
        "JsonPathLexerError",
        "UnsafeURLError",
        "ValueError",
        "TypeError",
        "KeyError",
        "OSError",
        "ValidationError",
        "JSONDecodeError",
        "InsecureBindError",
        "CancelledError",
        "ConfigError",
        "EOFError",
        "PatternError",
        "IsADirectoryError",
        "PydanticSerializationError",
        "NotImplementedError",
        "IndexError",
        "RecursionError",
    ] {
        let pat = format!("{}: ", cls);
        if let Some(rest) = display.strip_prefix(&pat) {
            return (cls, rest.to_string());
        }
    }
    ("Exception", display.to_string())
}

/// Compact JSON serialization (python jdump semantics: `json.dumps(...,
/// ensure_ascii=False, separators=(",", ":"))` via the py_json layer —
/// NaN/Infinity tokens and bigint digits verbatim).
fn json_compact(v: &serde_json::Value) -> Result<String, DomainError> {
    Ok(py_json::dump(v))
}

/// Serialize a value using compact Pydantic JSON formatting (`NaN`/`Inf` -> `null`).
fn json_compact_pydantic(v: &serde_json::Value) -> Result<String, DomainError> {
    match py_json::dump_pydantic(v) {
        Ok(s) => Ok(s),
        Err(py_json::DumpError::PydanticSerialization { message }) => {
            Err(DomainError::new("PydanticSerializationError", message))
        }
    }
}

fn render_value(v: serde_json::Value) -> String {
    match v {
        serde_json::Value::String(s) => s,
        other => py_json::dump(&other),
    }
}

fn is_config_getter(name: &str) -> bool {
    matches!(
        name,
        "get_config"
            | "get_langchain_cfg"
            | "get_adapted_llm_params"
            | "get_mode"
            | "get_project_source_root"
            | "get_default_test_id"
            | "get_dont_close_browser"
            | "get_cdp_config"
            | "get_browser_cookies"
            | "should_run_headless"
            | "should_record_video"
            | "should_take_screenshots"
            | "get_browser_type"
            | "should_capture_network"
            | "get_hf_home"
            | "get_delay_time"
            | "should_execute_bulk"
            | "should_run_guided"
            | "get_guided_test_description"
            | "should_dry_run"
            | "should_enable_tracing"
            | "should_enable_browser_logs"
            | "get_browser_channel"
            | "get_browser_path"
            | "get_browser_version"
            | "should_take_bounding_box_screenshots"
            | "should_enable_ublock_extension"
            | "should_auto_accept_screen_sharing"
            | "should_skip_wait_for_load_state"
            | "should_ignore_certificate_errors"
            | "get_input_gherkin_file_path"
            | "get_tmp_gherkin_path"
            | "get_junit_xml_base_path"
            | "get_test_data_path"
            | "get_project_temp_path"
            | "get_token_verbose"
            | "get_resolution"
            | "get_run_device"
            | "get_load_extra_tools"
            | "get_locale"
            | "get_timezone"
            | "get_geolocation"
            | "get_color_scheme"
            | "get_geo_provider"
            | "get_geo_api_key"
            | "get_trace_path"
            | "get_proof_path"
            | "get_source_log_folder_path"
            | "is_portkey_enabled"
            | "get_portkey_api_key"
            | "get_portkey_config"
            | "is_mcp_enabled"
            | "get_mcp_timeout"
            | "get_api_request_timeout"
            | "get_enable_ui_assertions"
            | "get_mcp_servers"
            | "get_sandbox_tenant_id"
            | "get_sandbox_packages"
            | "get_sandbox_custom_injections"
    )
}

fn config_getter_value(
    mgr: &mut oxidized_hercules::config::BaseConfigManager,
    name: &str,
) -> CmdResult {
    type V = serde_json::Value;
    let res: Result<V, DomainError> = match name {
        "get_config" => Ok(V::Object(mgr.get_config().clone())),
        "get_langchain_cfg" => mgr.get_langchain_cfg().map(V::Object).map_err(cerr),
        "get_adapted_llm_params" => mgr.get_adapted_llm_params().map(V::Object).map_err(cerr),
        "get_mode" => mgr.get_mode().map(V::String).map_err(cerr),
        "get_project_source_root" => mgr.get_project_source_root().map(V::String).map_err(cerr),
        "get_default_test_id" => Ok(V::String(mgr.get_default_test_id().to_string())),
        "get_dont_close_browser" => mgr.get_dont_close_browser().map(V::Bool).map_err(cerr),
        "get_cdp_config" => Ok(mgr.get_cdp_config().map(V::Object).unwrap_or(V::Null)),
        "get_browser_cookies" => mgr.get_browser_cookies().map(|o| o.unwrap_or(V::Null)).map_err(cerr),
        "should_run_headless" => mgr.should_run_headless().map(V::Bool).map_err(cerr),
        "should_record_video" => mgr.should_record_video().map(V::Bool).map_err(cerr),
        "should_take_screenshots" => mgr.should_take_screenshots().map(V::Bool).map_err(cerr),
        "get_browser_type" => mgr.get_browser_type().map(V::String).map_err(cerr),
        "should_capture_network" => mgr.should_capture_network().map(V::Bool).map_err(cerr),
        "get_hf_home" => mgr.get_hf_home().map(V::String).map_err(cerr),
        "get_delay_time" => mgr
            .get_delay_time()
            .map(|f| V::Number(py_json::number_from_f64_py(f)))
            .map_err(cerr),
        "should_execute_bulk" => mgr.should_execute_bulk().map(V::Bool).map_err(cerr),
        "should_run_guided" => mgr.should_run_guided().map(V::Bool).map_err(cerr),
        "get_guided_test_description" => Ok(mgr.get_guided_test_description().map(V::String).unwrap_or(V::Null)),
        "should_dry_run" => mgr.should_dry_run().map(V::Bool).map_err(cerr),
        "should_enable_tracing" => mgr.should_enable_tracing().map(V::Bool).map_err(cerr),
        "should_enable_browser_logs" => mgr.should_enable_browser_logs().map(V::Bool).map_err(cerr),
        "get_browser_channel" => Ok(mgr.get_browser_channel().map(V::String).unwrap_or(V::Null)),
        "get_browser_path" => Ok(mgr.get_browser_path().map(V::String).unwrap_or(V::Null)),
        "get_browser_version" => Ok(mgr.get_browser_version().map(V::String).unwrap_or(V::Null)),
        "should_take_bounding_box_screenshots" => mgr.should_take_bounding_box_screenshots().map(V::Bool).map_err(cerr),
        "should_enable_ublock_extension" => mgr.should_enable_ublock_extension().map(V::Bool).map_err(cerr),
        "should_auto_accept_screen_sharing" => mgr.should_auto_accept_screen_sharing().map(V::Bool).map_err(cerr),
        "should_skip_wait_for_load_state" => mgr.should_skip_wait_for_load_state().map(V::Bool).map_err(cerr),
        "should_ignore_certificate_errors" => mgr.should_ignore_certificate_errors().map(V::Bool).map_err(cerr),
        "get_input_gherkin_file_path" => mgr.get_input_gherkin_file_path().map(V::String).map_err(cerr),
        "get_tmp_gherkin_path" => mgr.get_tmp_gherkin_path().map(V::String).map_err(cerr),
        "get_junit_xml_base_path" => mgr.get_junit_xml_base_path().map(V::String).map_err(cerr),
        "get_test_data_path" => mgr.get_test_data_path().map(V::String).map_err(cerr),
        "get_project_temp_path" => mgr.get_project_temp_path(None).map(V::String).map_err(cerr),
        "get_token_verbose" => mgr.get_token_verbose().map(V::Bool).map_err(cerr),
        "get_resolution" => mgr.get_resolution().map(V::String).map_err(cerr),
        "get_run_device" => mgr.get_run_device().map(V::String).map_err(cerr),
        "get_load_extra_tools" => mgr.get_load_extra_tools().map(V::String).map_err(cerr),
        "get_locale" => mgr.get_locale().map(V::String).map_err(cerr),
        "get_timezone" => Ok(mgr.get_timezone().map(V::String).unwrap_or(V::Null)),
        "get_geolocation" => Ok(mgr.get_geolocation().map(V::String).unwrap_or(V::Null)),
        "get_color_scheme" => mgr.get_color_scheme().map(V::String).map_err(cerr),
        "get_geo_provider" => Ok(mgr.get_geo_provider().map(V::String).unwrap_or(V::Null)),
        "get_geo_api_key" => Ok(mgr.get_geo_api_key().map(V::String).unwrap_or(V::Null)),
        "get_trace_path" => mgr.get_trace_path(None).map(|d| V::Object(d)).map_err(cerr),
        "get_proof_path" => mgr.get_proof_path(None).map(V::String).map_err(cerr),
        "get_source_log_folder_path" => mgr.get_source_log_folder_path(None).map(V::String).map_err(cerr),
        "is_portkey_enabled" => mgr.is_portkey_enabled().map(V::Bool).map_err(cerr),
        "get_portkey_api_key" => Ok(mgr.get_portkey_api_key().map(V::String).unwrap_or(V::Null)),
        "get_portkey_config" => mgr.get_portkey_config().map(V::Object).map_err(cerr),
        "is_mcp_enabled" => mgr.is_mcp_enabled().map(V::Bool).map_err(cerr),
        "get_mcp_timeout" => mgr.get_mcp_timeout().map(|n| V::from(n)).map_err(cerr),
        "get_api_request_timeout" => mgr
            .get_api_request_timeout()
            .map(|f| V::Number(py_json::number_from_f64_py(f)))
            .map_err(cerr),
        "get_enable_ui_assertions" => Ok(V::Bool(mgr.get_enable_ui_assertions())),
        "get_mcp_servers" => Ok(mgr.get_mcp_servers()),
        "get_sandbox_tenant_id" => mgr.get_sandbox_tenant_id().map(V::String).map_err(cerr),
        "get_sandbox_packages" => mgr.get_sandbox_packages().map(V::String).map_err(cerr),
        "get_sandbox_custom_injections" => mgr.get_sandbox_custom_injections().map(V::String).map_err(cerr),
        _ => return Err(DomainError::new("ValueError", format!("unknown getter {}", utils::model_utils::python_repr_str(name)))),
    };
    res.map(|v| vec![render_value(v)])
}

fn cerr(e: oxidized_hercules::config::ConfigError) -> DomainError {
    DomainError::new(e.class(), e.message().to_string())
}

fn command_list() -> Vec<&'static str> {
    vec![
        "msgtype-from-value",
        "env-flag",
        "strict-exit-code",
        "adapt-llm-params",
        "detect-llm-loop",
        "cleanup-cancelled",
        "cli-answers",
        "jsonpath-find",
        "jsonpath-parent",
        "jsonpath-singular",
        "jsonpath-leaf",
        "response-parse",
        "url-validate",
        "url-is-public",
        "file-persist", "file-recall", "file-augment",
        "clipboard-route", "clipboard-read-offline",
        "geo-sdk-params", "geo-response-filter", "geo-current-no-geo",
        "geo-missing-conf", "geo-set-success", "geo-set-nolatlng",
        "pdf-extract-offline", "pdf-size-cap", "pdf-text-assembly", "pdf-cleanup",
        "cap-build", "keymap-android", "keymap-hardware", "keymap-ios",
        "keymap-meta", "keymap-char", "keyseq-expand", "keymap-table",
        "mobile-setting", "mobile-setting-keys", "mobile-validate",
        "mobile-reconcile", "mobile-warnings",
        "prompt-get", "prompt-table", "core-attr",
        "mprompt-get", "mprompt-table", "core-init-check",
        "browser-shot", "browser-capture", "drag-drop",
        "visual-compare", "visual-validate",
        "mobile-tool", "mobile-coerce", "mobile-clean-error",
        "mobile-format-error", "mobile-coords", "mobile-session",
        "appium-locators", "appium-tree", "appium-scroll-geom",
        "appium-keyhelper", "appium-caps", "appium-session",
        "gherkin-clean", "gherkin-gendesc",
        "oi-read", "oi-summarize", "oi-prompt", "oi-gen",
        "jc-report", "wl-config", "sv-assemble", "eg-gate", "lg-lint",
        "tos-trim", "bs-cdp", "lt-cdp",
        "cj-journey", "gf-functional", "gs-security", "vm-migrate",
        "junit-addcase", "junit-buildxml", "junit-fallback",
        "junit-flatten", "junit-respath",
        "exit-code", "bundle-classify", "main-banner",
        "mcp-confine", "mcp-prd-url", "mcp-scrub", "mcp-display", "mcp-config",
        "rb-plan-feature", "rb-describe-run",
        "llm-parse-resp", "llm-planner-sum", "llm-provider-settings", "llm-graph-summary",
    ]
}

fn is_mobile_getter(name: &str) -> bool {
    matches!(
        name,
        "get_device_manager"
            | "get_device_os"
            | "get_appium_server_port"
            | "get_appium_server_url"
            | "get_command_timeout_seconds"
            | "get_session_start_timeout_seconds"
            | "validate_mobile_settings"
            | "get_platform_name"
            | "get_device_name"
            | "get_automation_name"
            | "get_app_path"
            | "get_apk_path"
            | "get_device_uuid"
            | "get_platform_version"
            | "get_appium_capabilities"
            | "ui_assertions_enabled"
    )
}

fn mobile_env_set(key: &str, value: &str) {
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    let k = std::ffi::OsString::from_vec(py_json::surrogateescape_encode(key));
    let bytes = py_json::surrogateescape_encode(value);
    let v = std::ffi::OsStr::from_bytes(&bytes);
    std::env::set_var(&k, v);
}

fn mobile_env_remove(key: &str) {
    use std::os::unix::ffi::OsStringExt;
    let k = std::ffi::OsString::from_vec(py_json::surrogateescape_encode(key));
    std::env::remove_var(&k);
}

fn mobile_scrub_env() {
    for k in oxidized_hercules::core::mobile::settings::MOBILE_ENV_KEYS {
        mobile_env_remove(k);
    }
}

fn mobile_apply_env(envs: &[String]) -> Result<(), DomainError> {
    mobile_scrub_env();
    let mut conf_keys = serde_json::Map::new();
    for env_kv in envs {
        if let Some(eq) = env_kv.find('=') {
            let key = &env_kv[..eq];
            let value = env_kv[eq + 1..].to_string();
            if key == "ENABLE_UI_ASSERTIONS" {
                conf_keys.insert(key.to_string(), serde_json::Value::String(value));
            } else {
                mobile_env_set(key, &value);
            }
        } else if env_kv == "ENABLE_UI_ASSERTIONS" {
            let conf = oxidized_hercules::config::get_global_conf();
            let mut guard = conf.lock().unwrap_or_else(|p| p.into_inner());
            guard.get_config_mut().remove(env_kv);
        } else {
            mobile_env_remove(env_kv);
        }
    }
    if !conf_keys.is_empty() {
        if let Err(e) = oxidized_hercules::config::set_global_conf_keys(&conf_keys) {
            return Err(DomainError::new(e.class(), e.message().to_string()));
        }
    }
    Ok(())
}

const MOBILE_EXTRA_CONFIG_KEYS: [&str; 6] = [
    "REACTION_DELAY_TIME",
    "RECORD_VIDEO",
    "TAKE_SCREENSHOTS",
    "ENABLE_UI_ASSERTIONS",
    "APPIUM_CLIENT_AVAILABLE",
    "DRIVER_FAIL_CLASS_CHAIN",
];

fn mobile_extra_apply_envs(envs: &[String]) -> Result<(), DomainError> {
    mobile_scrub_env();
    let mut conf_keys = serde_json::Map::new();
    conf_keys.insert(
        "REACTION_DELAY_TIME".to_string(),
        serde_json::Value::String("0".to_string()),
    );
    let mut appium_client_available = true;
    let mut driver_fail_class_chain = false;
    for env_kv in envs {
        if let Some(eq) = env_kv.find('=') {
            let key = &env_kv[..eq];
            let value = env_kv[eq + 1..].to_string();
            if key == "APPIUM_CLIENT_AVAILABLE" {
                appium_client_available = value != "false";
            } else if key == "DRIVER_FAIL_CLASS_CHAIN" {
                driver_fail_class_chain = value != "false";
            } else if MOBILE_EXTRA_CONFIG_KEYS.contains(&key) {
                conf_keys.insert(key.to_string(), serde_json::Value::String(value));
            } else {
                mobile_env_set(key, &value);
            }
        } else if MOBILE_EXTRA_CONFIG_KEYS.contains(&env_kv.as_str()) {
            let conf = oxidized_hercules::config::get_global_conf();
            let mut guard = conf.lock().unwrap_or_else(|p| p.into_inner());
            guard.get_config_mut().remove(env_kv);
        } else {
            mobile_env_remove(env_kv);
        }
    }
    if !conf_keys.is_empty() {
        if let Err(e) = oxidized_hercules::config::set_global_conf_keys(&conf_keys) {
            return Err(DomainError::new(e.class(), e.message().to_string()));
        }
    }
    let conf = oxidized_hercules::config::get_global_conf();
    let mut guard = conf.lock().unwrap_or_else(|p| p.into_inner());
    guard.timestamp = "0".to_string();
    mobile_extra_appium_client_available_set(appium_client_available);
    MOBILE_EXTRA_DRIVER_FAIL_CLASS_CHAIN.store(driver_fail_class_chain, std::sync::atomic::Ordering::SeqCst);
    Ok(())
}

static MOBILE_EXTRA_APPIUM_CLIENT: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(true);
static MOBILE_EXTRA_DRIVER_FAIL_CLASS_CHAIN: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

fn mobile_extra_appium_client_available_set(v: bool) {
    MOBILE_EXTRA_APPIUM_CLIENT.store(v, std::sync::atomic::Ordering::SeqCst);
}

fn mobile_extra_appium_client_available() -> bool {
    MOBILE_EXTRA_APPIUM_CLIENT.load(std::sync::atomic::Ordering::SeqCst)
}

fn mobile_extra_ts_arg(raw: Option<&str>) -> Result<i64, DomainError> {
    match raw {
        None => Ok(1234567890),
        Some(text) => {
            match oxidized_hercules::orchestrator::scheduler::python_int_from_str_checked(text) {
                Ok(big) => match big.to_i64() {
                    Some(v) => Ok(v),
                    None => Err(DomainError::new(
                        "ValueError",
                        format!("{} is too large to be a unix timestamp", big.to_decimal_string()),
                    )),
                },
                Err(err) => Err(DomainError::new(err.class(), err.message())),
            }
        }
    }
}

/// Parse optional wait/percent arguments using Python `float(arg)` semantics.
fn mobile_extra_py_float(raw: &str) -> Result<f64, DomainError> {
    let t = raw.trim();
    let folded = match t.to_ascii_lowercase().as_str() {
        "+inf" | "inf" | "+infinity" | "infinity" => return Ok(f64::INFINITY),
        "-inf" | "-infinity" => return Ok(f64::NEG_INFINITY),
        "+nan" | "nan" | "-nan" => return Ok(f64::NAN),
        _ => t,
    };
    // PEP 515 underscores between digits.
    let chars: Vec<char> = folded.chars().collect();
    let mut cleaned = String::with_capacity(folded.len());
    for (i, c) in chars.iter().enumerate() {
        if *c == '_' {
            let prev = i > 0 && chars[i - 1].is_ascii_digit();
            let next = chars.get(i + 1).map(|c| c.is_ascii_digit()).unwrap_or(false);
            if prev && next {
                continue;
            }
            return Err(mobile_extra_float_error(raw));
        }
        cleaned.push(*c);
    }
    cleaned
        .parse::<f64>()
        .map_err(|_| mobile_extra_float_error(raw))
}

fn mobile_extra_float_error(raw: &str) -> DomainError {
    DomainError::new(
        "ValueError",
        format!(
            "could not convert string to float: {}",
            utils::model_utils::python_repr_str(raw)
        ),
    )
}

fn mobile_extra_png_fixture() -> Vec<u8> {
    b"\x89PNG\r\n\x1a\nfixture-stream-bytes".to_vec()
}

const DEFAULT_EXTRA_REF_PATH: &str = "/tmp/hercules_workspace/probe_ref.png";

pub const MOBILE_EXTRA_TREE_ANDROID: &str = "<hierarchy><node class='android.widget.EditText' text='admin' resource-id='com.app:id/user' content-desc='username field' bounds='[0,40][300,80]' clickable='true'/></hierarchy>";
pub const MOBILE_EXTRA_TREE_ANDROID_REAL: &str = "<?xml version='1.0' encoding='UTF-8' standalone='yes' ?><hierarchy rotation=\"0\"><node index=\"0\" text=\"\" resource-id=\"\" class=\"android.widget.FrameLayout\" package=\"com.app\" content-desc=\"\" checkable=\"false\" clickable=\"false\" bounds=\"[0,0][1080,1920]\"/><node index=\"1\" text=\"admin\" resource-id=\"com.app:id/user\" class=\"android.widget.EditText\" package=\"com.app\" content-desc=\"username field\" checkable=\"false\" clickable=\"true\" bounds=\"[0,40][300,80]\"/></hierarchy>";
pub const MOBILE_EXTRA_TREE_IOS: &str = "<hierarchy><node type='XCUIElementTypeTextField' name='usernameField' label='Username' value='admin' enabled='true' x='10.0' y='20.5' width='100' height='50'/></hierarchy>";
pub const MOBILE_EXTRA_TREE_IOS_REAL: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\"?><AppiumAUT><XCUIElementTypeApplication type=\"XCUIElementTypeApplication\"><XCUIElementTypeTextField name=\"usernameField\" label=\"Username\" value=\"admin\" enabled=\"true\" x=\"10.0\" y=\"20.5\" width=\"100\" height=\"50\"/><XCUIElementTypeButton name=\"Login\" label=\"Log In\" enabled=\"true\" x=\"0.0\" y=\"100.0\" width=\"200\" height=\"40\"/></XCUIElementTypeApplication></AppiumAUT>";
pub const MOBILE_EXTRA_TREE_ENTITIES: &str = "<hierarchy><node class='android.widget.TextView' text='a&amp;b &lt;x&gt; &#65;' bounds='[0,0][1,1]'/></hierarchy>";

fn mobile_extra_visual_factory(
    agent_kind: &str,
    ok_content: &'static str,
) -> Result<
    (
        Box<dyn oxidized_hercules::core::extra_tools::visual_skill::VisualAgentFactory>,
        std::rc::Rc<std::cell::RefCell<Option<String>>>,
    ),
    DomainError,
> {
    use oxidized_hercules::core::extra_tools::visual_skill::{FactoryError, VisualAgent, VisualAgentFactory};
    struct ConstAgent {
        content: String,
        prompt_cell: std::rc::Rc<std::cell::RefCell<Option<String>>>,
    }
    impl VisualAgent for ConstAgent {
        fn invoke(&mut self, prompt: &str) -> Result<String, String> {
            *self.prompt_cell.borrow_mut() = Some(prompt.to_string());
            Ok(self.content.clone())
        }
    }
    struct KindFactory {
        kind: String,
        ok_content: &'static str,
        prompt_cell: std::rc::Rc<std::cell::RefCell<Option<String>>>,
    }
    impl VisualAgentFactory for KindFactory {
        fn create(&mut self) -> Result<Box<dyn VisualAgent>, FactoryError> {
            match self.kind.as_str() {
                "ok" => Ok(Box::new(ConstAgent {
                    content: self.ok_content.to_string(),
                    prompt_cell: self.prompt_cell.clone(),
                })),
                "empty" => Ok(Box::new(ConstAgent {
                    content: String::new(),
                    prompt_cell: self.prompt_cell.clone(),
                })),
                _ => Err(FactoryError {
                    class: "ValueError".to_string(),
                    message: "LLM API key is missing. Set MODEL_API_KEY or model_api_key in config."
                        .to_string(),
                }),
            }
        }
    }
    if !matches!(agent_kind, "ok" | "empty" | "raise") {
        return Err(DomainError::new(
            "ValueError",
            format!("unknown agent {}", utils::model_utils::python_repr_str(agent_kind)),
        ));
    }
    let prompt_cell = std::rc::Rc::new(std::cell::RefCell::new(None));
    let factory = KindFactory {
        kind: agent_kind.to_string(),
        ok_content,
        prompt_cell: prompt_cell.clone(),
    };
    Ok((Box::new(factory), prompt_cell))
}

fn mobile_extra_visual_output(
    out: oxidized_hercules::core::extra_tools::browser_assist_tools::ToolOutput,
    dir_name: &str,
    title: &str,
    ts: i64,
    prompt_cell: Option<&std::rc::Rc<std::cell::RefCell<Option<String>>>>,
) -> CmdResult {
    use oxidized_hercules::core::extra_tools::browser_assist_tools::{proof_path_or_dot, slug_with_timestamp, ToolOutput};
    match out {
        ToolOutput::Raise(class, message) => Err(DomainError::new(class, message)),
        rendered => {
            let mut lines = vec![rendered.render()];
            let proof = proof_path_or_dot().unwrap_or_default();
            let slug = slug_with_timestamp(title, ts);
            let file = format!("{}/{}/{}.json", proof, dir_name, slug);
            if let Ok(content) = std::fs::read_to_string(&file) {
                lines.push(content);
            }
            if let Some(cell) = prompt_cell {
                if let Some(prompt) = cell.borrow().clone() {
                    lines.push(format!("prompt={}", py_json::dump(&serde_json::Value::String(prompt))));
                }
            }
            Ok(lines)
        }
    }
}

/// Simulate a platform-specific device screen capture in the CLI helper.
pub const MOBILE_EXTRA_ANDROID_XML: &str = "<hierarchy><node class='android.widget.EditText' text='admin' resource-id='com.app:id/user' content-desc='username field' bounds='[0,40][300,80]' clickable='true'/><node class='android.widget.Button' content-desc='Log In' bounds='[0,100][200,150]'/></hierarchy>";
pub const MOBILE_EXTRA_IOS_XML: &str = "<hierarchy><node type='XCUIElementTypeTextField' name='usernameField' label='Username' value='admin' enabled='true' x='10.0' y='20.5' width='100' height='50'/><node type='XCUIElementTypeButton' name='Login' label='Log In' enabled='true' x='0.0' y='100.0' width='200' height='40'/></hierarchy>";

/// The default test id for the manager stake (upstream get_default_test_id()).
fn mobile_extra_default_test_id() -> String {
    let conf = oxidized_hercules::config::get_global_conf();
    let guard = conf.lock().unwrap_or_else(|p| p.into_inner());
    guard.default_test_id.clone()
}

fn mobile_extra_session_manager(session_id: &str) -> oxidized_hercules::core::mobile::appium_manager::AppiumManager {
    use oxidized_hercules::core::mobile::appium_manager::{AppiumManager, FactoryMode};
    let mut mgr = AppiumManager::new(Some(&mobile_extra_default_test_id()), 1234567890);
    let source = if oxidized_hercules::core::mobile::settings::get_device_os() == "ios" {
        MOBILE_EXTRA_IOS_XML
    } else {
        MOBILE_EXTRA_ANDROID_XML
    };
    let driver = oxidized_hercules::core::mobile::tools::FakeAppiumDriver::new(session_id)
        .with_page_source(source);
    let driver = if MOBILE_EXTRA_DRIVER_FAIL_CLASS_CHAIN.load(std::sync::atomic::Ordering::SeqCst) {
        driver.with_failing_class_chain()
    } else {
        driver
    };
    mgr.factory_mode = Some(FactoryMode::Driver);
    mgr.factory_driver = Some(Box::new(driver));
    mgr
}

/// Dispatch a single mobile-session tool operation with parsed JSON keyword arguments.
fn mobile_extra_mobile_op(
    mgr: &mut oxidized_hercules::core::mobile::appium_manager::AppiumManager,
    tool: &str,
    kwargs: &serde_json::Map<String, serde_json::Value>,
) -> Result<String, DomainError> {
    use oxidized_hercules::core::mobile::tools as mt;
    let client = mobile_extra_appium_client_available();
    let missing = |name: &str| {
        DomainError::new(
            "TypeError",
            format!("{}() missing 1 required positional argument: '{}'", tool, name),
        )
    };
    let res = match tool {
        "start_mobile_session" => mt::start_mobile_session(mgr, client),
        "close_mobile_session" => mt::close_mobile_session(mgr, client),
        "tap" => {
            let x = kwargs.get("x").ok_or_else(|| missing("x"))?;
            let y = kwargs.get("y").ok_or_else(|| missing("y"))?;
            let wait = kwargs.get("wait_before_action").unwrap_or(&serde_json::Value::Null).clone();
            let wait = if kwargs.contains_key("wait_before_action") { wait } else { serde_json::Value::from(0.0) };
            mt::tap(mgr, client, x, y, &wait)
        }
        "swipe" => {
            let sx = kwargs.get("start_x").ok_or_else(|| missing("start_x"))?;
            let sy = kwargs.get("start_y").ok_or_else(|| missing("start_y"))?;
            let ex = kwargs.get("end_x").ok_or_else(|| missing("end_x"))?;
            let ey = kwargs.get("end_y").ok_or_else(|| missing("end_y"))?;
            let dur = if kwargs.contains_key("duration_ms") { kwargs.get("duration_ms").unwrap().clone() } else { serde_json::Value::from(800) };
            mt::swipe(mgr, client, sx, sy, ex, ey, &dur)
        }
        "scroll_up" => mt::scroll_up(mgr, client),
        "scroll_down" => mt::scroll_down(mgr, client),
        "long_press_element" => {
            let id = kwargs.get("accessibility_id").ok_or_else(|| missing("accessibility_id"))?;
            let dur = if kwargs.contains_key("duration_ms") { kwargs.get("duration_ms").unwrap().clone() } else { serde_json::Value::from(1000) };
            mt::long_press_element(mgr, client, id, &dur)
        }
        "click_element" => {
            let id = kwargs.get("accessibility_id").ok_or_else(|| missing("accessibility_id"))?;
            mt::click_element(mgr, client, id)
        }
        "enter_text" => {
            let id = kwargs.get("accessibility_id").ok_or_else(|| missing("accessibility_id"))?;
            let text = kwargs.get("text").ok_or_else(|| missing("text"))?;
            mt::enter_text(mgr, client, id, text)
        }
        "clear_text" => {
            let id = kwargs.get("accessibility_id").ok_or_else(|| missing("accessibility_id"))?;
            mt::clear_text(mgr, client, id)
        }
        "press_key" => {
            let k = kwargs.get("key_name").ok_or_else(|| missing("key_name"))?;
            mt::press_key(mgr, client, k)
        }
        "press_hardware_key" => {
            let k = kwargs.get("key_name").ok_or_else(|| missing("key_name"))?;
            mt::press_hardware_key(mgr, client, k)
        }
        "press_key_sequence" => {
            let s = kwargs.get("sequence").ok_or_else(|| missing("sequence"))?;
            mt::press_key_sequence(mgr, client, s)
        }
        "press_back_button" => mt::press_back_button(mgr, client),
        "press_home_button" => mt::press_home_button(mgr, client),
        "read_mobile_screen" => {
            let refresh = kwargs.get("refresh").and_then(|v| v.as_bool()).unwrap_or(false);
            mt::read_mobile_screen(mgr, client, refresh)
        }
        "take_mobile_screenshot" => {
            let name = kwargs.get("name").and_then(|v| v.as_str()).unwrap_or("mobile_screenshot");
            mt::take_mobile_screenshot(mgr, client, Some(name))
        }
        "start_screen_recording" => mt::start_screen_recording(mgr, client),
        "stop_screen_recording" => mt::stop_screen_recording(mgr, client),
        "get_mobile_viewport_size" => mt::get_mobile_viewport_size(mgr, client),
        other => {
            return Err(DomainError::new(
                "ValueError",
                format!("unknown tool {}", utils::model_utils::python_repr_str(other)),
            ))
        }
    };
    Ok(res)
}

/// Dispatch a mobile settings getter and render the formatted value.
fn mobile_getter_value(name: &str) -> CmdResult {
    use oxidized_hercules::core::mobile::settings as ms;
    type V = serde_json::Value;
    let res: Result<V, DomainError> = match name {
        "get_device_manager" => Ok(V::String(ms::get_device_manager())),
        "get_device_os" => Ok(V::String(ms::get_device_os())),
        "get_appium_server_port" => Ok(V::from(ms::get_appium_server_port())),
        "get_appium_server_url" => Ok(V::String(ms::get_appium_server_url())),
        "get_command_timeout_seconds" => Ok(V::Number(py_json::number_from_f64_py(ms::get_command_timeout_seconds()))),
        "get_session_start_timeout_seconds" => Ok(V::Number(py_json::number_from_f64_py(ms::get_session_start_timeout_seconds()))),
        "validate_mobile_settings" => Ok(V::Array(
            ms::validate_mobile_settings().into_iter().map(V::String).collect(),
        )),
        "get_platform_name" => Ok(V::String(ms::get_platform_name())),
        "get_device_name" => Ok(V::String(ms::get_device_name())),
        "get_automation_name" => Ok(V::String(ms::get_automation_name())),
        "get_app_path" => Ok(ms::get_app_path().map(V::String).unwrap_or(V::Null)),
        "get_apk_path" => Ok(ms::get_apk_path().map(V::String).unwrap_or(V::Null)),
        "get_device_uuid" => Ok(ms::get_device_uuid().map(V::String).unwrap_or(V::Null)),
        "get_platform_version" => Ok(ms::get_platform_version().map(V::String).unwrap_or(V::Null)),
        "get_appium_capabilities" => {
            let caps = V::Object(ms::get_appium_capabilities());
            match ms::json_dump_type_error(&caps) {
                Some(msg) => Err(DomainError::new("TypeError", msg)),
                None => Ok(caps),
            }
        }
        "ui_assertions_enabled" => Ok(V::Bool(ms::ui_assertions_enabled())),
        _ => Err(DomainError::new(
            "ValueError",
            format!("unknown getter {}", utils::model_utils::python_repr_str(name)),
        )),
    };
    res.map(|v| vec![render_value(v)])
}

fn scratch_files_base() -> String {
    format!(
        "{}/herc_tmp_files_{}",
        std::env::temp_dir().display(),
        std::process::id()
    )
}

fn memory_set_test_id(test_id: &str) {
    let global = oxidized_hercules::config::get_global_conf();
    let mut guard = global.lock().unwrap_or_else(|p| p.into_inner());
    guard.set_default_test_id(test_id);
}

/// Point `TEST_DATA_PATH` at `target` and resolve `get_test_data_path()`.
fn memory_set_test_data(target: &str) -> Result<String, DomainError> {
    let mut keys = serde_json::Map::new();
    keys.insert(
        "TEST_DATA_PATH".to_string(),
        serde_json::Value::String(target.to_string()),
    );
    oxidized_hercules::config::set_global_conf_keys(&keys).map_err(cerr)?;
    let global = oxidized_hercules::config::get_global_conf();
    let guard = global.lock().unwrap_or_else(|p| p.into_inner());
    guard.get_test_data_path().map_err(cerr)
}

/// `<scratch>/herc_data` from a spec object (filename -> content, insertion
/// order); `-` = empty folder. Only the string spec is accepted.
fn memory_prepare_test_data(spec_raw: &str) -> Result<String, DomainError> {
    let root = format!("{}/herc_data", scratch_files_base());
    if std::fs::metadata(&root).map(|m| m.is_dir()).unwrap_or(false) {
        let _ = std::fs::remove_dir_all(&root);
    }
    if std::fs::create_dir_all(&root).is_err() {
        return Err(DomainError::new("OSError", format!("cannot create {}", root)));
    }
    if spec_raw != "-" {
        let spec: serde_json::Value = match py_json::parse_argv_text(spec_raw) {
            Ok(v) => v,
            Err(err) => {
                return Err(DomainError::new(
                    "ValueError",
                    format!("invalid test data files json: {}", py_json::decode_error_text(&err, spec_raw)),
                ))
            }
        };
        let dict = match spec {
            serde_json::Value::Object(m) => m,
            _ => return Err(DomainError::new("TypeError", "test data files must be an object")),
        };
        for (name, content) in &dict {
            let content_str = match content {
                serde_json::Value::String(s) => s.clone(),
                _ => return Err(DomainError::new("TypeError", "file content must be a string")),
            };
            let path = mem_py_join(&root, name);
            let parent = mem_py_dirname(&path);
            if path.contains('\0') {
                // Reject embedded NUL bytes with Python-compatible ValueError before path operations.
                return Err(DomainError::new("ValueError", "embedded null byte"));
            }
            if !parent.is_empty() {
                if let Some(spot) = py_json::find_surrogate_mark(&parent) {
                    return Err(DomainError::new("UnicodeEncodeError", py_json::unicode_encode_error_text(spot)));
                }
                py_makedirs(&parent)?;
            }
            if let Some(spot) = py_json::find_surrogate_mark(&path) {
                return Err(DomainError::new("UnicodeEncodeError", py_json::unicode_encode_error_text(spot)));
            }
            if let Some(spot) = py_json::find_surrogate_mark(&content_str) {
                return Err(DomainError::new("UnicodeEncodeError", py_json::unicode_encode_error_text(spot)));
            }
            if let Err(err) = std::fs::write(&path, py_json::collapse_doubled_nul_for_disk(&content_str)) {
                return Err(py_os_error_for(&err, &path));
            }
        }
    }
    Ok(root)
}

/// Render a JSON state value for CLI stdout (raw strings verbatim, other JSON compacted).
fn render_state_value(v: serde_json::Value) -> String {
    match v {
        serde_json::Value::String(s) => s,
        other => py_json::dump(&other),
    }
}

fn mem_err(e: oxidized_hercules::core::memory::static_data_loader::LoaderError) -> DomainError {
    DomainError::new(e.class(), e.message().to_string())
}

/// CPython errno → OSError subclass + `strerror` text (the OSError subclass
/// table of `Python/errors.c`): EISDIR → IsADirectoryError, ENOTDIR →
/// NotADirectoryError, EEXIST → FileExistsError, EACCES/EPERM →
/// PermissionError, ENOENT → FileNotFoundError; every other errno stays a
/// plain `OSError` (e.g. EROFS is NOT a PermissionError in CPython).
fn py_os_error_for(e: &std::io::Error, path: &str) -> DomainError {
    let errno = e.raw_os_error().unwrap_or(0);
    let (class, text): (&str, String) = match errno {
        2 => ("FileNotFoundError", "No such file or directory".to_string()),
        1 => ("PermissionError", "Operation not permitted".to_string()),
        13 => ("PermissionError", "Permission denied".to_string()),
        17 => ("FileExistsError", "File exists".to_string()),
        20 => ("NotADirectoryError", "Not a directory".to_string()),
        21 => ("IsADirectoryError", "Is a directory".to_string()),
        _ => {
            // CPython strerror text ≙ Rust's Display minus the
            // " (os error N)" suffix (both come from the libc table).
            let display = e.to_string();
            let text = match display.find(" (os error ") {
                Some(pos) => display[..pos].to_string(),
                None => display,
            };
            ("OSError", text)
        }
    };
    DomainError::new(class, format!("[Errno {}] {}: '{}'", errno, text, path))
}

/// Recursively create parent directories (`os.makedirs(parent, exist_ok=True)`).
fn py_makedirs(path: &str) -> Result<(), DomainError> {
    if path.contains('\0') {
        return Err(DomainError::new("ValueError", "embedded null byte"));
    }
    let (mut head, tail) = match path.rfind('/') {
        Some(pos) => (&path[..pos], &path[pos + 1..]),
        None => ("", path),
    };
    let mut tail = tail;
    if tail.is_empty() {
        // CPython posixpath.makedirs: re-split when the tail is empty.
        match head.rfind('/') {
            Some(pos) => {
                tail = &head[pos + 1..];
                head = &head[..pos];
            }
            None => {
                tail = head;
                head = "";
            }
        }
    }
    if !head.is_empty() && !tail.is_empty() && std::fs::metadata(head).is_err() {
        // Recursive call; a FileExistsError from the parent creation is
        // swallowed (CPython's race handling around os.makedirs).
        let _ = py_makedirs(head);
    }
    match std::fs::create_dir(path) {
        Ok(()) => Ok(()),
        Err(err) => {
            // exist_ok=True: only an existing DIRECTORY is acceptable.
            if std::fs::metadata(path).map(|m| m.is_dir()).unwrap_or(false) {
                Ok(())
            } else {
                Err(py_os_error_for(&err, path))
            }
        }
    }
}

fn mem_py_join(base: &str, name: &str) -> String {
    if name.starts_with('/') {
        return name.to_string();
    }
    if base.ends_with('/') {
        format!("{}{}", base, name)
    } else {
        format!("{}/{}", base, name)
    }
}

fn mem_py_dirname(path: &str) -> String {
    let i = path.rfind('/').map(|p| p + 1).unwrap_or(0);
    let head = &path[..i];
    if head.is_empty() || head.chars().all(|c| c == '/') {
        return head.to_string();
    }
    head.trim_end_matches('/').to_string()
}


/// Shared workspace roots for file-handler CLI commands (wiped before each command run).
const FH_WS: &str = "/tmp/hercules_workspace/fh_ws";
const FH_TD: &str = "/tmp/hercules_workspace/fh_td";

fn fh_seed(spec_raw: &str) -> Result<(), DomainError> {
    for dir in [FH_WS, FH_TD] {
        if std::fs::metadata(dir).map(|m| m.is_dir()).unwrap_or(false) {
            let _ = std::fs::remove_dir_all(dir);
        }
        if std::fs::create_dir_all(dir).is_err() {
            return Err(DomainError::new("OSError", format!("cannot create {}", dir)));
        }
    }
    if spec_raw != "-" {
        let spec: serde_json::Value = match py_json::parse_argv_text(spec_raw) {
            Ok(v) => v,
            Err(err) => {
                return Err(DomainError::new(
                    "ValueError",
                    format!("invalid file seed json: {}", py_json::decode_error_text(&err, spec_raw)),
                ))
            }
        };
        let dict = match spec {
            serde_json::Value::Object(m) => m,
            _ => return Err(DomainError::new("TypeError", "file seed must be an object")),
        };
        for (root_name, root) in [("ws", FH_WS), ("td", FH_TD)] {
            if let Some(files) = dict.get(root_name) {
                let files = match files {
                    serde_json::Value::Object(m) => m,
                    _ => {
                        return Err(DomainError::new(
                            "TypeError",
                            format!("file seed {} must be an object", root_name),
                        ))
                    }
                };
                for (rel, content) in files {
                    let content_str = match content {
                        serde_json::Value::String(s) => s.clone(),
                        _ => return Err(DomainError::new("TypeError", "file content must be a string")),
                    };
                    let path = mem_py_join(root, rel);
                    let parent = mem_py_dirname(&path);
                    if !parent.is_empty() {
                        py_makedirs(&parent)?;
                    }
                    if let Err(err) = std::fs::write(&path, py_json::collapse_doubled_nul_for_disk(&content_str)) {
                        return Err(py_os_error_for(&err, &path));
                    }
                }
            }
        }
        if let Some(dirs) = dict.get("dirs") {
            let dirs = match dirs {
                serde_json::Value::Array(items) => items,
                _ => return Err(DomainError::new("TypeError", "file seed dirs must be a list")),
            };
            for rel in dirs {
                let rel = match rel {
                    serde_json::Value::String(s) => s.clone(),
                    _ => return Err(DomainError::new("TypeError", "file seed dirs entries must be strings")),
                };
                let path = mem_py_join(FH_WS, &rel);
                py_makedirs(&path)?;
            }
        }
        if let Some(links) = dict.get("links") {
            let links = match links {
                serde_json::Value::Object(m) => m,
                _ => return Err(DomainError::new("TypeError", "file seed links must be an object")),
            };
            for (rel, target) in links {
                let target = match target {
                    serde_json::Value::String(s) => s.clone(),
                    _ => return Err(DomainError::new("TypeError", "file content must be a string")),
                };
                let link_path = mem_py_join(FH_WS, rel);
                let parent = mem_py_dirname(&link_path);
                if !parent.is_empty() {
                    py_makedirs(&parent)?;
                }
                if let Err(err) = std::os::unix::fs::symlink(mem_py_join(FH_WS, &target), &link_path) {
                    return Err(py_os_error_for(&err, &link_path));
                }
            }
        }
    }
    let mut keys = serde_json::Map::new();
    keys.insert("PROJECT_SOURCE_ROOT".to_string(), serde_json::Value::String(FH_WS.to_string()));
    keys.insert("TEST_DATA_PATH".to_string(), serde_json::Value::String(FH_TD.to_string()));
    oxidized_hercules::config::set_global_conf_keys(&keys).map_err(cerr)
}

/// Seed deterministic temporary test files from a spec object (`-` leaves an empty folder).
fn pdf_cleanup_seed(spec_raw: &str) -> Result<(), DomainError> {
    let base = format!("{}/cleanup", scratch_files_base());
    if std::fs::metadata(&base).map(|m| m.is_dir()).unwrap_or(false) {
        let _ = std::fs::remove_dir_all(&base);
    }
    if std::fs::create_dir_all(&base).is_err() {
        return Err(DomainError::new("OSError", format!("cannot create {}", base)));
    }
    if spec_raw != "-" {
        let spec: serde_json::Value = match py_json::parse_argv_text(spec_raw) {
            Ok(v) => v,
            Err(err) => {
                return Err(DomainError::new(
                    "ValueError",
                    format!("invalid cleanup seed json: {}", py_json::decode_error_text(&err, spec_raw)),
                ))
            }
        };
        let dict = match spec {
            serde_json::Value::Object(m) => m,
            _ => return Err(DomainError::new("TypeError", "cleanup seed must be an object")),
        };
        for (name, content) in &dict {
            let content_str = match content {
                serde_json::Value::String(s) => s.clone(),
                _ => return Err(DomainError::new("TypeError", "file content must be a string")),
            };
            let path = mem_py_join(&base, name);
            let parent = mem_py_dirname(&path);
            if !parent.is_empty() {
                py_makedirs(&parent)?;
            }
            if let Err(err) = std::fs::write(&path, py_json::collapse_doubled_nul_for_disk(&content_str)) {
                return Err(py_os_error_for(&err, &path));
            }
        }
    }
    Ok(())
}

/// Read a required JSON object field, surfacing `KeyError` or `TypeError` on invalid input.
fn py_dict_get_required<'a>(v: &'a serde_json::Value, key: &str) -> Result<&'a serde_json::Value, DomainError> {
    match v {
        serde_json::Value::Object(map) => map
            .get(key)
            .ok_or_else(|| DomainError::new("KeyError", format!("'{}'", key))),
        serde_json::Value::Array(_) => Err(DomainError::new(
            "TypeError",
            "list indices must be integers or slices, not str",
        )),
        serde_json::Value::String(_) => Err(DomainError::new(
            "TypeError",
            "string indices must be integers, not 'str'",
        )),
        other => Err(DomainError::new(
            "TypeError",
            format!("'{}' object is not subscriptable", py_type_name(other)),
        )),
    }
}

fn junit_tmp_base() -> String {
    let base = format!("{}/herc_tmp_files_{}/junit", std::env::temp_dir().display(), std::process::id());
    let _ = std::fs::remove_dir_all(&base);
    let _ = std::fs::create_dir_all(&base);
    base
}

fn junit_opts_json(raw: &str) -> Result<serde_json::Value, DomainError> {
    let v: serde_json::Value = match py_json::parse_argv_text(raw) {
        Ok(v) => v,
        Err(err) => return Err(DomainError::new("ValueError", format!("invalid opts json: {}", py_json::decode_error_text(&err, raw)))),
    };
    if !v.is_object() {
        return Err(DomainError::new("TypeError", "opts must be an object"));
    }
    Ok(v)
}

fn junit_strict_apply(opts: &serde_json::Value) {
    let strict = matches!(opts.get("strict"), Some(serde_json::Value::String(s)) if s == "1")
        || matches!(opts.get("strict"), Some(serde_json::Value::Bool(true)));
    if strict {
        std::env::set_var("STRICT_VERDICT", "true");
    } else {
        std::env::remove_var("STRICT_VERDICT");
    }
}

fn junit_ledger_prepare(opts: &serde_json::Value, base: &str) -> Result<Option<String>, DomainError> {
    let Some(ledger) = opts.get("ledger") else { return Ok(None) };
    let Some(entries) = ledger.as_array() else {
        return Err(DomainError::new("TypeError", "ledger must be an array"));
    };
    let proofs_dir = format!("{base}/proofs");
    let _ = std::fs::create_dir_all(&proofs_dir);
    let mut content = String::new();
    for e in entries {
        content.push_str(&py_json::dump(e));
        content.push('\n');
    }
    std::fs::write(format!("{proofs_dir}/assertion_logs.log"), content.as_bytes())
        .map_err(|e| DomainError::new("OSError", format!("cannot write ledger: {}", e)))?;
    Ok(Some(proofs_dir))
}

/// Per-invocation output path under the junit scratch base.
fn junit_out_path(opts: &serde_json::Value, base: &str, default_name: &str) -> String {
    let name = opts.get("out_name").and_then(|v| v.as_str()).unwrap_or(default_name);
    format!("{base}/{}", name)
}

fn junit_emit(path: &str) -> CmdResult {
    let content = std::fs::read_to_string(path)
        .map_err(|e| DomainError::new("OSError", format!("cannot read generated xml {}: {}", path, e)))?;
    Ok(vec![path.to_string(), py_json::dump(&serde_json::Value::String(content))])
}

fn llm_validate_messages(messages: &serde_json::Value) -> Result<(), DomainError> {
    let items = match messages.as_array() {
        Some(items) => items,
        None => {
            return Err(DomainError::new(
                "TypeError",
                format!("'{}' object is not iterable", py_type_name(&messages)),
            ))
        }
    };
    for spec in items {
        let mtype_ok = spec
            .as_object()
            .and_then(|obj| obj.get("type"))
            .map(|t| t.is_string())
            .unwrap_or(false);
        if !mtype_ok {
            return Err(DomainError::new(
                "ValueError",
                "message entries must be objects with a 'type' string",
            ));
        }
        let mtype = spec["type"].as_str().unwrap_or("");
        if !matches!(mtype, "ai" | "human" | "system") {
            return Err(DomainError::new("ValueError", format!("unknown message type: {mtype}")));
        }
    }
    Ok(())
}

fn need1<'a>(args: &'a [String], usage: &str) -> &'a str {
    if args.len() < 1 {
        die_usage(usage);
    }
    args[0].as_str()
}

/// Ensure `args` is empty or exit with usage text.
fn need0(args: &[String], usage: &str) {
    if !args.is_empty() {
        die_usage(usage);
    }
}

fn parse_opts_object(raw: &str, what: &str) -> Result<serde_json::Map<String, serde_json::Value>, DomainError> {
    let parsed: serde_json::Value = match py_json::parse_argv_text(raw) {
        Ok(v) => v,
        Err(err) => return Err(DomainError::new("ValueError", format!("invalid {} json: {}", what, py_json::decode_error_text(&err, raw)))),
    };
    match parsed {
        serde_json::Value::Object(map) => Ok(map),
        _ => Err(DomainError::new("TypeError", "opts must be an object")),
    }
}

fn mcp_apply_env(obj: &serde_json::Map<String, serde_json::Value>) -> Result<(), DomainError> {
    match obj.get("env") {
        None | Some(serde_json::Value::Null) => Ok(()),
        Some(serde_json::Value::Object(env)) => {
            for (k, v) in env {
                match v {
                    serde_json::Value::String(s) => std::env::set_var(k, s),
                    _ => return Err(DomainError::new("TypeError", "env values must be strings")),
                }
            }
            Ok(())
        }
        Some(_) => Err(DomainError::new("TypeError", "env must be an object")),
    }
}

fn opt_mode(obj: &serde_json::Map<String, serde_json::Value>) -> Result<String, DomainError> {
    match obj.get("mode") {
        Some(serde_json::Value::String(s)) => Ok(s.clone()),
        _ => Err(DomainError::new("TypeError", "mode must be a string")),
    }
}

fn opt_string(obj: &serde_json::Map<String, serde_json::Value>, key: &str) -> Result<String, DomainError> {
    match obj.get(key) {
        Some(serde_json::Value::String(s)) => Ok(s.clone()),
        _ => Err(DomainError::new("TypeError", format!("{} must be a string", key))),
    }
}

fn opt_optional_string(obj: &serde_json::Map<String, serde_json::Value>, key: &str) -> Result<Option<String>, DomainError> {
    match obj.get(key) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(DomainError::new("TypeError", format!("{} must be a string or null", key))),
    }
}

fn opt_string_list(obj: &serde_json::Map<String, serde_json::Value>, key: &str) -> Result<Vec<String>, DomainError> {
    match obj.get(key) {
        None | Some(serde_json::Value::Null) => Ok(Vec::new()),
        Some(serde_json::Value::Array(items)) => {
            let mut out = Vec::new();
            for item in items {
                match item {
                    serde_json::Value::String(s) => out.push(s.clone()),
                    _ => return Err(DomainError::new("TypeError", format!("{} must be a list of strings", key))),
                }
            }
            Ok(out)
        }
        Some(_) => Err(DomainError::new("TypeError", format!("{} must be a list of strings", key))),
    }
}

fn bool_str(b: bool) -> &'static str {
    if b { "true" } else { "false" }
}

#[cfg(test)]
mod memory_path_tests {
    use super::*;

    #[test]
    fn py_os_error_for_maps_cpython_errno_classes() {
        let err = py_os_error_for(&std::io::Error::from_raw_os_error(21), "/tmp/herc_read/");
        assert_eq!(err.class, "IsADirectoryError");
        assert_eq!(err.message, "[Errno 21] Is a directory: '/tmp/herc_read/'");

        let err = py_os_error_for(&std::io::Error::from_raw_os_error(20), "/tmp/f/b");
        assert_eq!(err.class, "NotADirectoryError");
        assert_eq!(err.message, "[Errno 20] Not a directory: '/tmp/f/b'");

        let err = py_os_error_for(&std::io::Error::from_raw_os_error(17), "/tmp/f/a");
        assert_eq!(err.class, "FileExistsError");
        assert_eq!(err.message, "[Errno 17] File exists: '/tmp/f/a'");

        let err = py_os_error_for(&std::io::Error::from_raw_os_error(13), "/tmp/f");
        assert_eq!(err.class, "PermissionError");
        assert_eq!(err.message, "[Errno 13] Permission denied: '/tmp/f'");

        // EROFS has no CPython subclass — plain OSError with the libc text.
        let err = py_os_error_for(&std::io::Error::from_raw_os_error(30), "/tmp/f");
        assert_eq!(err.class, "OSError");
        assert_eq!(err.message, "[Errno 30] Read-only file system: '/tmp/f'");
    }

    #[test]
    fn py_makedirs_matches_os_makedirs_exist_ok() {
        let base = std::env::temp_dir().join("herc_makedirs_test");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("mkdir base");
        let nested = base.join("a/b");
        py_makedirs(nested.to_str().unwrap()).expect("nested");
        assert!(nested.is_dir());
        // exist_ok=True over an existing dir is a no-op.
        py_makedirs(nested.to_str().unwrap()).expect("existing dir");
        // exist_ok=True over an existing FILE raises FileExistsError [17].
        let file = base.join("f");
        std::fs::write(&file, "x").expect("write");
        let err = py_makedirs(file.to_str().unwrap()).expect_err("file exists");
        assert_eq!(err.class, "FileExistsError");
        assert_eq!(
            err.message,
            format!("[Errno 17] File exists: '{}'", file.display())
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn memory_nul_path_is_value_error() {
        let err = py_makedirs("/tmp/with\0null").expect_err("nul");
        assert_eq!(err.class, "ValueError");
        assert_eq!(err.message, "embedded null byte");
    }

    #[test]
    fn memory_files_json_real_nul_writes_one_byte_per_nul() {
        let root = memory_prepare_test_data(
            r#"{"n1.yaml": "k: a\u0000b\n", "n2.yaml": "k: a\u0000\u0000b\n", "n3.yaml": "k: a\u0000\u0000\u0000b\n", "n4.yaml": "k: a\u0000\u0000\u0000\u0000b\n", "g.yaml": "k: a\u0007b\n"}"#,
        )
        .expect("prepare");
        let read = |name: &str| -> Vec<u8> {
            std::fs::read(format!("{root}/{name}")).expect("read")
        };
        assert_eq!(read("n1.yaml"), b"k: a\x00b\n".to_vec());
        assert_eq!(read("n2.yaml"), b"k: a\x00\x00b\n".to_vec());
        assert_eq!(read("n3.yaml"), b"k: a\x00\x00\x00b\n".to_vec());
        assert_eq!(read("n4.yaml"), b"k: a\x00\x00\x00\x00b\n".to_vec());
        // Guard: content without NUL is written verbatim.
        assert_eq!(read("g.yaml"), b"k: a\x07b\n".to_vec());
    }
}
