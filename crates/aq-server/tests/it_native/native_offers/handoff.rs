//! Spec 0007 S7 end to end (live acceptance D5, review I8): a predecessor that
//! was handed off with a recorded result and a retained checkpoint; the next
//! poll offers its successor from the handoff commit, and the successor is
//! accepted and granted. The actual mounted poll, export, publication and
//! grant owners run; aq-git and the host are the synthetic native peers.
use crate::common::{
    native_offer::{self, Case, HANDOFF_CANDIDATE},
    native_started,
};
use aq_admission::{
    Label,
    control::{ControlReply, InitialGrantDelivery, decode_reply},
    startup::NativeOffer,
    transport::{Feature, ProcessOutcome, ResultReport, StopReason},
};
use aq_server::{
    execution::{
        authority::hot::HotState,
        profiled::{Effects, Retention},
    },
    profiled_execution::{
        handoff, initial_grant, registration,
        replacement::{self, Assessment},
        results, started, stopped,
    },
    worker_api::{self, AuthenticatedNode},
};
use serde_json::{Value, json};
use uuid::Uuid;

#[path = "handoff/workspace_requests.rs"]
mod workspace_requests;

async fn auth(c: &Case) -> AuthenticatedNode {
    let mut headers = axum::http::HeaderMap::new();
    let bearer = format!("Bearer {}", c.env.env.credential);
    headers.insert("authorization", bearer.parse().unwrap());
    worker_api::authenticate_context(&c.env.env.state, &headers)
        .await
        .unwrap()
}
pub(super) async fn granted(c: &mut Case, offer: &NativeOffer) -> InitialGrantDelivery {
    let (_, _, request, _) = native_offer::prepare_request(c, offer).await;
    let auth = auth(c).await;
    initial_grant::prepare(&c.env.env.state, &auth, &request, Uuid::new_v4())
        .await
        .unwrap()
}
pub(super) fn sole_offer(body: &Value) -> NativeOffer {
    let ControlReply::Poll(mut page) = decode_reply(&serde_json::to_vec(body).unwrap()).unwrap()
    else {
        panic!("{body}")
    };
    assert_eq!(page.offers.len(), 1, "{body}");
    page.offers.remove(0)
}

/// Start the predecessor and save its result from a known stopped owner.
/// A workspace request can exist before a natural success reaches AQ.
async fn run_and_hand_off(
    c: &Case,
    grant: &InitialGrantDelivery,
    checkpoint: &str,
    expanded: bool,
) {
    let completion = if expanded {
        Completion::WorkspaceExpansion
    } else {
        Completion::Handoff
    };
    record_stopped_result(c, grant, checkpoint, completion).await;
    let state = &c.env.env.state;
    let task = c.env.lineage.task_id;
    let now = (state.clock)().timestamp_millis() as u64;
    let assessed = replacement::assess_task(state, task, now).await.unwrap();
    let Assessment::Replace(r) = assessed else {
        panic!("the handed-off attempt is replaceable: {assessed:?}");
    };
    assert_eq!(
        r.exempt_attempts, r.attempts_started,
        "handoffs are not charged"
    );
    replacement::release(state, task, &r).await.unwrap();
}

/// A completed retained result whose local publication lost a sibling race.
pub(super) async fn unpublished(c: &mut Case, offer: &NativeOffer, checkpoint: &str) -> Uuid {
    let grant = granted(c, offer).await;
    record_stopped_result(c, &grant, checkpoint, Completion::Unpublished).await
}

pub(super) async fn failed_with_push(c: &mut Case, offer: &NativeOffer, checkpoint: &str) -> Uuid {
    let grant = granted(c, offer).await;
    record_stopped_result(
        c,
        &grant,
        checkpoint,
        Completion::Pushed(ProcessOutcome::Failed),
    )
    .await
}

pub(super) enum Completion {
    Handoff,
    WorkspaceExpansion,
    Unpublished,
    Retained { handle: Uuid, conflict: bool },
    Pushed(ProcessOutcome),
}

pub(super) async fn start(
    c: &Case,
    grant: &InitialGrantDelivery,
) -> aq_admission::started::Request {
    let state = &c.env.env.state;
    let auth = auth(c).await;
    let g = &grant.original;
    let mut start: aq_admission::started::Request = serde_json::from_str(include_str!(
        "../../../../aq-admission/artifacts/started.fixture.json"
    ))
    .unwrap();
    let runtime = &state
        .config
        .profiled_execution
        .as_ref()
        .unwrap()
        .qualified_runtimes[0];
    start.operation_id = Uuid::new_v4();
    start.binding = g.grant.binding.clone();
    start.grant_id = g.grant.grant_id;
    (start.guardian_id, start.launch_id) = (g.guardian_id, g.launch_id);
    start.reservation_id = g.reservation_id;
    start.runtime = runtime.runtime.clone();
    start.qualification = runtime.qualification.clone();
    start.journal_revision = 3;
    let intent = &mut start.observation.guardian.intent;
    intent.launch_id = g.launch_id;
    intent.session = start.binding.session.clone();
    intent.manifest_digest = start.binding.launch_manifest_digest.clone();
    start.observation_digest = start.observation.digest().unwrap();
    started::record(state, &auth, &start).await.unwrap();
    start
}

pub(super) async fn record_stopped_result(
    c: &Case,
    grant: &InitialGrantDelivery,
    checkpoint: &str,
    completion: Completion,
) -> Uuid {
    let start = start(c, grant).await;
    record_result_after_start(c, &start, checkpoint, completion).await
}

