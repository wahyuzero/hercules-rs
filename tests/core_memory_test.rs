//! Offline integration tests for the `core/memory` port
//! (`testzeus_hercules/core/memory/*`): state-handler semantics, the static
//! data loader, the StaticLTM cache and the yaml/json minification paths.
//!
//! Tests use unique state keys (per-test ids) and a mutex for the
//! process-global StaticLTM cache so sibling tests never interfere.

#![forbid(unsafe_code)]

use std::sync::{Mutex, OnceLock};

use oxidized_hercules::core::memory::state_handler::{
    clear_runtime_state, get_run_data_for_test_id, get_stored_data_for_test_id, store_data_for_test_id,
    store_run_data_for_test_id,
};
use oxidized_hercules::core::memory::static_data_loader::{
    get_test_data_file_paths, list_load_data, load_data, read_and_process_file,
};
use oxidized_hercules::core::memory::static_ltm::{get_user_ltm_for_test_id, reset};

/// Serializes every test that touches the process-global stores: the
/// state-handler maps are shared and `clear_runtime_state()` (inside the LTM
/// path-change flow) drops ALL keys, so cargo's parallel test threads must
/// not interleave.
fn ltm_lock() -> &'static Mutex<()> {
    static CELL: OnceLock<Mutex<()>> = OnceLock::new();
    CELL.get_or_init(|| Mutex::new(()))
}

fn temp_dir(tag: &str) -> String {
    let dir = format!(
        "{}/herc_core_mem_test_{}_{}",
        std::env::temp_dir().display(),
        std::process::id(),
        tag
    );
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");
    dir
}

// ---- state_handler ---------------------------------------------------------

#[test]
fn stored_state_appends_and_reads_empty_by_default() {
    let _seq = ltm_lock().lock().unwrap_or_else(|p| p.into_inner());
    let id = "core-mem-stored-1";
    assert_eq!(get_stored_data_for_test_id(id).as_str().unwrap_or_default(), "");
    store_data_for_test_id(id, "one");
    store_data_for_test_id(id, "two");
    assert_eq!(get_stored_data_for_test_id(id).as_str().unwrap_or_default(), "onetwo");
}

#[test]
fn run_state_evicts_beyond_two_and_joins_comma_space() {
    let _seq = ltm_lock().lock().unwrap_or_else(|p| p.into_inner());
    let id = "core-mem-run-1";
    assert_eq!(get_run_data_for_test_id(id).as_str().unwrap_or_default(), "");
    for text in ["a", "b", "c", "d"] {
        store_run_data_for_test_id(id, text);
    }
    assert_eq!(get_run_data_for_test_id(id).as_str().unwrap_or_default(), "c, d");
}

#[test]
fn clear_runtime_state_empties_every_key() {
    let _seq = ltm_lock().lock().unwrap_or_else(|p| p.into_inner());
    store_data_for_test_id("core-mem-clear-1", "s");
    store_run_data_for_test_id("core-mem-clear-1", "r");
    clear_runtime_state();
    assert_eq!(get_stored_data_for_test_id("core-mem-clear-1").as_str().unwrap_or_default(), "");
    assert_eq!(get_run_data_for_test_id("core-mem-clear-1").as_str().unwrap_or_default(), "");
}

#[test]
fn store_outcomes_render_the_upstream_message_dicts() {
    let _seq = ltm_lock().lock().unwrap_or_else(|p| p.into_inner());
    let stored = store_data_for_test_id("core-mem-msg-1", "x");
    assert_eq!(
        oxidized_hercules::utils::py_json::dump(&stored),
        r#"{"message":"Text appended successfully."}"#
    );
    let run = store_run_data_for_test_id("core-mem-msg-2", "y");
    assert_eq!(
        oxidized_hercules::utils::py_json::dump(&run),
        r#"{"message":"Context Added successfully."}"#
    );
}

// ---- static_data_loader ----------------------------------------------------

