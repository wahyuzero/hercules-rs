
//! CLI integration tests for `core/extra_tools` edge cases (`file-recall`,
//! `file-persist`, `file-augment`, `geo-response-filter`, `geo-set-success`,
//! and `geo-sdk-params`).

use std::process::Command;
use std::sync::{Mutex, OnceLock};

const EXE: &str = env!("CARGO_BIN_EXE_oxidized_hercules");

/// Serialize fixture-root resets across parallel test threads.
fn fixture_lock() -> std::sync::MutexGuard<'static, ()> {
    static CELL: OnceLock<Mutex<()>> = OnceLock::new();
    CELL.get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|p| p.into_inner())
}

/// Run `<cmd> <args...>` and return (rc, stdout, stderr).
fn run(cmd: &str, args: &[&str]) -> (i32, String, String) {
    let out = Command::new(EXE)
        .arg(cmd)
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("spawn oxidized_hercules {cmd}: {e}"));
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn attr_traceback(tname: &str) -> String {
    format!(
        "Traceback (most recent call last):\n  \
File \"testzeus_hercules/cli.py\", line 1492, in <module>\n    \
main()\n    ~~~~^^\n  \
File \"testzeus_hercules/cli.py\", line 1487, in main\n    \
out.write(format_line(line) + \"\\n\")\n              ~~~~~~~~~~~^^^^^^\n\
AttributeError: '{tname}' object has no attribute 'replace'\n"
    )
}


#[test]
fn file_handler_dangling_in_workspace_link_reports_enoent_on_the_target() {
    let _g = fixture_lock();
    let (rc, stdout, _stderr) = run(
        "file-recall",
        &["{\"links\":{\"dang.json\":\"missing.json\"}}", "dang.json"],
    );
    assert_eq!(rc, 0);
    assert_eq!(
        stdout,
        "Error reading file: [Errno 2] No such file or directory: '/tmp/hercules_workspace/fh_ws/missing.json'\n"
    );
}

#[test]
fn file_handler_dangling_link_outside_roots_is_the_boundary_error() {
    let _g = fixture_lock();
    let (rc, stdout, _stderr) = run(
        "file-recall",
        &["{\"links\":{\"in_td.json\":\"../../fh_td/t.json\"}}", "in_td.json"],
    );
    assert_eq!(rc, 0);
    assert_eq!(
        stdout,
        "Error reading file: Access denied: 'in_td.json' resolves to '/tmp/fh_td/t.json' which is outside the workspace root and test-data directory. Allowed roots: '/tmp/hercules_workspace/fh_ws', '/tmp/hercules_workspace/fh_td'.\n"
    );
    let (rc, stdout, _stderr) = run(
        "file-recall",
        &[
            "{\"links\":{\"in_td.json\":\"../../../hercules_workspace/fh_td/t.json\"},\"td\":{\"t.json\":\"TD-CONTENT\"}}",
            "in_td.json",
        ],
    );
    assert_eq!(rc, 0);
    assert_eq!(
        stdout,
        "Error reading file: Access denied: 'in_td.json' resolves to '/hercules_workspace/fh_td/t.json' which is outside the workspace root and test-data directory. Allowed roots: '/tmp/hercules_workspace/fh_ws', '/tmp/hercules_workspace/fh_td'.\n"
    );
}

#[test]
fn file_handler_persist_and_augment_through_dangling_out_link_is_boundary() {
    let _g = fixture_lock();
    let (rc, stdout, _stderr) = run(
        "file-persist",
        &["{\"links\":{\"out.json\":\"../../outside_missing.json\"}}", "out.json", "{}"],
    );
    assert_eq!(rc, 0);
    assert_eq!(
        stdout,
        "Error writing file: Access denied: 'out.json' resolves to '/tmp/outside_missing.json' which is outside the workspace root and test-data directory. Allowed roots: '/tmp/hercules_workspace/fh_ws', '/tmp/hercules_workspace/fh_td'.\n"
    );
    let (rc, stdout, _stderr) = run(
        "file-augment",
        &["{\"links\":{\"outa.json\":\"../../outside_a.json\"}}", "outa.json", "{\"z\":9}"],
    );
    assert_eq!(rc, 0);
    assert_eq!(
        stdout,
        "Error appending file: Access denied: 'outa.json' resolves to '/tmp/outside_a.json' which is outside the workspace root and test-data directory. Allowed roots: '/tmp/hercules_workspace/fh_ws', '/tmp/hercules_workspace/fh_td'.\n"
    );
}

