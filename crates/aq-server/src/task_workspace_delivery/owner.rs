use super::*;
use crate::{
    authz::RequireOwner,
    profiled_execution::{results, settlement::actor::ActorPin},
};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, FromRequestParts, Path, State},
    http::request::Parts,
    routing::get,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{Postgres, Transaction};

mod publication;

/// Who records workspace evidence: the human owner, or the global supervisor
/// acting for the owner. A project supervisor's delegated Home access never
/// reaches it.
struct Attester {
    user: crate::store::User,
    /// The global supervisor's actor when it, not the human, makes the request.
    supervisor: Option<Uuid>,
}

/// The global supervisor behind a delegated request, `None` for the human.
fn global_supervisor(extensions: &axum::http::Extensions) -> Result<Option<Uuid>, AppError> {
    use aq_supervisor_control::read::{delegated, delegated_supervisor};
    let supervisor = delegated_supervisor(extensions);
    if supervisor.is_some_and(|s| s.project_id.is_some())
        || (supervisor.is_none() && delegated(extensions).is_some())
    {
        return Err(AppError::Forbidden(
            "task workspace delivery requires the human owner or the global supervisor".into(),
        ));
    }
    Ok(supervisor.map(|s| s.actor_id))
}

impl FromRequestParts<AppState> for Attester {
    type Rejection = AppError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, AppError> {
        let supervisor = global_supervisor(&parts.extensions)?;
        let RequireOwner(user) = RequireOwner::from_request_parts(parts, state).await?;
        Ok(Self { user, supervisor })
    }
}

#[derive(Clone, Copy, Deserialize)]
struct Subject {
    project: Uuid,
    task: Uuid,
    report: Uuid,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Command {
    operation_id: Uuid,
    action: Action,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Action {
    IntegratedChecks {
        heads: BTreeMap<Uuid, String>,
        verdict: Verdict,
        evidence: String,
    },
    OwnerAcceptance {
        target_project_id: Uuid,
        head: String,
        evidence: String,
    },
    ExternalDelivery {
        target_project_id: Uuid,
        head: String,
        evidence: String,
    },
    Publish {
        target_project_id: Uuid,
        head: String,
    },
    VerifyMerge {
        target_project_id: Uuid,
        head: String,
        pull_request: u64,
    },
}

impl Action {
    /// The global supervisor attests what a run or the forge proves. Owner
    /// acceptance and publication stay the human owner's.
    fn open_to_supervisor(&self) -> bool {
        matches!(
            self,
            Self::IntegratedChecks { .. }
                | Self::ExternalDelivery { .. }
                | Self::VerifyMerge { .. }
        )
    }
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Verdict {
    Passed,
    Failed,
}

impl Verdict {
    fn name(self) -> &'static str {
        match self {
            Self::Passed => "passed",
            Self::Failed => "failed",
        }
    }
}

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/projects/{project}/tasks/{task}/results/{report}/workspace-delivery",
            get(read).post(write),
        )
        .layer(DefaultBodyLimit::max(12 * 1024))
}

async fn read(
    State(state): State<AppState>,
    _: Attester,
    Path(subject): Path<Subject>,
) -> Result<Json<Value>, AppError> {
    let mut tx = state.store.pool.begin().await.map_err(crate::error::db)?;
    let plan = plan(&state, &mut tx, subject, false).await?;
    let body = read_plan(&mut tx, &plan).await?;
    tx.commit().await.map_err(crate::error::db)?;
    Ok(Json(body))
}

