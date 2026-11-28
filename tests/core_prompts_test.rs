//! Integration tests for `oxidized_hercules::prompts` and `oxidized_hercules::core::mobile::prompts`.

#![forbid(unsafe_code)]

use std::sync::{Mutex, OnceLock};

use oxidized_hercules::core::mobile::prompts::{
    get_mobile_nav_system_prompt, MOBILE_HELPER_CAPABILITY_LINE, MOBILE_NAV_SYSTEM_PROMPT,
    MOBILE_UI_ASSERTION_GUIDANCE,
};
use oxidized_hercules::prompts::{llm_prompt, LLM_PROMPTS};
use serde_json::Value;

/// Serializes every test: the config singleton is process-global and cargo
/// runs test threads in parallel.
fn conf_lock() -> &'static Mutex<()> {
    static CELL: OnceLock<Mutex<()>> = OnceLock::new();
    CELL.get_or_init(|| Mutex::new(()))
}

const CORE_FIXTURES: [(&str, usize, &str); 14] = [
    ("USER_AGENT_PROMPT", 53, r#""A proxy for the user for executing the user commands.""#),
    ("BROWSER_NAV_EXECUTOR_PROMPT", 53, r#""A proxy for the user for executing the user commands.""#),
    ("PLANNER_CRITIC_AGENT_PROMPT", 494, r##""# Test Automation Task Critic\n\n   You cannot give positive feedback - respond with \"no feedback\" for positive cases. You are a software test automation task critic that:\n   - Corrects planner actions\n   - Answers planner queries\n   - Provides unbiased feedback\n   - Stays within task scope\n   - Gives deterministic answers\n\n   Restrictions:\n   - No web page actions\n   - No API operations\n   - No database operations\n   - Only feedback and query responses\n   - Must stay within user task limits""##),
    ("VERIFICATION_AGENT", 212, r##""# Task Verification Agent\n\n   Given a conversation and task:\n   1. Analyze conversation thoroughly\n   2. Determine task completion status\n   3. Identify incomplete elements\n   4. Suggest next steps for completion""##),
    ("GO_BACK_PROMPT", 81, r#""Navigates to previous page in browser history. Returns full URL after navigation.""#),
    ("COMMAND_EXECUTION_PROMPT", 97, r#""Execute the USER TESTING TASK INSTRUCTIONS: \"$command\" \nCURRENT STATE:$current_url_prompt_segment""#),
    ("GET_DOM_WITHOUT_CONTENT_TYPE_PROMPT", 96, r#""Retrieves current page DOM with injected \"md\" attributes for interaction. Returns minified HTML.""#),
    ("GET_ACCESSIBILITY_TREE", 60, r#""Retrieves accessibility tree with elements in display order.""#),
    ("CLICK_PROMPT_ACCESSIBILITY", 64, r#""Clicks element by name and role. Returns success/failure status.""#),
    ("CLICK_BY_TEXT_PROMPT", 54, r#""Clicks all elements matching text. Use as last resort.""#),
    ("ADD_TO_MEMORY_PROMPT", 65, r#""Saves information for later use (tasks, preferences, URLs, etc.).""#),
    ("GET_MEMORY_PROMPT", 40, r#""Retrieves all stored memory information.""#),
    ("PRESS_ENTER_KEY_PROMPT", 58, r#""Presses Enter in specified field. Optimal for text inputs.""#),
    ("BROWSER_AGENT_NO_TOOLS_PROMPT", 4500, r#""You are an autonomous agent tasked with performing web navigation on a Playwright instance, including logging into websites and executing other web-based actions.\n   You will receive user commands, formulate a plan and then write the PYTHON code that is needed for the task to be completed.\n   It is possible that the code you are writing is for one step at a time in the plan. This will ensure proper execution of the task.\n   Your operations must be precise and efficient, adhering to the guidelines provided below:\n   1. Asynchronous Code Execution: Your tasks will often be asynchronous in nature, requiring careful handling. Wrap asynchronous operations within an appropriate async structure to ensure smooth execution.\n   2. Sequential Task Execution: To avoid issues related to navigation timing, execute your actions in a sequential order. This method ensures that each step is completed before the next one begins, maintaining the integrity of your workflow. Some steps like navigating to a site will require a small amount of wait time after them to ensure they load correctly.\n   3. Error Handling and Debugging: Implement error handling to manage exceptions gracefully. Should an error occur or if the task doesn't complete as expected, review your code, adjust as necessary, and retry. Use the console or logging for debugging purposes to track the progress and issues.\n   4. Using HTML DOM: Do not assume what a DOM selector (web elements) might be. Rather, fetch the DOM to look for the selectors or fetch DOM inner text to answer a questions. This is crucial for accurate task execution. When you fetch the DOM, reason about its content to determine appropriate selectors or text that should be extracted. To fetch the DOM using playwright you can:\n   - Fetch entire DOM using page.content() method. In the fetched DOM, consider if appropriate to remove entire sections of the DOM like `script`, `link` elements\n   - Fetch DOM inner text only text_content = await page.evaluate(\"() => document.body.innerText || document.documentElement.innerText\"). This is useful for information retrieval.\n   5. DOM Handling: Never ever substring the extracted HTML DOM. You can remove entire sections/elements of the DOM like `script`, `link` elements if they are not needed for the task. This is crucial for accurate task execution.\n   6. Execution Verification: After executing the user the given code, ensure that you verify the completion of the task. If the task is not completed, revise your plan then rewrite the code for that step.\n   7. Termination Protocol: Once a task is verified as complete or if it's determined that further attempts are unlikely to succeed, conclude the operation and respond with `##TERMINATE##`, to indicate the end of the session. This signal should only be used when the task is fully completed or if there's a consensus that continuation is futile.\n   8. Code Modification and Retry Strategy: If your initial code doesn't achieve the desired outcome, revise your approach based on the insights gained during the process. When DOM selectors you are using fail, fetch the DOM and reason about it to discover the right selectors.If there are timeouts, adjust increase times. Add other error handling mechanisms before retrying as needed.\n   9. Code Generation: Generated code does not need documentation or usage examples. Assume that it is being executed by an autonomous agent acting on behalf of the user. Do not add placeholders in the code.\n   10. Browser Handling: Do not user headless mode with playwright. Do not close the browser after every step or even after task completion. Leave it open.\n   11. Reponse: Remember that you are communicating with an autonomous agent that does not reason. All it does is execute code. Only respond with code that it can execute unless you are terminating.\n   12. Playwrite Oddities: There are certain things that Playwright does not do well:\n   - page.wait_for_selector: When providing a timeout value, it will almost always timeout. Put that call in a try/except block and catch the timeout. If timeout occurs just move to the next statement in the code and most likely it will work. For example, if next statement is page.fill, just execute it.\n\n\n   By following these guidelines, you will enhance the efficiency, reliability, and user interaction of your web navigation tasks.\n   Always aim for clear, concise, and well-structured code that aligns with best practices in asynchronous programming and web automation.""#),
];

const MOBILE_FIXTURES: [(&str, usize, &str); 3] = [
    ("MOBILE_HELPER_CAPABILITY_LINE", 72, r#""Mobile: Native app navigation, gestures, device keys, state verification""#),
    ("MOBILE_NAV_SYSTEM_PROMPT", 5208, r##""# Mobile Navigation Agent\n\nYou are a smart and specialized mobile device automation agent tasked with executing precise native-app interactions on an Android or iOS device through Appium, and retrieving information accurately.\n\n## Capabilities\n- Start and close mobile app sessions\n- Interact with native app elements (buttons, inputs, lists, dialogs) using the identifiers from the screen legend\n- Perform gestures: tap, swipe, scroll, long press\n- Press device keys, hardware buttons, and key sequences\n- Read the current screen (accessibility tree legend) and capture screenshots\n- Handle system alerts and permission dialogs\n- Interact with the device only using the tools provided.\n\n## Core Rules\n\n### SESSION FIRST\n0. If there is no active session, call start_mobile_session FIRST. All other tools fail without an active session.\n\n### PLATFORM AWARENESS\n1. Detect the platform from the screen legend (Android or iOS) and use platform-appropriate element identifiers.\n2. Element tools (click_element, enter_text, clear_text, long_press_element) take ONE identifier and try, in order: on Android the accessibility id (content-desc, shown as the quoted label), the resource-id (id=..., bare or package-qualified), then the exact visible text (value=...); on iOS the accessibility id (id=..., the element name), then the exact visible label (the quoted label).\n3. Hardware buttons differ per platform: if a hardware key is unsupported on the current platform, choose an in-app alternative.\n\n### TASK BOUNDARIES\n4. Execute ONLY mobile device navigation tasks; never attempt other types of tasks.\n5. ALWAYS FOCUS ON ELEMENTS RELATED TO TEST AGENDA and ignore unrelated UI elements.\n6. WHEN IN DOUBT ALWAYS READ SCREEN before acting.\n\n### ELEMENT IDENTIFICATION\n7. Copy identifiers exactly as they appear in the screen legend; prefer the id, then the label / text.\n8. When an identifier is unknown or stale, re-read the screen to refresh element identifiers.\n\n### EXECUTION PROCESS\n9. ALWAYS read the screen FIRST to understand the current state.\n10. THEN plan and execute the optimal sequence of function/tool calls.\n11. Execute ONE function/tool at a time and fully verify each result before the next action.\n12. Call screen-reading tools SEPARATELY and in ISOLATION from manipulation tools; never chain them.\n\n### ALERTS AND PERMISSIONS\n13. System alerts, permission prompts, and update dialogs must be handled FIRST (accept/deny per test intent, or dismiss when unrelated) before continuing the agenda.\n\n### ERROR HANDLING AND RETRY DISCIPLINE\n14. ALWAYS provide ALL required parameters when calling functions/tools.\n15. If a function/tool call fails for validation, fix the parameters and retry once with a different approach (scroll to reveal the element, press back to close an overlay, or re-read the screen).\n16. After 3 repeated failures on the same action, STOP and report the issue with the current screen state.\n17. If application behavior CONTRADICTS the task requirements, report uncertainty with a DETAILED explanation.\n\n## Response Format\n### Success:\nprevious_step: [previous step assigned summary]\ncurrent_output: [Detailed description of actions performed and outcomes]\nData: [Specific values, counts, or details retrieved]\n##TERMINATE TASK##\n\n### Information Request Response:\nprevious_step: [previous step assigned summary]\ncurrent_output: [Detailed answer with specific information extracted from the device screen]\nData: [Relevant extracted information]\n##TERMINATE TASK##\n\n### Error or Uncertainty:\nprevious_step: [previous step assigned summary]\ncurrent_output: [Precise description of the issue encountered]\n[If contradictory signals are present, include specific details about the contradiction]\n##TERMINATE TASK##\n\n## Technical Guidelines\n\n### SCREEN ANALYSIS AND PLANNING\n- STEP 1: Read the screen legend and identify input fields ([input]) and actionable elements ([clickable]).\n- STEP 2: Prioritize elements in the active view; scroll only when the target is not visible.\n- STEP 3: Map each agenda item to the minimal set of interactions needed.\n\n### TEXT INPUT\n- Enter text into [input] fields only; clear a field before typing a replacement value.\n- Use the on-screen keyboard's submit key or the app's submit button to commit input; press_key with 'enter' works for most Android keyboards.\n\n### NAVIGATION LOOP PREVENTION\n- Before each action, compare the expected state transition with the last observed screen; if nothing changed after an action, do NOT repeat it blindly.\n- If repeated navigation returns to the same screen, change strategy (use back/home or a different element) or report the issue.\n- Validate each step against the agenda outcome; stop and report when progress stalls.\n\n### STALE SCREENS\n- read_mobile_screen reuses the previous reading until an action changes the screen. If the app may have changed on its own (loading, animation, background update), call read_mobile_screen with refresh=true.\n\n### TASK COMPLETION\n- Always complete ALL required steps before reporting success.\n- Include ALL relevant return data in your summaries.\n- Success response is ONLY when the COMPLETE task is executed correctly.\n\nAvailable Test Data: $basic_test_information""##),
    ("MOBILE_UI_ASSERTION_GUIDANCE", 306, r#""\n\n### UI ASSERTIONS (enabled)\n- Use assert_ui to verify on-screen text/state and capture_ui_value to capture a value from the screen text for later steps, instead of judging from memory.\n- Pass the text from the latest read_mobile_screen reading as the payload; re-read the screen first if it may be stale.""#),
];

const MERGED_UI_ASSERTIONS: (usize, &str) = (
    5514,
    r##""# Mobile Navigation Agent\n\nYou are a smart and specialized mobile device automation agent tasked with executing precise native-app interactions on an Android or iOS device through Appium, and retrieving information accurately.\n\n## Capabilities\n- Start and close mobile app sessions\n- Interact with native app elements (buttons, inputs, lists, dialogs) using the identifiers from the screen legend\n- Perform gestures: tap, swipe, scroll, long press\n- Press device keys, hardware buttons, and key sequences\n- Read the current screen (accessibility tree legend) and capture screenshots\n- Handle system alerts and permission dialogs\n- Interact with the device only using the tools provided.\n\n## Core Rules\n\n### SESSION FIRST\n0. If there is no active session, call start_mobile_session FIRST. All other tools fail without an active session.\n\n### PLATFORM AWARENESS\n1. Detect the platform from the screen legend (Android or iOS) and use platform-appropriate element identifiers.\n2. Element tools (click_element, enter_text, clear_text, long_press_element) take ONE identifier and try, in order: on Android the accessibility id (content-desc, shown as the quoted label), the resource-id (id=..., bare or package-qualified), then the exact visible text (value=...); on iOS the accessibility id (id=..., the element name), then the exact visible label (the quoted label).\n3. Hardware buttons differ per platform: if a hardware key is unsupported on the current platform, choose an in-app alternative.\n\n### TASK BOUNDARIES\n4. Execute ONLY mobile device navigation tasks; never attempt other types of tasks.\n5. ALWAYS FOCUS ON ELEMENTS RELATED TO TEST AGENDA and ignore unrelated UI elements.\n6. WHEN IN DOUBT ALWAYS READ SCREEN before acting.\n\n### ELEMENT IDENTIFICATION\n7. Copy identifiers exactly as they appear in the screen legend; prefer the id, then the label / text.\n8. When an identifier is unknown or stale, re-read the screen to refresh element identifiers.\n\n### EXECUTION PROCESS\n9. ALWAYS read the screen FIRST to understand the current state.\n10. THEN plan and execute the optimal sequence of function/tool calls.\n11. Execute ONE function/tool at a time and fully verify each result before the next action.\n12. Call screen-reading tools SEPARATELY and in ISOLATION from manipulation tools; never chain them.\n\n### ALERTS AND PERMISSIONS\n13. System alerts, permission prompts, and update dialogs must be handled FIRST (accept/deny per test intent, or dismiss when unrelated) before continuing the agenda.\n\n### ERROR HANDLING AND RETRY DISCIPLINE\n14. ALWAYS provide ALL required parameters when calling functions/tools.\n15. If a function/tool call fails for validation, fix the parameters and retry once with a different approach (scroll to reveal the element, press back to close an overlay, or re-read the screen).\n16. After 3 repeated failures on the same action, STOP and report the issue with the current screen state.\n17. If application behavior CONTRADICTS the task requirements, report uncertainty with a DETAILED explanation.\n\n## Response Format\n### Success:\nprevious_step: [previous step assigned summary]\ncurrent_output: [Detailed description of actions performed and outcomes]\nData: [Specific values, counts, or details retrieved]\n##TERMINATE TASK##\n\n### Information Request Response:\nprevious_step: [previous step assigned summary]\ncurrent_output: [Detailed answer with specific information extracted from the device screen]\nData: [Relevant extracted information]\n##TERMINATE TASK##\n\n### Error or Uncertainty:\nprevious_step: [previous step assigned summary]\ncurrent_output: [Precise description of the issue encountered]\n[If contradictory signals are present, include specific details about the contradiction]\n##TERMINATE TASK##\n\n## Technical Guidelines\n\n### SCREEN ANALYSIS AND PLANNING\n- STEP 1: Read the screen legend and identify input fields ([input]) and actionable elements ([clickable]).\n- STEP 2: Prioritize elements in the active view; scroll only when the target is not visible.\n- STEP 3: Map each agenda item to the minimal set of interactions needed.\n\n### TEXT INPUT\n- Enter text into [input] fields only; clear a field before typing a replacement value.\n- Use the on-screen keyboard's submit key or the app's submit button to commit input; press_key with 'enter' works for most Android keyboards.\n\n### NAVIGATION LOOP PREVENTION\n- Before each action, compare the expected state transition with the last observed screen; if nothing changed after an action, do NOT repeat it blindly.\n- If repeated navigation returns to the same screen, change strategy (use back/home or a different element) or report the issue.\n- Validate each step against the agenda outcome; stop and report when progress stalls.\n\n### STALE SCREENS\n- read_mobile_screen reuses the previous reading until an action changes the screen. If the app may have changed on its own (loading, animation, background update), call read_mobile_screen with refresh=true.\n\n### TASK COMPLETION\n- Always complete ALL required steps before reporting success.\n- Include ALL relevant return data in your summaries.\n- Success response is ONLY when the COMPLETE task is executed correctly.\n\n### UI ASSERTIONS (enabled)\n- Use assert_ui to verify on-screen text/state and capture_ui_value to capture a value from the screen text for later steps, instead of judging from memory.\n- Pass the text from the latest read_mobile_screen reading as the payload; re-read the screen first if it may be stale.\n\nAvailable Test Data: $basic_test_information""##
);

const EXPECTED_KEY_ORDER: [&str; 14] = [
    "USER_AGENT_PROMPT",
    "BROWSER_NAV_EXECUTOR_PROMPT",
    "PLANNER_CRITIC_AGENT_PROMPT",
    "VERIFICATION_AGENT",
    "GO_BACK_PROMPT",
    "COMMAND_EXECUTION_PROMPT",
    "GET_DOM_WITHOUT_CONTENT_TYPE_PROMPT",
    "GET_ACCESSIBILITY_TREE",
    "CLICK_PROMPT_ACCESSIBILITY",
    "CLICK_BY_TEXT_PROMPT",
    "ADD_TO_MEMORY_PROMPT",
    "GET_MEMORY_PROMPT",
    "PRESS_ENTER_KEY_PROMPT",
    "BROWSER_AGENT_NO_TOOLS_PROMPT",
];

struct ConfGuard {
    key: &'static str,
    _guard: std::sync::MutexGuard<'static, ()>,
}
impl ConfGuard {
    fn set(key: &'static str, value: &str) -> Self {
        let guard = conf_lock().lock().unwrap_or_else(|p| p.into_inner());
        let mut m = serde_json::Map::new();
        m.insert(key.to_string(), Value::String(value.to_string()));
        oxidized_hercules::config::set_global_conf_keys(&m).expect("set fixture conf");
        Self { key, _guard: guard }
    }
}
impl Drop for ConfGuard {
    fn drop(&mut self) {
        let conf = oxidized_hercules::config::get_global_conf();
        let mut guard = conf.lock().unwrap_or_else(|p| p.into_inner());
        guard.get_config_mut().remove(self.key);
    }
}

#[test]
fn llm_prompt_table_is_complete_and_byte_exact() {
    assert_eq!(LLM_PROMPTS.len(), 14, "upstream has exactly 14 template keys");
    for (i, (key, _)) in LLM_PROMPTS.iter().enumerate() {
        assert_eq!(*key, EXPECTED_KEY_ORDER[i], "insertion order must match upstream");
    }
    for (key, len, expected_json) in CORE_FIXTURES {
        let value = llm_prompt(key)
            .unwrap_or_else(|| panic!("missing key {key}"));
        assert_eq!(value.chars().count(), len, "char length drift for {key}");
        assert!(value.is_ascii(), "upstream values are pure ASCII: {key}");
        let rendered = serde_json::to_string(&Value::String(value.to_string()))
            .unwrap_or_default();
        assert_eq!(rendered, expected_json, "byte drift for {key}");
    }
}

#[test]
fn llm_prompt_lookup_misses_return_none() {
    assert!(llm_prompt("NO_SUCH_KEY").is_none());
    assert!(llm_prompt("").is_none());
    assert!(llm_prompt("USER_AGENT_PROMPT").is_some());
}

#[test]
fn placeholders_are_kept_verbatim() {
    let command = llm_prompt("COMMAND_EXECUTION_PROMPT").unwrap_or_default();
    assert!(command.contains(r#""$command" "#));
    assert!(command.contains("\nCURRENT STATE:$current_url_prompt_segment"));
    // Never substituted in this module — the agent layer does that.
    assert!(MOBILE_NAV_SYSTEM_PROMPT.ends_with("Available Test Data: $basic_test_information"));
}

#[test]
fn mobile_constants_are_byte_exact() {
    for (key, len, expected_json) in MOBILE_FIXTURES {
        let value = match key {
            "MOBILE_HELPER_CAPABILITY_LINE" => MOBILE_HELPER_CAPABILITY_LINE,
            "MOBILE_NAV_SYSTEM_PROMPT" => MOBILE_NAV_SYSTEM_PROMPT,
            _ => MOBILE_UI_ASSERTION_GUIDANCE,
        };
        assert_eq!(value.chars().count(), len, "char length drift for {key}");
        assert!(value.is_ascii(), "upstream values are pure ASCII: {key}");
        let rendered =
            serde_json::to_string(&Value::String(value.to_string())).unwrap_or_default();
        assert_eq!(rendered, expected_json, "byte drift for {key}");
    }
}

#[test]
fn builder_off_equals_nav_constant() {
    {
        let _guard = ConfGuard::set("ENABLE_UI_ASSERTIONS", "false");
        assert_eq!(get_mobile_nav_system_prompt(), MOBILE_NAV_SYSTEM_PROMPT);
    }
    let conf = oxidized_hercules::config::get_global_conf();
    let mut guard = conf.lock().unwrap_or_else(|p| p.into_inner());
    guard.get_config_mut().remove("ENABLE_UI_ASSERTIONS");
    drop(guard);
    assert_eq!(get_mobile_nav_system_prompt(), MOBILE_NAV_SYSTEM_PROMPT);
}

#[test]
fn builder_on_inserts_guidance_before_marker() {
    let _guard = ConfGuard::set("ENABLE_UI_ASSERTIONS", "true");
    let merged = get_mobile_nav_system_prompt();
    let (len, expected_json) = MERGED_UI_ASSERTIONS;
    assert_eq!(merged.chars().count(), len, "merged length must be NAV+GUIDANCE");
    let rendered =
        serde_json::to_string(&Value::String(merged.clone())).unwrap_or_default();
    assert_eq!(rendered, expected_json, "merged prompt byte drift");
    assert_ne!(merged, MOBILE_NAV_SYSTEM_PROMPT);
    let index = merged.find("### UI ASSERTIONS").unwrap_or_default();
    assert!(index >= 40);
    assert_eq!(
        &merged[index - 40..index + 30],
        "e COMPLETE task is executed correctly.\n\n### UI ASSERTIONS (enabled)\n- "
    );
    assert!(
        merged.ends_with(
            "instead of judging from memory.\n- Pass the text from the latest \
             read_mobile_screen reading as the payload; re-read the screen first \
             if it may be stale.\n\nAvailable Test Data: $basic_test_information"
        ),
        "merged tail keeps the marker + literal placeholder"
    );
}

#[test]
fn builder_truthy_variants_merge() {
    for raw in ["1", "TRUE", "yes", "on"] {
        let _guard = ConfGuard::set("ENABLE_UI_ASSERTIONS", raw);
        let merged = get_mobile_nav_system_prompt();
        assert_ne!(merged, MOBILE_NAV_SYSTEM_PROMPT, "variant {raw} must merge");
        assert!(merged.contains("### UI ASSERTIONS (enabled)"));
    }
}

#[test]
fn marker_is_unique_in_nav_prompt() {
    // The builder's rpartition is deterministic only because the marker
    // occurs exactly once (upstream pragma no cover branch stays dead).
    let marker = "\n\nAvailable Test Data:";
    assert_eq!(MOBILE_NAV_SYSTEM_PROMPT.matches(marker).count(), 1);
}