pub(super) async fn record_result_after_start(
    c: &Case,
    start: &aq_admission::started::Request,
    checkpoint: &str,
    completion: Completion,
) -> Uuid {
    let expanded = matches!(completion, Completion::WorkspaceExpansion);
    let handoff = matches!(completion, Completion::Handoff);
    let pushed = matches!(completion, Completion::Pushed(_));
    let state = &c.env.env.state;
    let auth = auth(c).await;
    if expanded {
        sqlx::query("INSERT INTO task_workspace_services(home_project_id,task_id,service,requested_attempt_id) VALUES($1,$2,'postgres',$3)")
            .bind(c.env.lineage.project_id)
            .bind(c.env.lineage.task_id)
            .bind(start.binding.attempt_id)
            .execute(&c.env.env.pool).await.unwrap();
    }
    let mut stop = native_started::stop_request(start);
    stop.evidence.stop_operation_id = Uuid::new_v4();
    if !handoff {
        stop.evidence.reason = match completion {
            Completion::Pushed(ProcessOutcome::Cancelled) => StopReason::Cancellation,
            _ => StopReason::Completed,
        };
    }
    // The legacy stop and result owners need host stop evidence: the synthetic
    // host advertises it for those reports, then the registration is restored.
    let pool = &c.env.env.pool;
    let node = "SELECT state->'native' FROM execution_nodes WHERE node_id=$1";
    let native: Value = sqlx::query_scalar(node)
        .bind(c.request.identity.node_id)
        .fetch_one(pool)
        .await
        .unwrap();
    let mut stop_capable: registration::NativeRegistration =
        serde_json::from_value(native.clone()).unwrap();
    if !stop_capable
        .request
        .features
        .contains(&Feature::HostStopEvidenceV1)
    {
        stop_capable
            .request
            .features
            .push(Feature::HostStopEvidenceV1);
    }
    stop_capable.semantic_digest = registration::semantic_digest(&stop_capable.request).unwrap();
    let registered = |value: Value| async move {
        let mut tx = pool.begin().await.unwrap();
        let set =
            "UPDATE execution_nodes SET state=jsonb_set(state,'{native}',$2) WHERE node_id=$1";
        sqlx::query("SET LOCAL session_replication_role=replica")
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query(set)
            .bind(c.request.identity.node_id)
            .bind(value)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    };
    registered(json!(stop_capable)).await;
    stopped::record(state, &auth, &stop).await.unwrap();

    let binding = &start.binding;
    let aq_session_protocol::SessionIdentity::Remote { node_id, .. } = binding.session else {
        unreachable!()
    };
    let report_id = Uuid::new_v4();
    let source_receipt_ids = if pushed {
        use aq_delivery::{
            commands::{SocketGit, task_branch},
            git_grant::{self, Pushed, PushedRef},
        };
        let socket = &state.source_retention.as_ref().unwrap().config.git_socket;
        git_grant::confirm_pushed(
            pool,
            &SocketGit::new(socket),
            (node_id, binding.attempt_id, report_id),
            &Pushed::At(PushedRef {
                reference: task_branch(c.env.lineage.task_id),
                head: checkpoint.into(),
            }),
        )
        .await
        .unwrap();
        vec![]
    } else {
        vec![match completion {
            Completion::Retained { handle, .. } => {
                let admitted: Value =
                    sqlx::query_scalar("SELECT manifest FROM source_bases WHERE attempt_id=$1")
                        .bind(binding.attempt_id)
                        .fetch_one(pool)
                        .await
                        .unwrap();
                retain_checkpoint_with_handle(
                    c,
                    binding,
                    checkpoint,
                    handle,
                    admitted["source"]["base"].clone(),
                )
                .await
            }
            _ => retain_checkpoint(c, binding, checkpoint).await,
        }]
    };
    if handoff {
        sqlx::query("INSERT INTO attempt_handoffs(attempt_id,node_id,reason,requested_at) VALUES($1,$2,'owner_stop',now()) ON CONFLICT(attempt_id) DO NOTHING")
            .bind(binding.attempt_id).bind(node_id).execute(pool).await.unwrap();
    }
    let report = ResultReport {
        agent_turns: None,
        provider_limit: None,
        started_head: None,
        schema_version: 1,
        operation_id: Uuid::new_v4(),
        report_id,
        identity: c.request.identity.clone(),
        binding: binding.clone(),
        supersedes: None,
        outcome: match completion {
            Completion::Pushed(outcome) => outcome,
            Completion::Retained { conflict: true, .. } => ProcessOutcome::Failed,
            Completion::Handoff => ProcessOutcome::Failed,
            _ => ProcessOutcome::Success,
        },
        stop: stop.evidence,
        source_receipt_ids,
        pending_effect_ids: vec![],
        conclusion: Label::new(
            if matches!(
                completion,
                Completion::Unpublished
                    | Completion::Retained {
                        conflict: false,
                        ..
                    }
            ) {
                "Completed work retained after publication refusal"
            } else if matches!(completion, Completion::Retained { conflict: true, .. }) {
                "Outcome: blocked; conflict in source; original retained implementation preserved"
            } else if pushed {
                "Stopped with a partial implementation"
            } else {
                "Handoff (owner stop): step1 and step2 saved"
            },
        )
        .unwrap(),
    };
    results::record(state, &auth, &report).await.unwrap();
    if expanded {
        let (worker_outcome, disposition, reason): (String, String, String) = sqlx::query_as(
            "SELECT convert_from(r.report_bytes,'UTF8')::jsonb->>'outcome', s.disposition, s.reason
             FROM profiled_result_reports r JOIN profiled_auto_settlements s USING(report_id)
             WHERE r.report_id=$1",
        )
        .bind(report.report_id)
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(worker_outcome, "success");
        assert_eq!(disposition, "rework_required");
        assert_eq!(reason, "workspace_expansion_requested");
    }
    registered(native).await;
    if pushed {
        return report.report_id;
    }

    // Synthetic retained and quiescent owner facts; the actual stop is kept.
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    let hot: Value =
        sqlx::query_scalar("SELECT state FROM profiled_authority_hot WHERE attempt_id=$1")
            .bind(binding.attempt_id)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
    let mut hot: HotState = serde_json::from_value(hot).unwrap();
    let artifact = |id: &str| crate::common::profiled::artifact(id, id.as_bytes());
    hot.retention = Retention::Retained {
        receipt: artifact("synthetic-retained"),
    };
    hot.effects = Effects::Quiescent {
        receipt: artifact("synthetic-effects"),
    };
    sqlx::query("UPDATE profiled_authority_hot SET state=$2 WHERE attempt_id=$1")
        .bind(binding.attempt_id)
        .bind(json!(hot))
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    report.report_id
}

pub(super) async fn retain_checkpoint(
    c: &Case,
    binding: &aq_admission::LaunchBinding,
    checkpoint: &str,
) -> Uuid {
    retain_checkpoint_with_handle(
        c,
        binding,
        checkpoint,
        Uuid::new_v4(),
        json!({"algorithm":"sha1","hex":"a".repeat(40)}),
    )
    .await
}

