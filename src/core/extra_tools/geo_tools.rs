#![forbid(unsafe_code)]

use serde_json::{Map, Value};

use crate::config::get_global_conf;
use crate::utils::model_utils::{python_repr, python_repr_str};
use crate::utils::py_json;

/// Upstream exception surface: `ValueError` (provider checks, float()
/// coercion of strings) and `Exception` (the Google status failure).
#[derive(Debug, Clone)]
pub struct GeoError {
    pub class: &'static str,
    pub message: String,
}

impl GeoError {
    pub fn new(class: &'static str, message: impl Into<String>) -> Self {
        GeoError { class, message: message.into() }
    }
}

impl std::fmt::Display for GeoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.class, self.message)
    }
}

pub trait GeoBrowser {
    fn user_geolocation(&self) -> Option<(f64, f64)>;
    fn set_geolocation(&mut self, lat: f64, lng: f64);
}

#[derive(Debug, Default)]
pub struct OfflineBrowser {
    pub recorded: Option<(f64, f64)>,
}

impl GeoBrowser for OfflineBrowser {
    fn user_geolocation(&self) -> Option<(f64, f64)> {
        None
    }

    fn set_geolocation(&mut self, lat: f64, lng: f64) {
        self.recorded = Some((lat, lng));
    }
}

pub trait GeoClient {
    fn geo_to_address(&self, lat: f64, lng: f64, hint: Option<&str>) -> Result<String, GeoError>;
    fn address_to_geo(&self, address: &str, hint: Option<&str>) -> Result<Value, GeoError>;
}


/// Validate `GEO_PROVIDER` and `GEO_API_KEY` from config, returning an error
/// dict when either setting is unset or empty.
fn conf_provider_key() -> Option<(String, String)> {
    let conf = get_global_conf();
    let guard = conf.lock().unwrap_or_else(|p| p.into_inner());
    let provider = guard.get_geo_provider();
    let api_key = guard.get_geo_api_key();
    match (provider, api_key) {
        (Some(p), Some(k)) if !p.is_empty() && !k.is_empty() => Some((p, k)),
        _ => None,
    }
}

fn missing_conf_error() -> Value {
    let mut map = Map::new();
    map.insert(
        "error".to_string(),
        Value::String("Missing GEO_PROVIDER or GEO_API_KEY in get_global_conf().".to_string()),
    );
    Value::Object(map)
}

fn error_value(message: String) -> Value {
    let mut map = Map::new();
    map.insert("error".to_string(), Value::String(message));
    Value::Object(map)
}

// ---------------------------------------------------------------------------
// GeoLocationSDK pure helpers
// ---------------------------------------------------------------------------

/// `GeoLocationSDK.__init__` provider check (geo_handler.py L25-27).
pub fn sdk_validate_provider(provider: &str) -> Result<(), GeoError> {
    if provider != "google" && provider != "maps_co" {
        return Err(GeoError::new(
            "ValueError",
            "Provider must be either 'google' or 'maps_co'.",
        ));
    }
    Ok(())
}

/// `GeoLocationSDK._validate_provider` (geo_handler.py L34-39).
fn sdk_require_provider(provider: &str, expected: &str) -> Result<(), GeoError> {
    if provider != expected {
        return Err(GeoError::new(
            "ValueError",
            format!("This method requires the '{}' provider.", expected),
        ));
    }
    Ok(())
}

/// One built SDK request (url + params in the Python dict-literal order).
#[derive(Debug, Clone)]
pub struct SdkRequest {
    pub url: String,
    pub params: Value,
}

/// Format a value using Python `str(value)` rules for URL/coordinate interpolation.
fn py_str_of(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Number(n) => py_json::py_repr_number(n),
        Value::Null => "None".to_string(),
        Value::Array(_) | Value::Object(_) => python_repr(v),
    }
}

/// Build a reverse-geocode SDK request for the configured provider (`google` or `maps_co`).
pub fn sdk_reverse_request(provider: &str, lat: &Value, lng: &Value, api_key: &str) -> Result<SdkRequest, GeoError> {
    sdk_validate_provider(provider)?;
    if provider == "google" {
        let mut params = Map::new();
        params.insert(
            "latlng".to_string(),
            Value::String(format!("{},{}", py_str_of(lat), py_str_of(lng))),
        );
        params.insert("key".to_string(), Value::String(api_key.to_string()));
        Ok(SdkRequest {
            url: "https://maps.googleapis.com/maps/api/geocode/json".to_string(),
            params: Value::Object(params),
        })
    } else {
        let mut params = Map::new();
        params.insert("lat".to_string(), lat.clone());
        params.insert("lon".to_string(), lng.clone());
        params.insert("api_key".to_string(), Value::String(api_key.to_string()));
        Ok(SdkRequest {
            url: "https://geocode.maps.co/reverse".to_string(),
            params: Value::Object(params),
        })
    }
}

