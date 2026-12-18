//! The ticket names branches. Only the Home repository binding authorizes them.
use super::*;
use aq_delivery::{
    git_grant::history::{History, Pin},
    main_sync::{MainFollower, Scope},
};
use aq_session_api::Permission;
use serde_json::Value;
use std::collections::BTreeSet;

fn requested(metadata: &Value) -> Result<BTreeSet<&str>, AppError> {
    let mut names = BTreeSet::new();
    let Some(request) = metadata.get("aq:git_branches") else {
        return Ok(names);
    };
    let bad = || {
        AppError::Conflict(
            "aq:git_branches requires exact, non-overlapping short branch names".into(),
        )
    };
    for name in request.as_array().ok_or_else(bad)? {
        let name = name.as_str().ok_or_else(bad)?;
        if name.starts_with(['-', '/'])
            || name.starts_with("refs/")
            || name.starts_with("aq-try/")
            || name.contains("..")
            || name.split('/').any(|part| {
                part.is_empty()
                    || part.starts_with('.')
                    || part.ends_with('.')
                    || part.ends_with(".lock")
                    || !part
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
            })
        {
            return Err(bad());
        }
        if name != "main" {
            names.insert(name);
        }
    }
    for name in &names {
        if name
            .match_indices('/')
            .any(|(i, _)| names.contains(&name[..i]))
        {
            return Err(bad());
        }
    }
    Ok(names)
}

fn writable(permissions: &[Permission], repository: Uuid) -> bool {
    permissions.iter().any(|p| {
        p.operation == aq_profiles::roles::SOURCE_WRITE
            && p.scope_reference == format!("repository:{repository}")
    })
}

pub(crate) async fn offer(
    state: &AppState,
    source: &Observation,
    metadata: &Value,
    permissions: &[Permission],
    mounted: bool,
) -> Result<History, AppError> {
    let names = requested(metadata)?;
    if !mounted && !names.is_empty() {
        return Err(AppError::Conflict(
            "requested branches require Home Git history".into(),
        ));
    }
    let admission = &source.admission;
    let mut history = History {
        allow_merge: mounted && writable(permissions, admission.repository_id),
        ..Default::default()
    };
    if names.is_empty() {
        return Ok(history);
    }
    let runtime = state.source_retention.as_ref().ok_or(AppError::Internal)?;
    let follower = MainFollower::new(&state.store.pool, &runtime.config.git_socket, || {
        u64::try_from((state.clock)().timestamp_millis()).unwrap_or(0)
    });
    for name in names {
        let scope = Scope::new(
            admission.project_id,
            admission.repository_id,
            admission.repository_binding_generation,
            &format!("refs/heads/{name}"),
        );
        let sync = follower.current(&scope).await.map_err(|_| {
            AppError::Conflict(format!(
                "Cannot retain {name} for Home. Check the branch and this binding's allowed_refs."
            ))
        })?;
        history.branches.insert(
            format!("requested/{name}"),
            Pin {
                head: sync.head,
                retention_handle: sync.retention_handle,
            },
        );
    }
    Ok(history)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn exact_requests_only() {
        assert!(
            requested(&json!({"body":"please include release"}))
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            requested(&json!({"aq:git_branches":["release/a","main","release/a"]})).unwrap(),
            BTreeSet::from(["release/a"])
        );
        for bad in [
            json!(["secret/*"]),
            json!(["refs/heads/foo"]),
            json!("branch"),
            json!([1]),
            json!(["aq-try/123"]),
            json!(["../foo"]),
            json!(["a", "a/b"]),
        ] {
            assert!(requested(&json!({"aq:git_branches":bad})).is_err());
        }
    }
    #[test]
    fn write_authority_is_for_one_repository() {
        let repo = Uuid::new_v4();
        let mut p = Permission {
            operation: "source.write".into(),
            scope_reference: format!("repository:{repo}"),
        };
        assert!(writable(std::slice::from_ref(&p), repo));
        assert!(!writable(std::slice::from_ref(&p), Uuid::new_v4()));
        p.operation = "source.read".into();
        assert!(!writable(&[p], repo));
    }
}
