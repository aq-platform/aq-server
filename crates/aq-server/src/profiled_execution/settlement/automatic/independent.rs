//! Task 98fd1031: a supervised, auditable decision that independent acceptance
//! evidence on protected main fulfills the task that a stopped attempt still
//! holds, whatever that attempt's own process outcome was. The original
//! attempt certifies nothing: its report, outcome and retained source stay as
//! they are, and a failed report stays failed. The decision is the attempt's
//! disposition and is recorded in the same transaction as the prepared Graph
//! completion. The attempt keeps its claim until that completion's validated
//! receipt releases it ([`graph_completion::confirm`]), so no replacement
//! dispatch window opens in between. A replay, the completion sweep after a
//! restart and a delivery playbook's `work.complete` all drive the same
//! frozen intent ([`drive`]); none of them prepares a second one.
use super::*;
use aq_admission::{TaskRevision, outcome::Criterion};
use aq_delivery::{
    commands::{GitTarget, onboarded_target},
    github::GitHubApp,
    local_integration::{self as ci, CiCommand},
    main_sync::{self, MainSync},
    source_checks::{Repository, commit_matches, hex40},
};
use aq_profiled_state::Stop;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub(crate) const KIND: &str = "aq.independent-delivery-decision.v1";
/// The original attempt's disposition the decision records.
pub(crate) const DISPOSITION: &str = "superseded_by_independent_delivery";
pub(super) const DECIDED_BY: &str = "independent_delivery";

/// The caller's decision: the exact claim it reviewed, the current task
/// version the acceptance was judged at, the delivered change on the latest
/// synced protected main, CI on exactly that main and evidence for every
/// pinned acceptance criterion.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Decision {
    pub operation_id: Uuid,
    pub repository_id: Uuid,
    pub attempt_id: Uuid,
    pub assignment_generation: u64,
    pub task_version: u64,
    pub published_head: String,
    pub delivered_base: String,
    pub delivered_head: String,
    pub commands: Vec<CiCommand>,
    pub acceptance: BTreeMap<String, String>,
    // Preserve the request digest for decisions recorded before path review.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub reviewed_paths: BTreeMap<String, String>,
    pub reason: String,
    /// Accept a successful no-change workspace result against current main.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_change: bool,
    /// Why the work fulfills the task's current content after its acceptance
    /// basis changed since the attempt was pinned. Required exactly when
    /// `result.delivery.independent.show` reports a re-pin; omitted from the
    /// request digest otherwise, so earlier decisions replay unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repin_reason: Option<String>,
}

impl Decision {
    fn validate(&self) -> Result<()> {
        if !self.no_change && self.delivered_base == self.delivered_head {
            return Err(refused(
                "no_change must be true for an unchanged delivered_base..delivered_head; supply a successful no-change report and no_change.sources evidence",
            ));
        }
        let heads = [
            &self.published_head,
            &self.delivered_base,
            &self.delivered_head,
        ];
        if [self.operation_id, self.repository_id, self.attempt_id]
            .iter()
            .any(Uuid::is_nil)
            || self.assignment_generation == 0
            || self.task_version == 0
            || !heads.iter().all(|h| hex40(h))
            || if self.no_change {
                self.delivered_base != self.published_head
                    || self.delivered_head != self.published_head
                    || !self.reviewed_paths.is_empty()
            } else {
                self.delivered_base == self.delivered_head
            }
            || !ci::valid_commands(&self.commands)
            || !has_evidence(&self.reason)
            || self.acceptance.is_empty()
            || self.acceptance.len() > 32
            || self.reviewed_paths.values().any(|text| !has_evidence(text))
            || self
                .repin_reason
                .as_deref()
                .is_some_and(|text| !has_evidence(text))
        {
            return Err(AppError::BadRequest(
                "a fresh operation ID, the exact attempt and generation, the task version, three exact commit IDs, executed CI commands, criterion evidence and a reason are required".into(),
            ));
        }
        if !ci::passed(&self.commands) {
            return Err(refused(
                "every CI command on the published main must have passed",
            ));
        }
        Ok(())
    }
}

/// The exact report revision the decision is for (from the scoped path).
pub(crate) struct Subject<'a> {
    pub project: Uuid,
    pub report: Uuid,
    pub revision: &'a str,
}

