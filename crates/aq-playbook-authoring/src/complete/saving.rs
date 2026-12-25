use super::{FACTS_CHANGED, Now, author, deploy, fail, family, prune, rollback_target};
use crate::{
    ActiveRun, Config, Ended, Error, Finished, Result, Run, Server, active, finish, runs, save,
};
use aq_playbooks_compiler::draft;
use aq_playbooks_model::{Artifact, Registry};
use aq_playbooks_simulation::{SavedChild, cases::Case};
use serde_json::{Value, json};
use sqlx::{PgPool, Postgres, Transaction};
use std::time::Duration;
#[cfg(feature = "delivery_enrollment")]
pub mod enrollment;

#[cfg_attr(
    feature = "scoped_playbooks",
    derive(Clone, serde::Serialize, serde::Deserialize)
)]
pub(super) struct Claim {
    pub(super) draft: Value,
    pub(super) cases: Vec<Case>,
    pub(super) artifact: String,
    pub(super) children: Vec<SavedChild>,
}

struct Checked {
    parent: save::Saved,
    children: Vec<family::CheckedChild>,
}

/// How many of the source's newest runs, one after another, were refused
/// because the facts changed.
async fn facts_restarts(pool: &PgPool, source: &str) -> Result<usize> {
    let refusals: Vec<Option<String>> = sqlx::query_scalar(
        "SELECT CASE WHEN status='refused' THEN refusal END FROM playbook_authoring_runs
         WHERE source_id=$1 AND status<>'superseded' ORDER BY id DESC LIMIT 64",
    )
    .bind(source)
    .fetch_all(pool)
    .await?;
    let changed = |r: &&Option<String>| r.as_deref() == Some(FACTS_CHANGED);
    Ok(refusals.iter().take_while(changed).count())
}

/// Automatic authoring can still use the original Host10 catalog. Never let
/// that remove the qualified route contract from an active built-in router.
/// Explicit owner restore and rollback select retained artifacts separately.
fn preserve_route_contract(
    record: &crate::SourceRecord,
    active: Option<&Registry>,
    proposed: &Registry,
) -> std::result::Result<(), save::Refusal> {
    if record.kind == crate::SourceKind::Builtin
        && record.id == crate::builtin::ROUTING
        && let Some(pin) = active.and_then(|r| r.commands.get("work.route"))
        && pin.version == "1.2.0"
        && proposed.commands.get("work.route") != Some(pin)
    {
        return Err(save::Refusal::new(
            "The active router requires qualified routes. Keep work.route 1.2.0 when compiling its replacement. The active router is unchanged.",
            "authored router would drop the qualified work.route contract",
        ));
    }
    Ok(())
}