async fn retain_checkpoint_with_handle(
    c: &Case,
    binding: &aq_admission::LaunchBinding,
    checkpoint: &str,
    handle: Uuid,
    base: Value,
) -> Uuid {
    let pool = &c.env.env.pool;
    // The worker's checkpoint transfer, centrally retained (validation only).
    let aq_session_protocol::SessionIdentity::Remote {
        node_id,
        session_id,
        ..
    } = binding.session
    else {
        unreachable!()
    };
    let (source, transfer_id, artifact_id) = (Uuid::new_v4(), Uuid::new_v4(), handle);
    let repository = c.env.frozen.project.binding.repository_id;
    let sha1 = |hex: &str| json!({"algorithm":"sha1","hex":hex});
    let manifest = json!({"transfer_id":transfer_id,"role":"checkpoint","checkpoint":sha1(checkpoint),
        "attempt":{"attempt_id":binding.attempt_id,"session_id":session_id,"generation":binding.assignment_generation},
        "resolved_spec_digest":binding.execution_spec_digest,
        "source":{"repository_id":repository,"binding_generation":1,"logical_identity":"synthetic-native-repository","base":base},
        "artifact_id":artifact_id,"manifest_digest":"a".repeat(64),"bundle_digest":null,"manifest_bytes":1,"bundle_bytes":0});
    let receipt = json!({"receipt_id":source,"transfer_id":transfer_id,"repository_id":repository,"binding_generation":1,
        "source":sha1(checkpoint),"retention_handle":artifact_id,"manifest_digest":"b".repeat(64)});
    let central = json!({"repository_id":repository,"binding_generation":1,"transfer_id":artifact_id,"retention_handle":artifact_id,
        "manifest_digest":"b".repeat(64),"source":sha1(checkpoint),"retention_state":"active","historical":false,"receiver_installation_id":Uuid::new_v4()});
    sqlx::query("INSERT INTO source_transfers(transfer_id,attempt_id,node_id,repository_id,artifact_id,import_operation_id,manifest,state,receipt,central_receipt) VALUES($1,$2,$3,$4,$5,$6,$7,'retained',$8,$9)")
        .bind(transfer_id).bind(binding.attempt_id).bind(node_id).bind(repository).bind(artifact_id).bind(source)
        .bind(manifest).bind(receipt).bind(central).execute(pool).await.unwrap();
    source
}

async fn export_of(c: &Case, attempt: Uuid) -> (Uuid, Value) {
    sqlx::query_as::<_, (Uuid, Value)>("SELECT x.operation_id,convert_from(e.request_bytes,'UTF8')::jsonb FROM profiled_launch_source_exports x JOIN profiled_source_exports e USING(operation_id) WHERE x.attempt_id=$1")
        .bind(attempt).fetch_one(&c.env.env.pool).await.unwrap()
}

async fn refused_poll(c: &Case) {
    let (status, body) = native_offer::poll(c).await;
    assert_eq!(status, 200, "{body}");
    let ControlReply::Poll(page) = decode_reply(&serde_json::to_vec(&body).unwrap()).unwrap()
    else {
        panic!("{body}")
    };
    assert!(page.offers.is_empty(), "{body}");
    // A refused successor is counted when the poll's assembly ends, which on a
    // loaded runner is after the poll has answered the empty page; until then
    // a further poll counts nothing.
    native_offer::assembled(c).await;
}

async fn handed_off() -> (Case, Uuid) {
    let (mut c, first) = native_offer::published().await;
    let grant = granted(&mut c, &first).await;
    run_and_hand_off(&c, &grant, &"5".repeat(40), false).await;
    (c, first.offered.offer.binding.attempt_id)
}

#[tokio::test]
async fn workspace_request_retains_natural_success_as_checkpoint_rework() {
    let (mut c, first) = native_offer::published().await;
    let grant = granted(&mut c, &first).await;
    // The worker submits its physical success before the machine poll has
    // delivered the workspace stop request.
    run_and_hand_off(&c, &grant, &"5".repeat(40), true).await;
}

#[tokio::test]
async fn handoff_successor_is_offered_and_granted_from_the_handoff_commit() {
    let (mut c, predecessor) = handed_off().await;

    // D5: this poll answered 409 on every retry in the live run.
    let (status, body) = native_offer::poll_offered(&c).await;
    assert_eq!(status, 200, "the handoff successor is offered: {body}");
    let successor = sole_offer(&body);
    let attempt = successor.offered.offer.binding.attempt_id;
    assert_ne!(attempt, predecessor);
    assert_eq!(
        successor.offered.offer.manifest.bindings.task_id,
        c.env.lineage.task_id
    );
    let pool = &c.env.env.pool.clone();
    let row = sqlx::query_as::<_, (Option<Uuid>, Option<String>, Option<Uuid>)>("SELECT candidate_operation_id,candidate_oid,note_comment_id FROM attempt_handoffs WHERE attempt_id=$1")
        .bind(predecessor).fetch_one(pool).await.unwrap();
    let candidate = handoff::candidate_operation(predecessor);
    assert_eq!(row.0, Some(candidate));
    assert_eq!(row.1.as_deref(), Some(HANDOFF_CANDIDATE));
    assert!(row.2.is_some(), "the handoff note is posted");
    // A fresh export of the handoff commit, held by the candidate handle.
    let (old_op, _) = export_of(&c, predecessor).await;
    let (new_op, request) = export_of(&c, attempt).await;
    assert_ne!(new_op, old_op, "never the predecessor's export");
    assert_eq!(request["base"]["hex"], HANDOFF_CANDIDATE, "{request}");
    assert_eq!(request["source_retention_handle"], json!(candidate));
    let base: Value = sqlx::query_scalar("SELECT manifest FROM source_bases WHERE attempt_id=$1")
        .bind(attempt)
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(base["source"]["base"]["hex"], HANDOFF_CANDIDATE, "{base}");

    // The next offer reuses the exact handoff export if this offer never grants.
    aq_server::profiled_execution::cancellation::cancel(
        &c.env.env.state,
        attempt,
        Uuid::new_v4(),
        "Close the ungranted handoff offer",
    )
    .await
    .unwrap();
    let (status, body) = native_offer::poll_offered(&c).await;
    assert_eq!(status, 200, "{body}");
    let successor = sole_offer(&body);
    let retry = successor.offered.offer.binding.attempt_id;
    assert_ne!(retry, attempt);
    assert_eq!(export_of(&c, retry).await.0, new_op);
    let delivery = granted(&mut c, &successor).await;
    assert_eq!(delivery.original.grant.binding.attempt_id, retry);
    let hot: Value =
        sqlx::query_scalar("SELECT state FROM profiled_authority_hot WHERE attempt_id=$1")
            .bind(retry)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(hot["status"], "granted", "{hot}");
    let comments: i64 =
        sqlx::query_scalar("SELECT count(*) FROM task_comments WHERE comment_id=$1")
            .bind(row.2)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(comments, 1, "one handoff note");
}

