#![forbid(unsafe_code)]

use serde_json::{Map, Value};

use crate::config::py_truthy;
use crate::utils::model_utils::python_repr;

/// Upstream `_normalize_platform` (capabilities.py L17-20):
/// `(platform or "").strip().lower()`, `startswith("ios")` → ios else android.
/// Never fails.
pub fn normalize_platform(platform: &str) -> String {
    let value = super::py_strip(platform).to_lowercase();
    if value.starts_with("ios") {
        "ios".to_string()
    } else {
        "android".to_string()
    }
}

/// Python `str(value)` per JSON type (capabilities `str(platform_version)`
/// etc.): strings pass through, `True`/`False` keep Python capitalization,
/// numbers render via the Python repr (int digits verbatim, `14.5`, `1e+16`),
/// containers via the Python repr shape (`[1, 'a']`, `{'a': 1}`).
fn py_str_of_value(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => python_repr(other),
    }
}

pub fn build_capabilities_for(
    platform: &str,
    device_name: &Value,
    automation_name: Option<&Value>,
    app: Option<&Value>,
    platform_version: Option<&Value>,
    udid: Option<&Value>,
    extra: Option<&Map<String, Value>>,
) -> Map<String, Value> {
    let normalized = normalize_platform(platform);
    let mut caps = Map::new();
    if normalized == "ios" {
        caps.insert("platformName".to_string(), Value::String("iOS".to_string()));
        caps.insert("deviceName".to_string(), device_name.clone());
        caps.insert(
            "automationName".to_string(),
            match automation_name {
                Some(v) if py_truthy(v) => v.clone(),
                _ => Value::String("XCUITest".to_string()),
            },
        );
        caps.insert("wdaLaunchTimeout".to_string(), Value::from(120000));
        caps.insert("wdaConnectionTimeout".to_string(), Value::from(120000));
        caps.insert("shouldUseSingletonTestManager".to_string(), Value::Bool(false));
        caps.insert("showXcodeLog".to_string(), Value::Bool(true));
        caps.insert("includeSafariInWebviews".to_string(), Value::Bool(true));
        caps.insert("maxTypingFrequency".to_string(), Value::from(60));
        caps.insert("fullReset".to_string(), Value::Bool(false));
        caps.insert("noReset".to_string(), Value::Bool(false));
        caps.insert("webviewConnectTimeout".to_string(), Value::from(90000));
        caps.insert("newCommandTimeout".to_string(), Value::from(300));
    } else {
        caps.insert("platformName".to_string(), Value::String("Android".to_string()));
        caps.insert("deviceName".to_string(), device_name.clone());
        caps.insert(
            "automationName".to_string(),
            match automation_name {
                Some(v) if py_truthy(v) => v.clone(),
                _ => Value::String("UiAutomator2".to_string()),
            },
        );
        caps.insert("noReset".to_string(), Value::Bool(false));
        caps.insert("newCommandTimeout".to_string(), Value::from(300));
        caps.insert("settings[waitForIdleTimeout]".to_string(), Value::from(0));
    }

    if let Some(v) = platform_version {
        if py_truthy(v) {
            caps.insert("platformVersion".to_string(), Value::String(py_str_of_value(v)));
        }
    }
    if let Some(v) = udid {
        if py_truthy(v) {
            caps.insert("udid".to_string(), Value::String(py_str_of_value(v)));
        }
    }
    if let Some(v) = app {
        if py_truthy(v) {
            caps.insert("app".to_string(), Value::String(py_str_of_value(v)));
        }
    }

    if let Some(extra) = extra {
        if !extra.is_empty() {
            // dict.update: existing keys keep their position, new keys append.
            for (k, v) in extra {
                caps.insert(k.clone(), v.clone());
            }
        }
    }
    caps
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn build(platform: &str, opts: Value) -> String {
        let obj = opts.as_object().cloned().unwrap_or_default();
        let caps = build_capabilities_for(
            platform,
            obj.get("device_name").unwrap_or(&Value::Null),
            obj.get("automation_name"),
            obj.get("app"),
            obj.get("platform_version"),
            obj.get("udid"),
            obj.get("extra").and_then(Value::as_object),
        );
        crate::utils::py_json::dump(&Value::Object(caps))
    }

    #[test]
    fn android_base_block_is_byte_exact() {
        assert_eq!(
            build("android", json!({"device_name": "emulator-5554"})),
            "{\"platformName\":\"Android\",\"deviceName\":\"emulator-5554\",\"automationName\":\
             \"UiAutomator2\",\"noReset\":false,\"newCommandTimeout\":300,\
             \"settings[waitForIdleTimeout]\":0}"
        );
    }

    /// Full iOS block (13 keys) in the upstream literal order.
    #[test]
    fn ios_base_block_is_byte_exact() {
        assert_eq!(
            build("ios", json!({"device_name": "iPhone Simulator"})),
            "{\"platformName\":\"iOS\",\"deviceName\":\"iPhone Simulator\",\"automationName\":\
             \"XCUITest\",\"wdaLaunchTimeout\":120000,\"wdaConnectionTimeout\":120000,\
             \"shouldUseSingletonTestManager\":false,\"showXcodeLog\":true,\
             \"includeSafariInWebviews\":true,\"maxTypingFrequency\":60,\"fullReset\":false,\
             \"noReset\":false,\"webviewConnectTimeout\":90000,\"newCommandTimeout\":300}"
        );
    }

    #[test]
    fn platform_normalization_variants() {
        assert_eq!(normalize_platform("iOS"), "ios");
        assert_eq!(normalize_platform("IOS"), "ios");
        assert_eq!(normalize_platform(" ios "), "ios");
        assert_eq!(normalize_platform("ios17"), "ios");
        assert_eq!(normalize_platform("ANDROID"), "android");
        assert_eq!(normalize_platform(""), "android");
        assert_eq!(normalize_platform("windows"), "android");
        assert_eq!(normalize_platform("iosx"), "ios");
        assert_eq!(build("iosx", json!({"device_name": "d"})).contains("\"platformName\":\"iOS\""), true);
        assert_eq!(build("windows", json!({"device_name": "d"})).contains("\"platformName\":\"Android\""), true);
    }

    #[test]
    fn automation_name_python_or_semantics() {
        // Truthy override wins verbatim (whitespace is truthy in Python).
        assert!(build("android", json!({"device_name": "d", "automation_name": "Flutter"}))
            .contains("\"automationName\":\"Flutter\""));
        assert!(build("android", json!({"device_name": "d", "automation_name": " "}))
            .contains("\"automationName\":\" \""));
        // Falsy → platform default (missing, empty, null, 0, false).
        for falsy in [json!(""), json!(null), json!(0), json!(false)] {
            let opts = json!({"device_name": "d", "automation_name": falsy});
            let android = build("android", opts.clone());
            assert!(android.contains("\"automationName\":\"UiAutomator2\""), "{android}");
            assert!(build("ios", opts).contains("\"automationName\":\"XCUITest\""));
        }
    }

    #[test]
    fn optional_keys_truthiness_and_str_rendering() {
        assert!(build("android", json!({"device_name": "d", "platform_version": 14}))
            .contains("\"platformVersion\":\"14\""));
        assert!(build("android", json!({"device_name": "d", "platform_version": 14.5}))
            .contains("\"platformVersion\":\"14.5\""));
        // str(True) == "True"
        assert!(build("android", json!({"device_name": "d", "platform_version": true}))
            .contains("\"platformVersion\":\"True\""));
        // Falsy optionals are skipped (0, "", null, false).
        for falsy in [json!(0), json!(""), json!(null), json!(false)] {
            let out = build("android", json!({"device_name": "d", "platform_version": falsy}));
            assert!(!out.contains("platformVersion"), "{out}");
        }
        // Order: platformVersion, udid, app (upstream assignment order).
        let out = build(
            "android",
            json!({"device_name": "d", "app": "/x/a.apk", "platform_version": "14", "udid": "u1"}),
        );
        let pv = out.find("\"platformVersion\"").unwrap_or(0);
        let ud = out.find("\"udid\"").unwrap_or(0);
        let app = out.find("\"app\"").unwrap_or(0);
        assert!(pv < ud && ud < app, "{out}");
    }

    #[test]
    fn extra_overrides_keep_position_and_append_new_keys() {
        assert_eq!(
            build("android", json!({"device_name": "d", "extra": {"platformName": "Foo", "newCommandTimeout": 1}})),
            "{\"platformName\":\"Foo\",\"deviceName\":\"d\",\"automationName\":\"UiAutomator2\",\
             \"noReset\":false,\"newCommandTimeout\":1,\"settings[waitForIdleTimeout]\":0}"
        );
        // Empty dict / null extra are no-ops (Python truthiness).
        let base = build("android", json!({"device_name": "d"}));
        assert_eq!(build("android", json!({"device_name": "d", "extra": {}})), base);
        assert_eq!(build("android", json!({"device_name": "d", "extra": null})), base);
        // New keys append at the tail (unicode included).
        let out = build(
            "android",
            json!({"device_name": "d", "extra": {"ключ": "значение", "appium:autoGrantPermissions": true}}),
        );
        assert!(out.ends_with(",\"ключ\":\"значение\",\"appium:autoGrantPermissions\":true}"), "{out}");
    }

    #[test]
    fn device_name_is_inserted_verbatim() {
        assert!(build("android", json!({"device_name": null})).contains("\"deviceName\":null"));
        assert!(build("android", json!({"device_name": 5})).contains("\"deviceName\":5"));
    }
}