/// What the locked read froze for the Git reads; compared again before the
/// decision is recorded.
struct Frozen {
    main: MainSync,
    project_revision: u64,
}

impl Frozen {
    fn same_basis(&self, current: Self) -> bool {
        let Self {
            mut main,
            project_revision,
        } = current;
        // main_sync::record can refresh the observation time on the same
        // retained head. Keep every other receipt field pinned across Git and CI.
        main.synced_at_ms = self.main.synced_at_ms;
        self.project_revision == project_revision && self.main == main
    }

    fn git(&self) -> GitTarget {
        GitTarget {
            repository_id: self.main.repository_id,
            binding_generation: self.main.binding_generation,
        }
    }
}

pub(crate) fn refused(why: &str) -> AppError {
    AppError::Conflict(format!("independent delivery refused: {why}"))
}

fn has_evidence(text: &str) -> bool {
    !text.trim().is_empty() && text.len() <= 2048
}

fn digest(value: &Value) -> Result<String> {
    aq_agent_api::digest(value).map_err(|_| AppError::Internal)
}

/// The settlement owner's transaction, waiting longer for a concurrent
/// decision or replay of the same result than an automatic sweep does.
async fn begin_waiting(state: &AppState) -> Result<Transaction<'_, Postgres>> {
    let mut tx = begin(state).await?;
    sqlx::query(
        "SELECT set_config('lock_timeout','3s',true),set_config('statement_timeout','4s',true)",
    )
    .execute(&mut *tx)
    .await
    .map_err(db)?;
    Ok(tx)
}

/// The recorded decision of `report`, if any.
pub(crate) async fn recorded(tx: &mut PgConnection, report: Uuid) -> Result<Option<Value>> {
    sqlx::query_scalar("SELECT receipt FROM independent_delivery_decisions WHERE report_id=$1")
        .bind(report)
        .fetch_optional(tx)
        .await
        .map_err(db)
}

async fn settlement(tx: &mut PgConnection, report: Uuid) -> Result<Option<Value>> {
    sqlx::query_scalar(
        "SELECT jsonb_build_object('disposition',disposition,'reason',reason,
          'operation_id',operation_id,'graph_receipt',receipt)
        FROM profiled_auto_settlements WHERE report_id=$1 AND evidence ? 'independent_delivery'",
    )
    .bind(report)
    .fetch_optional(tx)
    .await
    .map_err(db)
}

/// Every refusal that does not depend on the caller's evidence: the exact
/// current report and claim, a proven stop, no other holder, no outstanding
/// human gate and no other delivery or settlement owner.
async fn eligible_locked(
    state: &AppState,
    tx: &mut Transaction<'_, Postgres>,
    r: &results::RecordedResult,
    s: &Subject<'_>,
    d: Option<&Decision>,
    supervisor: bool,
) -> Result<()> {
    use super::super::publication::ancestry::{PUBLICATION_IN_FLIGHT, unbound};
    let attempt = r.report.binding.attempt_id;
    let task = r.spec.task.task_id;
    let report = r.report.report_id;
    if r.spec.lifecycle.project_id != s.project {
        return Err(refused("the report is not a result of this project"));
    }
    let named = d.map_or((attempt, None), |d| {
        (d.attempt_id, Some(d.assignment_generation))
    });
    if let Some(why) = unbound(r, s.revision, named.0, named.1) {
        return Err(refused(&why));
    }
    if d.is_some_and(|d| d.repository_id != r.spec.source.repository_id) {
        return Err(refused("repository_id is not the result's repository"));
    }
    let view =
        authority::load_locked(state, tx, &r.report.binding.session, Policy::IdentityOnly).await?;
    let hot = aq_profiled_state::result_reads::lock_hot_state(tx, attempt)
        .await
        .map_err(db)?;
    if !view.holds_task {
        return Err(refused("the attempt no longer holds its task"));
    }
    if !view.stopped || !matches!(hot.stop, Stop::Stopped { .. }) {
        return Err(refused("the attempt is live or has no confirmed stop"));
    }
    let blocked: Option<String> = sqlx::query_scalar(include_str!("independent_blockers.sql"))
        .bind(attempt)
        .bind(task)
        .bind(report)
        .bind(s.project)
        .bind(d.map(|d| d.delivered_head.as_str()))
        .bind(matches!(r.report.outcome, ProcessOutcome::Failed))
        .bind(aq_playbook_domain::delivery_decisions::NOT_DELIVERABLE)
        .fetch_one(&mut **tx)
        .await
        .map_err(db)?;
    if let Some(why) = blocked {
        return Err(refused(&why));
    }
    if crate::task_workspace_resume::checkpoint_required(tx, attempt).await? {
        return Err(refused("an owner checkpoint is required"));
    }
    if crate::hibernation::suspended_hold(tx, attempt)
        .await?
        .is_some()
        || aq_profiled_state::result_reads::owner_settled(tx, attempt)
            .await
            .map_err(db)?
    {
        return Err(refused("another settlement path owns the attempt"));
    }
    if d.is_some_and(|d| d.no_change) {
        crate::task_workspace_delivery::require_no_change_evidence(state, tx, r).await?;
    } else {
        check_workspace(state, tx, r).await?;
    }
    // The task's policy names the human owner as its reviewer: a supervisor
    // cannot give that approval, the owner's own decision is it.
    if supervisor && r.outcome.review == aq_admission::outcome::ReviewRequirement::HumanOwner {
        return Err(refused(
            "the task requires the owner's approval; ask the owner to decide",
        ));
    }
    aq_delivery::retained_publication::lock_publication(tx, report)
        .await
        .map_err(db)?;
    if let Some(operation) =
        aq_delivery::retained_publication::in_flight_operation(tx, report, None)
            .await
            .map_err(db)?
    {
        return Err(refused(&format!("{PUBLICATION_IN_FLIGHT}: {operation}")));
    }
    let publishing: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM profiled_delivery_evidence WHERE attempt_id=$1
         AND state='indeterminate' AND evidence->>'phase'='publishing')",
    )
    .bind(attempt)
    .fetch_one(&mut **tx)
    .await
    .map_err(db)?;
    if publishing {
        return Err(refused(PUBLICATION_IN_FLIGHT));
    }
    Ok(())
}

