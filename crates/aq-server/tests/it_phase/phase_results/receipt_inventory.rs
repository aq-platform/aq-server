use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use tower::ServiceExt;

async fn post(
    app: &Router,
    credential: &str,
    path: &str,
    document: &impl serde::Serialize,
) -> Vec<u8> {
    let request = Request::builder()
        .method("POST")
        .uri(path)
        .header("content-type", "application/json")
        .header("aq-phase-terminal-api-version", "1")
        .header("authorization", format!("Bearer {credential}"))
        .body(Body::from(serde_json::to_vec(document).unwrap()))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap()
        .to_vec();
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    body
}

#[tokio::test]
async fn receipt_inventory_reads_real_phase_wire_and_separate_release_facts() {
    on_heap(|| inventory_case(false)).await;
}

#[tokio::test]
async fn receipt_inventory_matches_only_an_unchanged_reports_own_prepared_head() {
    on_heap(|| inventory_case(true)).await;
}

async fn inventory_case(unchanged: bool) {
    use aq_admission::Digest;
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    let f = Box::pin(terminal::prepared_terminal()).await;
    let issued = on_heap(|| terminal::issue(&f)).await;
    let start = terminal::started_request(&f, &issued);
    let stop = terminal::stop_request(&start);
    let binding = &start.original.binding;
    let SessionIdentity::Remote {
        node_id, boot_id, ..
    } = binding.session
    else {
        panic!()
    };
    let env = &f.c.env.env;
    let state = env.state.clone();
    let app = aq_server::profiled_execution::phase_terminal::routes::routes(state.clone())
        .with_state(state);
    sqlx::query("UPDATE nodes SET machine_key='inventory-fixture',slot=1 WHERE id=$1")
        .bind(node_id)
        .execute(&env.pool)
        .await
        .unwrap();
    let slot: i32 =
        sqlx::query_scalar("SELECT slot FROM execution_attempt_slots WHERE attempt_id=$1")
            .bind(binding.attempt_id)
            .fetch_one(&env.pool)
            .await
            .unwrap();
    let start_digest = Digest::of(&serde_json::to_vec(&start).unwrap());
    let stop_digest = Digest::of(&serde_json::to_vec(&stop).unwrap());
    let report = ResultReport {
        agent_turns: None,
        schema_version: 1,
        operation_id: Uuid::new_v4(),
        identity: WorkerIdentity { node_id, boot_id },
        binding: binding.clone(),
        report_id: Uuid::new_v4(),
        supersedes: None,
        outcome: if unchanged {
            ProcessOutcome::Failed
        } else {
            ProcessOutcome::Success
        },
        stop: stop.original.evidence.clone(),
        source_receipt_ids: vec![],
        pending_effect_ids: vec![],
        conclusion: Label::new(if unchanged {
            "Outcome: blocked; Changes: none; Copied: none; No browser"
        } else {
            "Inventory fixture result"
        })
        .unwrap(),
    };
    let result_digest = Digest::of(&serde_json::to_vec(&report).unwrap());
    let req = json!({"contract":"receipt-inventory-v2","machine_id":"inventory-fixture","node_id":node_id,
        "boot_id":boot_id,"items":[{"attempt_id":binding.attempt_id,"generation":binding.assignment_generation,
        "slot":slot,"stopped_digest":stop_digest,"result":{"report_id":report.report_id,"body_digest":result_digest,"pushed_ref":null,"pushed_head":null},
        "outbox":[{"local_seq":501,"kind":"started","digest":start_digest},{"local_seq":509,"kind":"stopped","digest":stop_digest},
        {"local_seq":530,"kind":"result","digest":result_digest}]}]});
    async fn inventory(app: &Router, token: &str, req: &Value) -> Value {
        let bytes = post(app, token, "/v1/worker/profiled-v2/receipt-inventory", req).await;
        let v: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["contract"], "receipt-inventory-v2");
        v["items"][0].clone()
    }
    let no_start = inventory(&app, &env.credential, &req).await;
    assert_eq!(no_start["refusal"], "digest_mismatch");
    assert_eq!(no_start["missing"]["outbox_local_seqs"], json!([]));
    let ack = post(
        &app,
        &env.credential,
        "/v1/worker/profiled-v2/started",
        &start,
    )
    .await;
    let missing = inventory(&app, &env.credential, &req).await;
    assert_eq!(missing["status"], "missing");
    assert_eq!(missing["missing"]["outbox_local_seqs"], json!([509, 530]));
    assert_eq!(missing["started"]["request_digest"], json!(start_digest));
    assert_eq!(
        missing["started"]["request_digest"].as_str().unwrap().len(),
        64
    );
    assert_eq!(missing["started"]["ack_digest"], json!(Digest::of(&ack)));
    assert_eq!(missing["started"]["ack_body_b64"], STANDARD.encode(&ack));
    assert_eq!(missing["release"]["state"], "held");
    assert!(missing["stopped"].is_null());
    let stop_ack = post(
        &app,
        &env.credential,
        "/v1/worker/profiled-v2/stopped",
        &stop,
    )
    .await;
    let stopped = inventory(&app, &env.credential, &req).await;
    assert_eq!(
        stopped["stopped"],
        json!({"request_digest":stop_digest,"ack_digest":Digest::of(&stop_ack),
            "ack_body_b64":STANDARD.encode(&stop_ack)})
    );
    assert_eq!(stopped["missing"]["outbox_local_seqs"], json!([530]));
    assert_eq!(stopped["release"]["state"], "released");
    let task_id: Uuid =
        sqlx::query_scalar("SELECT task_id FROM execution_attempts WHERE attempt_id=$1")
            .bind(binding.attempt_id)
            .fetch_one(&env.pool)
            .await
            .unwrap();
    sqlx::query("INSERT INTO delivery_git_grants(attempt_id,repository_id,base,task_ref,lease) VALUES($1,$2,$3,$4,$5)")
        .bind(binding.attempt_id).bind(Uuid::new_v4()).bind("1".repeat(40)).bind(format!("refs/heads/aq/{task_id}")).bind("2".repeat(40))
        .execute(&env.pool).await.unwrap();
    let auth = terminal::auth(&f).await;
    on_heap(|| results::record(&env.state, &auth, &report))
        .await
        .unwrap();
    let done = inventory(&app, &env.credential, &req).await;
    assert_eq!(done["status"], "complete");
    assert_eq!(done["handoff"]["state"], "delivered");
    assert_eq!(done, inventory(&app, &env.credential, &req).await);
    let mut pushed = req.clone();
    pushed["items"][0]["result"]["pushed_ref"] = json!(format!("refs/heads/aq/{task_id}"));
    pushed["items"][0]["result"]["pushed_head"] = json!("2".repeat(40));
    let matching = inventory(&app, &env.credential, &pushed).await;
    if unchanged {
        assert_eq!(matching, done);
    } else {
        assert_eq!(matching["refusal"], "digest_mismatch");
    }
    for (key, value) in [
        ("pushed_ref", json!("refs/heads/other")),
        ("pushed_head", json!("1".repeat(40))),
        ("body_digest", json!(Digest::of(b"modified"))),
    ] {
        let mut bad = pushed.clone();
        bad["items"][0]["result"][key] = value;
        assert_eq!(
            inventory(&app, &env.credential, &bad).await["refusal"],
            "digest_mismatch"
        );
    }
    let mut wrong_head = req.clone();
    wrong_head["items"][0]["result"]["report_id"] = json!(Uuid::new_v4());
    assert_eq!(
        inventory(&app, &env.credential, &wrong_head).await["refusal"],
        "digest_mismatch"
    );
    // Simulate a recorded result whose independent delivery-facts write was deferred.
    sqlx::query("DELETE FROM delivery_result_facts WHERE report_id=$1")
        .bind(report.report_id)
        .execute(&env.pool)
        .await
        .unwrap();
    let pending = inventory(&app, &env.credential, &req).await;
    assert_eq!(pending["status"], "complete");
    assert_eq!(pending["handoff"]["state"], "pending");
    for (path, value, reason) in [
        (
            "/items/0/generation",
            json!(binding.assignment_generation + 1),
            "generation_mismatch",
        ),
        ("/boot_id", json!(Uuid::new_v4()), "boot_mismatch"),
        ("/items/0/slot", json!(slot + 1), "slot_reassigned"),
        (
            "/items/0/stopped_digest",
            json!(Digest::of(b"conflict")),
            "digest_mismatch",
        ),
        ("/node_id", json!(Uuid::new_v4()), "node_scope_mismatch"),
    ] {
        let mut bad = req.clone();
        *bad.pointer_mut(path).unwrap() = value;
        let refused = inventory(&app, &env.credential, &bad).await;
        assert_eq!(refused["refusal"], reason);
        assert!(refused["started"].is_null());
        assert!(refused.get("stopped").is_none());
    }
    // Task a7c3e1d2: the last digest_mismatch keeps both sides for attempt.source_handoff.show.
    let kept: Value = sqlx::query_scalar(
        "SELECT evidence FROM receipt_inventory_mismatches WHERE attempt_id=$1 AND node_id=$2",
    )
    .bind(binding.attempt_id)
    .bind(node_id)
    .fetch_one(&env.pool)
    .await
    .unwrap();
    assert_eq!(kept["observed"]["stopped_digest"], json!(Digest::of(b"conflict")));
    assert_eq!(kept["expected"]["stopped_digest"], json!(stop_digest), "{kept}");
    assert!(kept["differs"].as_array().unwrap().contains(&json!("stopped_digest")));
    let (mut tx, free) = aq_server::test_support::slot_poll_open(&env.state, &auth, slot as u32)
        .await
        .unwrap();
    assert!(free);
    let occupant = Uuid::new_v4();
    sqlx::query("INSERT INTO manual_agent_sessions(id,actor_id,node_id,project_id,spec,status,stage,created_at_ms,updated_at_ms) SELECT $1,id,$2,$3,'{}','running','Running',1,1 FROM users ORDER BY id LIMIT 1")
        .bind(occupant).bind(node_id).bind(f.c.env.lineage.project_id).execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO manual_agent_slots(session_id,node_id,slot) VALUES($1,$2,$3)")
        .bind(occupant)
        .bind(node_id)
        .bind(slot)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    // Task b2307a46: the stopped, released attempt is compared by its own identity
    // even though another claim now uses its slot.
    let reused = inventory(&app, &env.credential, &req).await;
    assert_eq!(reused, pending);
    assert!(reused["refusal"].is_null());
    let mut wrong_slot = req.clone();
    wrong_slot["items"][0]["slot"] = json!(slot + 1);
    assert_eq!(
        inventory(&app, &env.credential, &wrong_slot).await["refusal"],
        "slot_reassigned"
    );
    // An attempt that still holds compute is refused while another claim uses its slot.
    let set_released = |released: bool| {
        let pool = env.pool.clone();
        async move {
            let mut tx = pool.begin().await.unwrap();
            sqlx::query("SET LOCAL session_replication_role=replica")
                .execute(&mut *tx)
                .await
                .unwrap();
            sqlx::query("UPDATE execution_attempt_compute SET released=$2 WHERE attempt_id=$1")
                .bind(binding.attempt_id)
                .bind(released)
                .execute(&mut *tx)
                .await
                .unwrap();
            tx.commit().await.unwrap();
        }
    };
    set_released(false).await;
    let held = inventory(&app, &env.credential, &req).await;
    assert_eq!(held["refusal"], "slot_reassigned");
    assert!(held["started"].is_null());
    assert!(held.get("stopped").is_none());
    set_released(true).await;
    // The occupant is never read for evidence or changed.
    let (stopped_at, slots): (Option<i64>, i64) = sqlx::query_as(
        "SELECT m.stopped_at_ms,(SELECT count(*) FROM manual_agent_slots s
            WHERE s.session_id=m.id AND s.node_id=$2 AND s.slot=$3)
         FROM manual_agent_sessions m WHERE m.id=$1 AND m.status='running'",
    )
    .bind(occupant)
    .bind(node_id)
    .bind(slot)
    .fetch_one(&env.pool)
    .await
    .unwrap();
    assert_eq!((stopped_at, slots), (None, 1));
}