/// The source export guard stays exact: a successor may export only the
/// commit recorded as its predecessor's handoff candidate. A refusal skips the
/// task for this poll (Q1); it never fails the poll.
#[tokio::test]
async fn handoff_successor_cannot_export_a_commit_other_than_the_recorded_candidate() {
    let (c, predecessor) = handed_off().await;
    let pool = &c.env.env.pool;
    sqlx::query("UPDATE attempt_handoffs SET candidate_operation_id=$2,candidate_oid=$3 WHERE attempt_id=$1")
        .bind(predecessor).bind(handoff::candidate_operation(predecessor)).bind("7".repeat(40))
        .execute(pool).await.unwrap();
    let count = |sql: &'static str| async move {
        sqlx::query_scalar::<_, i64>(sql)
            .fetch_one(pool)
            .await
            .unwrap()
    };
    let exports = count("SELECT count(*) FROM profiled_source_exports").await;
    for _ in 0..2 {
        refused_poll(&c).await;
    }
    assert_eq!(
        count("SELECT count(*) FROM profiled_source_exports").await,
        exports,
        "no export of an unrecorded commit is reserved"
    );
    assert_eq!(count("SELECT count(*) FROM execution_attempts").await, 1);
}

/// #116 I1, M1: a handoff successor is exempt from the lineage budgets, so a refused one would be
/// skipped forever. Once it has been refused on every poll for `STUCK_MINUTES` and at least
/// `STUCK_SKIPS` times (and not before), the task is held visibly as `handoff_successor_stuck`:
/// recorded once, one system comment, its work view. AQ keeps trying it. Observing the task
/// closed clears the hold.
#[tokio::test]
async fn a_handoff_successor_refused_on_every_poll_is_held_once_stuck_not_before() {
    use aq_machine_control::holds;
    use std::sync::atomic::Ordering;
    let (c, predecessor) = handed_off().await;
    let pool = &c.env.env.pool;
    sqlx::query("UPDATE attempt_handoffs SET candidate_operation_id=$2,candidate_oid=$3 WHERE attempt_id=$1")
        .bind(predecessor).bind(handoff::candidate_operation(predecessor)).bind("7".repeat(40))
        .execute(pool).await.unwrap();
    let task = c.env.lineage.task_id;
    let hold_comment = Uuid::new_v5(&task, b"aq.task-hold/1/0");
    let skips = || async {
        sqlx::query_scalar::<_, i32>(
            "SELECT skips FROM successor_skips WHERE task_id=$1 AND predecessor=$2",
        )
        .bind(task)
        .bind(predecessor)
        .fetch_optional(pool)
        .await
        .unwrap()
    };
    let posted = || async {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM task_comments WHERE comment_id=$1")
            .bind(hold_comment)
            .fetch_one(pool)
            .await
            .unwrap()
    };
    // The case clock stands still: 20 skips within a moment are not stuck.
    for n in 1..=holds::STUCK_SKIPS {
        refused_poll(&c).await;
        assert_eq!(skips().await, Some(n));
        assert!(
            super::holds::hold_rows(&c, task).await.is_empty(),
            "not held after {n} skips"
        );
        assert_eq!(posted().await, 0);
    }
    // The skips began ten minutes ago (one per poll since): the next refusal holds it.
    sqlx::query(
        "UPDATE successor_skips SET first_at=first_at-interval '10 minutes' WHERE task_id=$1",
    )
    .bind(task)
    .execute(pool)
    .await
    .unwrap();
    refused_poll(&c).await;
    let readiness = super::holds::work(&c, task).await;
    assert_eq!(readiness["state"], "held", "{readiness}");
    assert_eq!(
        super::holds::held_reason(&readiness).as_deref(),
        Some("handoff_successor_stuck")
    );
    assert_eq!(
        super::holds::hold_rows(&c, task).await,
        [(
            "handoff_successor_stuck".to_owned(),
            hold_comment,
            true,
            None
        )]
    );
    // AQ keeps trying it; the hold and its one comment stay as they are.
    refused_poll(&c).await;
    assert_eq!(skips().await, Some(holds::STUCK_SKIPS + 2));
    assert_eq!(posted().await, 1);
    let comments = super::holds::system_comments(&c, task).await;
    let held: Vec<_> = comments
        .iter()
        .filter(|(id, _)| *id == hold_comment)
        .collect();
    assert_eq!(held.len(), 1, "{comments:?}");
    assert!(
        held[0]
            .1
            .contains("its handoff successor was refused on every poll for 10 minutes"),
        "{held:?}"
    );
    assert_eq!(super::holds::agree(&c, &[task]).await, 1);
    // The owner closes the task in Graph: the work view observes it and the hold clears there
    // and in the swarm read.
    c.mode.store(8, Ordering::SeqCst);
    let readiness = super::holds::work(&c, task).await;
    assert_eq!(readiness["state"], "canceled", "{readiness}");
    assert_eq!(super::holds::held_reason(&readiness), None);
    assert!(super::holds::swarm(&c).await.is_empty());
    let rows = super::holds::hold_rows(&c, task).await;
    assert_eq!(rows[0].3.as_deref(), Some("task_closed"), "{rows:?}");
}

