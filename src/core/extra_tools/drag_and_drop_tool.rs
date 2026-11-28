
use serde_json::Value;

use crate::utils::model_utils::python_repr_str;
use crate::utils::py_json;

/// Playwright element bounding box (`x`/`y`/`width`/`height` floats).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ElementBox {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Debug, Clone, Copy)]
pub struct DragElement {
    pub bounding_box: Option<ElementBox>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum MouseStep {
    Move(f64, f64),
    Down,
    Up,
}

#[derive(Debug, Default, Clone)]
pub struct DragTrace {
    pub sleeps: Vec<f64>,
    pub mouse: Vec<MouseStep>,
}

pub trait DragPage {
    /// `await page.wait_for_selector(selector, timeout=2000)`; Err = raise.
    fn wait_for_selector(&mut self, selector: &str) -> Result<DragElement, String>;
    fn mouse_move(&mut self, x: f64, y: f64);
    fn mouse_down(&mut self);
    fn mouse_up(&mut self);
    /// `await asyncio.sleep(seconds)` — recorded, never real.
    fn sleep(&mut self, seconds: f64);
}

pub const NO_ACTIVE_PAGE_MSG: &str = "No active page found. OpenURL command opens a new page.";

/// Prefixes used for outer and inner drag-and-drop failure messages.
const OUTER_PREFIX: &str = "Failed to perform drag and drop operation: ";
const INNER_PREFIX: &str = "Failed to perform drag and drop: ";

const DRAG_MODULE_PATH: &str = "testzeus_hercules/core/extra_tools/drag_and_drop_tool.py";

/// The raise sites reachable inside the tool body.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum RaiseSite {
    SourceNotFound,
    TargetNotFound,
    ElementPositions,
}

/// Exact `traceback.print_exc()` bytes written for a ValueError raised at `site`.
fn exc_bytes(site: RaiseSite, message: &str) -> String {
    let (line, src) = match site {
        RaiseSite::SourceNotFound => {
            (51, "raise ValueError(f\"Source element with selector: '{selector}' not found\")")
        }
        RaiseSite::TargetNotFound => {
            (96, "raise ValueError(f\"Target element not found using any of these selectors: {selectors_to_try}\")")
        }
        RaiseSite::ElementPositions => {
            (108, "raise ValueError(\"Unable to determine element positions\")")
        }
    };
    format!(
        "Traceback (most recent call last):\n  \
         File \"{DRAG_MODULE_PATH}\", line {line}, in drag_and_drop\n    \
         {src}\n\
         ValueError: {message}\n"
    )
}

/// Print the handled exception to stderr before returning the formatted error string.
fn print_exc(site: RaiseSite, message: &str) {
    eprint!("{}", exc_bytes(site, message));
}

#[derive(Debug, Clone)]
pub struct OfflineDragPage {
    pub trace: DragTrace,
    /// `wait_for_selector` behavior: return an error per selector, or return an
    /// element whose bounding box may be `None`.
    pub target: Result<DragElement, String>,
}

impl DragPage for OfflineDragPage {
    fn wait_for_selector(&mut self, _selector: &str) -> Result<DragElement, String> {
        self.target.clone()
    }

    fn mouse_move(&mut self, x: f64, y: f64) {
        self.trace.mouse.push(MouseStep::Move(x, y));
    }

    fn mouse_down(&mut self) {
        self.trace.mouse.push(MouseStep::Down);
    }

    fn mouse_up(&mut self) {
        self.trace.mouse.push(MouseStep::Up);
    }

    fn sleep(&mut self, seconds: f64) {
        self.trace.sleeps.push(seconds);
    }
}

pub fn normalize_source_selector(source_selector: &str) -> String {
    if source_selector.contains("md=") {
        source_selector.to_string()
    } else {
        format!("[md='{source_selector}']")
    }
}