#[test]
fn file_handler_controls_eloop_and_in_root_links() {
    let _g = fixture_lock();
    // Dangling in-root persist → O_NOFOLLOW ELOOP on the candidate (control).
    let (rc, stdout, _stderr) = run(
        "file-persist",
        &["{\"links\":{\"sub/link.json\":\"real.json\"}}", "sub/link.json", "{\"x\":1}"],
    );
    assert_eq!(rc, 0);
    assert_eq!(
        stdout,
        "Error writing file: [Errno 40] Too many levels of symbolic links: '/tmp/hercules_workspace/fh_ws/sub/link.json'\n"
    );
    let (rc, stdout, _stderr) = run(
        "file-persist",
        &["{\"links\":{\"loop.json\":\"loop.json\"}}", "loop.json", "{}"],
    );
    assert_eq!(rc, 0);
    assert_eq!(
        stdout,
        "Error writing file: [Errno 40] Too many levels of symbolic links: '/tmp/hercules_workspace/fh_ws/loop.json'\n"
    );
    // Link into the real td root → ELOOP (write) but the read follows the link.
    let (rc, stdout, _stderr) = run(
        "file-recall",
        &[
            "{\"links\":{\"in_td.json\":\"../../../tmp/hercules_workspace/fh_td/t.json\"},\"td\":{\"t.json\":\"TD-CONTENT\"}}",
            "in_td.json",
        ],
    );
    assert_eq!(rc, 0);
    assert_eq!(stdout, "Error reading file: Expecting value: line 1 column 1 (char 0)\n");
}


#[test]
fn geo_reverse_int_address_raises_attr_traceback() {
    let (rc, stdout, stderr) = run(
        "geo-response-filter",
        &["google", "reverse", "{\"status\":\"OK\",\"results\":[{\"formatted_address\":5}]}"],
    );
    assert_eq!(rc, 1);
    assert_eq!(stdout, "");
    assert_eq!(stderr, attr_traceback("int"));
    // bool rides through the same crash shape with its own type wording.
    let (rc, stdout, stderr) = run(
        "geo-response-filter",
        &["google", "reverse", "{\"status\":\"OK\",\"results\":[{\"formatted_address\":true}]}"],
    );
    assert_eq!(rc, 1);
    assert_eq!(stdout, "");
    assert_eq!(stderr, attr_traceback("bool"));
    // maps_co display_name: the identical int crash.
    let (rc, stdout, stderr) = run(
        "geo-response-filter",
        &["maps_co", "reverse", "{\"display_name\":7}"],
    );
    assert_eq!(rc, 1);
    assert_eq!(stdout, "");
    assert_eq!(stderr, attr_traceback("int"));
}

#[test]
fn geo_reverse_hint_on_non_string_address_raises_the_lower_attribute_error() {
    let (rc, stdout, stderr) = run(
        "geo-response-filter",
        &[
            "google",
            "reverse",
            "{\"status\":\"OK\",\"results\":[{\"formatted_address\":5}]}",
            "x",
        ],
    );
    assert_eq!(rc, 2);
    assert_eq!(stdout, "");
    assert_eq!(stderr, "AttributeError: 'int' object has no attribute 'lower'\n");
    let (rc, stdout, stderr) = run(
        "geo-response-filter",
        &[
            "google",
            "reverse",
            "{\"status\":\"OK\",\"results\":[{\"formatted_address\":true}]}",
            "x",
        ],
    );
    assert_eq!(rc, 2);
    assert_eq!(stdout, "");
    assert_eq!(stderr, "AttributeError: 'bool' object has no attribute 'lower'\n");
}