/// X7b: the successor of a handoff whose saved checkpoint is not yet confirmed is held with its
/// reason, responsible service, next action and last change in the work view. No attempt
/// starts and nothing is exported from the original base. Once the saved source is confirmed
/// the next poll starts the successor from the handoff candidate, exactly once: later polls
/// add no attempt and no second candidate operation.
#[tokio::test]
async fn a_handoff_successor_is_held_until_its_candidate_is_ready_then_starts_once() {
    let (c, predecessor) = handed_off().await;
    let pool = &c.env.env.pool;
    let task = c.env.lineage.task_id;
    let count = |sql: &'static str| async move {
        sqlx::query_scalar::<_, i64>(sql)
            .fetch_one(pool)
            .await
            .unwrap()
    };
    let transfer = |state: &'static str| async move {
        let moved = sqlx::query("UPDATE source_transfers SET state=$2 WHERE attempt_id=$1")
            .bind(predecessor)
            .bind(state)
            .execute(pool)
            .await
            .unwrap();
        assert_eq!(moved.rows_affected(), 1);
    };
    const ATTEMPTS: &str = "SELECT count(*) FROM execution_attempts";
    const EXPORTS: &str = "SELECT count(*) FROM profiled_source_exports";
    const CANDIDATES: &str =
        "SELECT count(*) FROM delivery_intents WHERE operation='candidate.create'";
    // The worker's checkpoint upload is not centrally confirmed yet.
    transfer("import_pending").await;
    let exports = count(EXPORTS).await;
    // Model the earlier ordering: the stop and upload are known before the
    // result head arrives. Restoring that head is the only clearing event.
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    let report: Uuid = sqlx::query_scalar(
        "DELETE FROM profiled_result_heads WHERE attempt_id=$1 RETURNING report_id",
    )
    .bind(predecessor)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    refused_poll(&c).await;
    let readiness = super::holds::work(&c, task).await;
    let missing = readiness["reasons"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["code"] == "handoff_candidate_not_ready")
        .unwrap_or_else(|| panic!("{readiness}"));
    assert_eq!(missing["reason"], "predecessor_result_missing");
    assert_eq!(missing["blocker_owner"], "aq_worker");
    assert_eq!(missing["wake_condition"], "predecessor_result_recorded");
    assert_eq!(count(ATTEMPTS).await, 1);
    assert_eq!(count(EXPORTS).await, exports);
    assert_eq!(count(CANDIDATES).await, 0);
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("INSERT INTO profiled_result_heads(attempt_id,report_id) VALUES($1,$2)")
        .bind(predecessor)
        .bind(report)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    refused_poll(&c).await;
    assert_eq!(count(ATTEMPTS).await, 1, "no attempt is spent");
    assert_eq!(
        count(EXPORTS).await,
        exports,
        "nothing from the original base"
    );
    assert_eq!(count(CANDIDATES).await, 0);
    let hold = |readiness: &Value| {
        assert_eq!(readiness["state"], "held", "{readiness}");
        (readiness["reasons"].as_array().unwrap().iter())
            .find(|r| r["code"] == "handoff_candidate_not_ready")
            .cloned()
            .unwrap_or_else(|| panic!("{readiness}"))
    };
    let held = hold(&super::holds::work(&c, task).await);
    assert_eq!(held["predecessor"], json!(predecessor), "{held}");
    assert_eq!(held["reason"], "saved_source_unconfirmed", "{held}");
    assert!(
        held["service"]
            .as_str()
            .unwrap()
            .contains("source retention"),
        "{held}"
    );
    assert!(!held["action"].as_str().unwrap().is_empty(), "{held}");
    // X7c: the hold names who clears it and the event that does.
    assert_eq!(held["blocker_owner"], "aq_worker", "{held}");
    assert_eq!(held["wake_condition"], "saved_source_retained", "{held}");
    assert_eq!(held_task(&super::holds::work(&c, task).await), None);
    let changed = held["recorded_at_ms"].as_i64().expect("the last change");
    assert!(changed > 0, "{held}");
    // Repeated reconciliation of the unchanged hold keeps it, and its last change, as it was.
    refused_poll(&c).await;
    let again = hold(&super::holds::work(&c, task).await);
    assert_eq!(again, held);
    assert_eq!(count(ATTEMPTS).await, 1);
    assert_eq!(count(EXPORTS).await, exports);

    // The saved source is confirmed: the successor starts from the candidate.
    transfer("retained").await;
    let (status, body) = native_offer::poll_offered(&c).await;
    assert_eq!(status, 200, "{body}");
    let successor = sole_offer(&body);
    let attempt = successor.offered.offer.binding.attempt_id;
    assert_ne!(attempt, predecessor);
    let (_, request) = export_of(&c, attempt).await;
    assert_eq!(request["base"]["hex"], HANDOFF_CANDIDATE, "{request}");
    assert_eq!(
        request["source_retention_handle"],
        json!(handoff::candidate_operation(predecessor))
    );
    let holds: i64 =
        sqlx::query_scalar("SELECT count(*) FROM task_offer_refusals WHERE task_id=$1")
            .bind(task)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(holds, 0, "the hold is released");
    // Later polls start nothing more for the task: at most they redeliver the
    // successor's own published offer.
    for _ in 0..2 {
        let (status, body) = native_offer::poll(&c).await;
        assert_eq!(status, 200, "{body}");
        let ControlReply::Poll(page) = decode_reply(&serde_json::to_vec(&body).unwrap()).unwrap()
        else {
            panic!("{body}")
        };
        for offer in &page.offers {
            assert_eq!(offer.offered.offer.binding.attempt_id, attempt);
        }
        native_offer::assembled(&c).await;
    }
    assert_eq!(count(ATTEMPTS).await, 2, "exactly one successor");
    assert_eq!(count(CANDIDATES).await, 1, "one candidate operation");
}

/// The `task_held` reason of a work view's readiness, if any.
fn held_task(readiness: &Value) -> Option<Value> {
    (readiness["reasons"].as_array().unwrap().iter())
        .find(|r| r["code"] == "task_held")
        .cloned()
}