/// A save: checked by the server, installed, recorded as active, activated.
pub(super) async fn saved<S: Server>(s: &S, run: &Run, now: Now, claim: Claim) -> Result<()> {
    let pool: &PgPool = s.as_ref();
    let (source, config) = (run.source_id.as_str(), s.config().await?);
    if !now.facts_are(run) {
        return restart_for_facts(s, run, config.facts_restarts as usize).await;
    }
    let cannot_deploy =
        "The playbook cannot be put into effect because playbooks are not running on this server.";
    let (_gate, callee_changes) = crate::calls::lock(pool).await?;
    let in_effect = active(pool, source).await?;
    let previous_children = match &in_effect {
        Some(active) if !claim.children.is_empty() => family::previous(pool, active.id).await?,
        _ => vec![],
    };
    let owner_tests = now.owner_tests.clone();
    let inputs = inputs_for(
        s,
        run,
        now,
        in_effect.as_ref(),
        previous_cases(pool, in_effect.as_ref()).await?,
    )?;
    let accepted = Vec::new();
    #[cfg(feature = "scoped_playbooks")]
    let accepted = {
        let (intended, sqlx::types::Json(differences)): (bool, sqlx::types::Json<Vec<Value>>) =
            sqlx::query_as(
                "SELECT comparison_intended,differences FROM playbook_authoring_runs WHERE id=$1",
            )
            .bind(run.id)
            .fetch_one(pool)
            .await?;
        if intended { differences } else { accepted }
    };
    let calls = crate::calls::Context::read(s, &inputs.record).await?;
    let markdown = inputs.markdown.clone();
    let record = inputs.record.clone();
    let claimed = claim.artifact.clone();
    let deadline = Duration::from_millis(config.check_deadline_ms);
    #[cfg(feature = "scoped_playbooks")]
    let pending_claim = serde_json::to_value(&claim).map_err(|_| Error::Corrupt)?;
    let checked = bounded(deadline, move || {
        let mut results = vec![];
        let checked = (|| {
            let active = inputs.previous.as_ref().map(|a| &a.content.registry);
            preserve_route_contract(&inputs.record, active, &inputs.catalog)?;
            let checked = check_set_required(
                &config,
                claim,
                &inputs,
                &calls,
                previous_children,
                accepted,
                (&owner_tests, &mut results),
            )?;
            preserve_route_contract(
                &inputs.record,
                active,
                &checked.parent.artifact.content.registry,
            )?;
            Ok(checked)
        })();
        Ok((checked, results))
    })
    .await;
    let checked = match checked {
        Ok((checked, results)) => {
            crate::owner_tests::record_results(pool, run.id, results).await?;
            checked
        }
        Err(refused) => Err(refused),
    };
    let checked = match checked {
        Ok(checked) => checked,
        Err(refused) if !refused.regressed.is_empty() => {
            tracing::warn!(source, detail = %refused.detail, "authored save regressed a previous case");
            let question = json!({"question": refused.owner, "sentences": []});
            let asked = Finished {
                status: Ended::Question,
                question: Some(question),
                ..Finished::default()
            };
            #[cfg(not(feature = "scoped_playbooks"))]
            finish(pool, run.id, &asked).await?;
            #[cfg(feature = "scoped_playbooks")]
            {
                let mut tx = pool.begin().await?;
                if runs::finish_in(&mut tx, run.id, &asked).await? {
                    sqlx::query("UPDATE playbook_authoring_runs SET pending_claim=$2,differences=$3 WHERE id=$1")
                        .bind(run.id).bind(pending_claim).bind(json!(refused.differences)).execute(&mut *tx).await?;
                }
                tx.commit().await?;
            }
            return prune(s, source).await;
        }
        Err(refused) => {
            tracing::warn!(source, detail = %refused.detail, "authored save refused");
            let finished = Finished {
                status: Ended::Refused,
                refusal: Some(refused.owner),
                refusal_code: refused.code,
                ..Finished::default()
            };
            finish(pool, run.id, &finished).await?;
            return prune(s, source).await;
        }
    };
    if checked.parent.artifact.digest != claimed {
        // The agent's digest is a claim; the server's artifact is what counts.
        tracing::warn!(
            source,
            "the agent's artifact digest differs from the server's"
        );
    }
    // In the scoped library the record describes the compiler catalog. Only
    // a published closure can determine a project's execution grant.
    if !cfg!(feature = "scoped_playbooks")
        && let Err(e) = s.ensure_grant(source, &record.capabilities).await
    {
        tracing::warn!(source, error = %e, "no grant for an authored playbook");
        fail(pool, run.id, Ended::Refused, cannot_deploy).await?;
        return Ok(());
    }
    let known = family::bindings(pool, source).await?;
    if !checked.children.is_empty() || !known.is_empty() {
        let saved = SavedSet {
            checked,
            markdown,
            record,
            known,
            in_effect,
        };
        if let Err(e) = saved.publish(s, run, callee_changes).await {
            match e {
                Error::Invalid(owner) => {
                    fail(pool, run.id, Ended::Refused, &owner).await?;
                }
                other => return Err(other),
            }
        }
        return prune(s, source).await;
    }
    if let Err(e) = s.install(&checked.parent.artifact).await {
        tracing::warn!(source, error = %e, "authored artifact not installed");
        let owner = "The playbook passed its checks but could not be installed.";
        fail(pool, run.id, Ended::Refused, owner).await?;
        return prune(s, source).await;
    }
    let finished = SavedRun {
        checked: checked.parent,
        markdown: Some(markdown),
    }
    .finished(in_effect.as_ref())?;
    // Review focus 2: a superseded run is not recorded as saved, so its
    // artifact is never activated.
    if !finish(pool, run.id, &finished).await? {
        return Ok(());
    }
    callee_changes.commit().await?;
    // The run is active but not yet deployed: when this fails, every pass of
    // `tick` tries again until the engine has the artifact on the binding.
    if let Err(e) = deploy(s, run.id).await {
        tracing::error!(source, error = %e, "authored artifact recorded active but not activated yet");
    }
    prune(s, source).await
}