#[test]
fn load_data_consolidates_text_files_and_skips_others() {
    let dir = temp_dir("load-data");
    std::fs::write(format!("{}/a.txt", dir), "line1\n\nline2").expect("write");
    std::fs::write(format!("{}/n.md", dir), "skip").expect("write");
    let out = load_data(&dir).expect("load");
    assert!(out.contains("\nfollowing is test_data from A_TXT\nline1\nline2\n"));
    assert!(!out.contains("n.md"));
    assert!(!out.contains("skip"));
}

#[test]
fn load_data_appends_helper_spec_paths_for_json_yaml_yml() {
    let dir = temp_dir("load-helpers");
    std::fs::write(format!("{}/x.json", dir), "{\"k\": 1}").expect("write");
    std::fs::write(format!("{}/x.yml", dir), "k: 1\n").expect("write");
    let out = load_data(&dir).expect("load");

    let (body, paths_str) = out
        .rsplit_once("\nhelper_spec_file_paths: ")
        .expect("helper_spec_file_paths line missing");
    assert!(
        !paths_str.contains('\n'),
        "helper_spec_file_paths must be the final line: {out:?}"
    );
    let paths: Vec<&str> = paths_str.split(", ").collect();
    let json_path = format!("{}/x.json", dir);
    let yml_path = format!("{}/x.yml", dir);
    assert_eq!(
        paths.len(),
        2,
        "expected exactly 2 helper spec paths, got: {paths:?}"
    );
    assert!(
        (paths[0] == json_path && paths[1] == yml_path)
            || (paths[0] == yml_path && paths[1] == json_path),
        "unexpected helper_spec_file_paths: {paths:?}"
    );

    let json_block = "\nfollowing is test_data from X_JSON\n{\"k\":1}\n";
    let yml_block = "\nfollowing is test_data from X_YML\n{k: 1}\n";
    let expected_body = if paths[0] == json_path {
        format!("{json_block}{yml_block}")
    } else {
        format!("{yml_block}{json_block}")
    };
    assert_eq!(body, expected_body);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn list_load_data_walks_subdirectories_with_rel_paths() {
    let dir = temp_dir("list-load");
    std::fs::create_dir_all(format!("{}/deep", dir)).expect("mkdir");
    std::fs::write(format!("{}/top.txt", dir), "t").expect("write");
    std::fs::write(format!("{}/deep/nested.txt", dir), "n").expect("write");
    let rows = list_load_data(&dir).expect("list");
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].0, "top.txt");
    assert_eq!(rows[1].0, "deep/nested.txt");
    assert!(rows[1].1.contains("following is test_data from deep/nested.txt\nn\n"));
}

#[test]
fn read_and_process_file_minifies_json_with_ensure_ascii() {
    let dir = temp_dir("read-json");
    let path = format!("{}/doc.json", dir);
    std::fs::write(&path, "{\"b\": 2, \"a\": \"héllo\"}").expect("write");
    let out = read_and_process_file(&path, "doc.json").expect("read");
    // json.dumps keeps dict insertion order (no sort_keys).
    assert_eq!(
        out,
        "\nfollowing is test_data from doc.json\n{\"b\":2,\"a\":\"h\\u00e9llo\"}\n"
    );
}

#[test]
fn read_and_process_file_roundtrips_yaml_sorted_flow() {
    let dir = temp_dir("read-yaml");
    let path = format!("{}/doc.yaml", dir);
    std::fs::write(&path, "port: 8080\nname: herc\nenabled: true\n").expect("write");
    let out = read_and_process_file(&path, "doc.yaml").expect("read");
    assert_eq!(
        out,
        "\nfollowing is test_data from doc.yaml\n{enabled: true, name: herc, port: 8080}\n"
    );
}

#[test]
fn read_and_process_file_yaml_failure_keeps_raw_text() {
    let dir = temp_dir("read-yaml-bad");
    let path = format!("{}/bad.yaml", dir);
    std::fs::write(&path, "key:\n\t- x").expect("write");
    let out = read_and_process_file(&path, "bad.yaml").expect("read");
    assert_eq!(out, "\nfollowing is test_data from bad.yaml\nkey:\n\t- x\n");
}