/// X7c: a predecessor whose saved work can never become the candidate (here: every checkpoint
/// upload of its result was rejected) does not keep its successor waiting forever. The first
/// poll records the terminal reason with the project owner and the owner's retry as its clearing
/// event; the next poll holds the task as `handoff_saved_work_unavailable`. Nothing starts or is
/// exported meanwhile, and never from the original base. A plain retry is refused; the owner's
/// fresh retry starts the task fresh, exactly once, and both reasons clear.
#[tokio::test]
async fn a_handoff_whose_saved_work_is_gone_is_held_for_an_owner_fresh_retry() {
    use aq_machine_control::fresh::HANDOFF_HOLD;
    let (mut c, predecessor) = handed_off().await;
    let pool = c.env.env.pool.clone();
    let task = c.env.lineage.task_id;
    let count = |sql: &'static str| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, i64>(sql)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    const ATTEMPTS: &str = "SELECT count(*) FROM execution_attempts";
    const EXPORTS: &str = "SELECT count(*) FROM profiled_source_exports";
    const CANDIDATES: &str =
        "SELECT count(*) FROM delivery_intents WHERE operation='candidate.create'";
    let rejected = sqlx::query("UPDATE source_transfers SET state='rejected' WHERE attempt_id=$1")
        .bind(predecessor)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(rejected.rows_affected(), 1);
    let exports = count(EXPORTS).await;
    refused_poll(&c).await;
    let readiness = super::holds::work(&c, task).await;
    assert_eq!(readiness["state"], "held", "{readiness}");
    let held = (readiness["reasons"].as_array().unwrap().iter())
        .find(|r| r["code"] == "handoff_candidate_not_ready")
        .cloned()
        .unwrap_or_else(|| panic!("{readiness}"));
    assert_eq!(held["reason"], "saved_source_rejected", "{held}");
    assert_eq!(held["blocker_owner"], "project_owner", "{held}");
    assert_eq!(held["wake_condition"], "owner_retry_authorized", "{held}");
    assert!(
        held["action"].as_str().unwrap().contains("fresh=true"),
        "{held}"
    );
    let mut conn = pool.acquire().await.unwrap();
    assert!(
        handoff::saved_work_unavailable(&mut conn, task, predecessor)
            .await
            .unwrap()
    );
    drop(conn);

    // The next poll moves the task to the named owner hold, recorded once.
    refused_poll(&c).await;
    let readiness = super::holds::work(&c, task).await;
    assert_eq!(readiness["state"], "held", "{readiness}");
    let hold = held_task(&readiness).unwrap_or_else(|| panic!("{readiness}"));
    assert_eq!(hold["hold_reason"], HANDOFF_HOLD, "{hold}");
    assert_eq!(hold["blocker_owner"], "project_owner", "{hold}");
    assert_eq!(hold["wake_condition"], "owner_retry_authorized", "{hold}");
    assert!(
        hold["message"].as_str().unwrap().contains("fresh=true"),
        "{hold}"
    );
    let rows = super::holds::hold_rows(&c, task).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].0, HANDOFF_HOLD);
    refused_poll(&c).await;
    assert_eq!(super::holds::hold_rows(&c, task).await.len(), 1);
    assert_eq!(count(ATTEMPTS).await, 1, "no attempt is spent");
    assert_eq!(
        count(EXPORTS).await,
        exports,
        "nothing from the original base"
    );
    assert_eq!(count(CANDIDATES).await, 0);

    // A plain retry cannot release it; the owner's fresh retry does.
    super::holds::owner_actions(&mut c).await;
    let (status, body) = super::holds::retry_with(&c, Uuid::new_v4(), None, false).await;
    assert_eq!(status, 422, "{body}");
    assert_eq!(body["code"], HANDOFF_HOLD, "{body}");
    assert!(
        body["message"].as_str().unwrap().contains("fresh=true"),
        "{body}"
    );
    let (status, body) =
        super::holds::retry_with(&c, Uuid::new_v4(), Some("start over"), true).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["data"]["disposition"], "confirmed", "{body}");
    let fresh: (i64, i64) = sqlx::query_as(
        "SELECT count(*),count(*) FILTER (WHERE hold_code=$2) FROM task_fresh_starts WHERE task_id=$1",
    )
    .bind(task)
    .bind(HANDOFF_HOLD)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(fresh.0, fresh.1);
    assert!(fresh.0 > 0, "the fresh start is recorded");
    let refusals: i64 =
        sqlx::query_scalar("SELECT count(*) FROM task_offer_refusals WHERE task_id=$1")
            .bind(task)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(refusals, 0, "the handoff hold is cleared");
    let (status, body) = native_offer::poll_offered(&c).await;
    assert_eq!(status, 200, "{body}");
    let next = sole_offer(&body).offered.offer.binding.attempt_id;
    assert_ne!(next, predecessor);
    let (_, request) = export_of(&c, next).await;
    assert_ne!(request["base"]["hex"], HANDOFF_CANDIDATE, "{request}");
    assert_ne!(
        request["source_retention_handle"],
        json!(handoff::candidate_operation(predecessor))
    );
    assert_eq!(held_task(&super::holds::work(&c, task).await), None);
    assert_eq!(count(ATTEMPTS).await, 2, "exactly one fresh attempt");
    assert_eq!(count(CANDIDATES).await, 0);
}

async fn workspace_poll(c: &Case) -> Value {
    workspace_poll_with_history(c, false).await
}