/// The protected main the decision is judged on, read under its locks.
async fn freeze(
    state: &AppState,
    tx: &mut Transaction<'_, Postgres>,
    r: &results::RecordedResult,
) -> Result<Frozen> {
    let scope = super::super::publication::ancestry::delivery_scope_locked(state, tx, r).await?;
    let project = crate::project_bindings::current_locked(tx, scope.project_id).await?;
    main_sync::lock_scope(tx, &scope)
        .await
        .map_err(|_| unavailable())?;
    let main = main_sync::latest(&mut **tx, &scope)
        .await
        .map_err(|_| unavailable())?
        .ok_or_else(|| refused("protected main has not been synced"))?;
    Ok(Frozen {
        main,
        project_revision: project.revision,
    })
}

/// Verify required CI through the bound repository's evidence provider.
/// The reviewer's task-specific commands and criterion attestations are kept alongside it.
async fn verify_ci(state: &AppState, frozen: &Frozen) -> Result<Value> {
    let main = &frozen.main;
    let target = onboarded_target(&state.store.pool, main.project_id, frozen.git())
        .await
        .map_err(db)?;
    if let Some(target) = target {
        if main.reference != format!("refs/heads/{}", target.default_branch) {
            return Err(refused(
                "the synced ref is not the protected default branch",
            ));
        }
        let github = state
            .config
            .delivery
            .as_ref()
            .and_then(|d| d.github.as_ref());
        let forge = GitHubApp::from_config(github).map_err(|_| unavailable())?;
        let checks = aq_delivery::reviewed_revision::protected_checks(&forge, &target, &main.head)
            .await
            .map_err(ci_error)?;
        return Ok(json!({"kind":"github_required_checks","checks":checks}));
    }
    let watcher = state
        .config
        .host_ci
        .get(&main.project_id)
        .ok_or_else(|| refused("no required CI evidence provider for the bound repository"))?;
    let socket = &state
        .source_retention
        .as_ref()
        .ok_or_else(unavailable)?
        .config
        .git_socket;
    let repo = Repository {
        id: main.repository_id,
        generation: main.binding_generation,
    };
    let commit = aq_delivery::offer_source::read(
        socket,
        repo,
        "inspect",
        json!({"oid":{"algorithm":"sha1","hex":main.head}}),
    )
    .await
    .map_err(|_| unavailable())?;
    if !commit_matches(&commit, &main.head) {
        return Err(refused("the synced CI commit tree is unavailable"));
    }
    let tree = commit["tree"]["hex"].as_str().ok_or_else(unavailable)?;
    let receipt = watcher
        .observe(main, tree, now(state)?)
        .await
        .map_err(ci_error)?;
    Ok(json!({"kind":"host_ci","receipt":receipt}))
}

