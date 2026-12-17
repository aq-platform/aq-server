//! Stable retry refusal codes and the structured missing-input diagnostic.
pub const MISSING: &str = "policy_retry_custody_missing";
pub const MISMATCH: &str = "policy_retry_custody_mismatch";
pub const NEEDS_RETRY: &str = "policy_retry_input_missing";
pub const EFFECTS: &str = "policy_retry_effects_outstanding";
pub const TOO_LARGE: &str = "policy_retry_patch_exceeds_budget";
pub const PATCH_UNAVAILABLE: &str = "policy_retry_patch_unavailable";

pub fn refusal_code(reason: &str) -> Option<&'static str> {
    if let Ok(super::OfferRefusal::PolicyRetryInputMissing { .. }) = serde_json::from_str(reason) {
        return Some(NEEDS_RETRY);
    }
    [
        MISSING,
        MISMATCH,
        NEEDS_RETRY,
        EFFECTS,
        TOO_LARGE,
        PATCH_UNAVAILABLE,
    ]
    .into_iter()
    .find(|code| *code == reason)
}