pub fn target_selectors(target_selector: &str) -> Vec<String> {
    if let Some(base_text) = target_selector.strip_prefix('#') {
        vec![
            target_selector.to_string(),
            format!(":text('{base_text}')"),
            format!("*:has-text('{base_text}')"),
            format!("[aria-label='{base_text}']"),
            format!("[title='{base_text}']"),
        ]
    } else if target_selector.contains("has-text") {
        let base_text = target_selector.split('\'').nth(1).unwrap_or("");
        vec![
            target_selector.to_string(),
            format!("#{base_text}"),
            format!(":text('{base_text}')"),
            format!("[aria-label='{base_text}']"),
            format!("[title='{base_text}']"),
        ]
    } else {
        vec![target_selector.to_string()]
    }
}

/// Format a Python-style list repr with per-element quote selection (`['#nope', ":text('nope')", ...]`).
fn py_list_repr(items: &[String]) -> String {
    let inner: Vec<String> = items.iter().map(|s| python_repr_str(s)).collect();
    format!("[{}]", inner.join(", "))
}

pub fn drag_and_drop(
    source_selector: &str,
    target_selector: &str,
    wait_before_execution: f64,
    delay_time: f64,
    source: Option<DragElement>,
    page: Option<&mut dyn DragPage>,
) -> Result<String, ()> {
    // L28-31: normalization (+ logging, no-op telemetry event).
    let normalized = normalize_source_selector(source_selector);
    let page = match page {
        Some(p) => p,
        None => return Err(()), // L41: raise ValueError(NO_ACTIVE_PAGE_MSG)
    };
    let outer = (|| -> Result<String, (RaiseSite, String)> {
        if wait_before_execution > 0.0 {
            page.sleep(wait_before_execution);
        }
        let source_element: DragElement = match source {
            Some(el) => el,
            None => {
                return Err((
                    RaiseSite::SourceNotFound,
                    format!("Source element with selector: '{normalized}' not found"),
                ))
            }
        };
        // L59-79: target strategies + per-selector try (the loop rebinds the
        // upstream `selector` variable — captured for the success message).
        let selectors_to_try = target_selectors(target_selector);
        let mut target_element: Option<DragElement> = None;
        let mut rebound = String::new();
        for sel in &selectors_to_try {
            match page.wait_for_selector(sel) {
                Ok(el) => {
                    target_element = Some(el);
                    rebound = sel.clone();
                    break;
                }
                Err(_) => continue,
            }
        }
        let target_element = match target_element {
            Some(el) => el,
            None => {
                return Err((
                    RaiseSite::TargetNotFound,
                    format!(
                        "Target element not found using any of these selectors: {}",
                        py_list_repr(&selectors_to_try)
                    ),
                ))
            }
        };
        // L83-134: geometry + mouse state machine (inner try).
        let inner = (|| -> Result<String, (RaiseSite, String)> {
            page.sleep(0.2);
            let source_box = match source_element.bounding_box {
                Some(b) => b,
                None => {
                    return Err((
                        RaiseSite::ElementPositions,
                        "Unable to determine element positions".to_string(),
                    ))
                }
            };
            let target_box = match target_element.bounding_box {
                Some(b) => b,
                None => {
                    return Err((
                        RaiseSite::ElementPositions,
                        "Unable to determine element positions".to_string(),
                    ))
                }
            };
            // Exact upstream op order: `box["x"] + box["width"] / 2`.
            let source_x = source_box.x + source_box.width / 2.0;
            let source_y = source_box.y + source_box.height / 2.0;
            let target_x = target_box.x + target_box.width / 2.0;
            let target_y = target_box.y + target_box.height / 2.0;
            page.mouse_move(source_x, source_y);
            page.sleep(0.3);
            page.mouse_down();
            page.sleep(0.3);
            let steps: f64 = 20.0;
            for i in 1..=20i64 {
                let fi = i as f64;
                // `source_x + (target_x - source_x) * (i / steps)` — same IEEE
                // op order as CPython so the trace floats match bit-exact.
                let current_x = source_x + (target_x - source_x) * (fi / steps);
                let current_y = source_y + (target_y - source_y) * (fi / steps);
                page.mouse_move(current_x, current_y);
                page.sleep(0.1);
            }
            page.mouse_move(target_x, target_y);
            page.sleep(0.5);
            page.mouse_up();
            page.sleep(delay_time);
            Ok(format!(
                "Successfully performed drag and drop from '{rebound}' to '{target_selector}'"
            ))
        })();
        match inner {
            Ok(msg) => Ok(msg),
            Err((site, e)) => {
                print_exc(site, &e);
                Ok(format!("{INNER_PREFIX}{e}"))
            }
        }
    })();
    match outer {
        Ok(msg) => Ok(msg),
        Err((site, e)) => {
            print_exc(site, &e);
            Ok(format!("{OUTER_PREFIX}{e}"))
        }
    }
}

