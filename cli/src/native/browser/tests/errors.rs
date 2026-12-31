use super::*;

#[test]
fn precondition_errors_keep_their_code_through_friendly_rewrite() {
    let err = "file_not_found: /tmp/timeout.txt does not exist";
    assert_eq!(to_ai_friendly_error(err), err);
    assert_eq!(precondition_code("timeout: x"), None);
}

#[test]
fn test_to_ai_friendly_error_strict_mode() {
    assert_eq!(
        to_ai_friendly_error("Strict mode violation: multiple elements"),
        "Element matched multiple results. Use a more specific selector."
    );
}

#[test]
fn test_to_ai_friendly_error_not_visible() {
    assert_eq!(
        to_ai_friendly_error("element is not visible"),
        "Element exists but is not visible. Wait for it to become visible or scroll it into view."
    );
}

#[test]
fn test_to_ai_friendly_error_intercept() {
    assert_eq!(
        to_ai_friendly_error("element intercepted by another element"),
        "Another element is covering the target element. Try scrolling or closing overlays."
    );
}

#[test]
fn test_to_ai_friendly_error_timeout() {
    assert_eq!(
        to_ai_friendly_error("Timeout waiting for element"),
        "Operation timed out. The page may still be loading or the element may not exist."
    );
}

/// Load-state timeouts keep the state and budget they report instead of
/// being flattened into the generic timeout advice.
#[test]
fn test_to_ai_friendly_error_keeps_load_state_timeout_detail() {
    let error = "Timed out after 30000ms waiting for load state 'networkidle'";
    assert_eq!(to_ai_friendly_error(error), error);
}

#[test]
fn test_to_ai_friendly_error_miss_wins_over_keyword_in_name() {
    // A genuine locator miss whose echoed name contains a classifier keyword
    // must classify as a miss, not be flattened by the broad substring checks.
    // Force-red: run the broad checks before is_locator_miss and this returns
    // the timeout guidance instead.
    let out = to_ai_friendly_error("No element found: getByRole('button', { name: 'timeout' })");
    assert!(
        out.starts_with("No element found") && out.contains("Verify the selector"),
        "miss with 'timeout' in the name must stay a miss, got: {out}"
    );
    let out = to_ai_friendly_error("No element found: getByText('please do not intercept')");
    assert!(
        out.contains("Verify the selector"),
        "miss with 'intercept' in the name must stay a miss, got: {out}"
    );
}

#[test]
fn test_to_ai_friendly_error_not_found() {
    assert_eq!(
        to_ai_friendly_error("Element not found"),
        "Element not found. Verify the selector, role, or name is correct and the element exists in the DOM."
    );
}

#[test]
fn test_to_ai_friendly_error_unknown() {
    let msg = "Some custom error message";
    assert_eq!(to_ai_friendly_error(msg), msg);
}

/// Errors containing "not found" but NOT "element" should pass through unchanged.
#[test]
fn test_to_ai_friendly_error_ignores_non_element_not_found() {
    let err = "Chrome not found. Install Chrome or use --executable-path.";
    assert_eq!(to_ai_friendly_error(err), err);
}

/// The specific selector/role/name that failed to match must survive:
/// this used to get discarded and replaced with a single indistinguishable
/// generic message, which made it impossible to tell a role miss from a
/// name miss from an index-out-of-range miss.
#[test]
fn test_to_ai_friendly_error_preserves_locator_detail() {
    assert_eq!(
        to_ai_friendly_error("No element found for css 'x'"),
        "No element found for css 'x'. Verify the selector, role, or name is correct and the element exists in the DOM."
    );
    assert_eq!(
        to_ai_friendly_error("No element found: getByRole('heading', { name: 'Skillz' })"),
        "No element found: getByRole('heading', { name: 'Skillz' }). Verify the selector, role, or name is correct and the element exists in the DOM."
    );
    assert_eq!(
        to_ai_friendly_error("No element at index 5 for selector '.card'"),
        "No element at index 5 for selector '.card'. Verify the selector, role, or name is correct and the element exists in the DOM."
    );
    assert_eq!(
        to_ai_friendly_error("Element not found in the selected frame: iframe#f"),
        "Element not found in the selected frame: iframe#f. Verify the selector, role, or name is correct and the element exists in the DOM."
    );
}

/// WebDriver protocol errors happen to contain "element" and "no" but
/// are not locator misses; "verify the selector is correct" would be
/// actively misleading advice for a malformed response payload. Genuine
/// WebDriver misses are translated to the anchored form before they get
/// here (see `element_id_from_value`), so only malformed payloads keep
/// this protocol shape.
#[test]
fn test_to_ai_friendly_error_does_not_flatten_webdriver_protocol_errors() {
    assert_eq!(
        to_ai_friendly_error("No element in response"),
        "No element in response"
    );
    assert_eq!(
        to_ai_friendly_error("No element ID in response"),
        "No element ID in response"
    );
}