#[test]
fn read_and_process_file_general_files_drop_blank_lines() {
    let dir = temp_dir("read-txt");
    let path = format!("{}/plain.csv", dir);
    std::fs::write(&path, "  a,b \n\n\t\n  c,d  \n").expect("write");
    let out = read_and_process_file(&path, "plain.csv").expect("read");
    assert_eq!(out, "\nfollowing is test_data from plain.csv\na,b\nc,d\n");
}

#[test]
fn read_and_process_file_raw_non_printable_yaml_keeps_raw_text() {
    let dir = temp_dir("read-yaml-nonprintable");
    let path = format!("{}/np.yaml", dir);
    std::fs::write(&path, "\u{7f}: a\n").expect("write");
    let out = read_and_process_file(&path, "np.yaml").expect("read");
    assert_eq!(out, "\nfollowing is test_data from np.yaml\n\u{7f}: a\n");

    let path2 = format!("{}/np2.yaml", dir);
    std::fs::write(&path2, "k: a\u{7}b\n").expect("write");
    let out2 = read_and_process_file(&path2, "np2.yaml").expect("read");
    assert_eq!(out2, "\nfollowing is test_data from np2.yaml\nk: a\u{7}b\n");
}

#[test]
fn read_and_process_file_yaml_escape_form_still_minifies() {
    let dir = temp_dir("read-yaml-esc");
    let path = format!("{}/esc.yaml", dir);
    std::fs::write(&path, "k: \"\\u007f\"\n").expect("write");
    let out = read_and_process_file(&path, "esc.yaml").expect("read");
    assert_eq!(
        out,
        "\nfollowing is test_data from esc.yaml\n{k: \"\\x7F\"}\n"
    );
}

#[test]
fn get_test_data_file_paths_filters_extensions() {
    let dir = temp_dir("file-paths");
    std::fs::write(format!("{}/a.rft", dir), "r").expect("write");
    std::fs::write(format!("{}/b.exe", dir), "x").expect("write");
    let mut paths = get_test_data_file_paths(&dir).expect("paths");
    paths.sort();
    assert_eq!(paths, vec![format!("{}/a.rft", dir)]);
}

// ---- static_ltm ------------------------------------------------------------

#[test]
fn ltm_folds_stored_and_run_snapshots() {
    let _seq = ltm_lock().lock().unwrap_or_else(|p| p.into_inner());
    reset();
    let dir = temp_dir("ltm-fold");
    store_data_for_test_id("core-ltm-fold", "the secret");
    store_run_data_for_test_id("core-ltm-fold", "old ctx");
    let out = get_user_ltm_for_test_id(&dir, "core-ltm-fold").expect("build");
    assert_eq!(
        out,
        "\nStored Data:the secret\nprevious_context_data: old ctx"
    );
    reset();
}

#[test]
fn ltm_caches_by_path_until_reset() {
    let _seq = ltm_lock().lock().unwrap_or_else(|p| p.into_inner());
    reset();
    let dir = temp_dir("ltm-cache");
    let first = get_user_ltm_for_test_id(&dir, "core-ltm-cache").expect("build");
    std::fs::write(format!("{}/late.txt", dir), "later").expect("write");
    let second = get_user_ltm_for_test_id(&dir, "core-ltm-cache").expect("cache hit");
    assert_eq!(first, second);
    assert_eq!(second, "");
    reset();
    let third = get_user_ltm_for_test_id(&dir, "core-ltm-cache").expect("reload");
    assert_eq!(third, "\nfollowing is test_data from LATE_TXT\nlater\n");
    reset();
}

#[test]
fn ltm_yaml_with_raw_non_printable_keeps_raw_text() {
    let _seq = ltm_lock().lock().unwrap_or_else(|p| p.into_inner());
    reset();
    let dir = temp_dir("ltm-nonprintable");
    std::fs::write(format!("{}/t.yaml", dir), "k: a\u{7}b\n").expect("write");
    let out = get_user_ltm_for_test_id(&dir, "core-ltm-nonprintable").expect("build");
    assert_eq!(
        out,
        format!(
            "\nfollowing is test_data from T_YAML\nk: a\u{7}b\n\
             \nhelper_spec_file_paths: {dir}/t.yaml"
        )
    );
    reset();
}