fn ci_error(error: aq_delivery::DeliveryError) -> AppError {
    match error {
        aq_delivery::DeliveryError::InvalidInput(reason) => refused(reason),
        _ => AppError::UpdatesUnavailable("required CI evidence is unavailable".into()),
    }
}

/// A decision already recorded for this report: the same request replays it,
/// any other request is refused.
async fn prior(tx: &mut PgConnection, report: Uuid, request: &str) -> Result<Option<Value>> {
    let receipt = recorded(tx, report).await?;
    if receipt
        .as_ref()
        .is_some_and(|r| r["request_digest"] != request)
    {
        return Err(refused("a different decision was already recorded"));
    }
    Ok(receipt)
}

fn validate_acceptance(criteria: &[Criterion], d: &Decision) -> Result<()> {
    if criteria.len() != d.acceptance.len()
        || !criteria.iter().all(|c| {
            d.acceptance
                .get(c.id.as_str())
                .is_some_and(|e| has_evidence(e))
        })
    {
        return Err(refused(
            "evidence is required for exactly each pinned acceptance criterion",
        ));
    }
    Ok(())
}

/// The task revision and criteria an independent decision is judged at.
/// `repin` is set when the task's content changed since the attempt was
/// pinned: the decision must then judge the current criteria and say why
/// (`repin_reason`), and the completion expects exactly that revision.
struct Judged {
    revision: TaskRevision,
    criteria: Vec<Criterion>,
    repin: Option<Value>,
}

const REPIN_ROUTE: &str = "read result.delivery.independent.show again, judge each current acceptance criterion and accept with its task_version and a repin_reason";

/// Observe the task outside all locks. A metadata-only edit rebases on the
/// current version as before. A content edit of the same active task is an
/// explicit re-pin at the current version, never a dead end.
async fn observe_judged(state: &AppState, r: &results::RecordedResult) -> Result<Judged> {
    let runtime = state.agent_access.as_deref().ok_or_else(unavailable)?;
    let pinned = &r.spec.task;
    let current = runtime
        .scheduling_context_latest(pinned, state)
        .await
        .map_err(|_| unavailable())?;
    let unchanged = |revision: TaskRevision| Judged {
        revision,
        criteria: r.outcome.acceptance_criteria.clone(),
        repin: None,
    };
    if current.revision == *pinned {
        return Ok(unchanged(current.revision));
    }
    let mut tx = state.store.pool.begin().await.map_err(db)?;
    let original = rebase::retained_context(&mut tx, r).await;
    tx.rollback().await.map_err(db)?;
    if let Some(revision) = original
        .and_then(|original| aq_profiled_state::task_content::rebased(pinned, &original, &current))
    {
        return Ok(unchanged(revision));
    }
    let now = &current.revision;
    let node = &current.context["node"];
    if (now.workspace_id, now.task_id) != (pinned.workspace_id, pinned.task_id)
        || now.version <= pinned.version
        || now.content_revision < pinned.content_revision
        || current.truncated
        || current.context["truncated"] != false
        || node["version"] != json!(now.version)
        || node["content_revision"] != json!(now.content_revision)
    {
        return Err(refused(
            "the task's pinned acceptance basis changed and its current revision cannot be read completely; retry result.delivery.independent.show",
        ));
    }
    let criteria = crate::profiled_execution::producer::task_criteria(node).map_err(|why| {
        refused(&format!(
            "the task's pinned acceptance basis changed and its current criteria are unusable ({why}); edit the task's acceptance criteria"
        ))
    })?;
    let repin = json!({"kind":"repinned_to_current_task_version",
        "pinned_task":pinned,"task":now,
        "pinned_acceptance_criteria":r.outcome.acceptance_criteria,
        "acceptance_criteria":criteria,
        "action":REPIN_ROUTE});
    Ok(Judged {
        revision: now.clone(),
        criteria,
        repin: Some(repin),
    })
}

