//! Spec 0022 §3: the node's harness bundle report, `ControlRequest.harnesses` (aq-protocol
//! 0.1.7, schema 3). The server checks it before retaining it for selection.
use aq_protocol::{DesiredHarness, HarnessBundleStatus, MAX_DESIRED_HARNESSES};

/// A bundle digest as the catalog writes it (`bundle.archive_sha256`): 64 lowercase hex.
pub fn valid_bundle_digest(digest: &str) -> bool {
    digest.len() == 64
        && digest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Format checks on a bundle report, the same ones `DesiredHarnessSet::validate` applies to the
/// desired set: bounded, unique names, 1-128 characters without control characters for name and
/// version, and an installed digest of 64 lowercase hex. A report that fails is refused (400).
pub fn validate_report(report: &[HarnessBundleStatus]) -> Result<(), crate::Error> {
    let short = |v: &str| (1..=128).contains(&v.len()) && !v.chars().any(char::is_control);
    if report.len() > MAX_DESIRED_HARNESSES {
        return Err(crate::Error::Invalid("harnesses: at most 32 bundles"));
    }
    for (i, status) in report.iter().enumerate() {
        if !short(&status.name) || !short(&status.version) {
            return Err(crate::Error::Invalid(
                "harnesses: name and version must be 1-128 characters without control characters",
            ));
        }
        if report[..i].iter().any(|o| o.name == status.name) {
            return Err(crate::Error::Invalid("harnesses: duplicate name"));
        }
        if status
            .bundle_digest
            .as_deref()
            .is_some_and(|d| !valid_bundle_digest(d))
        {
            return Err(crate::Error::Invalid(
                "harnesses: bundle_digest must be 64 lowercase hex",
            ));
        }
    }
    Ok(())
}

/// Whether the node holds `desired` exactly: installed, at the same version, and verified as the
/// same bundle archive. A missing digest (a waiting bundle, or an older worker) is never a match.
pub fn installed_as_desired(desired: &DesiredHarness, status: &HarnessBundleStatus) -> bool {
    status.installed
        && status.name == desired.name
        && status.version == desired.version
        && status.bundle_digest.as_deref() == Some(desired.bundle_digest.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;
    use aq_protocol::{ControlRequest, NODE_HARNESSES_SCHEMA_VERSION};

    fn desired(digest: &str) -> DesiredHarness {
        DesiredHarness {
            name: "antigravity".into(),
            version: "1.5.25".into(),
            bundle_digest: digest.into(),
        }
    }

    fn status(digest: Option<&str>) -> HarnessBundleStatus {
        HarnessBundleStatus {
            runnable_models: None,
            unsupported_models: None,
            name: "antigravity".into(),
            version: "1.5.25".into(),
            installed: true,
            waiting: None,
            bundle_digest: digest.map(Into::into),
        }
    }

    #[test]
    fn installed_matches_desired_only_on_the_same_digest() {
        let want = desired(&"a".repeat(64));
        assert!(installed_as_desired(&want, &status(Some(&"a".repeat(64)))));
        assert!(!installed_as_desired(&want, &status(Some(&"b".repeat(64)))));
        assert!(!installed_as_desired(&want, &status(None)));
        let mut waiting = status(Some(&"a".repeat(64)));
        waiting.installed = false;
        assert!(!installed_as_desired(&want, &waiting));
        let mut other = status(Some(&"a".repeat(64)));
        other.version = "1.5.26".into();
        assert!(!installed_as_desired(&want, &other));
    }

    #[test]
    fn a_schema_three_report_parses_with_and_without_the_digest() {
        let digest = "1b46028b579c9e14ddff352caa5d921a4e9c6bd81cdfa936ab4c48ec5c217210";
        let req: ControlRequest = serde_json::from_value(serde_json::json!({
            "schema_version": 3,
            "harnesses": [
                {"name": "antigravity", "version": "1.5.25", "installed": true, "bundle_digest": digest},
                {"name": "codex", "version": "0.167.0", "installed": true}
            ]
        }))
        .unwrap();
        assert_eq!(req.schema_version, NODE_HARNESSES_SCHEMA_VERSION);
        assert_eq!(req.harnesses[0].bundle_digest.as_deref(), Some(digest));
        assert_eq!(req.harnesses[1].bundle_digest, None);
        assert!(validate_report(&req.harnesses).is_ok());
        // An absent digest is not written back.
        let json = serde_json::to_value(&req.harnesses[1]).unwrap();
        assert!(json.get("bundle_digest").is_none());
    }

    #[test]
    fn a_malformed_report_is_refused() {
        for bad in [
            "A".repeat(64),
            "a".repeat(63),
            "a".repeat(65),
            "g".repeat(64),
        ] {
            assert!(matches!(
                validate_report(&[status(Some(&bad))]),
                Err(crate::Error::Invalid(m)) if m.contains("bundle_digest")
            ));
        }
        assert!(validate_report(&[status(None), status(None)]).is_err());
        let mut nameless = status(None);
        nameless.name = String::new();
        assert!(validate_report(&[nameless]).is_err());
        let many: Vec<_> = (0..=MAX_DESIRED_HARNESSES)
            .map(|i| HarnessBundleStatus {
                name: format!("h{i}"),
                ..status(None)
            })
            .collect();
        assert!(validate_report(&many).is_err());
        assert!(validate_report(&many[..MAX_DESIRED_HARNESSES]).is_ok());
    }
}