/// Forward-geocode request (geo_handler.py L91-107).
pub fn sdk_forward_request(provider: &str, address: &str, api_key: &str) -> Result<SdkRequest, GeoError> {
    sdk_validate_provider(provider)?;
    if provider == "google" {
        let mut params = Map::new();
        params.insert("address".to_string(), Value::String(address.to_string()));
        params.insert("key".to_string(), Value::String(api_key.to_string()));
        Ok(SdkRequest {
            url: "https://maps.googleapis.com/maps/api/geocode/json".to_string(),
            params: Value::Object(params),
        })
    } else {
        let mut params = Map::new();
        params.insert("q".to_string(), Value::String(address.to_string()));
        params.insert("api_key".to_string(), Value::String(api_key.to_string()));
        Ok(SdkRequest {
            url: "https://geocode.maps.co/search".to_string(),
            params: Value::Object(params),
        })
    }
}

/// `data.get(key)` with the upstream AttributeError text for non-dict
/// bodies (`'list' object has no attribute 'get'`).
fn py_get<'a>(v: &'a Value, key: &str) -> Result<Option<&'a Value>, GeoError> {
    match v {
        Value::Object(map) => Ok(map.get(key)),
        other => Err(GeoError::new(
            "AttributeError",
            format!("'{}' object has no attribute 'get'", py_type_name(other)),
        )),
    }
}

/// Return the CPython `type(value).__name__` for a JSON value.
pub fn py_type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(n) if n.is_f64() => "float",
        Value::Number(_) => "int",
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

/// Python truthiness of an optional JSON value (`if a` filters `None`,
/// `""`, `0`, `False`).
fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => py_json::number_truthy(n),
        Value::String(s) => !s.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

pub fn sdk_filter_reverse(provider: &str, body: &Value, hint: Option<&str>) -> Result<Option<Value>, GeoError> {
    sdk_validate_provider(provider)?;
    let mut addresses: Vec<Value> = Vec::new();
    if provider == "google" {
        sdk_require_provider(provider, "google")?;
        let status = py_get(body, "status")?;
        if status != Some(&Value::String("OK".to_string())) {
            let err_msg = py_get(body, "error_message")?;
            return Err(GeoError::new(
                "Exception",
                format!(
                    "Google Maps API error: {}",
                    match err_msg {
                        None => "None".to_string(),
                        Some(v) => py_str_of(v),
                    }
                ),
            ));
        }
        let results = py_get(body, "results")?.cloned().unwrap_or(Value::Array(Vec::new()));
        let results = match results {
            Value::Array(items) => items,
            other => vec![other],
        };
        for r in &results {
            let addr = py_get(r, "formatted_address")?.cloned();
            if let Some(addr) = addr {
                if truthy(&addr) {
                    addresses.push(addr);
                }
            }
        }
    } else if let Value::Object(_) = body {
        let name = py_get(body, "display_name")?.cloned();
        if let Some(name) = name {
            if truthy(&name) {
                addresses.push(name);
            }
        }
    } else if let Value::Array(items) = body {
        for x in items {
            let name = py_get(x, "display_name")?.cloned();
            if let Some(name) = name {
                if truthy(&name) {
                    addresses.push(name);
                }
            }
        }
    }
    if let Some(hint) = hint {
        if !hint.is_empty() && !addresses.is_empty() {
            let hint_lower = hint.to_lowercase();
            for addr in &addresses {
                match addr {
                    Value::String(s) => {
                        if s.to_lowercase().contains(&hint_lower) {
                            return Ok(Some(addr.clone()));
                        }
                    }
                    other => {
                        // `hint_lower in addr.lower()` — non-string candidates
                        // raise before later candidates are inspected.
                        return Err(GeoError::new(
                            "AttributeError",
                            format!("'{}' object has no attribute 'lower'", py_type_name(other)),
                        ));
                    }
                }
            }
        }
    }
    Ok(addresses.first().cloned())
}

