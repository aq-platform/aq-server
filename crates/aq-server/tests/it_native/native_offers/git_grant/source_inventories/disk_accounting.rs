//! Disk accounting against the actual native worker request. The negotiated
//! preparation hold carries only the base source reservation; the scheduler
//! counts supplemental LFS cache and checkout bytes once at placement and the
//! worker journal accounts for them during hydration. A worker with exactly
//! the placement need must accept the plan the scheduler selected, with a
//! cold and with a warm cache.
use super::*;
use aq_admission::{
    ArtifactKind, ArtifactRef, Resources, Text,
    preparation_v2::{
        self as phase, AcceptRequest, FactKind, OwnerAuthority, PhasePolicy, ResourceHold,
    },
};
use aq_server::profiled_execution::{
    accepted_preparation::{self as owner, PolicyDefinition, ProposalRequest},
    definitions::Definition,
    policies,
};

const BASE: u64 = 1 << 20;

fn reference(id: &str) -> ArtifactRef {
    ArtifactRef {
        id: Text::new(id).unwrap(),
        version: Text::new("1").unwrap(),
        digest: Digest::of(id.as_bytes()),
    }
}

async fn configure(c: &mut Case) {
    let mut config = (*c.env.env.state.config).clone();
    let mut p = (**config.profiled_execution.as_ref().unwrap()).clone();
    let r = &p.qualified_runtimes[0];
    let policy = PolicyDefinition {
        schema_version: 1,
        contract: phase::contract_artifact().unwrap(),
        runtime: r.runtime.clone(),
        qualification: r.qualification.clone(),
        phase: PhasePolicy {
            schema_version: 2,
            maximum_preparation_ms: 10000,
            maximum_execution_lease_ms: 10000,
            maximum_observation_ms: 2000,
        },
        source_profile: reference("synthetic-source-profile"),
        source_disk_bytes: BASE,
        owners: FactKind::all()
            .iter()
            .map(|k| OwnerAuthority {
                kind: *k,
                authority: reference(&format!("synthetic-owner/{k:?}")),
            })
            .collect(),
    };
    let body = serde_json::to_string(&policy).unwrap();
    let a = ArtifactRef {
        id: Text::new("aq.accepted-preparation-policy/synthetic-test").unwrap(),
        version: Text::new("1").unwrap(),
        digest: Digest::of(body.as_bytes()),
    };
    p.definition_bodies
        .push(Definition::new(a, ArtifactKind::Definition, body).unwrap());
    p.revision += 1;
    p.validate().unwrap();
    config.profiled_execution = Some(Arc::new(p));
    c.env.env.state.config = Arc::new(config);
    policies::install(&c.env.env.state).await.unwrap();
}

/// The worker's v2 acceptance of `offer`, holding `source_disk_bytes`.
async fn accept_request(c: &Case, offer: &NativeOffer, source_disk_bytes: u64) -> AcceptRequest {
    let negotiation = phase::Negotiation {
        contract: phase::contract_artifact().unwrap(),
        features: phase::required_features(),
    };
    let q = ProposalRequest {
        identity: c.request.identity.clone(),
        binding: offer.offered.offer.binding.clone(),
        negotiation: negotiation.clone(),
    };
    let node = auth_case(c).await;
    let proposal = owner::propose(&c.env.env.state, &node, &q).await.unwrap();
    let mut original = native_offer::acceptance(c, offer);
    original.reservation_remaining_ms = 1000;
    AcceptRequest {
        schema_version: 2,
        negotiation,
        proposal_digest: proposal.digest().unwrap(),
        hold: ResourceHold {
            maximum_preparation_ms: 10000,
            reservation: original.reservation.clone(),
            resources: Resources {
                slots: 1,
                memory_bytes: offer.offered.offer.manifest.resources.memory_bytes,
                cpu_millis: offer.offered.offer.manifest.resources.cpu_millis,
                disk_bytes: source_disk_bytes,
            },
            source_profile: reference("synthetic-source-profile"),
            source_disk_bytes,
        },
        original,
    }
}

async fn auth_case(c: &Case) -> AuthenticatedNode {
    let mut headers = axum::http::HeaderMap::new();
    headers.insert(
        "authorization",
        format!("Bearer {}", c.env.env.credential).parse().unwrap(),
    );
    worker_api::authenticate_context(&c.env.env.state, &headers)
        .await
        .unwrap()
}