#[test]
fn ltm_path_change_drops_runtime_state_and_rebuilds() {
    let _seq = ltm_lock().lock().unwrap_or_else(|p| p.into_inner());
    reset();
    let dir_a = temp_dir("ltm-path-a");
    let dir_b = temp_dir("ltm-path-b");
    std::fs::write(format!("{}/b.txt", dir_b), "suite b").expect("write");
    store_data_for_test_id("core-ltm-path", "suite a secret");
    let a = get_user_ltm_for_test_id(&dir_a, "core-ltm-path").expect("build a");
    assert!(a.contains("suite a secret"));
    // Different path → clear_runtime_state() then fresh build (no suite-A leak).
    let b = get_user_ltm_for_test_id(&dir_b, "core-ltm-path").expect("build b");
    assert_eq!(b, "\nfollowing is test_data from B_TXT\nsuite b\n");
    assert!(!b.contains("suite a secret"));
    // Same path again → cache hit, and the state stays cleared.
    let b2 = get_user_ltm_for_test_id(&dir_b, "core-ltm-path").expect("cache hit");
    assert_eq!(b2, b);
    reset();
}

#[test]
fn ltm_missing_folder_fails_without_caching() {
    let _seq = ltm_lock().lock().unwrap_or_else(|p| p.into_inner());
    reset();
    let dir = temp_dir("ltm-missing");
    std::fs::remove_dir_all(&dir).expect("remove");
    let err = get_user_ltm_for_test_id(&dir, "core-ltm-missing").expect_err("missing dir");
    assert_eq!(err.class(), "FileNotFoundError");
    reset();
}


