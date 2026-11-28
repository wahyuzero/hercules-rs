#![forbid(unsafe_code)]

use std::sync::{Mutex, OnceLock};

use serde_json::Value;

use crate::core::memory::state_handler::{
    clear_runtime_state, get_run_data_for_test_id, get_stored_data_for_test_id,
};
use crate::core::memory::static_data_loader::{load_data, LoaderError};

/// Upstream `StaticLTM` — the built memory snapshot.
#[derive(Debug, Clone)]
pub struct StaticLtm {
    /// Upstream `self.consolidated_data`.
    pub consolidated_data: String,
}

/// Upstream class state `_instance` + `_loaded_for`.
struct LtmCache {
    instance: Option<StaticLtm>,
    loaded_for: Option<String>,
}

fn ltm_cache() -> &'static Mutex<LtmCache> {
    static CELL: OnceLock<Mutex<LtmCache>> = OnceLock::new();
    CELL.get_or_init(|| Mutex::new(LtmCache { instance: None, loaded_for: None }))
}

pub fn get_user_ltm(test_data_path: &str) -> Result<String, LoaderError> {
    get_user_ltm_for_test_id(test_data_path, &current_test_id())
}

/// Parametric core of [`get_user_ltm`] using an explicit run configuration snapshot.
pub fn get_user_ltm_for_test_id(test_data_path: &str, test_id: &str) -> Result<String, LoaderError> {
    let mut cache = ltm_cache().lock().unwrap_or_else(|p| p.into_inner());
    let cache_hit = cache.instance.is_some() && cache.loaded_for.as_deref() == Some(test_data_path);
    if !cache_hit {
        // The stored/run state is process-global (keyed by test id): when the
        // test-data path changes it belongs to the previous suite, so drop it
        // before folding it into the fresh memory. Same-path reads keep the
        // state: cross-scenario sharing within a suite is intended.
        if cache.loaded_for.is_some() {
            clear_runtime_state();
        }
        // Build fully before publishing so a failed load cannot leave a
        // half-initialised instance cached.
        let result = load_data(test_data_path)?;
        let stored_data = get_stored_data_for(test_id);
        let run_data = get_run_data_for(test_id);
        let mut consolidated = result;
        if !stored_data.is_empty() {
            consolidated.push_str(&format!("\nStored Data:{}", stored_data));
        }
        if !run_data.is_empty() {
            consolidated.push_str(&format!("\nprevious_context_data: {}", run_data));
        }
        cache.instance = Some(StaticLtm { consolidated_data: consolidated });
        cache.loaded_for = Some(test_data_path.to_string());
    }
    Ok(cache
        .instance
        .as_ref()
        .map(|inst| inst.consolidated_data.clone())
        .unwrap_or_default())
}

/// Upstream `StaticLTM.reset()` — drop the cached memory so the next read
/// reloads from disk.
pub fn reset() {
    let mut cache = ltm_cache().lock().unwrap_or_else(|p| p.into_inner());
    cache.instance = None;
    cache.loaded_for = None;
}

/// The stored/run getters return the upstream union `str | {"error": ...}`;
/// the error dict is unreachable in the Rust port (the config read cannot
/// fail), and a non-string snapshot would TypeError the upstream concat, so
/// only the string form is folded in (documented, same reachability).
fn get_stored_data_for(test_id: &str) -> String {
    snapshot_text(get_stored_data_for_test_id(test_id))
}

fn get_run_data_for(test_id: &str) -> String {
    snapshot_text(get_run_data_for_test_id(test_id))
}

fn snapshot_text(v: Value) -> String {
    match v {
        Value::String(s) => s,
        _ => String::new(),
    }
}