async fn write(
    State(state): State<AppState>,
    Attester { user, supervisor }: Attester,
    Path(subject): Path<Subject>,
    Json(command): Json<Command>,
) -> Result<Json<Value>, AppError> {
    if command.operation_id.is_nil() {
        return Err(AppError::BadRequest(
            "invalid workspace delivery operation ID".into(),
        ));
    }
    if supervisor.is_some() && !command.action.open_to_supervisor() {
        return Err(AppError::Forbidden(
            "this workspace delivery action requires the human owner".into(),
        ));
    }
    let actor = ActorPin::observe(&state, &user).await?;
    let mut tx = state.store.pool.begin().await.map_err(crate::error::db)?;
    let plan = plan(&state, &mut tx, subject, true).await?;
    actor.fence(&mut tx).await?;
    let (operation, at) = (command.operation_id, now(&state)?);
    let external = matches!(&command.action, Action::ExternalDelivery { .. });
    match command.action {
        Action::IntegratedChecks {
            heads,
            verdict,
            evidence,
        } => {
            let stamp = (operation, actor.id(), at);
            attest_checks(&mut tx, &plan, stamp, &heads, verdict, &evidence).await?;
        }
        Action::OwnerAcceptance {
            target_project_id,
            head,
            evidence,
        }
        | Action::ExternalDelivery {
            target_project_id,
            head,
            evidence,
        } => {
            let source = source(&plan, target_project_id, &head)?;
            if source.target_ref.is_some()
                && source.publication_mode.as_deref() == Some("pull_request")
            {
                return Err(conflict(
                    "this target requires a verified merge to its configured branch",
                ));
            }
            let kind = if external {
                "external_delivery"
            } else {
                "owner_acceptance"
            };
            record_target(
                &mut tx,
                &plan,
                source,
                (operation, actor.id(), at),
                kind,
                &evidence,
            )
            .await?;
        }
        Action::Publish {
            target_project_id,
            head,
        } => {
            let source = source(&plan, target_project_id, &head)?;
            let admission = publication::Admission {
                subject,
                plan: &plan,
                source,
                operation,
                actor: &actor,
            };
            let output = publication::publish(&state, tx, admission).await?;
            return Ok(Json(output));
        }
        Action::VerifyMerge {
            target_project_id,
            head,
            pull_request,
        } => {
            let source = source(&plan, target_project_id, &head)?;
            if !(1..=1_000_000_000).contains(&pull_request) {
                return Err(AppError::BadRequest("invalid pull request number".into()));
            }
            let unverified =
                || conflict("target pull request has no verified merge for the retained revision");
            // A playbook-delivered target has no legacy policy: the merge the
            // playbook verified and recorded is the evidence.
            let url = if source.playbook_ref.is_some() {
                playbook_merge(&mut tx, &plan, source, pull_request)
                    .await?
                    .ok_or_else(unverified)?
            } else {
                let (delivery, target) = publication::configured(&state, source, &mut tx).await?;
                delivery
                    .verified_external_merge(&target, pull_request, &source.head)
                    .await
                    .map_err(|_| AppError::UpdatesUnavailable("target forge unavailable".into()))?
                    .ok_or_else(unverified)?
                    .url
            };
            record_target(
                &mut tx,
                &plan,
                source,
                (operation, actor.id(), at),
                "verified_merge",
                &url,
            )
            .await?;
        }
    }
    if let Some(supervisor) = supervisor {
        by_supervisor(&mut tx, operation, supervisor, at).await?;
    }
    let body = read_plan(&mut tx, &plan).await?;
    tx.commit().await.map_err(crate::error::db)?;
    // Bundle-backed Home tasks use the existing default settlement loop.
    // Replaying it after evidence changes also recovers a lost response.
    if let Err(error) = Box::pin(crate::profiled_execution::settlement::settle_after_record(
        &state,
        subject.report,
    ))
    .await
    {
        tracing::warn!(report = %subject.report, ?error, "workspace evidence retained; Home settlement deferred");
    }
    Ok(Json(body))
}

