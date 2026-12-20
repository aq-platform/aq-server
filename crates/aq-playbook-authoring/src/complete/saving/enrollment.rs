//! One-time, deterministic upgrade of the modular delivery policy. Reuse
//! the installed family's complete case history and standard save checks.
//! Staging is separate from activation and never dispatches authoring work.
use super::*;
use crate::{PreviousPlaybook, calls, complete, now_ms, request, source_digest};
use aq_role_settings::{Writer, save_delivery_document_in};
use uuid::Uuid;

/// This is an upgrade of the retained six-child version only. Never adapt
/// an independently edited policy using a best-effort text match.
const BASE_DIGEST: &str = "sha256:cd88fb9cd6c9a626e34a5194761e51c60f6524579f8566067dd7ac5b2d446868";
const SOURCE: &str = "delivery";
const OLD_RULE: &str = r#"1. Only the seven projects under "Enrolled projects" are delivered. Any other project ends out of scope before any call."#;
const NEW_RULE: &str = "1. Deliver results only for attempts with a delivery grant. This includes existing enrolled projects and projects whose owners explicitly opt in to delivery. An empty result outcome in the read below means no eligible result. End out of scope without publishing or settling it. Wait for protected branch requirements plus any additional checks listed below.";
const HEADING: &str = "### Enrolled projects";

fn mismatch() -> Error {
    Error::Conflict(
        "Expected the unchanged, active modular delivery family and its saved document.".into(),
    )
}

fn upgrade(markdown: &str, draft: &mut Value) -> Result<String> {
    if !markdown.contains(OLD_RULE)
        || !markdown.contains(HEADING)
        || draft["entries"]["main"]["start"] != "scope"
        || draft["steps"]["scope"]["edges"]["true"] != "read"
        || draft["steps"]["scope"]["edges"]["false"] != "out_of_scope"
        || draft["steps"]["event_revision"]["edges"]["true"] != "verified_review"
    {
        return Err(mismatch());
    }
    // work.read exposes an outcome only for the current, granted result.
    // Keep the task and revision fence ahead of decisions about its facts.
    draft["entries"]["main"]["start"] = json!("read");
    draft["steps"]["event_revision"]["edges"]["true"] = json!("scope");
    let scope = &mut draft["steps"]["scope"];
    scope["edges"]["true"] = json!("verified_review");
    scope["op"]["predicate"] = json!({"op":"not","value":{
        "op":"eq","left":{"op":"ref","path":["facts","outcome"],"root":"observed"},
        "right":{"op":"literal","value":""}
    }});
    Ok(markdown
        .replace(OLD_RULE, NEW_RULE)
        .replace(HEADING, "### Additional checks for existing projects"))
}

fn decode_cases(files: Vec<Value>) -> Result<Vec<Case>> {
    serde_json::from_value(Value::Array(files)).map_err(|_| Error::Corrupt)
}

fn new_cases(previous: &[Value]) -> Result<Vec<Case>> {
    let outside = previous
        .iter()
        .find(|c| c["name"] == "outside-project")
        .ok_or_else(mismatch)?;
    let mut allowed = previous
        .iter()
        .find(|c| c["name"] == "museum-merge-recorded-pr")
        .ok_or_else(mismatch)?
        .clone();
    allowed["start"]["payload"]["project_id"] = outside["start"]["payload"]["project_id"].clone();
    allowed["name"] = json!("opted-in-project");
    allowed["situation"] =
        json!("An owner opted a new project into delivery and its granted result is merged.");
    let mut excluded = allowed.clone();
    excluded["name"] = outside["name"].clone();
    excluded["situation"] =
        json!("An unenrolled project has no granted result. Reading it authorizes no change.");
    excluded["calls"] = json!({});
    excluded["expect"]["outcome"] = json!("out_of_scope");
    excluded["expect"]["calls"] = json!([excluded["expect"]["calls"][0]]);
    excluded["returns"] = json!({"work.read":excluded["returns"]["work.read"]});
    let facts = &mut excluded["returns"]["work.read"][0]["output"]["facts"];
    for key in ["outcome", "branch", "base", "head"] {
        facts[key] = json!("");
    }
    facts["changed"] = json!(false);
    facts["pull_request"] = Value::Null;
    // Missing cases are carried forward and replayed by check_set.
    let mut cases = vec![allowed, excluded];
    cases.extend(
        previous
            .iter()
            .filter(|c| c["name"] != "outside-project" && c.get("calls").is_some())
            .take(38)
            .cloned(),
    );
    decode_cases(cases)
}