/// Forward response filter (geo_handler.py L108-146): google = the first
/// result's `geometry.location` (hint = `formatted_address` match);
/// maps_co = `{"lat": r.get("lat"), "lng": r.get("lon")}`; no results →
/// `{}`.
pub fn sdk_filter_forward(provider: &str, body: &Value, hint: Option<&str>) -> Result<Value, GeoError> {
    sdk_validate_provider(provider)?;
    let results: Vec<Value> = if provider == "google" {
        sdk_require_provider(provider, "google")?;
        let status = py_get(body, "status")?;
        if status != Some(&Value::String("OK".to_string())) {
            let err_msg = py_get(body, "error_message")?;
            return Err(GeoError::new(
                "Exception",
                format!(
                    "Google Maps API error: {}",
                    match err_msg {
                        None => "None".to_string(),
                        Some(v) => py_str_of(v),
                    }
                ),
            ));
        }
        let results = py_get(body, "results")?.cloned().unwrap_or(Value::Array(Vec::new()));
        match results {
            Value::Array(items) => items,
            other => vec![other],
        }
    } else {
        match body {
            Value::Object(_) => vec![body.clone()],
            Value::Array(items) => items.clone(),
            _ => Vec::new(),
        }
    };

    if let Some(hint) = hint {
        if !hint.is_empty() {
            let hint_lower = hint.to_lowercase();
            for r in &results {
                let key = if provider == "google" { "formatted_address" } else { "display_name" };
                let address_match = py_get(r, key)?.cloned();
                if let Some(Value::String(s)) = address_match {
                    if !s.is_empty() && s.to_lowercase().contains(&hint_lower) {
                        return Ok(if provider == "google" {
                            geometry_location(py_get(r, "geometry")?)?
                        } else {
                            maps_co_geo(py_get(r, "lat")?, py_get(r, "lon")?)
                        });
                    }
                }
            }
        }
    }

    // No hint or hint not matched → take the first result; none → {}.
    if let Some(first) = results.first() {
        return Ok(if provider == "google" {
            geometry_location(py_get(first, "geometry")?)?
        } else {
            maps_co_geo(py_get(first, "lat")?, py_get(first, "lon")?)
        });
    }
    Ok(Value::Object(Map::new()))
}

/// `r.get("geometry", {}).get("location", {})` — a missing geometry falls
/// through the `{}` default; a non-dict geometry raises the upstream
/// AttributeError text; a missing location resolves to `{}`.
fn geometry_location(geometry: Option<&Value>) -> Result<Value, GeoError> {
    match geometry {
        None => Ok(Value::Object(Map::new())),
        Some(geom) => {
            let loc = py_get(geom, "location")?;
            Ok(loc.cloned().unwrap_or(Value::Object(Map::new())))
        }
    }
}

fn maps_co_geo(lat: Option<&Value>, lon: Option<&Value>) -> Value {
    let mut map = Map::new();
    map.insert("lat".to_string(), lat.cloned().unwrap_or(Value::Null));
    map.insert("lng".to_string(), lon.cloned().unwrap_or(Value::Null));
    Value::Object(map)
}

// ---------------------------------------------------------------------------
// float() coercion (geo_tools L61-62)
// ---------------------------------------------------------------------------

/// Python `float(value)`: bools → 1.0/0.0, ints truncate to f64 (overflow
/// raises), strings parse with the Python float grammar (inf/nan tokens,
/// underscores between digits, surrounding whitespace); everything else
/// carries the CPython TypeError text.
#[derive(Debug, Clone)]
pub struct FloatError {
    pub class: &'static str,
    pub message: String,
}