async fn plan(
    state: &AppState,
    tx: &mut Transaction<'_, Postgres>,
    subject: Subject,
    require_live: bool,
) -> Result<Plan, AppError> {
    let result = results::load_locked(state, tx, subject.report).await?;
    if result.spec.lifecycle.project_id != subject.project
        || result.spec.task.task_id != subject.task
    {
        return Err(AppError::NotFound("task workspace result not found".into()));
    }
    if !result.is_current_report_head {
        return Err(conflict(
            "workspace delivery needs the current retained result",
        ));
    }
    if require_live {
        let active: bool = sqlx::query_scalar(
            "SELECT a.holds_task AND hot.state->>'revoked'='false' AND hot.state->>'cancellation_id' IS NULL
             FROM execution_attempts a JOIN profiled_authority_hot hot USING (attempt_id)
             WHERE a.attempt_id=$1",
        )
        .bind(result.report.binding.attempt_id)
        .fetch_one(&mut **tx)
        .await
        .map_err(crate::error::db)?;
        if !active {
            return Err(conflict(
                "the result no longer has active task delivery authority",
            ));
        }
    }
    load(state, tx, &result)
        .await?
        .ok_or_else(|| AppError::NotFound("task has no supplemental workspaces".into()))
}

pub(super) async fn read_plan(db: &mut PgConnection, plan: &Plan) -> Result<Value, AppError> {
    let mut targets = BTreeMap::new();
    for s in plan.sources.values() {
        let accepted = !s.changed || target_accepted(db, plan, s).await?;
        let pr: Option<Value> = sqlx::query_scalar(
            "SELECT jsonb_build_object('published',published_at_ms IS NOT NULL,
                  'pull_request',pull_request,'url',pull_request_url)
             FROM task_workspace_publications
             WHERE home_project_id=$1 AND task_id=$2 AND target_project_id=$3
              AND repository_id=$4 AND binding_generation=$5 AND project_revision=$6
              AND result_head=$7 AND target_ref IS NOT DISTINCT FROM $8",
        )
        .bind(plan.home)
        .bind(plan.task)
        .bind(s.project_id)
        .bind(s.repository_id)
        .bind(s.binding_generation)
        .bind(s.project_revision)
        .bind(&s.head)
        .bind(&s.target_ref)
        .fetch_optional(&mut *db)
        .await
        .map_err(crate::error::db)?;
        targets.insert(s.project_id, json!({"accepted":accepted,"publication":pr}));
    }
    // `integrated_checks` says what satisfied them: the Home required checks
    // when no sibling changed, or an attestation at the exact set, the
    // owner's or the global supervisor's.
    let integrated = integrated(db, plan).await?;
    let basis = match integrated {
        Some(Integrated::Attestation) if supervisor_attested(db, plan).await? => {
            Some("supervisor_attestation")
        }
        other => other.map(Integrated::basis),
    };
    let checks = json!({
        "required": !siblings_unchanged(plan),
        "satisfied_by": basis,
    });
    Ok(json!({
        "plan": plan,
        "targets": targets,
        "integrated_checks_passed": integrated.is_some(),
        "integrated_checks": checks,
    }))
}

fn source<'a>(plan: &'a Plan, project: Uuid, head: &str) -> Result<&'a Source, AppError> {
    plan.sources
        .get(&project)
        .filter(|s| s.changed && s.head == head)
        .ok_or_else(|| conflict("target is not a changed writable workspace at the named revision"))
}

/// The delivery playbook's recorded merge of `pull_request` at the exact
/// repository, binding generation, configured branch and retained head.
pub(super) async fn playbook_merge(
    db: &mut PgConnection,
    plan: &Plan,
    source: &Source,
    pull_request: u64,
) -> Result<Option<String>, AppError> {
    let number = i64::try_from(pull_request).map_err(|_| AppError::Internal)?;
    sqlx::query_scalar(
        "SELECT coalesce('https://github.com/'||(target#>>'{github,owner}')||'/'||(target#>>'{github,name}')
             ||'/pull/'||pull_request,'pull request '||pull_request||' merged as '||merge_sha)
         FROM delivery_merge_evidence
         WHERE task_id=$1 AND project_id=$2 AND pull_request=$3 AND expected_head_sha=$4 AND target_ref=$5
           AND target#>>'{git,repository_id}'=$6::uuid::text AND target#>>'{git,binding_generation}'=$7::bigint::text
         ORDER BY observed_at_ms,operation_id LIMIT 1",
    ).bind(plan.task).bind(source.project_id).bind(number).bind(&source.head).bind(source.playbook_ref.as_deref())
     .bind(source.repository_id).bind(source.binding_generation).fetch_optional(db).await.map_err(crate::error::db)
}

