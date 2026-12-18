//! The ticket names branches. Only the Home repository binding authorizes them.
use super::*;
use aq_delivery::{
    git_grant::history::{History, Pin},
    main_sync::{MainFollower, Scope},
};
use aq_session_api::Permission;
use serde_json::Value;
use std::collections::BTreeSet;

fn labels(node: &Value) -> impl Iterator<Item = &str> {
    node["labels"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter_map(|s| s.strip_prefix("git-branch:"))
}

pub(crate) fn requests_branches(node: &Value) -> bool {
    labels(node).next().is_some()
}

fn requested(node: &Value) -> Result<BTreeSet<&str>, String> {
    let mut names = BTreeSet::new();
    let bad = || "exact, non-overlapping short branch names in git-branch labels".to_owned();
    for name in labels(node) {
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
    node: &Value,
    permissions: &[Permission],
    mounted: bool,
) -> Result<History, String> {
    let names = requested(node)?;
    if !mounted && requests_branches(node) {
        return Err("Home Git history enabled for the requested branches".into());
    }
    let admission = &source.admission;
    let mut history = History {
        allow_merge: mounted && writable(permissions, admission.repository_id),
        ..Default::default()
    };
    if names.is_empty() {
        return Ok(history);
    }
    let runtime = state
        .source_retention
        .as_ref()
        .ok_or("the Home Git service")?;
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
        let sync = follower.current(&scope).await.map_err(|error| {
            tracing::warn!(project=%admission.project_id, reference=%scope.reference, ?error, "requested branch unavailable");
            format!("Git history for {name}. Check that the branch exists and refs/heads/{name} is in the Home binding's allowed_refs")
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
        assert!(!requests_branches(
            &json!({"labels":["release"],"body":"git-branch:private"})
        ));
        assert_eq!(requested(&json!({"labels":["git-branch:release/a","git-branch:main","git-branch:release/a","priority"]})).unwrap(), BTreeSet::from(["release/a"]));
        for bad in [
            "secret/*",
            "refs/heads/foo",
            "",
            "aq-try/123",
            "../foo",
            "a/b",
        ] {
            assert!(
                requested(&json!({"labels":["git-branch:a",format!("git-branch:{bad}")]})).is_err()
            );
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
