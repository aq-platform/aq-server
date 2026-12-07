//! Delivery proven by observed ancestry (task f3941b27). A retained result
//! whose publication stayed indeterminate can already be on the published main:
//! its exact original head is an ancestor of the latest synced main. The owner
//! or project supervisor attests CI on that exact published main SHA. The
//! server checks ancestry and that the change survives on that main (matched
//! by path, mode and blob; a revert, or an ambiguous later change of the same
//! file, stays held), then records published delivery evidence once and lets
//! D3's policy re-evaluate. Nothing is pushed, and a human-owned review gate
//! stays with its decision owner. A Git-granted attempt's result is observed
//! by [`granted`] and settles through the delivery playbook's settlement.
use super::*;
use crate::{error::AppError, profiled_execution::settlement::actor::ActorPin};
use aq_delivery::{
    commands::GitTarget,
    delivered_ancestry::{KIND, Survival, survival},
    diff_patch::{self, CommitRange, MAX_PATCH_BYTES, PatchError},
    local_integration::{self as ci, CiCommand},
    main_sync::{self, MainSync, Scope},
    source_checks::hex40,
};
use serde::{Deserialize, Serialize};

mod granted;
pub use granted::PUBLICATION_IN_FLIGHT;
#[cfg(feature = "supervisor_full_access")]
pub(crate) use granted::{fence_recovery_settlement, recovery_candidate};

/// The owner's receipt: the exact original result it binds, the published main
/// SHA it observed and the CI commands executed on that tree.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Observation {
    pub operation_id: Uuid,
    pub attempt_id: Uuid,
    pub assignment_generation: u64,
    pub original_head: String,
    pub published_head: String,
    pub commands: Vec<CiCommand>,
}
/// The exact report revision the receipt is for (from the scoped path).
pub struct Subject<'a> {
    pub project: Uuid,
    pub report: Uuid,
    pub revision: &'a str,
}

pub const NOT_IN_MAIN: &str = "original_head_not_in_published_main";
pub const CI_FAILED: &str = "published_head_ci_failed";
pub const REVERTED: &str = "delivered_change_reverted";
pub const UNVERIFIABLE: &str = "delivery_ancestry_unverifiable";
pub(crate) const PUBLISHED_HEAD_CHANGED: &str = "published_head is not the latest synced main";
pub(crate) const SYNC_CHANGED: &str = "published main moved; observe the latest synced main";

fn refused(why: &str) -> AppError {
    AppError::Conflict(format!("delivery ancestry observation refused: {why}"))
}