pub fn py_float_of(v: &Value) -> Result<f64, FloatError> {
    let err = |class: &'static str, message: String| FloatError { class, message };
    match v {
        Value::Null => Err(err(
            "TypeError",
            "float() argument must be a string or a real number, not 'NoneType'".to_string(),
        )),
        Value::Bool(b) => Ok(if *b { 1.0 } else { 0.0 }),
        Value::Number(n) => match py_json::number_kind(n) {
            py_json::NumKind::Int => {
                let digits = py_json::py_repr_number(n);
                let f: f64 = digits.parse().map_err(|_| {
                    err("OverflowError", "int too large to convert to float".to_string())
                })?;
                if f.is_infinite() {
                    return Err(err("OverflowError", "int too large to convert to float".to_string()));
                }
                Ok(f)
            }
            _ => Ok(n.as_str().parse::<f64>().unwrap_or(f64::NAN)),
        },
        Value::String(s) => {
            let t = crate::intelligence::pycompat::py_trim(s);
            let folded: String = match t.to_ascii_lowercase().as_str() {
                "+inf" | "inf" | "+infinity" | "infinity" => return Ok(f64::INFINITY),
                "-inf" | "-infinity" => return Ok(f64::NEG_INFINITY),
                "+nan" | "nan" | "-nan" => return Ok(f64::NAN),
                _ => t.to_string(),
            };
            // PEP 515: underscores are allowed between digits.
            let mut cleaned = String::with_capacity(folded.len());
            let chars: Vec<char> = folded.chars().collect();
            for (i, c) in chars.iter().enumerate() {
                if *c == '_' {
                    let prev_digit = i > 0 && chars[i - 1].is_ascii_digit();
                    let next_digit = chars.get(i + 1).map(|c| c.is_ascii_digit()).unwrap_or(false);
                    if prev_digit && next_digit {
                        continue;
                    }
                    return Err(err(
                        "ValueError",
                        format!("could not convert string to float: {}", python_repr_str(s)),
                    ));
                }
                cleaned.push(*c);
            }
            match cleaned.parse::<f64>() {
                Ok(f) => Ok(f),
                Err(_) => Err(err(
                    "ValueError",
                    format!("could not convert string to float: {}", python_repr_str(s)),
                )),
            }
        }
        Value::Array(_) | Value::Object(_) => Err(err(
            "TypeError",
            format!(
                "float() argument must be a string or a real number, not '{}'",
                py_type_name(v)
            ),
        )),
    }
}

// ---------------------------------------------------------------------------
// Tools
// ---------------------------------------------------------------------------

pub fn get_current_geo_location_with(
    browser: &dyn GeoBrowser,
    client: &dyn GeoClient,
) -> Value {
    if conf_provider_key().is_none() {
        return missing_conf_error();
    }
    let lat_lng = match browser.user_geolocation() {
        Some((lat, lng)) => (lat, lng),
        None => return error_value("No current geolocation set in the browser.".to_string()),
    };
    match client.geo_to_address(lat_lng.0, lat_lng.1, None) {
        Ok(address) => {
            if address.is_empty() {
                return error_value("No matching address found for current geolocation.".to_string());
            }
            Value::String(address)
        }
        Err(e) => error_value(e.message),
    }
}

/// Invoke `get_current_geo_location_with` against an empty offline browser session.
pub fn get_current_geo_location_offline() -> Value {
    let browser = OfflineBrowser::default();
    get_current_geo_location_with(&browser, &OfflineClient)
}

struct OfflineClient;

impl GeoClient for OfflineClient {
    fn geo_to_address(&self, _lat: f64, _lng: f64, _hint: Option<&str>) -> Result<String, GeoError> {
        Err(GeoError::new("OSError", "offline: network transport disabled"))
    }

    fn address_to_geo(&self, _address: &str, _hint: Option<&str>) -> Result<Value, GeoError> {
        Err(GeoError::new("OSError", "offline: network transport disabled"))
    }
}