fn compile(
    config: &Config,
    old: PreviousPlaybook,
    previous: Vec<family::PreviousChild>,
) -> Result<(String, Checked)> {
    old.artifact.verify().map_err(|_| Error::Corrupt)?;
    if previous.len() != 6 {
        return Err(mismatch());
    }
    let mut draft = draft::unfill(&old.artifact);
    let markdown = upgrade(old.markdown.as_deref().ok_or_else(mismatch)?, &mut draft)?;
    let children = previous
        .iter()
        .map(|(name, child)| {
            child.artifact.verify().map_err(|_| Error::Corrupt)?;
            Ok(SavedChild {
                name: name.clone(),
                draft: draft::unfill(&child.artifact),
                cases: decode_cases(child.cases.clone())?,
                artifact: child.artifact.digest.clone(),
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let claim = Claim {
        draft,
        children,
        cases: new_cases(&old.cases)?,
        artifact: old.artifact.digest.clone(),
    };
    let record = crate::builtin::delivery(false);
    let inputs = save::Inputs {
        grant_capabilities: record.capabilities.clone(),
        catalog: request::pinned_catalog(&record)?,
        record,
        markdown: markdown.clone(),
        facts: Default::default(),
        facts_version: crate::facts_digest(&Default::default()),
        previous: Some(old.artifact),
        previous_cases: decode_cases(old.cases)?,
    };
    let checked = check_set(config, claim, &inputs, &calls::Context::default(), previous)
        .map_err(|e| Error::Invalid(format!("{} ({})", e.owner, e.detail)))?;
    Ok((markdown, checked))
}

/// Compare the expected active version on every run. Supply the reviewed
/// replacement digest and the namespace owner only when staging.
pub async fn prepare(pool: &PgPool, expected: &str, stage: Option<(&str, Uuid)>) -> Result<Value> {
    if cfg!(feature = "scoped_playbooks") || expected != BASE_DIGEST {
        return Err(mismatch());
    }
    let (base, old) = complete::previous(pool, SOURCE)
        .await?
        .ok_or_else(mismatch)?;
    if old.artifact.digest != expected {
        return Err(mismatch());
    }
    let (doc, revision) = aq_role_settings::delivery_document(pool)
        .await
        .map_err(|e| Error::Host(e.to_string()))?;
    if old.markdown.as_ref() != Some(&doc) {
        return Err(mismatch());
    }
    let previous = family::previous(pool, base).await?;
    let (config, limits_revision) =
        aq_role_settings::authoring_limits(&mut *pool.acquire().await?).await?;
    let (new, checked) = tokio::task::spawn_blocking(move || compile(&config, old, previous))
        .await
        .map_err(|_| Error::Corrupt)??;
    let digest = checked.parent.artifact.digest.clone();
    let mut info = json!({"previous":base,"expected_artifact":expected,"replacement":&digest,"rule":NEW_RULE,
        "cases":checked.parent.case_files.len(),"children":checked.children.len()});
    let Some((reviewed, owner)) = stage else {
        return Ok(info);
    };
    if digest != reviewed {
        return Err(mismatch());
    }
    let (_gate, mut tx) = calls::lock(pool).await?;
    // Lock the source before checking for a newer run. A concurrent author
    // takes the same lock before inserting its row.
    let source = sqlx::query_scalar::<_,String>(
        "SELECT s.id FROM playbook_sources s WHERE s.id='delivery' AND s.deleted_at_ms IS NULL
         AND s.requested_revision=$1 AND EXISTS (
            SELECT 1 FROM playbook_namespaces n JOIN playbook_engine_bindings b USING(namespace_id,generation)
            JOIN users u ON u.id=n.owner_user_id
            WHERE b.binding=s.binding AND b.artifact=$2 AND u.id=$3 AND u.role='owner')
         FOR UPDATE OF s"
    ).bind(revision).bind(expected).bind(owner).fetch_optional(&mut *tx).await?;
    if source.is_none() {
        return Err(mismatch());
    }
    let now = now_ms();
    let edit = Writer::new(pool, owner, now).edit(revision, Uuid::new_v4());
    let saved = save_delivery_document_in(&mut tx, edit, &new)
        .await
        .map_err(|e| Error::Host(e.to_string()))?;
    let record_digest = crate::record_digest(&crate::builtin::delivery(false));
    let facts_digest = crate::facts_digest(&Default::default());
    let row = sqlx::query(
        "UPDATE playbook_sources s SET requested_revision=$1
         FROM playbook_authoring_runs r WHERE s.id='delivery' AND r.source_id=s.id
         AND s.deleted_at_ms IS NULL AND s.requested_revision=$2
         AND r.id=$3 AND r.active AND r.deployed AND r.status='saved' AND r.artifact_digest=$4
         AND r.source_digest=$5 AND r.record_digest=$6 AND r.facts_digest=$7
         AND EXISTS (SELECT 1 FROM role_settings WHERE singleton AND authoring_limits_revision=$8)
         AND NOT EXISTS (SELECT 1 FROM playbook_authoring_runs newer WHERE newer.source_id=s.id AND newer.id>r.id)"
    ).bind(saved.revision).bind(revision).bind(base).bind(expected).bind(source_digest(&doc))
     .bind(&record_digest).bind(&facts_digest).bind(limits_revision).execute(&mut *tx).await?;
    if row.rows_affected() != 1 {
        return Err(mismatch());
    }
    let id = sqlx::query_scalar("INSERT INTO playbook_authoring_runs
        (source_id,source_revision,source_digest,facts_digest,record_digest,created_at_ms,previous_run_id)
        VALUES('delivery',$1,$2,$3,$4,$5,$6) RETURNING id")
        .bind(saved.revision).bind(source_digest(&new)).bind(&facts_digest).bind(&record_digest).bind(now).bind(base)
        .fetch_one(&mut *tx).await?;
    let run = Run {
        id,
        source_id: SOURCE.into(),
        source_revision: saved.revision.try_into().map_err(|_| Error::Corrupt)?,
        source_digest: source_digest(&new),
        facts_digest,
        record_digest,
        internal_task_id: None,
        created_at_ms: now,
    };
    let mut finished = SavedRun {
        checked: checked.parent,
        markdown: Some(new.clone()),
    }
    .finished(None)?;
    finished.activate = false;
    if !runs::finish_in(&mut tx, id, &finished).await? {
        return Err(Error::Corrupt);
    }
    for child in checked.children {
        family::record_child(&mut tx, &run, &new, child).await?;
    }
    tx.commit().await?;
    info["staged_run"] = json!(id);
    Ok(info)
}

#[cfg(test)]
mod tests {
    use super::*;
    use aq_playbooks_model::{EvalContext, EvalValue, Expr};

    fn before() -> Value {
        json!({
            "entries":{"main":{"start":"scope"}},
            "steps":{
                "scope":{"op":{"kind":"decide"},"edges":{"true":"read","false":"out_of_scope","unknown":"failed"}},
                "event_revision":{"edges":{"true":"verified_review","false":"superseded"}}
            }
        })
    }

    #[test]
    fn granted_results_are_deliverable_only_after_the_revision_check() {
        let mut draft = before();
        let markdown = upgrade(&format!("{OLD_RULE}\n{HEADING}"), &mut draft).unwrap();
        assert!(markdown.contains("explicitly opt in"));
        assert_eq!(draft["entries"]["main"]["start"], "read");
        let revision = &draft["steps"]["event_revision"]["edges"];
        assert_eq!(revision["true"], "scope");
        assert_eq!(revision["false"], "superseded");
        let scope = &draft["steps"]["scope"];
        assert_eq!(scope["edges"]["true"], "verified_review");
        assert_eq!(scope["edges"]["false"], "out_of_scope");
        assert_eq!(scope["edges"]["unknown"], "failed");
        let check: Expr = serde_json::from_value(scope["op"]["predicate"].clone()).unwrap();
        for (outcome, allowed) in [("", false), ("success", true), ("failed", true)] {
            let read = EvalValue::Known(json!({"facts":{"outcome":outcome}}));
            let context = EvalContext::from([("observed".into(), read)]);
            assert_eq!(
                check.eval(&context, &Default::default()).unwrap(),
                EvalValue::Known(json!(allowed))
            );
        }
    }

    #[test]
    fn never_replace_an_edited_rule_or_a_different_entry_point() {
        let mut draft = before();
        assert!(upgrade(HEADING, &mut draft).is_err());
        assert_eq!(draft, before());
        draft["entries"]["main"]["start"] = json!("other");
        assert!(upgrade(&format!("{OLD_RULE}\n{HEADING}"), &mut draft).is_err());
    }
}