fn f64_value(x: f64) -> Value {
    Value::Number(py_json::number_from_f64_py(x))
}

pub fn trace_value(trace: &DragTrace) -> Value {
    let sleeps: Vec<Value> = trace.sleeps.iter().map(|s| f64_value(*s)).collect();
    let mouse: Vec<Value> = trace
        .mouse
        .iter()
        .map(|m| match m {
            MouseStep::Move(x, y) => Value::Array(vec![f64_value(*x), f64_value(*y)]),
            MouseStep::Down => Value::Array(vec![Value::String("down".to_string())]),
            MouseStep::Up => Value::Array(vec![Value::String("up".to_string())]),
        })
        .collect();
    serde_json::json!({ "sleeps": sleeps, "mouse": mouse })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page_of(target: Result<DragElement, String>) -> OfflineDragPage {
        OfflineDragPage {
            trace: DragTrace::default(),
            target,
        }
    }

    const SRC_BOX: ElementBox = ElementBox { x: 1.0, y: 2.0, width: 3.0, height: 4.0 };
    const TGT_BOX: ElementBox = ElementBox { x: 10.0, y: 20.0, width: 30.0, height: 40.0 };

    fn run(scenario: &str, source_sel: &str, target_sel: &str, wait: f64) -> (Result<String, ()>, DragTrace) {
        let (source, target) = match scenario {
            "page_none" => (None, Err("no page".to_string())),
            "no_source" => (None, Ok(DragElement { bounding_box: Some(TGT_BOX) })),
            "no_target" => (
                Some(DragElement { bounding_box: Some(SRC_BOX) }),
                Err("timed out".to_string()),
            ),
            "nobox" => (
                Some(DragElement { bounding_box: None }),
                Ok(DragElement { bounding_box: None }),
            ),
            _ => (
                Some(DragElement { bounding_box: Some(SRC_BOX) }),
                Ok(DragElement { bounding_box: Some(TGT_BOX) }),
            ),
        };
        let present = scenario != "page_none";
        let mut pg = page_of(target);
        let page_arg = if present { Some(&mut pg as &mut dyn DragPage) } else { None };
        let res = drag_and_drop(source_sel, target_sel, wait, 0.0, source, page_arg);
        (res, pg.trace)
    }

    #[test]
    fn normalization_and_edge_cases_match() {
        assert_eq!(normalize_source_selector("my src"), "[md='my src']");
        assert_eq!(normalize_source_selector("[md='x']"), "[md='x']");
        assert_eq!(normalize_source_selector("cmd=x"), "cmd=x");
        let strategies = target_selectors("#Log In");
        assert_eq!(strategies.len(), 5);
        assert_eq!(strategies[1], ":text('Log In')");
        assert_eq!(strategies[2], "*:has-text('Log In')");
        let strategies = target_selectors("div:has-text('Log In')");
        assert_eq!(strategies[1], "#Log In");
        assert_eq!(target_selectors("t"), vec!["t".to_string()]);
    }

    #[test]
    fn scenario_messages_match_spec() {
        assert_eq!(run("page_none", "s", "#nope", 0.0).0, Err(()));
        assert_eq!(
            run("no_source", "s", "#nope", 0.0).0.unwrap(),
            "Failed to perform drag and drop operation: Source element with selector: '[md='s']' not found"
        );
        assert_eq!(
            run("no_target", "s", "#nope", 0.0).0.unwrap(),
            "Failed to perform drag and drop operation: Target element not found using any of these selectors: ['#nope', \":text('nope')\", \"*:has-text('nope')\", \"[aria-label='nope']\", \"[title='nope']\"]"
        );
        assert_eq!(
            run("nobox", "s", "t", 0.0).0.unwrap(),
            "Failed to perform drag and drop: Unable to determine element positions"
        );
        // Quirk: the "from" slot holds the rebound TARGET selector.
        assert_eq!(
            run("ok", "my src", "#Log In", 0.0).0.unwrap(),
            "Successfully performed drag and drop from '#Log In' to '#Log In'"
        );
        assert_eq!(
            run("ok", "[md='x']", "div:has-text('Log In')", 0.0).0.unwrap(),
            "Successfully performed drag and drop from 'div:has-text('Log In')' to 'div:has-text('Log In')'"
        );
        assert_eq!(
            run("ok", "cmd=x", "t", 0.0).0.unwrap(),
            "Successfully performed drag and drop from 't' to 't'"
        );
    }

    #[test]
    fn wait_sleep_is_recorded_first() {
        let (_, trace) = run("ok", "s", "t", 2.5);
        assert_eq!(trace.sleeps.first(), Some(&2.5));
        assert_eq!(trace.sleeps.len(), 26); // 2.5 + 0.2 + 0.3 + 0.3 + 20x0.1 + 0.5 + 0.0
        let (_, trace) = run("ok", "s", "t", 0.0);
        assert_eq!(trace.sleeps.len(), 25);
        // Mouse: initial move + 20 steps + final move + down + up.
        let moves = trace.mouse.iter().filter(|m| matches!(m, MouseStep::Move(..))).count();
        assert_eq!(moves, 22);
        assert!(trace.mouse.contains(&MouseStep::Down));
        assert!(trace.mouse.contains(&MouseStep::Up));
        // Interpolation endpoints are exact.
        assert_eq!(trace.mouse.first(), Some(&MouseStep::Move(2.5, 4.0)));
        assert_eq!(trace.mouse.get(21), Some(&MouseStep::Move(25.0, 40.0)));
    }

    #[test]
    fn print_exc_bytes_match_frames() {
        assert_eq!(
            exc_bytes(RaiseSite::SourceNotFound, "Source element with selector: '[md='s']' not found"),
            "Traceback (most recent call last):\n  \
             File \"testzeus_hercules/core/extra_tools/drag_and_drop_tool.py\", line 51, in drag_and_drop\n    \
             raise ValueError(f\"Source element with selector: '{selector}' not found\")\n\
             ValueError: Source element with selector: '[md='s']' not found\n"
        );
        let target_msg = format!(
            "Target element not found using any of these selectors: {}",
            py_list_repr(&target_selectors("#nope"))
        );
        assert_eq!(
            exc_bytes(RaiseSite::TargetNotFound, &target_msg),
            "Traceback (most recent call last):\n  \
             File \"testzeus_hercules/core/extra_tools/drag_and_drop_tool.py\", line 96, in drag_and_drop\n    \
             raise ValueError(f\"Target element not found using any of these selectors: {selectors_to_try}\")\n\
             ValueError: Target element not found using any of these selectors: ['#nope', \":text('nope')\", \"*:has-text('nope')\", \"[aria-label='nope']\", \"[title='nope']\"]\n"
        );
        assert_eq!(
            exc_bytes(RaiseSite::ElementPositions, "Unable to determine element positions"),
            "Traceback (most recent call last):\n  \
             File \"testzeus_hercules/core/extra_tools/drag_and_drop_tool.py\", line 108, in drag_and_drop\n    \
             raise ValueError(\"Unable to determine element positions\")\n\
             ValueError: Unable to determine element positions\n"
        );
    }
}