/// What the read under the report lock froze for the Git reads.
struct Frozen {
    source_op: Uuid,
    base: String,
    git: GitTarget,
    sync: MainSync,
}
enum Verdict {
    Delivered { patches: Value },
    Held(&'static str, Value),
}

pub(crate) async fn observe(
    state: &AppState,
    actor: &ActorPin,
    subject: &Subject<'_>,
    o: &Observation,
) -> Result<Value> {
    if o.operation_id.is_nil()
        || !hex40(&o.original_head)
        || !hex40(&o.published_head)
        || !ci::valid_commands(&o.commands)
    {
        return Err(AppError::BadRequest(
            "operation ID, exact heads and executed CI commands required".into(),
        ));
    }
    #[cfg(feature = "supervisor_full_access")]
    if crate::stall::followthrough::RECOVERY
        .try_with(|r| r.operation != o.operation_id || r.attempt != o.attempt_id)
        .unwrap_or(false)
    {
        return Err(refused(
            "the observation does not match the supervisor intent",
        ));
    }
    // One owner per report in this process, as for the D1 publication itself.
    let Some(_flight) = Flight::take(subject.report) else {
        return Err(AppError::Busy);
    };
    // The grant is frozen with the attempt; `bound` checks the attempt is the report's.
    if crate::profiled_execution::has_delivery_grant(&state.store.pool, o.attempt_id).await? {
        return granted::observe(state, actor, subject, o).await;
    }
    let verdict = match freeze(state, subject, o).await? {
        Some(frozen) => {
            let verdict = verify(state, &frozen.base, &frozen.git, o).await?;
            record(state, actor, subject, o, &frozen, &verdict).await?;
            Some(verdict)
        }
        // Already delivered by an earlier observation: settle only.
        None => None,
    };
    // Policy re-evaluation; HumanOwner results are not D3's (None).
    let settlement = settle_after_record(state, subject.report).await?;
    let (verdict, reason) = match &verdict {
        None | Some(Verdict::Delivered { .. }) => ("delivered", None),
        Some(Verdict::Held(reason, _)) => ("held", Some(*reason)),
    };
    Ok(
        json!({"operation_id":o.operation_id,"verdict":verdict,"reason":reason,"settlement":settlement}),
    )
}

/// The receipt names this report's current head, attempt and assignment
/// generation; the refusal names the first precondition that differs.
fn bound(r: &results::RecordedResult, s: &Subject<'_>, o: &Observation) -> Result<()> {
    if r.spec.source.project_id != s.project {
        return Err(refused("the report is not a result of this project"));
    }
    let generation = Some(o.assignment_generation);
    match unbound(r, s.revision, o.attempt_id, generation) {
        Some(why) => Err(refused(&why)),
        None => Ok(()),
    }
}

/// Why a delivery receipt does not name the exact current result: the first
/// precondition that differs, with the expected and the supplied value. An
/// attempt's assignment generation is readable with `attempt.show` and in
/// `task.work`'s execution. `None`: the receipt names it exactly.
pub(crate) fn unbound(
    r: &results::RecordedResult,
    revision: &str,
    attempt: Uuid,
    generation: Option<u64>,
) -> Option<String> {
    let binding = &r.report.binding;
    let recorded = r.receipt.report_digest.as_str();
    if recorded != revision {
        return Some(format!(
            "revision {revision} is not the report's recorded revision {recorded}"
        ));
    }
    if !r.is_current_report_head {
        return Some(format!(
            "the report is not its attempt's current report: report {} superseded it",
            r.head_report_id
        ));
    }
    if binding.attempt_id != attempt {
        return Some(format!(
            "attempt_id {attempt} is not the report's attempt {}",
            binding.attempt_id
        ));
    }
    match generation {
        Some(supplied) if supplied != binding.assignment_generation => Some(format!(
            "assignment_generation {supplied} is not the attempt's assignment generation {} \
             (attempt.show and task.work show it)",
            binding.assignment_generation
        )),
        _ => None,
    }
}

async fn delivery_row(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    attempt: Uuid,
    source_op: Uuid,
) -> Result<Option<(String, Value)>> {
    sqlx::query_as("SELECT state,evidence FROM profiled_delivery_evidence WHERE attempt_id=$1 AND source_operation_id=$2 FOR UPDATE")
        .bind(attempt).bind(source_op).fetch_optional(&mut **tx).await.map_err(db)
}
/// `Ok(true)`: still indeterminate. `Ok(false)`: delivered by an earlier observation.
fn pending(row: Option<&(String, Value)>) -> Result<bool> {
    match row {
        Some((s, _)) if s == "indeterminate" => Ok(true),
        Some((s, e)) if s == "published" && e["kind"] == KIND => Ok(false),
        _ => Err(refused("no indeterminate delivery for the retained source")),
    }
}
async fn latest(tx: &mut sqlx::Transaction<'_, sqlx::Postgres>, scope: &Scope) -> Result<MainSync> {
    main_sync::latest(&mut **tx, scope)
        .await
        .map_err(|_| unavailable())?
        .ok_or_else(|| refused("no synced main"))
}

/// Reads under the report lock; `None` when an earlier observation already
/// recorded the delivery.
async fn freeze(state: &AppState, s: &Subject<'_>, o: &Observation) -> Result<Option<Frozen>> {
    let mut tx = state.store.pool.begin().await.map_err(db)?;
    let r = results::load_locked(state, &mut tx, s.report).await?;
    bound(&r, s, o)?;
    let attempt = r.report.binding.attempt_id;
    if crate::profiled_execution::has_delivery_grant(&mut *tx, attempt).await? {
        return Err(refused(
            "a Git-granted attempt settles through its playbook",
        ));
    }
    let (source_op, confirmed) = crate::source_retention::first_confirmed_locked(&mut tx, &r)
        .await?
        .ok_or_else(|| refused("no confirmed retained source"))?;
    if confirmed.manifest.checkpoint.hex != o.original_head {
        return Err(refused("original_head is not the retained head"));
    }
    if !pending(delivery_row(&mut tx, attempt, source_op).await?.as_ref())? {
        return Ok(None);
    }
    let admitted = &r.spec.source;
    let binding = crate::project_bindings::current(state, s.project)
        .await?
        .binding;
    let identity = (
        admitted.repository_id,
        admitted.repository_binding_generation,
    );
    let target = binding
        .publication
        .filter(|p| p.mode == PublicationMode::FastForward)
        .map(|p| p.target)
        .ok_or_else(|| refused("no fast_forward publication target"))?;
    let retained = &confirmed.manifest.source;
    if (binding.repository_id, binding.repository_binding_generation) != identity
        || (retained.repository_id, retained.binding_generation) != identity
    {
        return Err(refused("repository binding changed"));
    }
    let scope = Scope::new(s.project, identity.0, identity.1, &target);
    let sync = latest(&mut tx, &scope).await?;
    if sync.head != o.published_head {
        return Err(refused(PUBLISHED_HEAD_CHANGED));
    }
    let base = aq_machine_control::lineage_base(
        &mut tx,
        r.spec.task.task_id,
        &admitted.resolved_object.hex,
    )
    .await?
    .ok_or_else(|| refused("lineage history unknown"))?;
    tx.rollback().await.map_err(db)?;
    Ok(Some(Frozen {
        source_op,
        base,
        git: GitTarget {
            repository_id: identity.0,
            binding_generation: identity.1,
        },
        sync,
    }))
}

/// Git reads only: ancestry, then the original and later patches of the
/// change from `base`.
async fn verify(state: &AppState, base: &str, git: &GitTarget, o: &Observation) -> Result<Verdict> {
    if !ci::passed(&o.commands) {
        return Ok(Verdict::Held(CI_FAILED, Value::Null));
    }
    verify_change(state, base, git, o).await
}

async fn verify_change(
    state: &AppState,
    base: &str,
    git: &GitTarget,
    o: &Observation,
) -> Result<Verdict> {
    let socket = &state
        .source_retention
        .as_ref()
        .ok_or_else(|| AppError::UpdatesUnavailable("central Git is not configured".into()))?
        .config
        .git_socket;
    let contained =
        main_sync::commit_contains(socket, git, &o.original_head, &o.published_head).await;
    match contained {
        Ok(true) => {}
        Ok(false) => return Ok(Verdict::Held(NOT_IN_MAIN, Value::Null)),
        Err(_) => {
            return Err(AppError::UpdatesUnavailable(
                "central Git could not verify the retained head's ancestry".into(),
            ));
        }
    }
    let repository = diff_patch::Repository {
        repository_id: git.repository_id,
        binding_generation: git.binding_generation,
    };
    let read = |base: &str, target: &str| {
        let (base, target) = (base.to_owned(), target.to_owned());
        async move {
            let range = CommitRange {
                base: &base,
                target: &target,
            };
            diff_patch::read(socket, repository, range, MAX_PATCH_BYTES).await
        }
    };
    let original = read(base, &o.original_head).await;
    let later = if o.original_head == o.published_head {
        Ok(None)
    } else {
        read(&o.original_head, &o.published_head).await.map(Some)
    };
    let (original, later) = match (original, later) {
        (Ok(original), Ok(later)) => (original, later),
        (Ok(original), Err(PatchError::LimitExceeded { .. })) => {
            return match diff_patch::unchanged_paths(
                socket,
                repository,
                &original,
                &o.published_head,
            )
            .await
            {
                Ok(Some(proof)) => Ok(Verdict::Delivered {
                    patches: json!({"original_sha256":original.sha256,"later_path_proof":proof}),
                }),
                Err(PatchError::Unavailable) => Err(AppError::UpdatesUnavailable(
                    "central Git could not verify the changed paths on published main".into(),
                )),
                Ok(None) => Ok(Verdict::Held(
                    UNVERIFIABLE,
                    json!("an original path changed on published main"),
                )),
                Err(error) => Ok(Verdict::Held(UNVERIFIABLE, json!(error.to_string()))),
            };
        }
        (Err(PatchError::Unavailable), _) | (_, Err(PatchError::Unavailable)) => {
            return Err(AppError::UpdatesUnavailable(
                "central Git could not read the original or later patch".into(),
            ));
        }
        (Err(e), _) | (_, Err(e)) => {
            return Ok(Verdict::Held(UNVERIFIABLE, json!(e.to_string())));
        }
    };
    let later_bytes = later.as_ref().map_or(&[][..], |p| p.bytes.as_slice());
    // Judged per path, mode and blob; anything not exact stays held.
    match survival(&original.bytes, later_bytes) {
        Survival::Intact => {}
        Survival::Reverted { path } => {
            return Ok(Verdict::Held(REVERTED, json!({"path":path})));
        }
        Survival::Unverifiable { path, why } => {
            return Ok(Verdict::Held(UNVERIFIABLE, json!({"path":path,"why":why})));
        }
    }
    Ok(Verdict::Delivered {
        patches: json!({"original_sha256":original.sha256,"later_sha256":later.map(|p| p.sha256).unwrap_or_default()}),
    })
}

/// Under the same locks as D3's settlement, re-check the frozen facts and
/// record once: `published` evidence, or the held reason beside the
/// indeterminate evidence (its state is unchanged).
async fn record(
    state: &AppState,
    actor: &ActorPin,
    s: &Subject<'_>,
    o: &Observation,
    f: &Frozen,
    verdict: &Verdict,
) -> Result<()> {
    let mut tx = state.store.pool.begin().await.map_err(db)?;
    let r = results::load_locked(state, &mut tx, s.report).await?;
    aq_profiled_state::result_reads::lock_settlement(&mut tx, s.report)
        .await
        .map_err(db)?;
    bound(&r, s, o)?;
    let attempt = r.report.binding.attempt_id;
    let row = delivery_row(&mut tx, attempt, f.source_op).await?;
    if !pending(row.as_ref())? {
        return Ok(());
    }
    if latest(&mut tx, &f.sync.scope()).await? != f.sync {
        return Err(refused(SYNC_CHANGED));
    }
    actor.fence(&mut tx).await?;
    let observation = json!({"kind":KIND,"operation_id":o.operation_id,"actor_id":actor.id(),
        "report_id":s.report,"revision":s.revision,"attempt_id":o.attempt_id,
        "assignment_generation":o.assignment_generation,"original_head":o.original_head,
        "source_base":f.base,"published_head":o.published_head,"reference":f.sync.reference,
        "main_sync":{"retention_handle":f.sync.retention_handle,"synced_at_ms":f.sync.synced_at_ms},
        "commands":o.commands});
    let previous = row.map(|(_, evidence)| evidence).unwrap_or_default();
    let time = now(state)?;
    let query = match verdict {
        Verdict::Delivered { patches } => {
            let mut evidence = observation;
            evidence["patches"] = patches.clone();
            evidence["previous"] = json!({"state":"indeterminate","evidence":previous});
            sqlx::query("UPDATE profiled_delivery_evidence SET state='published',evidence=$3,recorded_at_ms=$4 WHERE attempt_id=$1 AND source_operation_id=$2 AND state='indeterminate'")
                .bind(attempt).bind(f.source_op).bind(evidence).bind(time)
        }
        // The held reason sits beside the original evidence (its fence fields too).
        Verdict::Held(reason, detail) => {
            let mut held = observation;
            held["verdict"] = json!("held");
            held["reason"] = json!(reason);
            held["detail"] = detail.clone();
            held["observed_at_ms"] = json!(time);
            sqlx::query("UPDATE profiled_delivery_evidence SET evidence=evidence||jsonb_build_object('ancestry_observation',$3::jsonb) WHERE attempt_id=$1 AND source_operation_id=$2 AND state='indeterminate'")
                .bind(attempt).bind(f.source_op).bind(held)
        }
    };
    query.execute(&mut *tx).await.map_err(db)?;
    tx.commit().await.map_err(db)?;
    Ok(())
}