#[test]
fn geo_reverse_falsy_and_string_addresses_behave_as_expected() {
    // Falsy scalar/container values resolve to `"null"`.
    for raw in ["0", "false", "\"\"", "[]", "{}"] {
        let (rc, stdout, _stderr) = run(
            "geo-response-filter",
            &[
                "google",
                "reverse",
                &format!("{{\"status\":\"OK\",\"results\":[{{\"formatted_address\":{raw}}}]}}"),
            ],
        );
        assert_eq!((rc, stdout.as_str()), (0, "null\n"), "raw={raw}");
    }
    // String candidates and hint matching are untouched.
    let (rc, stdout, _stderr) = run(
        "geo-response-filter",
        &[
            "google",
            "reverse",
            "{\"status\":\"OK\",\"results\":[{\"formatted_address\":\"Str\"},{\"formatted_address\":9}]}",
            "str",
        ],
    );
    assert_eq!(rc, 0);
    assert_eq!(stdout, "Str\n");
}


#[test]
fn geo_sdk_params_latlng_dict_and_list_render_as_python_repr() {
    let (rc, stdout, _stderr) = run(
        "geo-sdk-params",
        &["google", "reverse", "{\"lat\":{\"x\":1},\"lng\":1}"],
    );
    assert_eq!(rc, 0);
    assert_eq!(
        stdout,
        "{\"url\":\"https://maps.googleapis.com/maps/api/geocode/json\",\"params\":{\"latlng\":\"{'x': 1},1\",\"key\":\"\"}}\n"
    );
    let (rc, stdout, _stderr) = run(
        "geo-sdk-params",
        &["google", "reverse", "{\"lat\":[1,2],\"lng\":1}"],
    );
    assert_eq!(rc, 0);
    assert_eq!(
        stdout,
        "{\"url\":\"https://maps.googleapis.com/maps/api/geocode/json\",\"params\":{\"latlng\":\"[1, 2],1\",\"key\":\"\"}}\n"
    );
}

#[test]
fn geo_sdk_params_scalars_and_strings_keep_their_renderings() {
    let (rc, stdout, _stderr) = run(
        "geo-sdk-params",
        &["google", "reverse", "{\"lat\":{\"k\":\"v\"},\"lng\":1}"],
    );
    assert_eq!(rc, 0);
    assert_eq!(
        stdout,
        "{\"url\":\"https://maps.googleapis.com/maps/api/geocode/json\",\"params\":{\"latlng\":\"{'k': 'v'},1\",\"key\":\"\"}}\n"
    );
    let (rc, stdout, _stderr) = run(
        "geo-sdk-params",
        &["google", "reverse", "{\"lat\":[1.5,\"a\"],\"lng\":1}"],
    );
    assert_eq!(rc, 0);
    assert_eq!(
        stdout,
        "{\"url\":\"https://maps.googleapis.com/maps/api/geocode/json\",\"params\":{\"latlng\":\"[1.5, 'a'],1\",\"key\":\"\"}}\n"
    );
    // Scalar guards: floats repr, ints digits, bool True, null None, []/{}.
    let (rc, stdout, _stderr) = run(
        "geo-sdk-params",
        &["google", "reverse", "{\"lat\":true,\"lng\":null}"],
    );
    assert_eq!(rc, 0);
    assert_eq!(
        stdout,
        "{\"url\":\"https://maps.googleapis.com/maps/api/geocode/json\",\"params\":{\"latlng\":\"True,None\",\"key\":\"\"}}\n"
    );
    let (rc, stdout, _stderr) = run(
        "geo-sdk-params",
        &["google", "reverse", "{\"lat\":[],\"lng\":{}}"],
    );
    assert_eq!(rc, 0);
    assert_eq!(
        stdout,
        "{\"url\":\"https://maps.googleapis.com/maps/api/geocode/json\",\"params\":{\"latlng\":\"[],{}\",\"key\":\"\"}}\n"
    );
    let (rc, stdout, _stderr) = run(
        "geo-sdk-params",
        &["google", "reverse", "{\"lat\":37.7749,\"lng\":-122.4194}"],
    );
    assert_eq!(rc, 0);
    assert_eq!(
        stdout,
        "{\"url\":\"https://maps.googleapis.com/maps/api/geocode/json\",\"params\":{\"latlng\":\"37.7749,-122.4194\",\"key\":\"\"}}\n"
    );
}