fn evidence_valid(text: &str) -> Result<(), AppError> {
    if text.trim().is_empty() || text.len() > 2048 || text.chars().any(char::is_control) {
        return Err(AppError::BadRequest(
            "invalid workspace delivery evidence reference".into(),
        ));
    }
    Ok(())
}

type Stamp = (Uuid, Uuid, i64);

/// Records `verdict` for the plan when `heads` names every exact frozen
/// checkout. The record is keyed by the digest of that set, so any head that
/// changes afterwards leaves it void.
pub(super) async fn attest_checks(
    db: &mut PgConnection,
    plan: &Plan,
    stamp: Stamp,
    heads: &BTreeMap<Uuid, String>,
    verdict: Verdict,
    evidence: &str,
) -> Result<(), AppError> {
    if !plan.complete()
        || heads.len() != plan.sources.len()
        || plan
            .sources
            .iter()
            .any(|(project, source)| heads.get(project) != Some(&source.head))
    {
        return Err(conflict(
            "integrated checks must name every exact frozen checkout",
        ));
    }
    record_checks(db, plan, stamp, verdict, evidence).await
}

/// Marks evidence `operation` as recorded by the global supervisor: its row
/// names the owner the supervisor acts for.
pub(super) async fn by_supervisor(
    db: &mut PgConnection,
    operation: Uuid,
    supervisor: Uuid,
    at: i64,
) -> Result<(), AppError> {
    sqlx::query(
        "INSERT INTO task_workspace_supervisor_attestations(operation_id,supervisor_id,recorded_at_ms)
         VALUES($1,$2,$3) ON CONFLICT(operation_id) DO NOTHING",
    )
    .bind(operation)
    .bind(supervisor)
    .bind(at)
    .execute(db)
    .await
    .map_err(crate::error::db)?;
    Ok(())
}

async fn supervisor_attested(db: &mut PgConnection, plan: &Plan) -> Result<bool, AppError> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM task_workspace_supervisor_attestations WHERE operation_id=(
           SELECT operation_id FROM task_workspace_integrated_checks
           WHERE home_project_id=$1 AND task_id=$2 AND inputs_digest=$3
           ORDER BY sequence DESC LIMIT 1))",
    )
    .bind(plan.home)
    .bind(plan.task)
    .bind(plan.digest()?)
    .fetch_one(db)
    .await
    .map_err(crate::error::db)
}

async fn record_checks(
    db: &mut PgConnection,
    plan: &Plan,
    stamp: Stamp,
    verdict: Verdict,
    evidence: &str,
) -> Result<(), AppError> {
    evidence_valid(evidence)?;
    let (operation, actor, at) = stamp;
    let digest = plan.digest()?;
    sqlx::query(
        "INSERT INTO task_workspace_integrated_checks(operation_id,home_project_id,task_id,inputs_digest,verdict,evidence,actor_id,recorded_at_ms)
         VALUES($1,$2,$3,$4,$5,$6,$7,$8) ON CONFLICT(operation_id) DO NOTHING",
    ).bind(operation).bind(plan.home).bind(plan.task).bind(&digest).bind(verdict.name()).bind(evidence).bind(actor).bind(at)
     .execute(&mut *db).await.map_err(crate::error::db)?;
    let exact:bool=sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM task_workspace_integrated_checks WHERE operation_id=$1 AND home_project_id=$2
           AND task_id=$3 AND inputs_digest=$4 AND verdict=$5 AND evidence=$6 AND actor_id=$7)",
    ).bind(operation).bind(plan.home).bind(plan.task).bind(digest).bind(verdict.name()).bind(evidence).bind(actor)
     .fetch_one(db).await.map_err(crate::error::db)?;
    if !exact {
        return Err(conflict(
            "workspace integrated check operation ID already used",
        ));
    }
    Ok(())
}

