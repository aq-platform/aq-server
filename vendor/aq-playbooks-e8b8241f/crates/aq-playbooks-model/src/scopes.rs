//! Scope registration is separate from exact event/activation routing.
use crate::{ModelError, valid_name};
use std::collections::BTreeSet;

/// A catalog declaration accepting concrete project UUID scopes when enabled.
pub const PROJECT_SCOPE_PATTERN: &str = "project:<uuid>";

fn project_uuid(scope: &str) -> bool {
    scope.strip_prefix("project:").is_some_and(|uuid| {
        uuid.len() == 36
            && uuid.bytes().enumerate().all(|(i, b)| {
                if matches!(i, 8 | 13 | 18 | 23) {
                    b == b'-'
                } else {
                    b.is_ascii_hexdigit()
                }
            })
    })
}

/// Validate concrete scopes without normalizing their spelling. With the feature
/// disabled the pre-existing validation at each call site remains authoritative.
pub fn validate_scope(scope: &str) -> Result<(), ModelError> {
    if cfg!(feature = "scoped_playbooks") && !valid_name(scope) && !project_uuid(scope) {
        return Err(ModelError::InvalidScope(scope.into()));
    }
    Ok(())
}

/// Catalog eligibility only. Destinations, dependencies and waits continue to
/// compare concrete scope strings for equality; `project` never matches a UUID.
pub fn scope_allowed(scopes: &BTreeSet<String>, scope: &str) -> bool {
    if cfg!(feature = "scoped_playbooks") && validate_scope(scope).is_err() {
        return false;
    }
    scopes.contains(scope)
        || (cfg!(feature = "scoped_playbooks")
            && project_uuid(scope)
            && scopes.contains(PROJECT_SCOPE_PATTERN))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_scope_validation_and_registration() {
        let a = "project:11111111-1111-4111-8111-111111111111";
        let scopes = BTreeSet::from(["project".into(), PROJECT_SCOPE_PATTERN.into()]);
        assert!(validate_scope("project").is_ok());
        assert!(validate_scope(a).is_ok());
        assert_eq!(
            scope_allowed(&scopes, a),
            cfg!(feature = "scoped_playbooks")
        );
        assert!(!scope_allowed(&BTreeSet::from(["project".into()]), a));
        if cfg!(feature = "scoped_playbooks") {
            for malformed in [
                "project:",
                "project:bad",
                PROJECT_SCOPE_PATTERN,
                "project:11111111111141118111111111111111",
                "project:11111111-1111-4111-8111-11111111111z",
            ] {
                assert!(matches!(
                    validate_scope(malformed),
                    Err(ModelError::InvalidScope(_))
                ));
            }
        }
    }
}
