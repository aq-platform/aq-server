//! The ticket names branches and retained results. Only the Home repository
//! binding authorizes them.
use super::*;
use aq_delivery::{
    git_grant::history::{self as frozen, History, Pin, ResultGap},
    main_sync::{MainFollower, Scope},
    source_checks::{Repository, retention_holds},
};
use aq_role_settings::refusals::OfferRefusal;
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

fn result_labels(node: &Value) -> impl Iterator<Item = &str> {
    node["labels"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter_map(|s| s.strip_prefix("git-result:"))
}

/// Branches or retained results the task asks for in its Git history.
pub(crate) fn requests_branches(node: &Value) -> bool {
    labels(node).next().is_some() || result_labels(node).next().is_some()
}

/// Retained results named as verification input (`git-result:<result id>`).
fn requested_results(node: &Value) -> Result<BTreeSet<Uuid>, String> {
    result_labels(node)
        .map(|id| {
            Uuid::try_parse(id)
                .ok()
                .filter(|parsed| !parsed.is_nil() && parsed.hyphenated().to_string() == id)
                .ok_or_else(|| "exact result UUIDs in git-result labels".to_owned())
        })
        .collect()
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

fn tool(tool: String) -> OfferRefusal {
    OfferRefusal::RouteToolUnavailable { tool }
}

pub(crate) async fn offer(
    state: &AppState,
    source: &Observation,
    node: &Value,
    permissions: &[Permission],
    mounted: bool,
) -> Result<History, OfferRefusal> {
    let names = requested(node).map_err(tool)?;
    let results = requested_results(node).map_err(tool)?;
    if !mounted && requests_branches(node) {
        return Err(tool(
            "Home Git history enabled for the requested branches".into(),
        ));
    }
    let admission = &source.admission;
    let mut history = History {
        allow_merge: mounted && writable(permissions, admission.repository_id),
        ..Default::default()
    };
    // Result pins use `requested/results/<id>`; a branch alias must not overlap.
    let overlaps = names
        .iter()
        .any(|n| *n == "results" || n.starts_with("results/"));
    if overlaps && !results.is_empty() {
        return Err(tool(
            "git-branch labels outside results/ when git-result labels are present".into(),
        ));
    }
    for result in results {
        let pin = result_pin(state, admission, result).await?;
        history.branches.insert(frozen::result_alias(result), pin);
    }
    if names.is_empty() {
        return Ok(history);
    }
    let runtime = state
        .source_retention
        .as_ref()
        .ok_or_else(|| tool("the Home Git service".into()))?;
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
            tool(format!("Git history for {name}. Check that the branch exists and refs/heads/{name} is in the Home binding's allowed_refs"))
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

/// Pin retained result `result` at its exact head by the aq-git handle that
/// retains its central checkpoint. This only reads AQ's records and aq-git
/// retention: the result is not published, enqueued or released, and its
/// publication hold is untouched. A head aq-git no longer holds is a typed
/// hold, never a fallback to the forge.
async fn result_pin(
    state: &AppState,
    admission: &aq_admission::SourceAdmission,
    result: Uuid,
) -> Result<Pin, OfferRefusal> {
    let gap = |reason: &str, action: String| OfferRefusal::VerificationResultUnavailable {
        result_id: result,
        reason: reason.into(),
        action,
    };
    let unavailable = || {
        gap(
            "git_service_unavailable",
            "Restore the central AQ Git service and AQ database; AQ rechecks on each scheduling pass.".into(),
        )
    };
    let recorded = frozen::retained_result(&state.store.pool, admission, result)
        .await
        .map_err(|_| unavailable())?;
    let pin = match recorded {
        Ok(pin) => pin,
        Err(ResultGap::NotFound) => {
            return Err(gap(
                "result_not_found",
                "Name a recorded result of this project's current Home repository binding whose head AQ confirmed, or remove the git-result label.".into(),
            ));
        }
        Err(ResultGap::TaskRefOnly { task_ref }) => {
            return Err(gap(
                "result_not_retained_by_handle",
                format!(
                    "The result's head is held only on the task ref {task_ref}, which AQ cannot pin for another attempt. Record the result with a central checkpoint receipt, or remove the git-result label."
                ),
            ));
        }
        Err(ResultGap::NotRetained) => {
            return Err(gap(
                "retained_source_lost",
                "The result's central checkpoint is not retained. Recover the exact checkpoint and re-upload it to central AQ Git, or remove the git-result label.".into(),
            ));
        }
    };
    let runtime = state.source_retention.as_ref().ok_or_else(unavailable)?;
    let repository = Repository {
        id: admission.repository_id,
        generation: admission.repository_binding_generation,
    };
    let params = serde_json::json!({"handle_id": pin.retention_handle, "limit": 1});
    use aq_delivery::offer_source::ReadError;
    let held = match aq_delivery::offer_source::read(
        &runtime.config.git_socket,
        repository,
        "retention.inspect",
        params,
    )
    .await
    {
        Ok(record) => retention_holds(&record, pin.retention_handle, repository, &pin.head),
        // aq-git refused: the handle is unknown to it.
        Err(ReadError::Failed) => false,
        Err(ReadError::Unreachable | ReadError::Busy) => return Err(unavailable()),
    };
    if !held {
        tracing::warn!(%result, handle = %pin.retention_handle, head = %pin.head, "retained result not held by central aq-git");
        return Err(gap(
            "retained_source_lost",
            format!(
                "Central AQ Git no longer holds commit {} under retention handle {}. Recover the exact checkpoint and re-upload it to central AQ Git, or remove the git-result label.",
                pin.head, pin.retention_handle
            ),
        ));
    }
    Ok(pin)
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
    fn result_requests_name_exact_result_ids() {
        let id = Uuid::new_v4();
        let node = json!({"labels":[format!("git-result:{id}"),"verification"]});
        assert!(requests_branches(&node));
        assert_eq!(requested_results(&node).unwrap(), BTreeSet::from([id]));
        assert!(requested(&node).unwrap().is_empty());
        let upper = id.hyphenated().to_string().to_uppercase();
        for bad in [
            "fc93fd92".to_owned(),
            upper,
            id.simple().to_string(),
            Uuid::nil().to_string(),
        ] {
            let node = json!({"labels":[format!("git-result:{bad}")]});
            assert!(requested_results(&node).is_err(), "{bad}");
        }
        assert!(!requests_branches(&json!({"labels":["result"]})));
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