#[test]
fn geo_set_nolatlng_wrapper_ignores_config_check() {
    let (rc, stdout, _stderr) = run("geo-set-nolatlng", &["google", "", "A"]);
    assert_eq!(rc, 0);
    assert_eq!(stdout, "{\"error\":\"Could not find lat/lng for address: 'A'\"}\n");
    // Non-empty api-key and an unconfigured provider behave identically.
    let (rc, stdout, _stderr) = run("geo-set-nolatlng", &["google", "k1", "Berlin"]);
    assert_eq!(rc, 0);
    assert_eq!(stdout, "{\"error\":\"Could not find lat/lng for address: 'Berlin'\"}\n");
    let (rc, stdout, _stderr) = run("geo-set-nolatlng", &["nokia", "k1", "Somewhere"]);
    assert_eq!(rc, 0);
    assert_eq!(stdout, "{\"error\":\"Could not find lat/lng for address: 'Somewhere'\"}\n");
    // Empty address renders as ''.
    let (rc, stdout, _stderr) = run("geo-set-nolatlng", &["google", "k1", ""]);
    assert_eq!(rc, 0);
    assert_eq!(stdout, "{\"error\":\"Could not find lat/lng for address: ''\"}\n");
}

#[test]
fn geo_set_success_wrapper_skips_config_check_and_keeps_float_semantics() {
    let (rc, stdout, _stderr) = run("geo-set-success", &["google", "", "Berlin", "52.52", "13.405"]);
    assert_eq!(rc, 0);
    assert_eq!(stdout, "Set browser geolocation to 'Berlin' (lat=52.52, lng=13.405).\n");
    let (rc, stdout, _stderr) = run("geo-set-success", &["maps_co", "", "X", "1.5", "2.5"]);
    assert_eq!(rc, 0);
    assert_eq!(stdout, "Set browser geolocation to 'X' (lat=1.5, lng=2.5).\n");
    // Float parsing errors surface inside the returned JSON error dict.
    let (rc, stdout, _stderr) = run("geo-set-success", &["google", "", "Berlin", "null", "13.405"]);
    assert_eq!(rc, 0);
    assert_eq!(
        stdout,
        "{\"error\":\"float() argument must be a string or a real number, not 'NoneType'\"}\n"
    );
    let (rc, stdout, _stderr) = run("geo-set-success", &["google", "k1", "Z", "-0.0", "1e3"]);
    assert_eq!(rc, 0);
    assert_eq!(stdout, "Set browser geolocation to 'Z' (lat=-0.0, lng=1000.0).\n");
    let (rc, stdout, _stderr) = run("geo-set-success", &["google", "k1", "Berlin", "null", "1.0"]);
    assert_eq!(rc, 0);
    assert_eq!(
        stdout,
        "{\"error\":\"float() argument must be a string or a real number, not 'NoneType'\"}\n"
    );
}

#[test]
fn geo_overflow_set_success_overflow_tokens_render_python_inf_forms() {
    // float('1e400') = inf; the f-string renders inf/-inf/nan — and the
    // underflow forms keep the signed zero (float('-1e-400') = -0.0).
    for (lat, expect) in [
        ("1e400", "inf"),
        ("-1e400", "-inf"),
        ("1e309", "inf"),
        ("-1e309", "-inf"),
        ("2e308", "inf"),
        ("1.7976931348623158e309", "inf"),
        ("1e10000", "inf"),
        ("NaN", "nan"),
        ("Infinity", "inf"),
        ("-Infinity", "-inf"),
        ("1e-400", "0.0"),
        ("-1e-400", "-0.0"),
    ] {
        let (rc, stdout, _stderr) = run("geo-set-success", &["google", "", "Berlin", lat, "13.405"]);
        assert_eq!(rc, 0, "lat={lat}");
        assert_eq!(
            stdout,
            format!("Set browser geolocation to 'Berlin' (lat={expect}, lng=13.405).\n"),
            "lat={lat}"
        );
    }
    // The LNG operand reaches the same json! site.
    let (rc, stdout, _stderr) = run("geo-set-success", &["google", "", "Berlin", "13.405", "1e400"]);
    assert_eq!(rc, 0);
    assert_eq!(stdout, "Set browser geolocation to 'Berlin' (lat=13.405, lng=inf).\n");
    // Normal finite guard stays byte-exact.
    let (rc, stdout, _stderr) = run("geo-set-success", &["google", "", "Berlin", "52.52", "-13.405"]);
    assert_eq!(rc, 0);
    assert_eq!(stdout, "Set browser geolocation to 'Berlin' (lat=52.52, lng=-13.405).\n");
}