pub(super) async fn record_target(
    db: &mut PgConnection,
    plan: &Plan,
    source: &Source,
    stamp: Stamp,
    kind: &str,
    evidence: &str,
) -> Result<(), AppError> {
    evidence_valid(evidence)?;
    let (operation, actor, at) = stamp;
    sqlx::query(
        "INSERT INTO task_workspace_target_acceptance(operation_id,home_project_id,task_id,target_project_id,
            project_revision,repository_id,binding_generation,result_head,target_ref,kind,evidence,actor_id,recorded_at_ms)
         VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13) ON CONFLICT(operation_id) DO NOTHING",
    ).bind(operation).bind(plan.home).bind(plan.task).bind(source.project_id).bind(source.project_revision)
     .bind(source.repository_id).bind(source.binding_generation).bind(&source.head).bind(&source.target_ref)
     .bind(kind).bind(evidence).bind(actor).bind(at).execute(&mut *db).await.map_err(crate::error::db)?;
    let exact:bool=sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM task_workspace_target_acceptance WHERE operation_id=$1 AND home_project_id=$2
          AND task_id=$3 AND target_project_id=$4 AND project_revision=$5 AND repository_id=$6 AND binding_generation=$7
          AND result_head=$8 AND target_ref IS NOT DISTINCT FROM $9 AND kind=$10 AND evidence=$11 AND actor_id=$12)",
    ).bind(operation).bind(plan.home).bind(plan.task).bind(source.project_id).bind(source.project_revision)
     .bind(source.repository_id).bind(source.binding_generation).bind(&source.head).bind(&source.target_ref)
     .bind(kind).bind(evidence).bind(actor).fetch_one(db).await.map_err(crate::error::db)?;
    if !exact {
        return Err(conflict(
            "workspace target evidence operation ID already used",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use aq_supervisor_control::read::{DelegatedSupervisor, ReadOwner};

    fn delegated(supervisor: Option<DelegatedSupervisor>) -> axum::http::Extensions {
        let mut extensions = axum::http::Extensions::new();
        extensions.insert(ReadOwner {
            id: Uuid::new_v4(),
            email: "owner@example.org".into(),
            issuer: None,
            subject: None,
        });
        if let Some(supervisor) = supervisor {
            extensions.insert(supervisor);
        }
        extensions
    }

    #[test]
    fn only_the_human_owner_and_the_global_supervisor_reach_workspace_evidence() {
        let actor_id = Uuid::new_v4();
        let human = axum::http::Extensions::new();
        assert_eq!(global_supervisor(&human).unwrap(), None);
        let global = delegated(Some(DelegatedSupervisor {
            actor_id,
            project_id: None,
        }));
        assert_eq!(global_supervisor(&global).unwrap(), Some(actor_id));
        let project = delegated(Some(DelegatedSupervisor {
            actor_id,
            project_id: Some(Uuid::new_v4()),
        }));
        // A bridged owner with no supervisor identity is not the human either.
        for refused in [project, delegated(None)] {
            assert!(matches!(
                global_supervisor(&refused),
                Err(AppError::Forbidden(_))
            ));
        }
    }

    #[test]
    fn the_supervisor_attests_what_a_run_or_the_forge_proves_and_nothing_else() {
        let action = |value: Value| serde_json::from_value::<Action>(value).unwrap();
        let (target, head) = (Uuid::new_v4(), "a".repeat(40));
        for (kind, open) in [("external_delivery", true), ("owner_acceptance", false)] {
            let body =
                json!({"kind":kind,"target_project_id":target,"head":head,"evidence":"PR 7"});
            assert_eq!(action(body).open_to_supervisor(), open, "{kind}");
        }
        let checks =
            json!({"kind":"integrated_checks","heads":{},"verdict":"passed","evidence":"run 7"});
        assert!(action(checks).open_to_supervisor());
        let merge =
            json!({"kind":"verify_merge","target_project_id":target,"head":head,"pull_request":7});
        assert!(action(merge).open_to_supervisor());
        let publish = json!({"kind":"publish","target_project_id":target,"head":head});
        assert!(!action(publish).open_to_supervisor());
    }
}