/// The decision names the judged basis: a re-pin needs its reason, an
/// unchanged basis refuses one, and the task version is the judged one.
fn check_judged(judged: &Judged, d: &Decision) -> Result<()> {
    match (&judged.repin, &d.repin_reason) {
        (Some(repin), None) => {
            return Err(refused(&format!(
                "the task's pinned acceptance basis changed (version {} to {}); {REPIN_ROUTE}",
                repin["pinned_task"]["version"], judged.revision.version
            )));
        }
        (None, Some(_)) => {
            return Err(AppError::BadRequest(
                "repin_reason applies only when result.delivery.independent.show reports a changed acceptance basis; omit it".into(),
            ));
        }
        _ => {}
    }
    if judged.revision.version != d.task_version {
        return Err(refused(&format!(
            "task_version {} is not the task's current version {}; read result.delivery.independent.show again",
            d.task_version, judged.revision.version
        )));
    }
    validate_acceptance(&judged.criteria, d)
}

async fn fence_actor(
    state: &AppState,
    tx: &mut Transaction<'_, Postgres>,
    actor: &super::super::actor::ActorPin,
) -> Result<()> {
    actor
        .fence_delegation(tx, (state.clock)().timestamp_millis())
        .await
}

/// `result.delivery.independent.show`: the recorded decision and its
/// settlement, or what a decision must name now. Writes nothing.
pub(crate) async fn show(state: &AppState, s: &Subject<'_>, supervisor: bool) -> Result<Value> {
    let mut tx = begin_waiting(state).await?;
    let r = results::load_locked(state, &mut tx, s.report).await?;
    if r.spec.lifecycle.project_id != s.project {
        return Err(refused("the report is not a result of this project"));
    }
    if let Some(receipt) = recorded(&mut tx, s.report).await? {
        let settled = settlement(&mut tx, s.report).await?;
        tx.commit().await.map_err(db)?;
        return Ok(json!({"receipt":receipt,"settlement":settled}));
    }
    aq_profiled_state::result_reads::lock_settlement(&mut tx, s.report)
        .await
        .map_err(db)?;
    eligible_locked(state, &mut tx, &r, s, None, supervisor).await?;
    let frozen = freeze(state, &mut tx, &r).await?;
    let no_change = crate::task_workspace_delivery::no_change_evidence(state, &mut tx, &r).await?;
    let quiescent = refresh_stopped_facts_locked(state, &mut tx, &r)
        .await?
        .effects_quiescent;
    // Read-only: an effect reconciliation is kept only by the decision.
    tx.rollback().await.map_err(db)?;
    let judged = observe_judged(state, &r).await?;
    let b = &r.report.binding;
    let mut shown = json!({"basis":{
        "project_id":s.project,"report_id":s.report,"revision":s.revision,
        "repository_id":frozen.main.repository_id,"binding_generation":frozen.main.binding_generation,
        "attempt_id":b.attempt_id,"assignment_generation":b.assignment_generation,
        "task_id":r.spec.task.task_id,"task_version":judged.revision.version,
        "original_outcome":r.report.outcome,"source_receipt_ids":r.report.source_receipt_ids,
        "reference":frozen.main.reference,"published_head":frozen.main.head,
        "effects_quiescent":quiescent,"review_requirement":r.outcome.review,
        "acceptance_criteria":judged.criteria,
    }});
    if let Some(evidence) = no_change {
        shown["basis"]["no_change"] = evidence;
    }
    if let Some(repin) = judged.repin {
        shown["basis"]["acceptance_basis"] = repin;
    }
    Ok(shown)
}

