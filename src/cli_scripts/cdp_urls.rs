
use super::{need, exit1, script_root, ScriptError, ScriptResult};
use serde_json::Value;

/// `urllib.parse.quote(s)` defaults: unreserved `A-Za-z0-9_.-~` plus safe `\/`.
pub(super) fn py_quote(s: &str) -> String {
    let mut out = String::new();
    for b in s.as_bytes() {
        let c = *b as char;
        if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-' | '~' | '/') {
            out.push(c);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

fn env_value(mode: &str, fallback: &'static str, key: &'static str) -> String {
    match mode {
        "-" => fallback.to_string(),
        "empty" => String::new(),
        _ => std::env::var(key).unwrap_or_else(|_| fallback.to_string()),
    }
}

fn split_token(pw_output: &str) -> Result<String, ScriptError> {
    // `subprocess.getoutput('playwright --version').strip().split()[1]`
    let stripped = pw_output.trim();
    match stripped.split_whitespace().nth(1) {
        Some(tok) => Ok(tok.to_string()),
        None => Err(exit1("IndexError: list index out of range")),
    }
}

fn run_cdp(args: &[String], name: &str, usage: &str) -> Result<ScriptResult, ScriptError> {
    need(args, 3, usage)?;
    let root = script_root(name)?;
    std::env::set_current_dir(&root).map_err(|e| super::py_os_error_for(&e, &root))?;
    let env_keys: [&str; 2] = if name == "bs" {
        ["BROWSERSTACK_USERNAME", "BROWSERSTACK_ACCESS_KEY"]
    } else {
        ["LAMBDATEST_USERNAME", "LAMBDATEST_ACCESS_KEY"]
    };
    for k in env_keys {
        std::env::remove_var(k);
    }
    for (k, mode) in env_keys.iter().zip([&args[1], &args[2]]) {
        if mode != "-" {
            std::env::set_var(k, mode);
        }
    }
    let playwright_version = split_token(&args[0])?;

    let (caps, url_base) = if name == "bs" {
        let caps = serde_json::json!({
            "os": "osx",
            "os_version": "catalina",
            "browser": "chrome",
            "browser_version": "latest",
            "browserstack.username": env_value(&args[1], "BROWSERSTACK_USERNAME", "BROWSERSTACK_USERNAME"),
            "browserstack.accessKey": env_value(&args[2], "BROWSERSTACK_ACCESS_KEY", "BROWSERSTACK_ACCESS_KEY"),
            "project": "My First Project",
            "build": "playwright-python-1",
            "name": "My First Test",
            "buildTag": "reg",
            "resolution": "1280x1024",
            "browserstack.local": "false",
            "browserstack.localIdentifier": "local_connection_name",
            "browserstack.playwrightVersion": "1.latest",
            "client.playwrightVersion": "1.latest",
            "browserstack.debug": "true",
            "browserstack.console": "info",
            "browserstack.networkLogs": "true",
            "browserstack.interactiveDebugging": "true",
        });
        (caps, "wss://cdp.browserstack.com/playwright?caps=")
    } else {
        let caps = serde_json::json!({
            "browserName": "Chrome",
            "browserVersion": "latest",
            "LT:Options": {
                "platform": "Windows 11",
                "build": "Playwright Python Build",
                "name": "Playwright Test",
                "user": env_value(&args[1], "LAMBDATEST_USERNAME", "LAMBDATEST_USERNAME"),
                "accessKey": env_value(&args[2], "LAMBDATEST_ACCESS_KEY", "LAMBDATEST_ACCESS_KEY"),
                "network": true,
                "video": true,
                "console": true,
                "tunnel": false,
                "playwrightClientVersion": "1.latest",
            },
        });
        (caps, "wss://cdp.lambdatest.com/playwright?capabilities=")
    };

    // overwrite the dynamic version field in place (same insertion position)
    let caps = match caps {
        Value::Object(mut m) => {
            if name == "bs" {
                m.insert("client.playwrightVersion".to_string(), Value::String(playwright_version));
            } else if let Some(Value::Object(lt)) = m.get_mut("LT:Options") {
                lt.insert("playwrightClientVersion".to_string(), Value::String(playwright_version));
            }
            Value::Object(m)
        }
        other => other,
    };

    let raw_caps = super::jsonfmt::dump_default(&caps);
    let url = format!("{url_base}{}", py_quote(&raw_caps));
    Ok(ScriptResult { items: vec![url], rc: 0 })
}

pub fn run_bs(args: &[String]) -> Result<ScriptResult, ScriptError> {
    run_cdp(args, "bs", "bs-cdp <pw-output> <username-mode> <accesskey-mode>")
}

pub fn run_lt(args: &[String]) -> Result<ScriptResult, ScriptError> {
    run_cdp(args, "lt", "lt-cdp <pw-output> <username-mode> <accesskey-mode>")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quote_matches_urllib_default() {
        assert_eq!(py_quote("{\"a\": 1}"), "%7B%22a%22%3A%201%7D");
        assert_eq!(py_quote("a/b~c_d.e-f"), "a/b~c_d.e-f");
        assert_eq!(py_quote("\u{fc}"), "%C3%BC");
        assert_eq!(py_quote("\\u00fc"), "%5Cu00fc");
    }

    #[test]
    fn split_token_reports_index_error() {
        assert_eq!(split_token("1.2.3").is_err(), true);
        assert_eq!(split_token("Version 1.50.0").unwrap(), "1.50.0");
        assert_eq!(split_token("Playwright Version 9.9.9").unwrap(), "Version");
    }
}