struct SavedSet {
    checked: Checked,
    markdown: String,
    record: crate::SourceRecord,
    known: Vec<String>,
    in_effect: Option<ActiveRun>,
}

impl SavedSet {
    async fn publish(
        self,
        s: &impl Server,
        run: &Run,
        mut tx: Transaction<'_, Postgres>,
    ) -> Result<()> {
        let Self {
            checked,
            markdown,
            record,
            known,
            in_effect,
        } = self;
        let artifact = checked.parent.artifact.clone();
        let same_parent = in_effect
            .as_ref()
            .is_some_and(|a| a.artifact_digest == artifact.digest);
        let previous = if let Some(active) = &in_effect {
            let prior = family::previous(&mut *tx, active.id).await?;
            let same_children = prior.len() == checked.children.len()
                && prior.iter().all(|(name, child)| {
                    checked.children.iter().any(|c| {
                        &c.name == name && c.checked.artifact.digest == child.artifact.digest
                    })
                });
            if same_parent && same_children {
                rollback_target(&mut *tx, &record.id, false)
                    .await?
                    .map(|(id, _, _)| id)
            } else {
                Some(active.id)
            }
        } else {
            None
        };
        let mut finished = SavedRun {
            checked: checked.parent,
            markdown: Some(markdown.clone()),
        }
        .finished(None)?;
        finished.previous_digest = None;
        if !runs::finish_in(&mut tx, run.id, &finished).await? {
            return Ok(());
        }
        for child in checked.children {
            family::record_child(&mut tx, run, &markdown, child).await?;
        }
        family::switch_children(&mut tx, &record.id, run.id).await?;
        sqlx::query(
            "UPDATE playbook_authoring_runs SET previous_run_id=$2,deployed=TRUE WHERE id=$1",
        )
        .bind(run.id)
        .bind(previous)
        .execute(&mut *tx)
        .await?;
        family::publish(s, &mut *tx, &record, run.id, artifact, known).await?;
        tx.commit().await?;
        Ok(())
    }
}

async fn restart_for_facts<S: Server>(s: &S, run: &Run, limit: usize) -> Result<()> {
    let pool = s.as_ref();
    let source = &run.source_id;
    // Review focus 3: nothing changes, and authoring starts again.
    fail(pool, run.id, Ended::Refused, FACTS_CHANGED).await?;
    if !cfg!(feature = "scoped_playbooks") && facts_restarts(pool, source).await? <= limit {
        author(s, source).await?;
    }
    Ok(())
}

fn inputs_for<S: Server>(
    s: &S,
    run: &Run,
    now: Now,
    in_effect: Option<&ActiveRun>,
    previous_cases: Vec<Case>,
) -> Result<save::Inputs> {
    let previous: Option<Artifact> =
        in_effect.and_then(|a| serde_json::from_value(a.artifact.clone()).ok());
    let catalog = s.catalog(&now.record)?;
    #[cfg(feature = "scoped_playbooks")]
    let now = now.for_catalog(&catalog)?;
    Ok(save::Inputs {
        grant_capabilities: now.record.capabilities.clone(),
        record: now.record,
        markdown: now.markdown,
        catalog,
        facts: now.facts,
        facts_version: run.facts_digest.clone(),
        previous,
        previous_cases,
    })
}

/// The case files the active run was sealed with. Files this engine no
/// longer reads are none: they cannot be run again.
async fn previous_cases(pool: &PgPool, in_effect: Option<&ActiveRun>) -> Result<Vec<Case>> {
    let Some(active) = in_effect else {
        return Ok(vec![]);
    };
    let files: Option<Option<sqlx::types::Json<Value>>> =
        sqlx::query_scalar("SELECT case_files FROM playbook_authoring_runs WHERE id=$1")
            .bind(active.id)
            .fetch_optional(pool)
            .await?;
    let Some(sqlx::types::Json(files)) = files.flatten() else {
        return Ok(vec![]);
    };
    Ok(serde_json::from_value(files).unwrap_or_else(|e| {
        tracing::warn!(error = %e, "the active run's case files are unreadable");
        vec![]
    }))
}