pub(super) async fn workspace_poll_with_history(c: &Case, history: bool) -> Value {
    use axum::body::Body;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    let mut request = axum::http::Request::post("/v1/worker/profiled/poll")
        .header("authorization", format!("Bearer {}", c.env.env.credential))
        .header("content-type", "application/json")
        .header("AQ-Workspace-Expansion", "1");
    if history {
        request = request.header("AQ-Git-History", "1");
    }
    let response = aq_server::build_worker_router(c.env.env.state.clone())
        .oneshot(
            request
                .body(Body::from(serde_json::to_vec(&c.request).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    serde_json::from_slice::<Value>(&response.into_body().collect().await.unwrap().to_bytes())
        .unwrap()
}

#[cfg(feature = "project_environments")]
pub(super) async fn workspace_successor(
    c: &mut Case,
) -> aq_profiled_state::git_author::OfferDelivery {
    workspace_successor_with_history(c, false).await
}

#[cfg(feature = "project_environments")]
pub(super) async fn workspace_successor_with_history(
    c: &mut Case,
    history: bool,
) -> aq_profiled_state::git_author::OfferDelivery {
    c.request.operation_id = Uuid::new_v4();
    let mut reasons = aq_server::test_support::scheduling_reasons(&mut c.env.env.state);
    for _ in 0..5 {
        let body = workspace_poll_with_history(c, history).await;
        let decoded = aq_profiled_state::git_author::decode_poll_reply(
            &serde_json::to_vec(&body).unwrap(),
            &c.request,
        )
        .unwrap();
        if let [offer] = decoded.offers.as_slice() {
            return offer.clone();
        }
        assert!(decoded.offers.is_empty(), "{body}");
        native_offer::assembled(c).await;
    }
    let work = super::holds::full_work(c, c.env.lineage.task_id).await;
    panic!(
        "no workspace successor: {work}; poll reasons: {:?}",
        reasons()
    );
}

/// Workspace-capable polls that offer nothing; the task's work read then
/// holds it with `code`, whose reason is returned.
#[cfg(feature = "project_environments")]
pub(super) async fn workspace_refused(c: &mut Case, code: &str) -> Value {
    for _ in 0..5 {
        c.request.operation_id = Uuid::new_v4();
        let body = workspace_poll(c).await;
        let decoded = aq_profiled_state::git_author::decode_poll_reply(
            &serde_json::to_vec(&body).unwrap(),
            &c.request,
        )
        .unwrap();
        assert!(decoded.offers.is_empty(), "{body}");
        native_offer::assembled(c).await;
        let work = super::holds::full_work(c, c.env.lineage.task_id).await;
        let reasons = work["readiness"]["reasons"].as_array().cloned();
        if let Some(reason) = reasons.into_iter().flatten().find(|r| r["code"] == code) {
            return reason;
        }
    }
    let work = super::holds::full_work(c, c.env.lineage.task_id).await;
    panic!("no {code} hold: {work}");
}

/// The sealed workspace plan the node reads for `attempt`.
#[cfg(feature = "project_environments")]
pub(super) async fn workspace_plan(c: &Case, attempt: Uuid) -> Value {
    let path = format!("/v1/git/grants/{attempt}/workspaces");
    let credential = &c.env.env.credential;
    let (status, plan) = workspace_requests::call(c, &path, credential, None).await;
    assert_eq!(status, 200, "{plan}");
    plan
}

#[cfg(feature = "project_environments")]
#[tokio::test]
async fn workspace_service_waits_for_a_provider_then_resumes_under_the_same_pinned_role() {
    use super::environments::{TEMPLATE, definition_of, on_web, ready, republish};
    use crate::common::roles;
    use aq_profiles::roles::Kind;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    let mut c = native_offer::setup().await;
    on_web(&mut c).await;
    // Keep the original job's profile pin even though the project permits an
    // additional environment and the node can launch either image.
    roles::save(
        &c.env.env.pool,
        c.env.actor,
        Kind::Execution,
        "sandbox",
        &roles::execution(8192),
    )
    .await;
    sqlx::query("UPDATE environment_versions SET provides=$1 WHERE environment_id='example.web'")
        .bind(json!(["postgres"]))
        .execute(&c.env.env.pool)
        .await
        .unwrap();
    ready(&c, json!([])).await;
    republish(&c).await;

    let (status, body) = native_offer::poll_offered(&c).await;
    assert_eq!(status, 200, "{body}");
    let first = sole_offer(&body);
    assert_eq!(
        first.offered.offer.manifest.harness.environment.id.as_str(),
        roles::ENVIRONMENT
    );
    let first_grant = granted(&mut c, &first).await;
    // An earlier agent requested postgres; the provider is now absent. The
    // successor is not offered without it: it waits for a node that runs the
    // providing environment.
    run_and_hand_off(&c, &first_grant, &"5".repeat(40), true).await;
    let reason = workspace_refused(&mut c, "no_node_has_environment").await;
    assert_eq!(reason["environment"], "example.web", "{reason}");
    let work = super::holds::full_work(&c, c.env.lineage.task_id).await;
    assert_eq!(
        work["workspace_services"]["unavailable"],
        json!(["postgres"]),
        "{work}"
    );
    assert!(
        work["workspace_services"]["message"]
            .as_str()
            .unwrap()
            .contains("no live worker")
    );
    // Advertise the provider. The stored request is applied without a new
    // agent request.
    ready(&c, json!([TEMPLATE])).await;
    republish(&c).await;

    let successor = workspace_successor(&mut c).await;
    assert!(successor.workspace_required);
    let successor = successor.native;
    assert_eq!(
        successor.offered.offer.manifest.harness.environment,
        definition_of(&c).await
    );
    assert_eq!(
        successor.offered.offer.manifest.bindings.task_id,
        first.offered.offer.manifest.bindings.task_id
    );
    assert_eq!(
        successor.offered.offer.manifest.agent_profile,
        first.offered.offer.manifest.agent_profile
    );
    assert_eq!(
        successor.offered.offer.manifest.execution_profile,
        first.offered.offer.manifest.execution_profile
    );
    let attempt = successor.offered.offer.binding.attempt_id;
    assert_ne!(attempt, first.offered.offer.binding.attempt_id);
    let scope: Value =
        sqlx::query_scalar("SELECT scope FROM task_workspace_offer_fences WHERE attempt_id=$1")
            .bind(attempt)
            .fetch_one(&c.env.env.pool)
            .await
            .unwrap();
    assert_eq!(scope["services"], json!(["postgres"]));
    assert_eq!(
        workspace_plan(&c, attempt).await["services"],
        json!([{"service":"postgres"}])
    );
    let (_, source) = export_of(&c, attempt).await;
    assert_eq!(source["base"]["hex"], HANDOFF_CANDIDATE);

    let (_, plan, request, _) = native_offer::prepare_request(&mut c, &successor).await;
    let nonce = Uuid::new_v4();
    let response = aq_server::build_worker_router(c.env.env.state.clone())
        .oneshot(
            axum::http::Request::post("/v1/worker/profiled/prepare")
                .header("authorization", format!("Bearer {}", c.env.env.credential))
                .header("content-type", "application/json")
                .header("aq-delivery-nonce", nonce.to_string())
                .body(axum::body::Body::from(
                    serde_json::to_vec(&request).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&bytes));
    let ControlReply::InitialGrant(delivery) = decode_reply(&bytes).unwrap() else {
        panic!("expected initial grant");
    };
    delivery
        .validate_for(&request, &plan, &successor, nonce)
        .unwrap();
    assert_eq!(delivery.original.grant.binding.attempt_id, attempt);
    start(&c, &delivery).await;
}

/// Tasks e720 and e734: a task whose workspace requests postgres is sealed
/// with `workspace_required` and the service in its plan, and is offered only
/// to a node that lists the exact environment definition (digest included)
/// that provides postgres. A node still listing an older version of the
/// environment, which does not provide it, is no such node: the task waits
/// with `no_node_has_environment` instead of running without the service.
#[cfg(feature = "project_environments")]
#[tokio::test]
async fn a_postgres_task_waits_for_a_node_listing_the_providing_environment_digest() {
    use super::environments::{TEMPLATE, definition_of, on_web, ready, republish};
    const PROVIDER: &str =
        "sha256:eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";

    async fn check_wait(c: &Case, held: bool) {
        use aq_playbook_domain::supervisor_digest::{WorkerScope, store};
        let env = &c.env.env;
        let task = c.env.lineage.task_id;
        let work = super::holds::full_work(c, task).await;
        assert_eq!(
            work["readiness"]["state"],
            if held { "held" } else { "ready" },
            "{work}"
        );
        let service = if held { "unavailable" } else { "available" };
        assert_eq!(
            work["workspace_services"][service],
            json!(["postgres"]),
            "{work}"
        );
        let scope = WorkerScope {
            boot: None,
            projects: &env.state.config.projects,
            offline_after_secs: env.state.config.workers.offline_after_secs,
        };
        let (limits, _) = aq_role_settings::supervisor_limits(&env.pool)
            .await
            .unwrap();
        let facts = store::gather(
            &env.pool,
            (env.state.clock)().timestamp_millis(),
            &limits,
            scope,
        )
        .await
        .unwrap();
        let wait = facts
            .environments
            .iter()
            .find(|obs| obs.task == task)
            .unwrap();
        assert_eq!(
            wait.capacity.reporting_nodes,
            usize::from(!held),
            "{wait:?}"
        );
    }

    let mut c = native_offer::setup().await;
    let harness = on_web(&mut c).await;
    // The node lists example.web@1, which provides nothing.
    ready(&c, json!([TEMPLATE])).await;
    let listed = republish(&c).await;
    let old = listed
        .iter()
        .find(|h| h.environment.id.as_str() == "example.web")
        .map(|h| h.environment.clone())
        .expect("the node lists example.web@1");
    // example.web@2, on another template, provides postgres; no node runs it yet.
    let carried = json!([{"harness": harness.harness, "version": harness.cli_version}]);
    sqlx::query(
        "INSERT INTO environment_versions(environment_id,version,project_id,template_digest,image,provides,harnesses,warm,admitted_at) \
         VALUES('example.web','2',$1,$2,'registry.example/web@'||$2,'[\"postgres\"]',$3,'[]',now()+interval '1 second')",
    )
    .bind(c.env.lineage.project_id)
    .bind(PROVIDER)
    .bind(carried)
    .execute(&c.env.env.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO task_workspace_services(home_project_id,task_id,service) VALUES($1,$2,'postgres')",
    )
    .bind(c.env.lineage.project_id)
    .bind(c.env.lineage.task_id)
    .execute(&c.env.env.pool)
    .await
    .unwrap();

    let reason = workspace_refused(&mut c, "no_node_has_environment").await;
    assert_eq!(reason["environment"], "example.web", "{reason}");
    let launches: i64 = sqlx::query_scalar("SELECT count(*) FROM profiled_launches")
        .fetch_one(&c.env.env.pool)
        .await
        .unwrap();
    assert_eq!(launches, 0, "no offer is sealed without the service");
    check_wait(&c, true).await;

    // The node reports the providing template ready and lists @2.
    ready(&c, json!([PROVIDER])).await;
    let mut listed = republish(&c).await;
    let provider = definition_of(&c).await;
    assert_eq!(provider.version.as_str(), "2");
    assert_ne!(provider.digest, old.digest);

    // The version string alone cannot make a worker eligible.
    let mut changed = false;
    for harness in &mut listed {
        if harness.environment == provider {
            harness.environment.digest = old.digest.clone();
            changed = true;
        }
    }
    assert!(changed);
    sqlx::query("UPDATE intelligence_node_snapshots SET snapshot=jsonb_set(snapshot,'{harnesses}',$1) WHERE node_id=$2")
        .bind(json!(listed))
        .bind(c.env.env.node)
        .execute(&c.env.env.pool)
        .await
        .unwrap();
    check_wait(&c, true).await;
    republish(&c).await;
    check_wait(&c, false).await;
    let offer = workspace_successor(&mut c).await;
    assert!(offer.workspace_required);
    let attempt = offer.native.offered.offer.binding.attempt_id;
    assert_eq!(
        offer.native.offered.offer.manifest.harness.environment,
        provider
    );
    let sealed: Value = sqlx::query_scalar(
        "SELECT graph_task_observation->'native_offer'->'workspace_required' FROM profiled_launches WHERE attempt_id=$1",
    )
    .bind(attempt)
    .fetch_one(&c.env.env.pool)
    .await
    .unwrap();
    assert_eq!(sealed, json!(true));
    assert_eq!(
        workspace_plan(&c, attempt).await["services"],
        json!([{"service":"postgres"}])
    );
}

#[tokio::test]
async fn workspace_approval_wakes_only_capable_offer_and_freezes_scope() {
    use axum::{body::Body, http::Request};
    use http_body_util::BodyExt;
    use std::sync::Arc;
    use tower::ServiceExt;

    let (mut c, predecessor) = handed_off().await;
    let pool = &c.env.env.pool;
    let (home, task) = (c.env.lineage.project_id, c.env.lineage.task_id);
    let (sibling, repository) = (Uuid::new_v4(), Uuid::new_v4());
    sqlx::query(
        "INSERT INTO project_execution_bindings
         (project_id,revision,binding,validated_at_ms,binding_observation)
         VALUES ($1,1,jsonb_build_object('enabled',true,'repository_id',$2::text,
                                         'repository_binding_generation',1),1,'{}')",
    )
    .bind(sibling)
    .bind(repository.to_string())
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO task_workspace_sources
         (home_project_id,task_id,target_project_id,project_revision,repository_id,
          binding_generation,commit_oid,access,state,requested_attempt_id)
         VALUES($1,$2,$3,1,$4,1,repeat('a',40),'read','pending',$5)",
    )
    .bind(home)
    .bind(task)
    .bind(sibling)
    .bind(repository)
    .bind(predecessor)
    .execute(pool)
    .await
    .unwrap();

    assert_eq!(workspace_poll(&c).await["body"]["offers"], json!([]));
    native_offer::assembled(&c).await;
    sqlx::query("UPDATE task_workspace_sources SET state='approved' WHERE task_id=$1")
        .bind(task)
        .execute(pool)
        .await
        .unwrap();
    refused_poll(&c).await;

    let mut body = workspace_poll(&c).await;
    native_offer::assembled(&c).await;
    if body["body"]["offers"] == json!([]) {
        body = workspace_poll(&c).await;
    }
    assert_eq!(body["body"]["offers"][0]["workspace_required"], true);
    let decoded = aq_profiled_state::git_author::decode_poll_reply(
        &serde_json::to_vec(&body).unwrap(),
        &c.request,
    )
    .unwrap();
    assert!(decoded.offers[0].workspace_required);
    let offer = decoded.offers[0].native.clone();
    let attempt = offer.offered.offer.binding.attempt_id;
    assert_ne!(attempt, predecessor);
    let frozen: Value =
        sqlx::query_scalar("SELECT scope FROM task_workspace_offer_fences WHERE attempt_id=$1")
            .bind(attempt)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(frozen["sources"][0]["target_project_id"], json!(sibling));
    assert_eq!(frozen["sources"][0]["commit_oid"], json!("a".repeat(40)));
    assert_eq!(frozen["services"], json!([]));
    refused_poll(&c).await;

    let grant = granted(&mut c, &offer).await;
    assert_eq!(grant.original.grant.binding.attempt_id, attempt);
    Arc::make_mut(&mut c.env.env.state.config).delivery =
        Some(aq_delivery::github::DeliveryConfig {
            git_http_socket: Some(c.env.env._dir.path().join("git-http.sock")),
            ..Default::default()
        });
    let reply = aq_server::build_worker_router(c.env.env.state.clone())
        .oneshot(
            Request::get(format!("/v1/git/grants/{attempt}/workspaces"))
                .header("authorization", format!("Bearer {}", c.env.env.credential))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = reply.status();
    let bytes = reply.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&bytes));
    let checkout: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(checkout["workspaces"].as_array().unwrap().len(), 1);
    let source = &checkout["workspaces"][0];
    assert_eq!(source["project_id"], json!(sibling));
    assert_eq!(source["access"], "read");
    assert_eq!(source["checkout_head"], frozen["sources"][0]["commit_oid"]);
}
