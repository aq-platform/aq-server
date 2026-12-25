//! Dependency reasons stored in Graph's edge descriptions.
use serde_json::Value;

pub const ORDERING_ONLY: &str = "ordering only";
pub const UNSPECIFIED: &str = "unspecified";

pub fn stated(reason: Option<&str>) -> &str {
    reason.unwrap_or(ORDERING_ONLY).trim()
}

pub fn valid(reason: Option<&str>) -> bool {
    let reason = stated(reason);
    !reason.is_empty()
        && reason.len() <= 4096
        && reason != UNSPECIFIED
        && !reason.chars().any(char::is_control)
}

pub fn why(edge: &Value) -> &str {
    edge["description"]
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .unwrap_or(UNSPECIFIED)
}