#[cfg(any(test, feature = "delivery_enrollment"))]
fn check_set(
    config: &Config,
    claim: Claim,
    inputs: &save::Inputs,
    calls: &crate::calls::Context,
    previous: Vec<family::PreviousChild>,
) -> std::result::Result<Checked, save::Refusal> {
    check_set_required(
        config,
        claim,
        inputs,
        calls,
        previous,
        vec![],
        (&[], &mut vec![]),
    )
}

#[cfg(all(test, feature = "scoped_playbooks"))]
fn check_set_accepted(
    config: &Config,
    claim: Claim,
    inputs: &save::Inputs,
    calls: &crate::calls::Context,
    previous: Vec<family::PreviousChild>,
    accepted: Vec<Value>,
) -> std::result::Result<Checked, save::Refusal> {
    let owner_tests = (&[][..], &mut vec![]);
    check_set_required(
        config,
        claim,
        inputs,
        calls,
        previous,
        accepted,
        owner_tests,
    )
}

/// Checks a save: owner tests first, then each child and the parent.
fn check_set_required(
    config: &Config,
    claim: Claim,
    inputs: &save::Inputs,
    calls: &crate::calls::Context,
    previous: Vec<family::PreviousChild>,
    _accepted: Vec<Value>,
    (owner_tests, results): (
        &[crate::owner_tests::OwnerTest],
        &mut crate::owner_tests::Results,
    ),
) -> std::result::Result<Checked, save::Refusal> {
    #[cfg(feature = "scoped_playbooks")]
    let (mut claim, mut inputs) = (claim, inputs.clone());
    #[cfg(feature = "scoped_playbooks")]
    let inputs = &mut inputs;
    if claim.children.is_empty() {
        let ws = save::workspace(&claim.draft, inputs, calls)?;
        let artifact = draft::seal(&ws)
            .map_err(|faults| save::Refusal::new(save::DOES_NOT_CHECK, save::first(&faults)))?;
        // Owner tests run on the agent's own cases, before any case is
        // accepted, so a failing owner test is refused, never asked.
        crate::owner_tests::check(owner_tests, &[(&artifact, &claim.cases)], config, results)?;
        #[cfg(feature = "scoped_playbooks")]
        let retired =
            save::accept_cases(&artifact, &[], &mut claim.cases, inputs, config, &_accepted)?;
        save::verify(&artifact, &ws.catalog, inputs)?;
        calls.verify_interfaces(&inputs.record, &artifact)?;
        #[allow(unused_mut)]
        let mut parent = save::check_cases(artifact, &[], &claim.cases, inputs, config)?;
        #[cfg(feature = "scoped_playbooks")]
        save::note_retired(&mut parent, retired);
        return Ok(Checked {
            parent,
            children: vec![],
        });
    }
    let ws = save::workspace(&claim.draft, inputs, calls)?;
    let drafts: Vec<_> = claim
        .children
        .iter()
        .map(|child| draft::ChildDraft {
            name: child.name.clone(),
            draft: child.draft.clone(),
        })
        .collect();
    let sealed = draft::seal_family(&ws, &drafts)
        .map_err(|(_, faults)| save::Refusal::new(save::DOES_NOT_CHECK, save::first(&faults)))?;
    let mut required_artifacts: Vec<_> = sealed
        .children
        .iter()
        .zip(&claim.children)
        .map(|(artifact, child)| (&artifact.artifact, child.cases.as_slice()))
        .collect();
    required_artifacts.push((&sealed.artifact, &claim.cases));
    crate::owner_tests::check(owner_tests, &required_artifacts, config, results)?;
    let mut children = Vec::with_capacity(drafts.len());
    #[cfg(feature = "scoped_playbooks")]
    let mut regressions: Option<save::Refusal> = None;
    let family: Vec<Artifact> = sealed.children.iter().map(|c| c.artifact.clone()).collect();
    for (child, child_claim) in sealed.children.into_iter().zip(claim.children) {
        #[allow(unused_mut)]
        let mut claim = child_claim;
        let record = crate::SourceRecord {
            id: child.workspace.record.id,
            binding: child.workspace.record.binding,
            purpose: child.artifact.content.playbook.purpose.clone(),
            ..inputs.record.clone()
        };
        crate::http::source_name("child source id", &record.id)
            .and_then(|()| crate::http::source_name("child binding", &record.binding))
            .map_err(|e| save::Refusal::new(&e.to_string(), e.to_string()))?;
        let mut child_inputs = inputs.clone();
        child_inputs.record = record.clone();
        let old = previous
            .iter()
            .find(|(name, _)| name == &child.name)
            .map(|(_, p)| p);
        child_inputs.previous = old.map(|p| p.artifact.clone());
        child_inputs.previous_cases = old
            .and_then(|p| serde_json::from_value(Value::Array(p.cases.clone())).ok())
            .unwrap_or_default();
        #[cfg(feature = "scoped_playbooks")]
        let retired = save::accept_cases(
            &child.artifact,
            &[],
            &mut claim.cases,
            &mut child_inputs,
            config,
            &_accepted,
        )?;
        let checked = (|| {
            save::verify(&child.artifact, &ws.catalog, &child_inputs)?;
            calls.verify_pending_interfaces(&child_inputs.record, &child.artifact)?;
            save::check_cases(child.artifact, &[], &claim.cases, &child_inputs, config)
        })()
        .map_err(|mut refused| {
            refused.owner = format!("Child playbook {}: {}", child.name, refused.owner);
            refused
        });
        #[cfg(feature = "scoped_playbooks")]
        let checked = match checked {
            Err(refused) if !refused.regressed.is_empty() => {
                merge_regressions(&mut regressions, refused);
                continue;
            }
            other => other,
        };
        #[allow(unused_mut)]
        let mut checked = checked?;
        #[cfg(feature = "scoped_playbooks")]
        save::note_retired(&mut checked, retired);
        if checked.artifact.digest != claim.artifact {
            tracing::warn!(child = %child.name, "the agent's child artifact digest differs from the server's");
        }
        children.push(family::CheckedChild {
            name: child.name,
            record,
            checked,
        });
    }
    save::verify(&sealed.artifact, &ws.catalog, inputs)?;
    calls.verify_interfaces(&inputs.record, &sealed.artifact)?;
    #[cfg(feature = "scoped_playbooks")]
    let retired = save::accept_cases(
        &sealed.artifact,
        &family,
        &mut claim.cases,
        inputs,
        config,
        &_accepted,
    )?;
    let parent = save::check_cases(sealed.artifact, &family, &claim.cases, inputs, config);
    #[cfg(feature = "scoped_playbooks")]
    let parent = match parent {
        Err(refused) if !refused.regressed.is_empty() => {
            merge_regressions(&mut regressions, refused);
            Err(regressions.take().unwrap())
        }
        other => match regressions {
            Some(refused) => Err(refused),
            None => other,
        },
    };
    #[allow(unused_mut)]
    let mut parent = parent?;
    #[cfg(feature = "scoped_playbooks")]
    save::note_retired(&mut parent, retired);
    Ok(Checked { parent, children })
}

