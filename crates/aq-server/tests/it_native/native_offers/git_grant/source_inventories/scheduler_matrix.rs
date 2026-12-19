//! The scheduler matrix over the actual poll route and private PostgreSQL:
//! ordinary, asset-only, linked-only and combined grants on compatible,
//! legacy, stale and low-space nodes. Missing or stale support keeps only
//! the affected feature ineligible; an unrelated task still runs, and an
//! unchanged wait is recorded once and resumes when the node improves.
use super::*;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Feature {
    Ordinary,
    /// A primary LFS inventory with no siblings.
    Asset,
    /// A mapped direct child without LFS.
    Linked,
    /// A primary LFS inventory and a mapped child that tracks LFS.
    Combined,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Node {
    Compatible,
    /// Neither the runtime nor its environments advertise source features.
    Legacy,
    /// The environment inventory advertises them; the admitted runtime of
    /// the current boot no longer does.
    Stale,
    /// Only enough disk for an ordinary source bundle.
    LowSpace,
}

const FEATURES: [&str; 2] = ["lfs_v1", "submodule_v1"];

async fn feature_case(feature: Feature) -> Case {
    let mut case = match feature {
        Feature::Ordinary => native_offer::setup_source_features().await,
        Feature::Asset => source_case(false, false, true, false).await.0,
        Feature::Linked => source_case(true, false, false, false).await.0,
        Feature::Combined => source_case(true, true, true, false).await.0,
    };
    enroll(&mut case, true);
    case
}

/// Withdraw the source features from the node's environment inventory
/// and/or its admitted runtime registration.
async fn withdraw(case: &Case, inventory: bool, registration: bool) {
    let pool = &case.env.env.pool;
    let node = case.env.env.node;
    if inventory {
        let mut snapshot: Value =
            sqlx::query_scalar("SELECT snapshot FROM intelligence_node_snapshots WHERE node_id=$1")
                .bind(node)
                .fetch_one(pool)
                .await
                .unwrap();
        for harness in snapshot["harnesses"].as_array_mut().unwrap() {
            harness["capabilities"]
                .as_array_mut()
                .unwrap()
                .retain(|c| !FEATURES.contains(&c["id"].as_str().unwrap()));
        }
        sqlx::query("UPDATE intelligence_node_snapshots SET snapshot=$2 WHERE node_id=$1")
            .bind(node)
            .bind(snapshot)
            .execute(pool)
            .await
            .unwrap();
    }
    if registration {
        set_registration(case, false).await;
    }
}

async fn set_registration(case: &Case, features: bool) {
    let pool = &case.env.env.pool;
    let node = case.env.env.node;
    let raw: Value =
        sqlx::query_scalar("SELECT state->'native' FROM execution_nodes WHERE node_id=$1")
            .bind(node)
            .fetch_one(pool)
            .await
            .unwrap();
    let mut native: aq_server::profiled_execution::registration::NativeRegistration =
        serde_json::from_value(raw).unwrap();
    let capabilities = &mut native.request.capabilities;
    capabilities.retain(|cap| !FEATURES.contains(&cap.id.as_str()));
    if features {
        for id in FEATURES {
            capabilities.push(aq_session_protocol::Capability {
                id: aq_admission::Text::new(id).unwrap(),
                version: 1,
            });
        }
    }
    native.semantic_digest =
        aq_server::profiled_execution::registration::semantic_digest(&native.request).unwrap();
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("UPDATE execution_nodes SET state=jsonb_set(state,'{native}',$2) WHERE node_id=$1")
        .bind(node)
        .bind(json!(native))
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

async fn on_node(case: &mut Case, node: Node) {
    match node {
        Node::Compatible => {}
        Node::Legacy => withdraw(case, true, true).await,
        Node::Stale => withdraw(case, false, true).await,
        Node::LowSpace => case.request.available.disk_bytes = 2_097_152,
    }
}

/// Polls like a worker until a page carries an offer; `None` after the
/// fixed number of assembled polls.
async fn offered(case: &Case) -> Option<(Uuid, NativeOffer, bool)> {
    for _ in 0..4 {
        let response = aq_server::build_worker_router(case.env.env.state.clone())
            .oneshot(
                Request::post("/v1/worker/profiled/poll")
                    .header(
                        "authorization",
                        format!("Bearer {}", case.env.env.credential),
                    )
                    .header("aq-workspace-expansion", "1")
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_vec(&case.request).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 2_097_152).await.unwrap();
        assert_eq!(status, 200, "{}", String::from_utf8_lossy(&bytes));
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        if let Some(item) = body["body"]["offers"].as_array().unwrap().first() {
            let required = item["workspace_required"].as_bool().unwrap_or(false);
            let page =
                aq_profiled_state::git_author::decode_poll_reply(&bytes, &case.request).unwrap();
            let offer = page.offers[0].native.clone();
            return Some((offer.offered.lifecycle_binding.task_id, offer, required));
        }
        native_offer::assembled(case).await;
        // Each poll of the matrix is a fresh observation of the node.
        aq_machine_control::skip_memo::forget(case.env.lineage.task_id);
    }
    None
}

async fn refusal(case: &Case, task: Uuid) -> Option<(Value, i64)> {
    sqlx::query_as("SELECT refusal,recorded_at_ms FROM task_offer_refusals WHERE task_id=$1")
        .bind(task)
        .fetch_optional(&case.env.env.pool)
        .await
        .unwrap()
}

async fn attempts(case: &Case, task: Uuid) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM execution_attempts WHERE task_id=$1")
        .bind(task)
        .fetch_one(&case.env.env.pool)
        .await
        .unwrap()
}

/// The expected outcome: `Ok(workspace_required)` for an offer of the
/// task, `Err(code)` for its recorded wait.
fn expected(feature: Feature, node: Node) -> Result<bool, &'static str> {
    use {Feature::*, Node::*};
    match (feature, node) {
        (Ordinary, _) => Ok(false),
        (_, Compatible) => Ok(true),
        (Linked, LowSpace) => Ok(true),
        (Asset | Combined, LowSpace) => Err("slot_resources_short"),
        (_, Legacy | Stale) => Err("workspace_source_unavailable"),
    }
}