/// One poll of a node that is short on disk: the recorded wait's required
/// and available bytes.
async fn placement_need(case: &mut Case, available: u64) -> (u64, u64) {
    case.request.available.disk_bytes = available;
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
    assert_eq!(response.status(), 200);
    let body = to_bytes(response.into_body(), 2_097_152).await.unwrap();
    let page: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(page["body"]["offers"], json!([]), "{page}");
    native_offer::assembled(case).await;
    let reason: Value =
        sqlx::query_scalar("SELECT refusal FROM task_offer_refusals WHERE task_id=$1")
            .bind(case.env.lineage.task_id)
            .fetch_one(&case.env.env.pool)
            .await
            .unwrap();
    assert_eq!(reason["code"], "slot_resources_short", "{reason}");
    // The node polls again with different space: not this poll's memo.
    aq_machine_control::skip_memo::forget(case.env.lineage.task_id);
    (
        reason["required"]["disk_bytes"].as_u64().unwrap(),
        reason["available"]["disk_bytes"].as_u64().unwrap(),
    )
}

/// The node hydrates every object of the admitted inventory through the
/// authenticated source channel, warming its cache.
async fn hydrate(c: &Case, attempt: Uuid, descriptor: &Value) {
    let object = native_offer::lfs_fixture_bytes();
    let path = format!(
        "/v1/git/grants/{attempt}/workspaces/lfs/{}/{}/object?binding_generation=1&checkout_head={}&size={}",
        descriptor["repository_id"].as_str().unwrap(),
        Digest::of(&object).as_str(),
        descriptor["checkout_head"].as_str().unwrap(),
        object.len(),
    );
    let (status, bytes) = get(c, &path).await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&bytes));
    assert_eq!(Digest::of(&bytes), Digest::of(&object));
}

#[tokio::test]
async fn placement_and_phase_acceptance_count_supplemental_bytes_once_cold_and_warm() {
    let mut case = native_offer::setup_source_features().await;
    let repository = case.env.frozen.project.binding.repository_id;
    let descriptor = install_inventory(&case, repository, &"a".repeat(40), vec![], true).unwrap();
    enroll(&mut case, true);
    configure(&mut case).await;
    let object = native_offer::lfs_fixture_bytes().len() as u64;
    // 400 checkout paths of one object and one cached copy of it.
    let supplemental = 401 * object;
    let (need, available) = placement_need(&mut case, 2_097_152).await;
    assert_eq!(available, 2_097_152);
    assert!(
        (supplemental + 1..supplemental + BASE).contains(&need),
        "{need}"
    );
    // One byte less than the need still waits; exactly the need is placed.
    assert_eq!(placement_need(&mut case, need - 1).await, (need, need - 1));
    case.request.available.disk_bytes = need;
    for warm in [false, true] {
        let offer = feature_offer(&case, true).await;
        let attempt = offer.offered.offer.binding.attempt_id;
        let node = auth_case(&case).await;
        let state = &case.env.env.state;
        let request = accept_request(&case, &offer, BASE).await;
        // Adding the supplemental bytes to the hold counts them twice.
        let mut doubled = request.clone();
        doubled.hold.source_disk_bytes = BASE + supplemental;
        doubled.hold.resources.disk_bytes = BASE + supplemental;
        assert!(
            owner::accept(state, &node, &doubled, Uuid::new_v4())
                .await
                .is_err(),
            "warm={warm}"
        );
        owner::accept(state, &node, &request, Uuid::new_v4())
            .await
            .unwrap_or_else(|e| panic!("warm={warm}: {e:?}"));
        let hot: Value =
            sqlx::query_scalar("SELECT state FROM profiled_authority_hot WHERE attempt_id=$1")
                .bind(attempt)
                .fetch_one(&case.env.env.pool)
                .await
                .unwrap();
        assert_eq!(hot["status"], "preparing", "warm={warm}");
        // Hydration fills the node and central caches before the retry.
        hydrate(&case, attempt, &descriptor).await;
        release(&case, attempt).await;
    }
}

/// The attempt stops before execution; the node frees its slot and the
/// task's claim is released so the same task is placed again.
async fn release(case: &Case, attempt: Uuid) {
    native_offer::fail(case, attempt).await;
    let pool = &case.env.env.pool;
    let now = (case.env.env.state.clock)().timestamp_millis();
    let digest = |id: &str| Digest::of(id.as_bytes()).as_str().to_owned();
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("INSERT INTO profiled_replacement_releases(attempt_id,task_id,reason,stop_receipt_digest,retained_source_receipt_digest,effect_reconciliation_receipt_digest,attempts_started,recorded_at_ms) VALUES($1,$2,'failed_attempt_replacement',$3,$4,$5,1,$6)")
        .bind(attempt)
        .bind(case.env.lineage.task_id)
        .bind(digest("stop"))
        .bind(digest("retained"))
        .bind(digest("effects"))
        .bind(now)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("UPDATE execution_attempts SET holds_task=FALSE WHERE attempt_id=$1")
        .bind(attempt)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    aq_machine_control::skip_memo::forget(case.env.lineage.task_id);
}