#[cfg(feature = "scoped_playbooks")]
fn merge_regressions(all: &mut Option<save::Refusal>, next: save::Refusal) {
    match all {
        None => *all = Some(next),
        Some(all) => {
            all.owner.push_str(&format!("\n{}", next.owner));
            all.detail.push_str(&format!("\n{}", next.detail));
            all.regressed.extend(next.regressed);
            all.differences.extend(next.differences);
        }
    }
}

/// Runs the server's check of a save on a blocking thread and gives up on it
/// after `deadline`. A check that panics and one that is still running are
/// different refusals: the second one is cured by raising `check_deadline_ms`.
async fn bounded<T: Send + 'static>(
    deadline: Duration,
    check: impl FnOnce() -> std::result::Result<T, save::Refusal> + Send + 'static,
) -> std::result::Result<T, save::Refusal> {
    let running = tokio::task::spawn_blocking(check);
    match tokio::time::timeout(deadline, running).await {
        Ok(Ok(checked)) => checked,
        Ok(Err(_)) => Err(save::Refusal::new(
            "The server's check of the saved playbook failed unexpectedly.",
            "check panicked",
        )),
        Err(_) => {
            let owner = format!(
                "The server's check of the saved playbook did not finish within {} ms. \
                 Raise check_deadline_ms in the authoring limits and author again.",
                deadline.as_millis()
            );
            Err(save::Refusal::new(&owner, "check deadline"))
        }
    }
}