/// One feature row of the matrix across every node kind.
async fn row(feature: Feature) {
    for node in [Node::Compatible, Node::Legacy, Node::Stale, Node::LowSpace] {
        {
            let mut case = feature_case(feature).await;
            on_node(&mut case, node).await;
            let task = case.env.lineage.task_id;
            let cell = format!("{feature:?} on {node:?}");
            match (expected(feature, node), offered(&case).await) {
                (Ok(required), Some((offered, _, workspace))) => {
                    assert_eq!(offered, task, "{cell}");
                    assert_eq!(workspace, required, "{cell}");
                    assert!(refusal(&case, task).await.is_none(), "{cell}");
                }
                (Err(code), None) => {
                    let (reason, _) = refusal(&case, task).await.expect(&cell);
                    assert_eq!(reason["code"], code, "{cell}: {reason}");
                    assert_eq!(attempts(&case, task).await, 0, "{cell}");
                    let message = aq_role_settings::refusals::OfferRefusal::message(
                        &serde_json::from_value(reason.clone()).unwrap(),
                    );
                    if code == "slot_resources_short" {
                        let required = reason["required"]["disk_bytes"].as_u64().unwrap();
                        let available = reason["available"]["disk_bytes"].as_u64().unwrap();
                        assert!(required > available, "{cell}: {reason}");
                        assert_eq!(available, 2_097_152, "{cell}");
                    } else {
                        let missing = match feature {
                            Feature::Linked => "submodule_v1",
                            _ => "lfs_v1",
                        };
                        for expected in [
                            missing,
                            "Responsible: worker runtime and environment qualification.",
                            "Next: register a worker",
                            "AQ rechecks this task when worker capabilities change",
                        ] {
                            assert!(message.contains(expected), "{cell}: {message}");
                        }
                    }
                }
                (expected, actual) => panic!(
                    "{cell}: expected {expected:?}, got {:?}",
                    actual.map(|(task, _, required)| (task, required))
                ),
            }
        }
    }
}

#[tokio::test]
async fn matrix_ordinary_source_runs_on_every_node() {
    row(Feature::Ordinary).await;
}

#[tokio::test]
async fn matrix_asset_only_primary_without_siblings() {
    row(Feature::Asset).await;
}

#[tokio::test]
async fn matrix_linked_only_child() {
    row(Feature::Linked).await;
}

#[tokio::test]
async fn matrix_combined_child_asset_and_primary_asset() {
    row(Feature::Combined).await;
}

#[tokio::test]
async fn unchanged_wait_is_recorded_once_unrelated_work_runs_and_restored_support_resumes_once() {
    // The asset lives on a read-only sibling of this task only, so the
    // second ready task of the project is ordinary work.
    let mut case = native_offer::setup_source_features().await;
    let (project, repository) = (Uuid::new_v4(), Uuid::new_v4());
    let head = "a".repeat(40);
    sqlx::query("INSERT INTO project_execution_bindings(project_id,revision,binding,validated_at_ms,binding_observation) VALUES($1,1,jsonb_build_object('enabled',true,'repository_id',$2::text,'repository_binding_generation',1),1,'{}')")
        .bind(project).bind(repository.to_string()).execute(&case.env.env.pool).await.unwrap();
    sqlx::query("INSERT INTO task_workspace_sources(home_project_id,task_id,target_project_id,project_revision,repository_id,binding_generation,commit_oid,access,state) VALUES($1,$2,$3,1,$4,1,$5,'read','approved')")
        .bind(case.env.lineage.project_id).bind(case.env.lineage.task_id).bind(project).bind(repository).bind(&head).execute(&case.env.env.pool).await.unwrap();
    install_inventory(&case, repository, &head, vec![], true);
    enroll(&mut case, true);
    withdraw(&case, true, true).await;
    // Mode 7 lists the project's second, lower-priority ready task.
    case.mode.store(7, std::sync::atomic::Ordering::SeqCst);
    let task = case.env.lineage.task_id;
    let (unrelated, _, workspace) = offered(&case).await.expect("the unrelated task runs");
    assert_eq!(unrelated, case.second_task);
    assert!(!workspace);
    let (first, recorded) = refusal(&case, task).await.expect("a durable wait");
    assert_eq!(first["code"], "workspace_source_unavailable");
    // Unchanged conditions neither record the wait again nor dispatch.
    for _ in 0..3 {
        aq_machine_control::skip_memo::forget(task);
        let _ = offered(&case).await;
        assert_eq!(refusal(&case, task).await, Some((first.clone(), recorded)));
    }
    assert_eq!(attempts(&case, task).await, 0);
    assert_eq!(attempts(&case, case.second_task).await, 1);
}