fn current_test_id() -> String {
    let conf = crate::config::get_global_conf();
    let guard = conf.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.get_default_test_id().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::memory::state_handler::{
        store_data_for_test_id, store_run_data_for_test_id,
    };
    use std::sync::{Mutex, OnceLock};

    /// Serializes the LTM tests: the singleton cache is process-global.
    fn test_lock() -> &'static Mutex<()> {
        static CELL: OnceLock<Mutex<()>> = OnceLock::new();
        CELL.get_or_init(|| Mutex::new(()))
    }

    fn temp_dir(tag: &str) -> String {
        let dir = format!(
            "{}/herc_ltm_test_{}_{}",
            std::env::temp_dir().display(),
            std::process::id(),
            tag
        );
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    #[test]
    fn builds_memory_from_folder_then_caches_by_path() {
        let _seq = test_lock().lock().unwrap_or_else(|p| p.into_inner());
        reset();
        let dir = temp_dir("build");
        std::fs::write(format!("{}/a.txt", dir), "hello").expect("write");
        let first = get_user_ltm_for_test_id(&dir, "ltm-t1").expect("build");
        assert_eq!(first, "\nfollowing is test_data from A_TXT\nhello\n");
        // Same path → cache hit even after the stored/run state changes.
        store_data_for_test_id("ltm-t1", "secret");
        let second = get_user_ltm_for_test_id(&dir, "ltm-t1").expect("cached");
        assert_eq!(second, first);
        // A different path drops the state and rebuilds.
        let dir2 = temp_dir("build2");
        std::fs::write(format!("{}/b.txt", dir2), "next").expect("write");
        let third = get_user_ltm_for_test_id(&dir2, "ltm-t1").expect("rebuild");
        assert_eq!(third, "\nfollowing is test_data from B_TXT\nnext\n");
        assert!(!third.contains("secret"));
        reset();
    }

    #[test]
    fn folds_stored_and_run_snapshots_when_present() {
        let _seq = test_lock().lock().unwrap_or_else(|p| p.into_inner());
        reset();
        let dir = temp_dir("fold");
        store_data_for_test_id("ltm-fold", "stored text");
        store_run_data_for_test_id("ltm-fold", "ctx A");
        let out = get_user_ltm_for_test_id(&dir, "ltm-fold").expect("build");
        assert_eq!(
            out,
            "\nStored Data:stored text\nprevious_context_data: ctx A"
        );
        reset();
    }

    #[test]
    fn run_data_joined_with_comma_space_in_snapshot() {
        let _seq = test_lock().lock().unwrap_or_else(|p| p.into_inner());
        reset();
        let dir = temp_dir("fold-run");
        store_run_data_for_test_id("ltm-fold-run", "a");
        store_run_data_for_test_id("ltm-fold-run", "b");
        store_run_data_for_test_id("ltm-fold-run", "c");
        let out = get_user_ltm_for_test_id(&dir, "ltm-fold-run").expect("build");
        assert_eq!(out, "\nprevious_context_data: b, c");
        reset();
    }

    #[test]
    fn empty_folder_and_empty_state_build_empty_memory() {
        let _seq = test_lock().lock().unwrap_or_else(|p| p.into_inner());
        reset();
        let dir = temp_dir("empty");
        let out = get_user_ltm_for_test_id(&dir, "ltm-empty").expect("build");
        assert_eq!(out, "");
        reset();
    }

    #[test]
    fn reset_forces_reload_from_disk() {
        let _seq = test_lock().lock().unwrap_or_else(|p| p.into_inner());
        reset();
        let dir = temp_dir("reset");
        let first = get_user_ltm_for_test_id(&dir, "ltm-reset").expect("build");
        assert_eq!(first, "");
        std::fs::write(format!("{}/late.txt", dir), "now here").expect("write");
        let cached = get_user_ltm_for_test_id(&dir, "ltm-reset").expect("cached");
        assert_eq!(cached, "");
        reset();
        let reloaded = get_user_ltm_for_test_id(&dir, "ltm-reset").expect("reload");
        assert_eq!(reloaded, "\nfollowing is test_data from LATE_TXT\nnow here\n");
        reset();
    }

    #[test]
    fn failed_load_leaves_no_half_initialised_cache() {
        let _seq = test_lock().lock().unwrap_or_else(|p| p.into_inner());
        reset();
        let dir = temp_dir("fail");
        std::fs::remove_dir_all(&dir).expect("remove"); // missing folder
        let err = get_user_ltm_for_test_id(&dir, "ltm-fail").expect_err("load fails");
        assert_eq!(err.class(), "FileNotFoundError");
        // The cache must still be empty after the failed build.
        {
            let cache = ltm_cache().lock().unwrap_or_else(|p| p.into_inner());
            assert!(cache.instance.is_none());
            assert!(cache.loaded_for.is_none());
        }
        reset();
    }
}