#[test]
fn geo_overflow_set_success_int_token_keeps_int_semantics() {
    let big = format!("1{}", "0".repeat(400));
    let (rc, stdout, _stderr) = run("geo-set-success", &["google", "", "Berlin", &big, "13.405"]);
    assert_eq!(rc, 0);
    assert_eq!(stdout, "{\"error\":\"int too large to convert to float\"}\n");
    // 10**308 still fits f64: the int converts (repr '1e+308').
    let fits = format!("1{}", "0".repeat(308));
    let (rc, stdout, _stderr) = run("geo-set-success", &["google", "", "Berlin", &fits, "13.405"]);
    assert_eq!(rc, 0);
    assert_eq!(stdout, "Set browser geolocation to 'Berlin' (lat=1e+308, lng=13.405).\n");
}

#[test]
fn geo_overflow_sdk_params_dumps_overflow_markers_verbatim() {
    let big = format!("1{}", "0".repeat(400));
    let cases = [
        (
            r#"{"lat":1e400,"lng":1}"#,
            r#"{"url":"https://geocode.maps.co/reverse","params":{"lat":Infinity,"lon":1,"api_key":""}}"#,
        ),
        (
            r#"{"lat":-1e400,"lng":1}"#,
            r#"{"url":"https://geocode.maps.co/reverse","params":{"lat":-Infinity,"lon":1,"api_key":""}}"#,
        ),
        (
            r#"{"lat":NaN,"lng":1}"#,
            r#"{"url":"https://geocode.maps.co/reverse","params":{"lat":NaN,"lon":1,"api_key":""}}"#,
        ),
        (
            r#"{"lat":1e-400,"lng":-1e-400}"#,
            r#"{"url":"https://geocode.maps.co/reverse","params":{"lat":0.0,"lon":-0.0,"api_key":""}}"#,
        ),
        (
            r#"{"lat":[1e400,-1e-400],"lng":true}"#,
            r#"{"url":"https://geocode.maps.co/reverse","params":{"lat":[Infinity,-0.0],"lon":true,"api_key":""}}"#,
        ),
        (
            &format!(r#"{{"lat":{},"lng":1}}"#, big)[..],
            &format!(
                r#"{{"url":"https://geocode.maps.co/reverse","params":{{"lat":{},"lon":1,"api_key":""}}}}"#,
                big
            )[..],
        ),
    ];
    for (input, expect) in cases {
        let (rc, stdout, _stderr) = run("geo-sdk-params", &["maps_co", "reverse", input]);
        assert_eq!(rc, 0, "input={input}");
        assert_eq!(stdout, format!("{expect}\n"), "input={input}");
    }
    // Min-subnormal finite tokens never collapse into the markers.
    let (rc, stdout, _stderr) = run(
        "geo-sdk-params",
        &["maps_co", "reverse", r#"{"lat":5e-324,"lng":-5e-324}"#],
    );
    assert_eq!(rc, 0);
    assert_eq!(
        stdout,
        format!(
            "{}\n",
            r#"{"url":"https://geocode.maps.co/reverse","params":{"lat":5e-324,"lon":-5e-324,"api_key":""}}"#
        )
    );
}

#[test]
fn geo_overflow_sdk_params_google_path_converts_before_the_dump() {
    // The google path stringifies via py_str_of BEFORE the response dict is
    // built (safe pre-fix guard): latlng f-string uses str(inf) = 'inf'.
    let (rc, stdout, _stderr) = run("geo-sdk-params", &["google", "reverse", r#"{"lat":1e400,"lng":1}"#]);
    assert_eq!(rc, 0);
    assert_eq!(
        stdout,
        format!(
            "{}\n",
            r#"{"url":"https://maps.googleapis.com/maps/api/geocode/json","params":{"latlng":"inf,1","key":""}}"#
        )
    );
    let (rc, stdout, _stderr) = run("geo-sdk-params", &["google", "reverse", r#"{"lat":NaN,"lng":-1e400}"#]);
    assert_eq!(rc, 0);
    assert_eq!(
        stdout,
        format!(
            "{}\n",
            r#"{"url":"https://maps.googleapis.com/maps/api/geocode/json","params":{"latlng":"nan,-inf","key":""}}"#
        )
    );
}