/// `result.delivery.independent.accept`: verify, record the decision and the
/// prepared completion together, and send the completion once.
pub(crate) async fn accept(
    state: &AppState,
    actor: &super::super::actor::ActorPin,
    s: &Subject<'_>,
    d: &Decision,
    reviewer: &Value,
    supervisor: bool,
) -> Result<Value> {
    d.validate()?;
    let request = digest(
        &json!({"subject":{"project_id":s.project,"report_id":s.report,
        "revision":s.revision},"reviewer":reviewer,"decision":d}),
    )?;
    // A replay returns its receipt before any Git or Graph read.
    let mut tx = begin_waiting(state).await?;
    let r = results::load_locked(state, &mut tx, s.report).await?;
    aq_profiled_state::result_reads::lock_settlement(&mut tx, s.report)
        .await
        .map_err(db)?;
    if let Some(receipt) = prior(&mut tx, s.report, &request).await? {
        fence_actor(state, &mut tx, actor).await?;
        tx.commit().await.map_err(db)?;
        return replay(state, s.report, receipt).await;
    }
    eligible_locked(state, &mut tx, &r, s, Some(d), supervisor).await?;
    let frozen = freeze(state, &mut tx, &r).await?;
    let no_change = if d.no_change {
        Some(crate::task_workspace_delivery::require_no_change_evidence(state, &mut tx, &r).await?)
    } else {
        None
    };
    tx.rollback().await.map_err(db)?;
    if frozen.main.head != d.published_head {
        return Err(refused(&format!(
            "published_head {} is not the latest synced main {}; attest CI on the latest synced main",
            d.published_head, frozen.main.head
        )));
    }
    // Git and Graph reads hold no lock.
    let range = (
        d.delivered_base.as_str(),
        d.delivered_head.as_str(),
        d.published_head.as_str(),
    );
    let change = if let Some(evidence) = &no_change {
        evidence.clone()
    } else {
        super::super::publication::ancestry::verify_delivered_change(
            state,
            &frozen.git(),
            range,
            &d.reviewed_paths,
        )
        .await?
        .map_err(|(reason, detail)| refused(&format!("{reason}: {detail}")))?
    };
    let judged = observe_judged(state, &r).await?;
    check_judged(&judged, d)?;
    let observed = judged.revision.clone();
    let required_ci = verify_ci(state, &frozen).await?;

    let mut tx = begin_waiting(state).await?;
    let r = results::load_locked(state, &mut tx, s.report).await?;
    aq_profiled_state::result_reads::lock_settlement(&mut tx, s.report)
        .await
        .map_err(db)?;
    if let Some(receipt) = prior(&mut tx, s.report, &request).await? {
        fence_actor(state, &mut tx, actor).await?;
        tx.commit().await.map_err(db)?;
        return replay(state, s.report, receipt).await;
    }
    let previous = graph_completion::lock_row(&mut tx, s.report)
        .await
        .map_err(db)?
        .map(|row| row.get::<Value, _>("evidence"));
    eligible_locked(state, &mut tx, &r, s, Some(d), supervisor).await?;
    if !frozen.same_basis(freeze(state, &mut tx, &r).await?) {
        return Err(refused(
            "the delivery target, project binding or synced main changed",
        ));
    }
    if d.no_change
        && crate::task_workspace_delivery::no_change_evidence(state, &mut tx, &r).await?
            != no_change
    {
        return Err(refused("the no-change workspace evidence changed"));
    }
    fence_actor(state, &mut tx, actor).await?;
    // Reconcile the attempt's outstanding effects and retain its source. The
    // progress is kept even when the decision must wait for the rest.
    let mut facts = refresh_stopped_facts_locked(state, &mut tx, &r).await?;
    let attempt = r.report.binding.attempt_id;
    let mut hot = lock_hot_state(&mut tx, attempt).await.map_err(db)?;
    let mut checkout = None;
    // Only after independent acceptance, with the exact main and every
    // authority fence locked. The proof and decision commit together.
    if !facts.source_retained
        && facts.effects_quiescent
        && let Some(runtime) = &state.source_retention
        && let Some(proof) = aq_delivery::git_grant::prepared::retained_checkout(
            &mut tx,
            &runtime.config.git_socket,
            r.spec.task.task_id,
            &r.report,
            &frozen.main,
            &d.delivered_head,
        )
        .await
        .map_err(db)?
    {
        hot.retention = Retention::Retained {
            receipt: reference(format!("aq.retained-checkout/{}", s.report), &proof)?,
        };
        facts = save_facts(&mut tx, &r, &hot, true).await?;
        checkout = Some(proof);
    }
    if let Some(why) = missing_facts(facts) {
        tx.commit().await.map_err(db)?;
        return Err(refused(why));
    }
    let delivery_hold: Option<Value> =
        sqlx::query_scalar("SELECT to_jsonb(d) FROM delivery_decisions d WHERE result_id=$1")
            .bind(s.report)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db)?;
    let task = rebase::expected_for(&r, &observed).clone();
    let time = now(state)?;
    let mut receipt = json!({"kind":KIND,"operation_id":d.operation_id,"reviewer":reviewer,
        "request_digest":request,"reason":d.reason,
        "identity":{"project_id":s.project,"report_id":s.report,"revision":s.revision,
            "repository_id":frozen.main.repository_id,"binding_generation":frozen.main.binding_generation,
            "task_id":r.spec.task.task_id,"attempt_id":attempt,
            "assignment_generation":r.report.binding.assignment_generation},
        "attempt_disposition":if d.no_change { "accepted_no_change" } else { DISPOSITION },
        "original":{"outcome":r.report.outcome,"report":r.receipt_artifact,
            "source_receipt_ids":r.report.source_receipt_ids,"stop":hot.stop,
            "retention":hot.retention,"effects":hot.effects},
        "task":{"observed":observed,"expected":task},
        "provenance":{"reference":frozen.main.reference,"published_head":d.published_head,
            "main_retention_handle":frozen.main.retention_handle,
            "project_revision":frozen.project_revision,
            "delivered_base":d.delivered_base,"delivered_head":d.delivered_head,"change":change,
            "required_ci":required_ci},
        "commands":d.commands,"acceptance":d.acceptance,
        "previous_settlement":previous,"previous_delivery_decision":delivery_hold,
        "recorded_at_ms":time});
    if let Some(proof) = checkout {
        receipt["original"]["retained_checkout"] = proof;
    }
    if let (Some(mut repin), Some(why)) = (judged.repin, &d.repin_reason) {
        repin["reason"] = json!(why);
        repin
            .as_object_mut()
            .ok_or(AppError::Internal)?
            .remove("action");
        receipt["task"]["acceptance_basis"] = repin;
    }
    let inserted = sqlx::query(
        "INSERT INTO independent_delivery_decisions(report_id,attempt_id,task_id,operation_id,
            repository_id,binding_generation,delivered_head,published_head,request_digest,receipt,recorded_at_ms)
         VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11) ON CONFLICT DO NOTHING",
    )
    .bind(s.report)
    .bind(attempt)
    .bind(r.spec.task.task_id)
    .bind(d.operation_id)
    .bind(frozen.main.repository_id)
    .bind(i64::try_from(frozen.main.binding_generation).map_err(|_| AppError::Internal)?)
    .bind(&d.delivered_head)
    .bind(&d.published_head)
    .bind(&request)
    .bind(&receipt)
    .bind(time)
    .execute(&mut *tx)
    .await
    .map_err(db)?
    .rows_affected();
    if inserted != 1 {
        return Err(refused("operation ID already used"));
    }
    let mut evidence = json!({"policy_actor": ACTOR, "decided_by": DECIDED_BY,
        "decision": DECIDED_BY, "independent_delivery": d.operation_id,
        "report": r.receipt_artifact});
    if d.no_change {
        evidence["no_change"] = json!(true);
    }
    if task != r.spec.task {
        evidence["expected_task"] = json!(task);
    }
    let row = prepare_locked(state, &mut tx, &r, &task, evidence, time, DECIDED_BY).await?;
    let settled = dispatch(state, tx, &row, &r).await?;
    Ok(json!({"receipt":receipt,"settlement":settled}))
}