pub fn set_current_geo_location_with(
    address: &str,
    forward_geo: Option<&Value>,
    browser: &mut dyn GeoBrowser,
) -> Value {
    if conf_provider_key().is_none() {
        return missing_conf_error();
    }
    let geo = match forward_geo {
        Some(g) => g.clone(),
        None => Value::Object(Map::new()),
    };
    let lat = py_get(&geo, "lat").ok().flatten().cloned();
    let lng = py_get(&geo, "lng").ok().flatten().cloned();
    let (lat, lng) = match (lat, lng) {
        (Some(la), Some(ln)) => (la, ln),
        _ => return error_value(format!("Could not find lat/lng for address: '{}'", address)),
    };
    let latitude = match py_float_of(&lat) {
        Ok(f) => f,
        Err(e) => return error_value(e.message),
    };
    let longitude = match py_float_of(&lng) {
        Ok(f) => f,
        Err(e) => return error_value(e.message),
    };
    browser.set_geolocation(latitude, longitude);
    Value::String(format!(
        "Set browser geolocation to '{}' (lat={}, lng={}).",
        address,
        py_json::py_repr_f64(latitude),
        py_json::py_repr_f64(longitude)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sdk_provider_check_matches_upstream_text() {
        let err = sdk_validate_provider("nokia").unwrap_err();
        assert_eq!(err.class, "ValueError");
        assert_eq!(err.message, "Provider must be either 'google' or 'maps_co'.");
        assert!(sdk_validate_provider("google").is_ok());
        assert!(sdk_validate_provider("maps_co").is_ok());
    }

    #[test]
    fn sdk_reverse_params_keep_the_literal_order() {
        // google: latlng first, then key (dict-literal order).
        let req = sdk_reverse_request(
            "google",
            &Value::Number(py_json::number_from_f64_py(37.7749)),
            &Value::Number(py_json::number_from_f64_py(-122.4194)),
            "K1",
        )
        .expect("request");
        assert_eq!(req.url, "https://maps.googleapis.com/maps/api/geocode/json");
        assert_eq!(
            py_json::dump(&req.params),
            r#"{"latlng":"37.7749,-122.4194","key":"K1"}"#
        );
        // maps_co: lat, lon, api_key.
        let req = sdk_reverse_request(
            "maps_co",
            &Value::Number(py_json::number_from_f64_py(1.5)),
            &Value::Number(py_json::number_from_f64_py(2.5)),
            "",
        )
        .expect("request");
        assert_eq!(req.url, "https://geocode.maps.co/reverse");
        assert_eq!(
            py_json::dump(&req.params),
            r#"{"lat":1.5,"lon":2.5,"api_key":""}"#
        );
    }

    #[test]
    fn sdk_reverse_params_use_python_float_str() {
        // f"{3.0}" renders "3.0" (not "3"); ints stay digits.
        let req = sdk_reverse_request(
            "google",
            &Value::Number(py_json::number_from_f64_py(3.0)),
            &Value::Number(py_json::number_from_f64_py(2.0)),
            "",
        )
        .expect("request");
        assert_eq!(py_json::dump(&req.params), r#"{"latlng":"3.0,2.0","key":""}"#);
        let req = sdk_reverse_request(
            "google",
            &Value::Number(py_json::number_from_raw("7".to_string())),
            &Value::Number(py_json::number_from_f64_py(2.5)),
            "",
        )
        .expect("request");
        assert_eq!(py_json::dump(&req.params), r#"{"latlng":"7,2.5","key":""}"#);
    }

    #[test]
    fn sdk_forward_params_keep_the_literal_order() {
        let req = sdk_forward_request("google", "Berlin", "K").expect("request");
        assert_eq!(req.url, "https://maps.googleapis.com/maps/api/geocode/json");
        assert_eq!(py_json::dump(&req.params), r#"{"address":"Berlin","key":"K"}"#);
        let req = sdk_forward_request("maps_co", "Berlin", "").expect("request");
        assert_eq!(req.url, "https://geocode.maps.co/search");
        assert_eq!(py_json::dump(&req.params), r#"{"q":"Berlin","api_key":""}"#);
    }

    #[test]
    fn google_status_check_raises_expected_exception() {
        let body: Value = py_json::parse(r#"{"status":"ERROR","error_message":"quota"}"#).expect("json");
        let err = sdk_filter_reverse("google", &body, None).unwrap_err();
        assert_eq!(err.class, "Exception");
        assert_eq!(err.message, "Google Maps API error: quota");
        // None error_message renders `None`.
        let body: Value = py_json::parse(r#"{"status":"ERROR"}"#).expect("json");
        assert_eq!(
            sdk_filter_reverse("google", &body, None).unwrap_err().message,
            "Google Maps API error: None"
        );
    }

    #[test]
    fn google_reverse_filters_and_hints() {
        let body: Value = py_json::parse(
            r#"{"status":"OK","results":[{"formatted_address":"A"},{"formatted_address":"B"}]}"#,
        )
        .expect("json");
        assert_eq!(
            sdk_filter_reverse("google", &body, None).expect("addr"),
            Some(Value::String("A".to_string()))
        );
        assert_eq!(
            sdk_filter_reverse("google", &body, Some("b")).expect("addr"),
            Some(Value::String("B".to_string()))
        );
        // Empty results → None.
        let body: Value = py_json::parse(r#"{"status":"OK","results":[]}"#).expect("json");
        assert_eq!(sdk_filter_reverse("google", &body, None).expect("addr"), None);
    }

    #[test]
    fn maps_co_reverse_handles_dict_and_list_bodies() {
        let body: Value = py_json::parse(r#"{"display_name":"X"}"#).expect("json");
        assert_eq!(
            sdk_filter_reverse("maps_co", &body, None).expect("addr"),
            Some(Value::String("X".to_string()))
        );
        let body: Value = py_json::parse(r#"{"display_name":null}"#).expect("json");
        assert_eq!(sdk_filter_reverse("maps_co", &body, None).expect("addr"), None);
        let body: Value = py_json::parse(r#"[{"display_name":"L"}]"#).expect("json");
        assert_eq!(
            sdk_filter_reverse("maps_co", &body, None).expect("addr"),
            Some(Value::String("L".to_string()))
        );
    }

    #[test]
    fn reverse_keeps_truthy_non_string_addresses_and_hint_raises() {
        let body: Value =
            py_json::parse(r#"{"status":"OK","results":[{"formatted_address":5}]}"#).expect("json");
        assert_eq!(
            sdk_filter_reverse("google", &body, None).expect("addr"),
            Some(Value::Number(py_json::number_from_raw("5".to_string())))
        );
        let err = sdk_filter_reverse("google", &body, Some("x")).unwrap_err();
        assert_eq!(err.class, "AttributeError");
        assert_eq!(err.message, "'int' object has no attribute 'lower'");
        for (raw, tname) in [
            ("true", "bool"),
            ("5.5", "float"),
            (r#"{"a":1}"#, "dict"),
            ("[1]", "list"),
        ] {
            let body: Value = py_json::parse(
                &format!(r#"{{"status":"OK","results":[{{"formatted_address":{}}}]}}"#, raw),
            )
            .expect("json");
            let err = sdk_filter_reverse("google", &body, Some("x")).unwrap_err();
            assert_eq!(err.class, "AttributeError");
            assert_eq!(err.message, format!("'{}' object has no attribute 'lower'", tname));
        }
        // A non-string candidate raises BEFORE later string candidates.
        let body: Value =
            py_json::parse(r#"[{"display_name":1},{"display_name":"L2"}]"#).expect("json");
        let err = sdk_filter_reverse("maps_co", &body, Some("l")).unwrap_err();
        assert_eq!(err.message, "'int' object has no attribute 'lower'");
        let body: Value =
            py_json::parse(r#"{"status":"OK","results":[{"formatted_address":0}]}"#).expect("json");
        assert_eq!(sdk_filter_reverse("google", &body, None).expect("addr"), None);
    }

    #[test]
    fn py_str_of_uses_python_repr_for_dict_and_list() {
        let req = sdk_reverse_request(
            "google",
            &py_json::parse(r#"{"x":1}"#).expect("json"),
            &Value::Number(py_json::number_from_raw("1".to_string())),
            "",
        )
        .expect("request");
        assert_eq!(py_json::dump(&req.params), r#"{"latlng":"{'x': 1},1","key":""}"#);
        let req = sdk_reverse_request(
            "google",
            &py_json::parse("[1,2]").expect("json"),
            &Value::Number(py_json::number_from_raw("1".to_string())),
            "",
        )
        .expect("request");
        assert_eq!(py_json::dump(&req.params), r#"{"latlng":"[1, 2],1","key":""}"#);
        let req = sdk_reverse_request(
            "google",
            &py_json::parse(r#"{"k":"v"}"#).expect("json"),
            &Value::Number(py_json::number_from_raw("1".to_string())),
            "",
        )
        .expect("request");
        assert_eq!(py_json::dump(&req.params), r#"{"latlng":"{'k': 'v'},1","key":""}"#);
        let req = sdk_reverse_request(
            "google",
            &py_json::parse(r#"{"n":{"x":1}}"#).expect("json"),
            &Value::Number(py_json::number_from_raw("1".to_string())),
            "",
        )
        .expect("request");
        assert_eq!(py_json::dump(&req.params), r#"{"latlng":"{'n': {'x': 1}},1","key":""}"#);
        let req = sdk_reverse_request(
            "google",
            &py_json::parse("[1.5,\"a\"]").expect("json"),
            &Value::Number(py_json::number_from_raw("1".to_string())),
            "",
        )
        .expect("request");
        assert_eq!(py_json::dump(&req.params), r#"{"latlng":"[1.5, 'a'],1","key":""}"#);
        let req = sdk_reverse_request("google", &Value::Bool(true), &Value::Null, "").expect("request");
        assert_eq!(py_json::dump(&req.params), r#"{"latlng":"True,None","key":""}"#);
        let req = sdk_reverse_request(
            "google",
            &py_json::parse("[]").expect("json"),
            &py_json::parse("{}").expect("json"),
            "",
        )
        .expect("request");
        assert_eq!(py_json::dump(&req.params), r#"{"latlng":"[],{}","key":""}"#);
    }

    #[test]
    fn forward_filters_return_first_result_geo() {
        let body: Value = py_json::parse(
            r#"{"status":"OK","results":[{"geometry":{"location":{"lat":1,"lng":2}}}]}"#,
        )
        .expect("json");
        assert_eq!(
            py_json::dump(&sdk_filter_forward("google", &body, None).expect("geo")),
            r#"{"lat":1,"lng":2}"#
        );
        let body: Value = py_json::parse(r#"[{"lat":"1.1","lon":"2.2"}]"#).expect("json");
        assert_eq!(
            py_json::dump(&sdk_filter_forward("maps_co", &body, None).expect("geo")),
            r#"{"lat":"1.1","lng":"2.2"}"#
        );
        // Empty results → {}.
        let body: Value = py_json::parse(r#"{"status":"OK","results":[]}"#).expect("json");
        assert_eq!(
            py_json::dump(&sdk_filter_forward("google", &body, None).expect("geo")),
            "{}"
        );
    }

    #[test]
    fn float_coercion_matches_python() {
        assert_eq!(py_float_of(&Value::Bool(true)).expect("f"), 1.0);
        assert_eq!(
            py_float_of(&Value::String("1.5".to_string())).expect("f"),
            1.5
        );
        let err = py_float_of(&Value::Null).unwrap_err();
        assert_eq!(err.class, "TypeError");
        assert_eq!(
            err.message,
            "float() argument must be a string or a real number, not 'NoneType'"
        );
        let err = py_float_of(&Value::String("abc".to_string())).unwrap_err();
        assert_eq!(err.class, "ValueError");
        assert_eq!(err.message, "could not convert string to float: 'abc'");
    }

    /// Guard process-global `GEO_PROVIDER` / `GEO_API_KEY` environment state during parallel tests.
    fn conf_lock() -> std::sync::MutexGuard<'static, ()> {
        use std::sync::{Mutex, OnceLock};
        static CELL: OnceLock<Mutex<()>> = OnceLock::new();
        CELL.get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|p| p.into_inner())
    }

    fn set_geo_conf() {
        let mut keys = serde_json::Map::new();
        keys.insert("GEO_PROVIDER".to_string(), Value::String("google".to_string()));
        keys.insert("GEO_API_KEY".to_string(), Value::String("k".to_string()));
        crate::config::set_global_conf_keys(&keys).expect("set geo conf");
    }

    #[test]
    fn success_message_uses_expected_format() {
        let _seq = conf_lock();
        set_geo_conf();
        let mut browser = OfflineBrowser::default();
        let geo: Value =
            py_json::parse(r#"{"lat": 52.52, "lng": 13.405}"#).expect("json");
        let out = set_current_geo_location_with("Berlin", Some(&geo), &mut browser);
        match out {
            Value::String(s) => assert_eq!(s, "Set browser geolocation to 'Berlin' (lat=52.52, lng=13.405)."),
            other => panic!("expected string, got {}", other),
        }
        assert_eq!(browser.recorded, Some((52.52, 13.405)));
    }

    #[test]
    fn nolatlng_error_carries_the_address() {
        let _seq = conf_lock();
        set_geo_conf();
        let mut browser = OfflineBrowser::default();
        let out = set_current_geo_location_with("Berlin", None, &mut browser);
        assert_eq!(
            py_json::dump(&out),
            r#"{"error":"Could not find lat/lng for address: 'Berlin'"}"#
        );
    }

    #[test]
    fn offline_current_geo_lands_on_the_no_geolocation_dict() {
        let _seq = conf_lock();
        {
            let conf = crate::config::get_global_conf();
            let mut guard = conf.lock().unwrap_or_else(|p| p.into_inner());
            guard.get_config_mut().remove("GEO_PROVIDER");
            guard.get_config_mut().remove("GEO_API_KEY");
        }
        let out = get_current_geo_location_offline();
        assert_eq!(
            py_json::dump(&out),
            r#"{"error":"Missing GEO_PROVIDER or GEO_API_KEY in get_global_conf()."}"#
        );
    }
}