pub(super) struct SavedRun {
    pub(super) checked: save::Saved,
    pub(super) markdown: Option<String>,
}

impl SavedRun {
    pub(super) fn finished(self, in_effect: Option<&ActiveRun>) -> Result<Finished> {
        let Self { checked, markdown } = self;
        let case_files = serde_json::to_value(&checked.case_files).map_err(|_| Error::Corrupt)?;
        let digest = checked.artifact.digest.clone();
        // Saving the same playbook again keeps what a rollback would bring back.
        let previous_digest = match in_effect {
            Some(a) if a.artifact_digest == digest => a.previous_digest.clone(),
            Some(a) => Some(a.artifact_digest.clone()),
            None => None,
        };
        Ok(Finished {
            status: Ended::Saved,
            activate: true,
            artifact_digest: Some(digest),
            artifact: Some(serde_json::to_value(&checked.artifact).map_err(|_| Error::Corrupt)?),
            previous_digest,
            comparison: checked.comparison,
            cases: Some(checked.cases),
            markdown,
            case_files: Some(case_files),
            ..Finished::default()
        })
    }
}

#[cfg(test)]
mod split;
#[cfg(test)]
mod split_deadline;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qualified_router_rejects_automatic_contract_loss_only() {
        let routing = crate::builtin::routing();
        let legacy = crate::request::catalog_2_3().unwrap();
        let mut qualified = legacy.clone();
        qualified.commands.get_mut("work.route").unwrap().version = "1.2.0".into();
        let prior = Some(&qualified);
        let refused = preserve_route_contract(&routing, prior, &legacy).unwrap_err();
        assert!(refused.owner.contains("work.route 1.2.0"));
        let mut altered = qualified.clone();
        altered.commands.get_mut("work.route").unwrap().deadline_ms += 1;
        assert!(preserve_route_contract(&routing, prior, &altered).is_err());
        let mut missing = qualified.clone();
        missing.commands.remove("work.route");
        assert!(preserve_route_contract(&routing, prior, &missing).is_err());
        assert!(preserve_route_contract(&routing, prior, &qualified).is_ok());
        assert!(preserve_route_contract(&routing, None, &legacy).is_ok());
        assert!(preserve_route_contract(&routing, Some(&legacy), &legacy).is_ok());
        assert!(preserve_route_contract(&routing, Some(&legacy), &qualified).is_ok());
        assert!(preserve_route_contract(&crate::builtin::delivery(false), prior, &legacy).is_ok());
        let registered = crate::save::tests::inputs().record;
        assert!(preserve_route_contract(&registered, prior, &legacy).is_ok());
    }

    fn block_on<T>(future: impl Future<Output = T>) -> T {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build();
        runtime.unwrap().block_on(future)
    }

    #[test]
    fn a_check_that_panics_is_not_refused_as_a_deadline() {
        let refused = block_on(bounded::<()>(Duration::from_secs(3600), || {
            panic!("fixture")
        }));
        let refused = refused.unwrap_err();
        assert_eq!(refused.detail, "check panicked");
        assert!(refused.owner.contains("failed unexpectedly"), "{refused:?}");
        assert!(!refused.owner.contains("check_deadline_ms"), "{refused:?}");
    }

    #[test]
    fn a_check_still_running_at_the_deadline_names_the_setting_to_raise() {
        // The check cannot finish before it is released, which is after the
        // refusal: the runtime waits for blocking work when it is dropped.
        let (release, held) = std::sync::mpsc::channel::<()>();
        let refused = block_on(async move {
            let refused = bounded::<()>(Duration::from_millis(5), move || {
                let _ = held.recv();
                Err(save::Refusal::new("finished", "finished"))
            })
            .await;
            drop(release);
            refused
        });
        let refused = refused.unwrap_err();
        assert_eq!(refused.detail, "check deadline");
        assert!(
            refused.owner.contains("did not finish within 5 ms"),
            "{refused:?}"
        );
        assert!(refused.owner.contains("check_deadline_ms"), "{refused:?}");
    }

    #[test]
    fn a_check_that_finishes_gives_its_own_answer() {
        let refused = block_on(bounded::<()>(Duration::from_secs(3600), || {
            Err(save::Refusal::new("its own", "its own detail"))
        }));
        assert_eq!(refused.unwrap_err().detail, "its own detail");
    }
}