/// With the validated Graph receipt ([`confirm_dispatch_locked`]): the
/// result's delivery hold ends as completed.
pub(super) async fn confirmed_locked(
    tx: &mut Transaction<'_, Postgres>,
    report: Uuid,
    time: i64,
) -> Result<()> {
    use aq_playbook_domain::delivery_decisions::{self, Decision};
    let task: Uuid =
        sqlx::query_scalar("SELECT task_id FROM independent_delivery_decisions WHERE report_id=$1")
            .bind(report)
            .fetch_one(&mut **tx)
            .await
            .map_err(db)?;
    delivery_decisions::record(
        tx,
        &Decision {
            task,
            result: report,
            decision: "completed",
            reason: None,
            detail: None,
            update_from_main: None,
        },
        time,
    )
    .await
    .map_err(|_| unavailable())?;
    Ok(())
}

async fn replay(state: &AppState, report: Uuid, receipt: Value) -> Result<Value> {
    let settled = Box::pin(drive(state, report)).await?;
    Ok(json!({"receipt":receipt,"settlement":settled}))
}

/// Drive the recorded decision's frozen completion: a possibly dispatched one
/// replays the same payload, a prepared one is sent once its fences still
/// hold, and a final one is answered as it is.
pub(crate) async fn drive(state: &AppState, report: Uuid) -> Result<AutoSettlement> {
    let mut tx = begin_waiting(state).await?;
    let r = results::load_locked(state, &mut tx, report).await?;
    aq_profiled_state::result_reads::lock_settlement(&mut tx, report)
        .await
        .map_err(db)?;
    let row = graph_completion::lock_row(&mut tx, report)
        .await
        .map_err(db)?
        .ok_or_else(unavailable)?;
    let s = status(&row)?;
    if s.evidence.get("independent_delivery").is_none() {
        return Err(conflict());
    }
    match s.disposition {
        AutoDisposition::Possible => dispatch(state, tx, &row, &r).await,
        AutoDisposition::Prepared => {
            send_fences(state, &mut tx, &r).await?;
            dispatch(state, tx, &row, &r).await
        }
        _ => {
            tx.commit().await.map_err(db)?;
            Ok(s)
        }
    }
}