#[test]
fn data_json_lone_surrogate_reescaped_on_dump() {
    let dir = temp_dir("fn1-surrogate");
    let path = format!("{}/p.json", dir);
    std::fs::write(&path, "{\"k\": \"\\udcff\"}").expect("write");
    let out = read_and_process_file(&path, "P").expect("read");
    assert_eq!(out, "\nfollowing is test_data from P\n{\"k\":\"\\udcff\"}\n");
    // Lone surrogate in a KEY position re-escapes the same way.
    std::fs::write(&path, "{\"\\ud800\": 1}").expect("write");
    let out = read_and_process_file(&path, "P").expect("read");
    assert_eq!(out, "\nfollowing is test_data from P\n{\"\\ud800\":1}\n");
    // Paired + lone mixed: the pair stays a pair, the lone escapes.
    std::fs::write(&path, "{\"k\": \"\\ud83d\\ude00\\udfff\"}").expect("write");
    let out = read_and_process_file(&path, "P").expect("read");
    assert_eq!(out, "\nfollowing is test_data from P\n{\"k\":\"\\ud83d\\ude00\\udfff\"}\n");
    // DEL is escaped like any other non-printable-ASCII char.
    std::fs::write(&path, "{\"k\": \"a\u{7f}b\"}").expect("write");
    let out = read_and_process_file(&path, "P").expect("read");
    assert_eq!(out, "\nfollowing is test_data from P\n{\"k\":\"a\\u007fb\"}\n");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn data_yaml_invalid_timestamp_document_raw() {
    let _seq = ltm_lock().lock().unwrap_or_else(|p| p.into_inner());
    let dir = temp_dir("fn2-timestamp");
    let path = format!("{}/rt.yaml", dir);
    std::fs::write(&path, "k: 2001-13-45\n").expect("write");
    assert_eq!(
        read_and_process_file(&path, "RT").expect("read"),
        "\nfollowing is test_data from RT\nk: 2001-13-45\n"
    );
    std::fs::write(&path, "k: 2001-01-01 25:00:00\n").expect("write");
    assert_eq!(
        read_and_process_file(&path, "RT").expect("read"),
        "\nfollowing is test_data from RT\nk: 2001-01-01 25:00:00\n"
    );
    // A valid timestamp in the same document still minifies; minute values
    // above 59 in the tz normalize (timedelta semantics).
    std::fs::write(&path, "k: 2001-01-01T10:00:00+01:99\n").expect("write");
    assert_eq!(
        read_and_process_file(&path, "RT").expect("read"),
        "\nfollowing is test_data from RT\n{k: !!timestamp '2001-01-01 10:00:00+02:39'}\n"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn data_yaml_block_scalar_indent_indicator_absolute() {
    let _seq = ltm_lock().lock().unwrap_or_else(|p| p.into_inner());
    let dir = temp_dir("fn3-indicator");
    let path = format!("{}/rt.yaml", dir);
    std::fs::write(&path, "k: |2\n   a\n    b\n").expect("write");
    assert_eq!(
        read_and_process_file(&path, "RT").expect("read"),
        "\nfollowing is test_data from RT\n{k: \" a\\n  b\"}\n"
    );
    // Nested indicator is relative to the parent mapping indent.
    std::fs::write(&path, "z:\n  k: |3\n     a\n      b").expect("write");
    assert_eq!(
        read_and_process_file(&path, "RT").expect("read"),
        "\nfollowing is test_data from RT\n{z: {k: \"a\\n b\"}}\n"
    );
    // Folded style + sibling key after the block (the clip break after the
    // last in-document content line is kept).
    std::fs::write(&path, "k: >2\n   a\n    b\nj: 1").expect("write");
    assert_eq!(
        read_and_process_file(&path, "RT").expect("read"),
        "\nfollowing is test_data from RT\n{j: 1, k: \" a\\n  b\\n\"}\n"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn data_yaml_plain_value_colon_indicator_raw_fallback() {
    let _seq = ltm_lock().lock().unwrap_or_else(|p| p.into_inner());
    let dir = temp_dir("fn4-colon");
    let path = format!("{}/rt.yaml", dir);
    std::fs::write(&path, "k: v:\nj: v#w").expect("write");
    assert_eq!(
        read_and_process_file(&path, "RT").expect("read"),
        "\nfollowing is test_data from RT\nk: v:\nj: v#w\n"
    );
    // A colon with a non-space successor stays inside the scalar.
    std::fs::write(&path, "k: a:b").expect("write");
    assert_eq!(
        read_and_process_file(&path, "RT").expect("read"),
        "\nfollowing is test_data from RT\n{k: 'a:b'}\n"
    );
    let _ = std::fs::remove_dir_all(&dir);
}


#[test]
fn data_yaml_write_double_quoted_split_after_escape_is_pyyaml_slicing() {
    let _seq = ltm_lock().lock().unwrap_or_else(|p| p.into_inner());
    let dir = temp_dir("cjk-split");
    let path = format!("{}/cjk.yaml", dir);
    let cjk: String = "\u{4f60}".repeat(15);
    std::fs::write(&path, format!("k: {}", cjk)).expect("write");
    let out = read_and_process_file(&path, "CJK").expect("no panic");
    let escaped = "\\u4F60".repeat(13);
    let tail = "\\u4F60".repeat(2);
    assert_eq!(
        out,
        format!("\nfollowing is test_data from CJK\n{{k: \"{}\\\n    {}\"}}\n", escaped, tail)
    );
    // The other trigger classes must not panic either.
    let emoji: String = "\u{1f600}".repeat(10);
    std::fs::write(&path, format!("k: {}", emoji)).expect("write");
    assert!(read_and_process_file(&path, "CJK").expect("no panic").starts_with("\nfollowing is test_data from CJK\n{k: \""));
    // Bare tabs cannot start a token cleanly; quoted escapes fold through serialization.
    let tabs = format!("k: \"{}\"", "\\t".repeat(42));
    std::fs::write(&path, tabs).expect("write");
    let out = read_and_process_file(&path, "TAB").expect("no panic");
    assert!(out.contains("\\\n    \\t"), "folded continuation missing: {:?}", out);
    // Trailing whitespace strips before parsing, so add a trailing char to exercise folding.
    let nbsp = format!("{}x", "\u{a0}".repeat(42));
    std::fs::write(&path, format!("k: {}", nbsp)).expect("write");
    assert!(read_and_process_file(&path, "NBSP").expect("no panic").contains("\\\n"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn data_list_walk_swallows_file_as_top_like_os_walk() {
    let _seq = ltm_lock().lock().unwrap_or_else(|p| p.into_inner());
    let dir = temp_dir("walk");
    let file = format!("{}/a.txt", dir);
    std::fs::write(&file, "x").expect("write");
    assert_eq!(list_load_data(&file).expect("walk"), Vec::<(String, String)>::new());
    // The real folder still walks.
    let sub = format!("{}/sub", dir);
    std::fs::create_dir_all(&sub).expect("mkdir");
    std::fs::write(format!("{}/b.txt", sub), "y").expect("write");
    let rows = list_load_data(&dir).expect("walk");
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].0, "a.txt");
    assert_eq!(rows[1].0, "sub/b.txt");
    assert!(rows[1].1.contains("following is test_data from sub/b.txt"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn data_yaml_roundtrip_pyyaml_families() {
    let _seq = ltm_lock().lock().unwrap_or_else(|p| p.into_inner());
    let dir = temp_dir("families");
    let path = format!("{}/rt.yaml", dir);
    std::fs::write(
        &path,
        "k: y\nj: 017\nm: 1_000\nn: 1:30\no: 2001-01-01\np: 2001-01-01 10:00:00\n",
    )
    .expect("write");
    let out = read_and_process_file(&path, "RT").expect("read");
    assert_eq!(
        out,
        "\nfollowing is test_data from RT\n{j: 15, k: y, m: 1000, n: 90, o: 2001-01-01, p: !!timestamp '2001-01-01 10:00:00'}\n"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn data_yaml_roundtrip_subset_shapes() {
    let _seq = ltm_lock().lock().unwrap_or_else(|p| p.into_inner());
    let dir = temp_dir("shapes");
    let path = format!("{}/rt.yaml", dir);
    std::fs::write(&path, "- b: 1\n- c: 2").expect("write");
    assert_eq!(
        read_and_process_file(&path, "RT").expect("read"),
        "\nfollowing is test_data from RT\n[{b: 1}, {c: 2}]\n"
    );
    std::fs::write(&path, "{ a: 1 }").expect("write");
    assert_eq!(
        read_and_process_file(&path, "RT").expect("read"),
        "\nfollowing is test_data from RT\n{a: 1}\n"
    );
    std::fs::write(&path, "'quoted'").expect("write");
    assert_eq!(
        read_and_process_file(&path, "RT").expect("read"),
        "\nfollowing is test_data from RT\nquoted\n...\n"
    );
    std::fs::write(&path, "k: |\n  line1\n  line2").expect("write");
    assert_eq!(
        read_and_process_file(&path, "RT").expect("read"),
        "\nfollowing is test_data from RT\n{k: 'line1\n\n    line2'}\n"
    );
    // Malformed YAML inputs fall back to returning raw file text.
    std::fs::write(&path, "a: 1\n  b: 2").expect("write");
    assert_eq!(
        read_and_process_file(&path, "RT").expect("read"),
        "\nfollowing is test_data from RT\na: 1\n  b: 2\n"
    );
    std::fs::write(&path, "key:\n\t- x").expect("write");
    assert_eq!(
        read_and_process_file(&path, "RT").expect("read"),
        "\nfollowing is test_data from RT\nkey:\n\t- x\n"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn data_yaml_mixed_type_keys_keep_insertion_order() {
    let _seq = ltm_lock().lock().unwrap_or_else(|p| p.into_inner());
    let dir = temp_dir("keys");
    let path = format!("{}/rt.yaml", dir);
    std::fs::write(&path, "a: x\n1: y").expect("write");
    assert_eq!(
        read_and_process_file(&path, "RT").expect("read"),
        "\nfollowing is test_data from RT\n{a: x, 1: y}\n"
    );
    // Same-kind keys still sort.
    std::fs::write(&path, "10: a\n2: b").expect("write");
    assert_eq!(
        read_and_process_file(&path, "RT").expect("read"),
        "\nfollowing is test_data from RT\n{2: b, 10: a}\n"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
