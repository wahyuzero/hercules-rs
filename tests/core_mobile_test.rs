
#![forbid(unsafe_code)]

use std::sync::{Mutex, OnceLock};

use oxidized_hercules::core::mobile::capabilities::build_capabilities_for;
use oxidized_hercules::core::mobile::keymaps::{android_metastate, expand_key_sequence};
use oxidized_hercules::core::mobile::settings;
use oxidized_hercules::utils::py_json;
use serde_json::{json, Value};

/// Serializes every test: the settings warn registry, the config singleton
/// and the process environment are process-global and cargo runs test
/// threads in parallel.
fn mobile_lock() -> &'static Mutex<()> {
    static CELL: OnceLock<Mutex<()>> = OnceLock::new();
    CELL.get_or_init(|| Mutex::new(()))
}

struct EnvGuard {
    key: &'static str,
}
impl EnvGuard {
    fn set(key: &'static str, value: &str) -> Self {
        std::env::set_var(key, value);
        Self { key }
    }
}
impl Drop for EnvGuard {
    fn drop(&mut self) {
        std::env::remove_var(self.key);
    }
}

fn scrub_and_set(envs: &[(&str, Option<&str>)]) {
    for (k, v) in envs {
        match v {
            Some(value) => std::env::set_var(k, value),
            None => std::env::remove_var(k),
        }
    }
}

/// Upstream composition (appium_manager previews the session caps): settings
/// getters feed `build_capabilities` / `reconcile_platform_name`.
#[test]
fn settings_feed_capability_builder_per_device_os() {
    let _seq = mobile_lock().lock().unwrap_or_else(|p| p.into_inner());
    settings::reset_warn_state();
    scrub_and_set(&[("DEVICE_OS", Some("ios")), ("DEVICE_NAME", Some("Test Sim"))]);
    let caps = build_capabilities_for(
        &settings::get_device_os(),
        &Value::String(settings::get_device_name()),
        Some(&Value::String(settings::get_automation_name())),
        None,
        None,
        None,
        None,
    );
    assert_eq!(
        py_json::dump(&Value::Object(caps)),
        "{\"platformName\":\"iOS\",\"deviceName\":\"Test Sim\",\"automationName\":\"XCUITest\",\
         \"wdaLaunchTimeout\":120000,\"wdaConnectionTimeout\":120000,\
         \"shouldUseSingletonTestManager\":false,\"showXcodeLog\":true,\
         \"includeSafariInWebviews\":true,\"maxTypingFrequency\":60,\"fullReset\":false,\
         \"noReset\":false,\"webviewConnectTimeout\":90000,\"newCommandTimeout\":300}"
    );
    // DEVICE_OS decides everything; the deprecated PLATFORM_NAME is ignored.
    scrub_and_set(&[("DEVICE_OS", None), ("DEVICE_NAME", None)]);
    assert_eq!(settings::get_platform_name(), "Android");
    settings::reset_warn_state();
}

/// Press-order chain: the expanded sequence's modifier keycodes map to the
/// meta-state masks consumed by `appium_manager`.
#[test]
fn key_sequence_expansion_feeds_metastate_masks() {
    let expanded = expand_key_sequence("ctrl+shift+a,Enter,5").unwrap_or_default();
    assert_eq!(expanded.len(), 3);
    let mut masks = Vec::new();
    for (mods, code) in &expanded {
        let state = android_metastate(
            &mods.iter().map(|m| py_json::big::Big::from_i64(*m)).collect::<Vec<_>>(),
        )
        .unwrap_or_default();
        masks.push((state, *code));
    }
    assert_eq!(masks, vec![(12353, 29), (0, 66), (0, 12)]);
}

/// Verify the warn-once registry resets cleanly per simulated invocation.
#[test]
fn warn_once_registry_resets_per_simulated_invocation() {
    let _seq = mobile_lock().lock().unwrap_or_else(|p| p.into_inner());
    for _ in 0..2 {
        settings::reset_warn_state();
        let _env = EnvGuard::set("APPIUM_SERVER_PORT", "70000");
        settings::begin_warning_capture();
        let _ = settings::get_appium_server_port();
        let _ = settings::get_appium_server_port();
        let msgs = settings::end_warning_capture();
        assert_eq!(
            msgs,
            vec!["Invalid APPIUM_SERVER_PORT '70000' (must be an integer 1-65535); falling back to 4723"]
        );
        assert_eq!(settings::warn_state_snapshot().len(), 1);
    }
    settings::reset_warn_state();
}

#[test]
fn ui_assertions_setting_flows_through_config() {
    let _seq = mobile_lock().lock().unwrap_or_else(|p| p.into_inner());
    let mut keys = serde_json::Map::new();
    keys.insert("ENABLE_UI_ASSERTIONS".to_string(), json!("1"));
    let _ = oxidized_hercules::config::set_global_conf_keys(&keys);
    assert!(settings::ui_assertions_enabled());
    let conf = oxidized_hercules::config::get_global_conf();
    let mut guard = conf.lock().unwrap_or_else(|p| p.into_inner());
    guard.get_config_mut().remove("ENABLE_UI_ASSERTIONS");
    drop(guard);
    assert!(!settings::ui_assertions_enabled());
}