async fn check_workspace(
    state: &AppState,
    tx: &mut Transaction<'_, Postgres>,
    r: &results::RecordedResult,
) -> Result<()> {
    // A read-only checkout isn't another delivery. Validate every changed
    // target, including Home, under the normal workspace locks.
    if crate::task_workspace_delivery::no_change_evidence(state, tx, r)
        .await?
        .is_none()
        && !crate::task_workspace_delivery::gate(state, tx, r, false).await?
    {
        return Err(refused(
            crate::task_workspace_delivery::TARGET_ACCEPTANCE_REQUIRED,
        ));
    }
    Ok(())
}

/// Fence a send after restart or after Graph confirms the original request is absent.
pub(super) async fn send_fences(
    state: &AppState,
    tx: &mut Transaction<'_, Postgres>,
    r: &results::RecordedResult,
) -> Result<()> {
    let attempt = r.report.binding.attempt_id;
    let view =
        authority::load_locked(state, tx, &r.report.binding.session, Policy::IdentityOnly).await?;
    let gated: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM task_holds_current WHERE task_id=$2)
             OR EXISTS(SELECT 1 FROM question_decisions WHERE attempt_id=$1 AND state='pending')
             OR EXISTS(SELECT 1 FROM review_subjects s JOIN human_decision_requests d USING(subject_digest)
                       WHERE s.report_id=$3 AND d.state='pending')
             OR EXISTS(SELECT 1 FROM owner_task_retry_intents i JOIN dashboard_operations d USING(operation_id)
                       WHERE i.predecessor=$1 AND i.released_at IS NULL AND d.disposition IN ('pending','unknown'))",
    )
    .bind(attempt)
    .bind(r.spec.task.task_id)
    .bind(r.report.report_id)
    .fetch_one(&mut **tx)
    .await
    .map_err(db)?;
    if !view.holds_task || !view.stopped {
        return Err(refused("the attempt no longer holds its task"));
    }
    if gated || crate::task_workspace_resume::checkpoint_required(tx, attempt).await? {
        return Err(refused("an owner decision is pending"));
    }
    check_workspace(state, tx, r).await?;
    let receipt = recorded(tx, r.report.report_id)
        .await?
        .ok_or_else(unavailable)?;
    if receipt["attempt_disposition"] == "accepted_no_change"
        && crate::task_workspace_delivery::no_change_evidence(state, tx, r)
            .await?
            .as_ref()
            != Some(&receipt["provenance"]["change"])
    {
        return Err(refused("the no-change workspace evidence changed"));
    }
    let frozen = freeze(state, tx, r).await?;
    if receipt["provenance"]["published_head"] != frozen.main.head
        || receipt["provenance"]["reference"] != frozen.main.reference
        || receipt["provenance"]["project_revision"] != frozen.project_revision
    {
        return Err(refused(
            "the synced main or project binding changed before dispatch",
        ));
    }
    if let Some(why) = missing_facts(refresh_stopped_facts_locked(state, tx, r).await?) {
        return Err(refused(why));
    }
    Ok(())
}

fn missing_facts(facts: ReplacementFacts) -> Option<&'static str> {
    if !facts.effects_quiescent {
        Some("effects_unknown: the attempt's effects are not reconciled yet")
    } else if !facts.source_retained {
        Some("source_not_retained: the attempt's source retention is unconfirmed")
    } else {
        None
    }
}