#[tokio::test]
async fn restored_capabilities_and_space_resume_the_same_task_once() {
    for node in [Node::Legacy, Node::LowSpace] {
        let mut case = feature_case(Feature::Combined).await;
        on_node(&mut case, node).await;
        let task = case.env.lineage.task_id;
        assert!(offered(&case).await.is_none(), "{node:?}");
        assert!(refusal(&case, task).await.is_some(), "{node:?}");
        // Conditions improve: the worker re-registers its features, or
        // frees disk. The next poll places the same task exactly once.
        match node {
            Node::Legacy => restore_features(&case, false).await,
            _ => case.request.available.disk_bytes = 2_147_483_648,
        }
        aq_machine_control::skip_memo::forget(task);
        let (offered_task, offer, workspace) = offered(&case).await.expect("resumed");
        assert_eq!(offered_task, task, "{node:?}");
        assert!(workspace, "{node:?}");
        assert!(refusal(&case, task).await.is_none(), "{node:?}");
        // A duplicate poll redelivers the same offer: one pickup.
        let again = offered(&case)
            .await
            .map(|(_, o, _)| o.offered.offer.binding);
        assert!(
            again.is_none_or(|binding| binding == offer.offered.offer.binding),
            "{node:?}"
        );
        assert_eq!(attempts(&case, task).await, 1, "{node:?}");
    }
}

/// The worker advertises its source features again. With `lost`, the
/// inventory change fires no wake (as if its notification were lost).
async fn restore_features(case: &Case, lost: bool) {
    set_registration(case, true).await;
    let pool = &case.env.env.pool;
    let mut snapshot: Value =
        sqlx::query_scalar("SELECT snapshot FROM intelligence_node_snapshots WHERE node_id=$1")
            .bind(case.env.env.node)
            .fetch_one(pool)
            .await
            .unwrap();
    for harness in snapshot["harnesses"].as_array_mut().unwrap() {
        for id in FEATURES {
            harness["capabilities"]
                .as_array_mut()
                .unwrap()
                .push(json!({"id":id,"version":1}));
        }
    }
    let mut tx = pool.begin().await.unwrap();
    if lost {
        sqlx::query("SET LOCAL session_replication_role=replica")
            .execute(&mut *tx)
            .await
            .unwrap();
    }
    sqlx::query("UPDATE intelligence_node_snapshots SET snapshot=$2 WHERE node_id=$1")
        .bind(case.env.env.node)
        .bind(snapshot)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn lost_capability_event_and_server_restart_recover_to_one_assignment() {
    let mut case = feature_case(Feature::Combined).await;
    on_node(&mut case, Node::Legacy).await;
    let task = case.env.lineage.task_id;
    assert!(offered(&case).await.is_none());
    let (wait, _) = refusal(&case, task).await.expect("a durable wait");
    assert_eq!(wait["code"], "workspace_source_unavailable");
    // The worker regains its features, but no wake reaches the scheduler.
    restore_features(&case, true).await;
    // The server restarts: a new store connection and no in-process memory
    // of earlier skips. Only durable state carries over.
    case.env.env.state.store = aq_server::store::Store::connect_with(case.env.env._db.options())
        .await
        .unwrap();
    aq_machine_control::skip_memo::forget(task);
    assert_eq!(
        refusal(&case, task).await.map(|(r, _)| r),
        Some(wait),
        "the wait survives the restart"
    );
    // The next ordinary poll rechecks the durable wait and places the same
    // task once; a duplicate poll creates no second attempt.
    let (offered_task, offer, workspace) = offered(&case).await.expect("recovered");
    assert_eq!(offered_task, task);
    assert!(workspace);
    assert!(refusal(&case, task).await.is_none());
    let again = offered(&case)
        .await
        .map(|(_, o, _)| o.offered.offer.binding);
    assert!(again.is_none_or(|binding| binding == offer.offered.offer.binding));
    assert_eq!(attempts(&case, task).await, 1);
}
