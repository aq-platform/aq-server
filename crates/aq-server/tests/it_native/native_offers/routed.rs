//! Spec 0011 §4 and spec 0014 §5.2: placement honors a task's route. A route names its
//! level by class id, so a routed task is offered on the level document of that id with
//! the route's preferences; an unrouted one waits while routing is on and otherwise runs on the
//! project's default level; a route that cannot be read is cleared so the task is routed
//! again, and a class with no level document holds the task. The actual mounted poll,
//! selection and publication run; the Graph peer and the routing switch are synthetic owner
//! facts (no routing policy is compiled and no provider is called).
use crate::common::native_offer::{
    Case, READY_WITHOUT_BLOCKERS, assembled, fail_and_release, poll, poll_offered, setup,
};
use crate::common::roles;
use aq_admission::control::{ControlReply, decode_reply};
use aq_profiles::roles::Kind;
use serde_json::{Value, json};
use std::sync::atomic::Ordering;
use uuid::Uuid;

/// The level the routed tasks of these tests run on.
const LEVEL: &str = "intelligence:standard-high";
/// The level of an unrouted task: the project's default.
const DEFAULT: &str = "intelligence:standard-medium";

/// The routed level's own model; no other level of the fixture names it.
const CLASS_MODEL: &str = "model-c";

/// Saves the level document `standard-high` with its own model ([`CLASS_MODEL`]) and
/// unknown availability allowed, as the owner would in Settings.
async fn on_the_router(c: &mut Case) {
    let level = roles::open_level("standard-high", &[("fixture-a", CLASS_MODEL, "high")]);
    let pool = &c.env.env.pool;
    roles::save(
        pool,
        c.env.actor,
        Kind::Intelligence,
        "standard-high",
        &level,
    )
    .await;
    c.env.snapshot = roles::active(pool).await;
}
/// The installation's routing switch, written directly (no compiled policy is needed here).
async fn routing(c: &Case, on: bool) {
    sqlx::query("UPDATE routing_state SET enabled=$1 WHERE singleton")
        .bind(on)
        .execute(&c.env.env.pool)
        .await
        .unwrap();
}
/// Puts a router route of `class` with preferred harnesses `harnesses` on the task.
fn route(c: &Case, class: &str, harnesses: &[&str]) {
    let route = json!({"c":class,"h":harnesses,"p":[],"pf":[],"l":null,"i":"any","d":null,"s":"router","n":1});
    *c.metadata.lock().unwrap() = json!({"aq:route": route});
}
/// Puts a pinned router route of `class` on the task.
fn pinned_route(c: &Case, class: &str) {
    let route =
        json!({"c":class,"h":[],"p":[],"pf":[],"l":null,"i":"pinned","d":null,"s":"router","n":1});
    *c.metadata.lock().unwrap() = json!({"aq:route": route});
}
fn stored_route(c: &Case) -> Option<Value> {
    c.metadata.lock().unwrap().get("aq:route").cloned()
}
/// The offered manifests' intelligence profile identities.
fn offered(body: &Value) -> Vec<String> {
    let ControlReply::Poll(page) = decode_reply(&serde_json::to_vec(body).unwrap()).unwrap() else {
        panic!("{body}")
    };
    (page.offers.iter())
        .map(|o| {
            o.offered
                .offer
                .manifest
                .intelligence_profile
                .id
                .as_str()
                .to_owned()
        })
        .collect()
}
/// Polls until an offer arrives (a refused poll fails the test) and returns its task.
async fn offered_task(c: &Case) -> Uuid {
    let (status, body) = poll_offered(c).await;
    assert_eq!(status, 200, "{body}");
    let ControlReply::Poll(page) = decode_reply(&serde_json::to_vec(&body).unwrap()).unwrap()
    else {
        panic!("{body}")
    };
    assert_eq!(page.offers.len(), 1, "{body}");
    page.offers[0].offered.offer.manifest.bindings.task_id
}
/// Polls until an offer arrives and returns its intelligence profile identity.
async fn offered_on(c: &Case) -> String {
    let (status, body) = poll_offered(c).await;
    assert_eq!(status, 200, "{body}");
    let mut offered = offered(&body);
    assert_eq!(offered.len(), 1, "{body}");
    offered.remove(0)
}
/// Several polls, a few hundred milliseconds apart, none of which offers the task; the
/// number of them that were refused (a selection that refuses a first attempt fails the
/// poll, as for any task no candidate can serve).
async fn not_offered(c: &Case) -> usize {
    let mut refused = 0;
    for _ in 0..4 {
        let (status, body) = poll(c).await;
        if status == 409 && body["body"]["code"] == "conflict" {
            refused += 1;
        } else {
            assert_eq!(status, 200, "{body}");
            assert!(offered(&body).is_empty(), "{body}");
        }
        // What the assembly records lands when it ends, not when the poll answers.
        assembled(c).await;
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    assert_eq!(attempts(c).await, 0, "no attempt was published");
    refused
}
async fn attempts(c: &Case) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM execution_attempts WHERE task_id=$1")
        .bind(c.env.lineage.task_id)
        .fetch_one(&c.env.env.pool)
        .await
        .unwrap()
}
/// The intelligence profile and override the task's latest selection decision used.
async fn decided(c: &Case) -> (Value, Option<Value>) {
    sqlx::query_as(
        "SELECT decision#>'{inputs,project,intelligence_profile}',decision#>'{inputs,intelligence_override}' \
         FROM intelligence_decisions WHERE decision#>>'{inputs,project,lineage,task_id}'=$1::TEXT \
         ORDER BY decision#>'{inputs,now_ms}' DESC LIMIT 1",
    )
    .bind(c.env.lineage.task_id)
    .fetch_one(&c.env.env.pool)
    .await
    .unwrap()
}
async fn history(c: &Case) -> Vec<Option<aq_routing::Route>> {
    let pool = &c.env.env.pool;
    let rows = aq_server::routing::history(pool, c.env.lineage.task_id)
        .await
        .unwrap();
    rows.into_iter().map(|r| r.route).collect()
}
async fn skips(c: &Case) -> i64 {
    sqlx::query_scalar(
        "SELECT COALESCE(SUM(skips),0)::BIGINT FROM successor_skips WHERE task_id=$1",
    )
    .bind(c.env.lineage.task_id)
    .fetch_one(&c.env.env.pool)
    .await
    .unwrap()
}
async fn holds(c: &Case) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM task_holds WHERE task_id=$1")
        .bind(c.env.lineage.task_id)
        .fetch_one(&c.env.env.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn routed_task_is_offered_on_the_level_document_of_its_class() {
    let mut c = setup().await;
    on_the_router(&mut c).await;
    routing(&c, true).await;
    route(&c, "standard-high", &[]);
    assert!(c.request.available.slots > 0);
    assert_eq!(attempts(&c).await, 0, "the eligible polling node is idle");
    let mut reasons = aq_server::test_support::scheduling_reasons(&mut c.env.env.state);
    // A cancellation-only poll advertises zero; verify capture before checking
    // that a poll advertising the idle slot never records that refusal.
    let slots = c.request.available.slots;
    c.request.available.slots = 0;
    let (status, body) = poll(&c).await;
    assert_eq!(status, 200, "{body}");
    assert!(offered(&body).is_empty());
    assert_eq!(reasons(), ["zero_available_slots"]);
    c.request.available.slots = slots;
    c.request.operation_id = Uuid::new_v4();
    let level = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        let level = offered_on(&c).await;
        assembled(&c).await;
        level
    })
    .await
    .expect("fresh credentials and an idle eligible slot must admit the routed task within 30s");
    assert_eq!(level, LEVEL);
    assert!(!reasons().iter().any(|r| r == "zero_available_slots"));
    // The decision names the level itself: nothing stands in for it.
    assert_eq!(decided(&c).await, (json!("standard-high"), None));
    assert!(stored_route(&c).is_some(), "a placed route is kept");
}

/// A ready routed task with an eligible node is never skipped silently: while
/// its project is skipped whole, each poll names the task with the reason;
/// released, it is offered within one poll (2026-12-07: a held project's
/// routed task had no attempt for hours and no record named it).
#[tokio::test]
async fn a_skipped_routed_task_is_named_with_its_reason_and_offered_once_released() {
    let mut c = setup().await;
    on_the_router(&mut c).await;
    routing(&c, true).await;
    route(&c, "standard-high", &[]);
    let mut decisions = aq_server::test_support::scheduling_decisions(&mut c.env.env.state);
    let (project, task) = (c.env.lineage.project_id, c.env.lineage.task_id);
    let pause = "UPDATE project_execution_bindings SET paused=$2 WHERE project_id=$1";
    let set = async |paused: Option<Value>| {
        let query = sqlx::query(pause).bind(project).bind(paused);
        query.execute(&c.env.env.pool).await.unwrap();
    };
    set(Some(json!({}))).await;
    assert_eq!(not_offered(&c).await, 0, "a skip is not a refusal");
    let named = decisions();
    assert!(
        named.contains(&(Some(task), "project_paused".to_owned())),
        "every skipped poll names the ready task: {named:?}"
    );
    set(None).await;
    c.request.operation_id = Uuid::new_v4();
    let level = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        let level = offered_on(&c).await;
        assembled(&c).await;
        level
    })
    .await
    .expect("a released routed task with an eligible idle node is offered within one poll");
    assert_eq!(level, LEVEL);
    assert!(
        !decisions()
            .iter()
            .any(|(_, reason)| reason == "project_paused"),
        "released, the task is no longer skipped"
    );
}

#[tokio::test]
async fn unrouted_task_is_not_offered_when_routing_is_on_and_is_offered_when_off() {
    let mut c = setup().await;
    on_the_router(&mut c).await;
    routing(&c, true).await;
    assert_eq!(not_offered(&c).await, 0, "a wait is not a refusal");
    assert!(history(&c).await.is_empty(), "waiting writes no route");
    assert_eq!(holds(&c).await, 0, "waiting is not a hold");
    // The wait is recorded once for the playbook owner, which asks for a route from it.
    let wanted: Vec<(i64, i64, i64, Uuid, Uuid)> = sqlx::query_as(
        "SELECT wanted_version,task_version,emitted_at_ms,workspace_id,project_id FROM route_needed_emissions WHERE task_id=$1",
    )
    .bind(c.env.lineage.task_id)
    .fetch_all(&c.env.env.pool)
    .await
    .unwrap();
    let l = &c.env.lineage;
    assert_eq!(wanted.len(), 1);
    assert!(wanted[0].0 >= 1, "the task version that waits");
    assert_eq!(wanted[0].1..=wanted[0].2, 0..=0, "nothing asked yet");
    assert_eq!((wanted[0].3, wanted[0].4), (l.workspace_id, l.project_id));
    // Off, an unrouted task runs on the project's default level.
    routing(&c, false).await;
    assert_eq!(offered_on(&c).await, DEFAULT);
    assert_eq!(decided(&c).await, (json!("standard-medium"), None));
}

/// Codex review 1: a task that waits at the head of the ready list does not hide the ready
/// tasks behind it. When the head page offers nothing, each poll also reads one further page.
#[tokio::test]
async fn a_waiting_task_at_the_head_does_not_hide_the_ready_tasks_behind_it() {
    let mut c = setup().await;
    on_the_router(&mut c).await;
    routing(&c, true).await;
    c.mode.store(11, Ordering::SeqCst);
    assert_eq!(not_offered(&c).await, 0);
    let wanted: Vec<Uuid> = sqlx::query_scalar(
        "SELECT task_id FROM route_needed_emissions ORDER BY wanted_at_ms,task_id",
    )
    .fetch_all(&c.env.env.pool)
    .await
    .unwrap();
    assert_eq!(
        wanted.len(),
        2,
        "the task on the second page waits for a route too"
    );
    assert!(wanted.contains(&c.env.lineage.task_id) && wanted.contains(&c.second_task));
}

/// A released head task can be offered again immediately. The next poll
/// still reaches the eligible task on page two before repeating the head.
#[tokio::test]
async fn successful_head_offer_yields_to_the_next_ready_page() {
    let c = setup().await;
    c.mode.store(11, Ordering::SeqCst);
    let (status, body) = poll_offered(&c).await;
    assert_eq!(status, 200, "{body}");
    let ControlReply::Poll(mut page) = decode_reply(&serde_json::to_vec(&body).unwrap()).unwrap()
    else {
        panic!("{body}")
    };
    let first = page.offers.remove(0).offered.offer;
    assert_eq!(first.manifest.bindings.task_id, c.env.lineage.task_id);
    fail_and_release(&c, first.binding.attempt_id).await;
    assert_eq!(offered_task(&c).await, c.second_task);
}

/// Tasks recorded as waiting for a route.
async fn waiting(c: &Case) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM route_needed_emissions")
        .fetch_one(&c.env.env.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn changed_router_inputs_refresh_once_before_the_first_attempt() {
    let mut c = setup().await;
    on_the_router(&mut c).await;
    routing(&c, true).await;
    route(&c, "standard-high", &[]);
    let edit: aq_human_work::TaskEdit = serde_json::from_value(json!({
        "operation_id":Uuid::new_v4(), "project_id":c.env.lineage.project_id,
        "expected_version":"3", "body":"Use the current checkout alone"
    }))
    .unwrap();
    let node =
        json!({"body":"Compare earlier commits", "metadata":c.metadata.lock().unwrap().clone()});
    let patch = edit.patch(&node).unwrap();
    *c.metadata.lock().unwrap() = patch["metadata"].clone();
    assert_eq!(not_offered(&c).await, 0);
    assert_eq!(attempts(&c).await, 0);
    assert_eq!(history(&c).await, [None]);
    assert_eq!(waiting(&c).await, 1);
    route(&c, "standard-high", &[]);
    assert_eq!(offered_task(&c).await, c.env.lineage.task_id);
    assert_eq!(attempts(&c).await, 1);
    assert_eq!(history(&c).await, [None]);
}

/// Slot two's own replacement assessment releases the predecessor after placement.
/// Publishing the first route would let the next poll invalidate a live offer.
#[tokio::test]
async fn a_replacement_waits_for_rerouting_after_releasing_its_predecessor() {
    use super::node_slots;
    use crate::common::native_offer::{assembled_in_slot, fail};

    let mut c = setup().await;
    on_the_router(&mut c).await;
    routing(&c, true).await;
    route(&c, "standard-high", &[]);
    node_slots::register(&c, 2, None).await;
    let first = node_slots::offered(&c, 1).await;
    fail(&c, first.offered.offer.binding.attempt_id).await;

    assert!(node_slots::poll_slot(&c, 2).await.is_empty());
    assembled_in_slot(&c, 2).await;
    assert_eq!(attempts(&c).await, 1);
    assert_eq!(history(&c).await, [None]);
    assert_eq!(stored_route(&c), None);
    assert_eq!((skips(&c).await, holds(&c).await), (0, 0));

    route(&c, "standard-high", &[]);
    c.metadata.lock().unwrap()["aq:route"]["a"] = json!(1);
    let next = node_slots::offered(&c, 2).await;
    assert_eq!(
        next.offered.offer.manifest.bindings.task_id,
        c.env.lineage.task_id
    );
    assert_eq!(attempts(&c).await, 2);
    assert_eq!(history(&c).await, [None]);
}

/// A router route is for the attempts the task had when it was written. After a later
/// attempt ended, the task is routed again: a failure may change the level.
#[tokio::test]
async fn a_task_retried_after_routing_is_routed_again() {
    let mut c = setup().await;
    on_the_router(&mut c).await;
    routing(&c, true).await;
    route(&c, "standard-high", &[]);
    let (status, body) = poll_offered(&c).await;
    assert_eq!(status, 200, "{body}");
    let ControlReply::Poll(mut page) = decode_reply(&serde_json::to_vec(&body).unwrap()).unwrap()
    else {
        panic!("{body}")
    };
    assert_eq!(waiting(&c).await, 0, "a routed task does not wait");
    fail_and_release(&c, page.offers.remove(0).offered.offer.binding.attempt_id).await;
    // The route was written before that attempt ended (`a` 0 < 1 ended attempt).
    for _ in 0..3 {
        let (status, body) = poll(&c).await;
        assert_eq!(status, 200, "{body}");
        assert!(offered(&body).is_empty(), "{body}");
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    assert_eq!(attempts(&c).await, 1, "not offered on the outdated route");
    assert_eq!(stored_route(&c), None, "the outdated route is cleared");
    assert_eq!(history(&c).await, [None]);
    assert_eq!(
        (skips(&c).await, holds(&c).await),
        (0, 0),
        "a wait, not a refusal"
    );
    assert_eq!(waiting(&c).await, 1, "and a route is asked for");
    // A route written after that attempt ended (`a` 1) is placed.
    let again = json!({"c":"standard-high","h":[],"p":[],"pf":[],"l":null,"i":"any","d":null,"s":"router","n":2,"a":1});
    *c.metadata.lock().unwrap() = json!({"aq:route": again});
    let (status, body) = poll_offered(&c).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(attempts(&c).await, 2);
    // Codex review 6: placement saw it routed, so it no longer waits for a route.
    let still: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM route_needed_emissions WHERE wanted_at_ms IS NOT NULL",
    )
    .fetch_one(&c.env.env.pool)
    .await
    .unwrap();
    assert_eq!(still, 0);
}

#[tokio::test]
async fn partial_result_raises_the_next_attempt_one_route_step() {
    use crate::common::native_offer::fail;
    use axum::{body::Body, http::Request};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    let mut c = setup().await;
    on_the_router(&mut c).await;
    super::holds::owner_actions(&mut c).await;
    routing(&c, true).await;
    route(&c, "standard-medium", &[]);
    let (status, body) = poll_offered(&c).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(offered(&body), [DEFAULT]);
    let ControlReply::Poll(mut page) = decode_reply(&serde_json::to_vec(&body).unwrap()).unwrap()
    else {
        panic!("{body}");
    };
    let prior = page.offers.remove(0).offered.offer.binding.attempt_id;
    let pool = &c.env.env.pool;
    let result = Uuid::new_v4();
    fail(&c, prior).await;
    let mut tx = pool.begin().await.unwrap();
    // Seed the same stopped/result owner facts as the neighboring replacement
    // fixtures. The hold, routing write, selection and offer run normally.
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO profiled_result_reports(report_id,attempt_id,node_id,operation_id,report_bytes,
           report_digest,receipt_bytes,outcome_artifact_id)
         VALUES($1,$2,$3,$4,$5,encode(sha256($5),'hex'),'{}'::bytea,$4)",
    )
    .bind(result)
    .bind(prior)
    .bind(c.env.env.node)
    .bind(Uuid::new_v4())
    .bind(br#"{"outcome":"success"}"#.as_slice())
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query("INSERT INTO profiled_result_heads VALUES($1,$2)")
        .bind(prior)
        .bind(result)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    let operation = Uuid::new_v4();
    let (project, task) = (c.env.lineage.project_id, c.env.lineage.task_id);
    let request = json!({"params": {
        "project_id": project, "task_id": task, "operation_id": operation,
        "mode": "publish", "reason": "Acceptance criterion two is incomplete.",
        "release_condition": "Include evidence for criterion two.",
        "partial_result_id": result
    }});
    let reply = aq_server::build_admin_router(c.env.env.state.clone())
        .oneshot(
            Request::post("/api/v1/commands/task.delivery.hold")
                .header("x-aq-dev-email", "owner@localhost")
                .header("x-aq-request", "1")
                .header("content-type", "application/json")
                .body(Body::from(request.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = reply.status();
    let body = reply.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    let review: (String, Uuid) =
        sqlx::query_as("SELECT verdict,evidence_id FROM routing_result_reviews WHERE report_id=$1")
            .bind(result)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(review, ("partial_result".to_owned(), operation));

    // Delivery reworks the result and the scheduler releases the old claim.
    super::holds::record_delivery_return_settlement(pool, prior, result).await;
    sqlx::query(
        "INSERT INTO delivery_decisions(result_id,task_id,decision,reason,decided_at_ms,update_from_main)
         VALUES($1,$2,'returned','checks_failed',1000,false)",
    )
    .bind(result)
    .bind(task)
    .execute(pool)
    .await
    .unwrap();
    fail_and_release(&c, prior).await;
    assert_eq!(offered_on(&c).await, LEVEL);
    let routes = history(&c).await;
    let written = routes[0].as_ref().unwrap();
    assert_eq!(routes.len(), 1);
    assert_eq!(written.ended_attempts, 1);
    assert_eq!(written.reasons[0].code, "retry_after_result_review");
    assert!(written.reasons[0].detail.contains(&result.to_string()));
}

#[tokio::test]
async fn an_unreadable_route_is_cleared_and_a_class_with_no_level_document_holds_the_task() {
    let mut c = setup().await;
    on_the_router(&mut c).await;
    routing(&c, true).await;
    // A route that cannot be read is cleared, keeping the task's other metadata.
    *c.metadata.lock().unwrap() = json!({"aq:route": {"c": "simple-wrong"}, "aq:priority": 1});
    assert_eq!(not_offered(&c).await, 0, "a route to redo is not a refusal");
    assert_eq!(*c.metadata.lock().unwrap(), json!({"aq:priority": 1}));
    assert_eq!(
        history(&c).await,
        [None],
        "the clear is in the route history"
    );
    // `deep-max` is a class the router may name, and no level document has that id: the
    // task is held with the reason. It is not routed again and not run on another level.
    route(&c, "deep-max", &[]);
    assert_eq!(not_offered(&c).await, 0, "a hold is not a refusal");
    assert!(stored_route(&c).is_some(), "the route is left alone");
    assert_eq!(history(&c).await, [None]);
    assert_eq!((skips(&c).await, holds(&c).await), (0, 0), "read live");
    let readiness = super::holds::work(&c, c.env.lineage.task_id).await;
    assert_eq!(readiness["state"], "held", "{readiness}");
    let reason = &readiness["reasons"][0];
    assert_eq!(reason["code"], "level_missing", "{readiness}");
    assert_eq!(reason["level"], "deep-max");
    assert_eq!(
        reason["message"],
        "AQ does not offer this task: it was routed to `deep-max`, and no intelligence profile `deep-max` exists. Add that intelligence profile in Settings or route the task again."
    );
    // Once the level exists the task is offered on it.
    let level = roles::level("deep-max", &[("fixture-a", "model-a", "high")]);
    let pool = &c.env.env.pool;
    roles::save(pool, c.env.actor, Kind::Intelligence, "deep-max", &level).await;
    assert_eq!(offered_on(&c).await, "intelligence:deep-max");
}

/// Review finding 2: a running routed attempt is counted in its class profile's capacity
/// cell, not the router's, so a cell limit holds for routed work. The class profile's model
/// is not among the router's candidates.
#[tokio::test]
async fn a_running_routed_attempt_occupies_the_cell_of_its_level() {
    use aq_swarm_settings::admission::{Cell, check};
    let mut c = setup().await;
    on_the_router(&mut c).await;
    routing(&c, true).await;
    let pool = c.env.env.pool.clone();
    let cell = |class: &str| Cell {
        provider: "fixture-a".into(),
        intelligence_class: class.into(),
    };
    let limits = json!({"cell_limits":[
        {"provider":"fixture-a","intelligence_class":"standard-high","limit":1},
        {"provider":"fixture-a","intelligence_class":"standard-medium","limit":1}]});
    sqlx::query("UPDATE swarm_settings SET limits=$1 WHERE singleton")
        .bind(limits)
        .execute(&pool)
        .await
        .unwrap();
    route(&c, "standard-high", &[]);
    assert_eq!(offered_on(&c).await, LEVEL);
    let mut conn = pool.acquire().await.unwrap();
    // The admission check the offer path makes for the next task of each cell.
    let routed = check(&mut conn, Some(&cell("standard-high")))
        .await
        .unwrap();
    assert!(
        routed.is_some(),
        "a second routed task of the class is not admitted"
    );
    let unrouted = check(&mut conn, Some(&cell("standard-medium")))
        .await
        .unwrap();
    assert_eq!(unrouted, None, "a task on another level still is");
}

/// An attempt recorded before roles and profiles has no launches in its decision. It still
/// holds capacity: it is counted, unclassified, and nothing of an old catalog is read.
#[tokio::test]
async fn an_attempt_recorded_before_roles_is_counted_unclassified() {
    use aq_swarm_settings::admission::counts;
    let mut c = setup().await;
    on_the_router(&mut c).await;
    routing(&c, true).await;
    let pool = c.env.env.pool.clone();
    route(&c, "standard-high", &[]);
    assert_eq!(offered_on(&c).await, LEVEL);
    let mut tx = pool.begin().await.unwrap();
    let running = |all: Vec<aq_swarm_settings::admission::Count>| -> Vec<(String, u32)> {
        (all.into_iter().filter(|n| n.running > 0))
            .map(|n| (n.intelligence_class, n.running))
            .collect()
    };
    assert_eq!(
        running(counts(&mut tx).await.unwrap()),
        [("standard-high".to_owned(), 1)]
    );
    // The decision as an attempt from before roles recorded it: it names a
    // catalog, not a role snapshot. A decision is sealed, so the guard is
    // off for this rolled-back transaction only.
    sqlx::raw_sql(
        "ALTER TABLE intelligence_decisions DISABLE TRIGGER USER;
         UPDATE intelligence_decisions SET decision = jsonb_set(
             decision #- '{inputs,launches}' #- '{inputs,project,role_snapshot_digest}',
             '{inputs,project,catalog_digest}', to_jsonb(repeat('a',64)))",
    )
    .execute(&mut *tx)
    .await
    .unwrap();
    assert_eq!(
        running(counts(&mut tx).await.unwrap()),
        [("__unclassified".to_owned(), 1)]
    );
    // Its node revoked, the attempt can never report a stop: it holds no capacity
    // and no longer blocks every limited cell of its provider.
    sqlx::query(
        "UPDATE nodes SET revoked_at=now() WHERE id IN (SELECT node_id FROM execution_attempts)",
    )
    .execute(&mut *tx)
    .await
    .unwrap();
    assert_eq!(running(counts(&mut tx).await.unwrap()), []);
    tx.rollback().await.unwrap();
}

#[tokio::test]
async fn unknown_harness_preference_keeps_the_routed_level_eligible() {
    let mut c = setup().await;
    on_the_router(&mut c).await;
    c.mode.store(7, Ordering::SeqCst);
    route(&c, "standard-high", &["claude-code"]);
    let prior = stored_route(&c);
    provider_offer(&c, "fixture-a", CLASS_MODEL).await;
    assert_eq!(stored_route(&c), prior);
    assert_eq!(holds(&c).await, 0);
}

/// An unavailable level with no eligible candidate leaves the next ready task schedulable.
#[tokio::test]
async fn a_level_without_an_available_candidate_does_not_fail_the_poll() {
    let mut c = setup().await;
    on_the_router(&mut c).await;
    let mut scope = c.env.input.observations[0].scope.clone();
    scope.model = Some(CLASS_MODEL.into());
    let revision: i64 =
        sqlx::query_scalar("SELECT revision FROM intelligence_registry WHERE singleton")
            .fetch_one(&c.env.env.pool)
            .await
            .unwrap();
    let observation = json!({"operation_id":Uuid::new_v4(),"expected_revision":revision,"sequence":1,
        "scope":scope,"state":"quota_unavailable","ttl_ms":30_000,"cooldown_ms":20_000});
    let app = aq_server::build_admin_router(c.env.env.state.clone());
    let path = "/api/intelligence/observations";
    let (status, body) =
        crate::common::selection::call(&app, path, Some(observation), "owner@localhost").await;
    assert_eq!(status, 200, "{body}");
    c.mode.store(7, Ordering::SeqCst);
    pinned_route(&c, "standard-high");
    assert_eq!(offered_task(&c).await, c.second_task);
    assert!(
        stored_route(&c).is_some(),
        "the route is valid, so it is kept"
    );
    assert_eq!(holds(&c).await, 0);
}

async fn two_provider_capacity_case() -> Case {
    use crate::common::native_offer::setup_with_secondary_provider;

    let c = setup_with_secondary_provider().await;
    let pool = &c.env.env.pool;
    let level = format!(
        "{}| anthropic | model-b | high | claude |\n",
        roles::level("standard-high", &[("fixture-a", "model-a", "high")])
    );
    roles::save(
        pool,
        c.env.actor,
        Kind::Intelligence,
        "standard-high",
        &level,
    )
    .await;
    // Availability of both provider accounts is independent of the swarm caps.
    let mut scope = c.env.input.observations[1].scope.clone();
    scope.provider = "anthropic".into();
    let revision: i64 =
        sqlx::query_scalar("SELECT revision FROM intelligence_registry WHERE singleton")
            .fetch_one(pool)
            .await
            .unwrap();
    let observation = json!({"operation_id":Uuid::new_v4(),"expected_revision":revision,"sequence":1,
        "scope":scope,"state":"available","ttl_ms":30_000,"cooldown_ms":0});
    let (status, body) = crate::common::selection::call(
        &c.env.env.app,
        "/api/intelligence/observations",
        Some(observation),
        "owner@localhost",
    )
    .await;
    assert_eq!(status, 200, "{body}");
    route(&c, "standard-high", &[]);
    c
}

async fn limits(c: &Case, preferred: u32, secondary: u32) {
    let limits = json!({"cell_limits": [
        {"provider":"fixture-a", "intelligence_class":"standard-high", "limit":preferred},
        {"provider":"anthropic", "intelligence_class":"standard-high", "limit":secondary},
    ]});
    sqlx::query("UPDATE swarm_settings SET limits=$1,revision=revision+1 WHERE singleton")
        .bind(limits)
        .execute(&c.env.env.pool)
        .await
        .unwrap();
}

async fn provider_offer(
    c: &Case,
    provider: &str,
    model: &str,
) -> aq_admission::startup::NativeOffer {
    let (status, body) = poll_offered(c).await;
    assert_eq!(status, 200, "{body}");
    let ControlReply::Poll(mut page) = decode_reply(&serde_json::to_vec(&body).unwrap()).unwrap()
    else {
        panic!("{body}");
    };
    page.validate_for(&c.request).unwrap();
    assert_eq!(page.offers.len(), 1, "{body}");
    let offer = page.offers.remove(0);
    let manifest = &offer.offered.offer.manifest;
    assert_eq!(manifest.bindings.task_id, c.env.lineage.task_id);
    assert_eq!(manifest.intelligence_profile.id.as_str(), LEVEL);
    assert_eq!(manifest.model.provider.as_str(), provider);
    assert_eq!(manifest.model.model.as_str(), model);
    let selection: Value = sqlx::query_scalar(
        "SELECT selection->'choice' FROM intelligence_attempt_selections WHERE attempt_id=$1",
    )
    .bind(manifest.bindings.attempt_id)
    .fetch_one(&c.env.env.pool)
    .await
    .unwrap();
    assert_eq!(selection["provider"], provider);
    assert_eq!(selection["model"], model);
    offer
}

async fn assert_capacity_wait(c: &Case) {
    let (status, body) = poll(c).await;
    assert_eq!(status, 200, "{body}");
    assert!(offered(&body).is_empty(), "{body}");
    assembled(c).await;
    assert_eq!(
        attempts(c).await,
        0,
        "capacity wait cannot publish an attempt"
    );
    assert_eq!(holds(c).await, 0, "capacity wait is transient");
    assert_eq!(
        skips(c).await,
        0,
        "capacity wait cannot consume a successor retry"
    );
    let denied: Option<String> =
        sqlx::query_scalar("SELECT reason FROM swarm_waiting WHERE task_id=$1")
            .bind(c.env.lineage.task_id)
            .fetch_optional(&c.env.env.pool)
            .await
            .unwrap();
    assert_eq!(
        denied.as_deref(),
        Some(aq_swarm_settings::admission::CEILING)
    );
}

#[tokio::test]
async fn provider_capacity_keeps_the_preferred_choice_when_both_cells_are_open() {
    let c = two_provider_capacity_case().await;
    limits(&c, 1, 1).await;
    provider_offer(&c, "fixture-a", "model-a").await;
}

#[tokio::test]
async fn provider_capacity_wait_ignores_an_excluded_opencode_refusal() {
    use aq_role_settings::refusals::{self, OfferRefusal, RefusedTask};

    let mut c = two_provider_capacity_case().await;
    let mut decisions = aq_server::test_support::scheduling_decisions(&mut c.env.env.state);
    let (project, task) = (c.env.lineage.project_id, c.env.lineage.task_id);
    let pool = &c.env.env.pool;
    let execution = roles::execution(8192).replace(
        &format!("harnesses: [claude, {}]", roles::HARNESS),
        &format!("harnesses: [claude, {}, opencode]", roles::HARNESS),
    );
    roles::save(pool, c.env.actor, Kind::Execution, "sandbox", &execution).await;
    let owner_route = json!({"aq:route":{
        "c":"standard-high","h":[roles::HARNESS],"p":["fixture-a"],"pf":[],
        "l":null,"i":"any","d":null,"s":"owner","n":1
    }});
    *c.metadata.lock().unwrap() = owner_route.clone();
    let level = |candidates: &[(&str, &str, &str)]| {
        format!(
            "{}| ollama | local-model | default | opencode |\n",
            roles::level("standard-high", candidates)
        )
    };
    // With no capacity wait, the excluded candidate still explains the node's
    // skip. Its missing inventory cannot establish a refusal for this route.
    roles::save(
        pool,
        c.env.actor,
        Kind::Intelligence,
        "standard-high",
        &level(&[("fixture-a", "unobserved-model", "high")]),
    )
    .await;
    limits(&c, 1, 1).await;
    let (status, body) = poll(&c).await;
    assert_eq!(status, 200, "{body}");
    assert!(offered(&body).is_empty(), "{body}");
    assembled(&c).await;
    assert!(decisions().contains(&(Some(task), "node_opencode_route_unavailable".into())));
    let waiting: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM swarm_waiting WHERE task_id=$1)")
            .bind(task)
            .fetch_one(pool)
            .await
            .unwrap();
    assert!(!waiting);
    let refusal = refusals::shown(pool, task).await;
    assert!(
        refusal.is_none(),
        "excluded candidate persisted a refusal: {refusal:?}"
    );

    roles::save(
        pool,
        c.env.actor,
        Kind::Intelligence,
        "standard-high",
        &level(&[("fixture-a", "model-a", "high")]),
    )
    .await;
    c.request.operation_id = Uuid::new_v4();
    limits(&c, 0, 1).await;
    assert_capacity_wait(&c).await;
    let refusal = refusals::shown(pool, task).await;
    assert!(
        refusal.is_none(),
        "excluded candidate persisted a refusal: {refusal:?}"
    );
    let work = format!("/api/human/projects/{project}/tasks/{task}/work");
    let read = async || {
        let (status, body) =
            crate::common::selection::call(&c.env.env.app, &work, None, "owner@localhost").await;
        assert_eq!(status, 200, "{body}");
        body["data"]["readiness"].clone()
    };
    let first = read().await;
    assert_eq!(first["state"], "waiting", "{first}");
    assert_eq!(
        first["reasons"][0]["code"],
        aq_swarm_settings::admission::CEILING
    );

    // A refusal recorded before the fix may outlive the poll that wrote it.
    refusals::record(
        pool,
        RefusedTask { task, project },
        &OfferRefusal::NodeOpenCodeRouteUnavailable {
            node_id: c.env.env.node,
            provider: "ollama".into(),
            model: "local-model".into(),
        },
        (c.env.env.state.clock)().timestamp_millis(),
    )
    .await;
    let stored = refusals::shown(pool, task).await.unwrap();
    assert_eq!(stored["code"], "node_opencode_route_unavailable");
    let with_legacy_refusal = read().await;
    assert_eq!(with_legacy_refusal, first);

    sqlx::query("DELETE FROM swarm_waiting WHERE task_id=$1")
        .bind(task)
        .execute(pool)
        .await
        .unwrap();
    {
        let mut metadata = c.metadata.lock().unwrap();
        metadata["aq:route"]["h"] = json!(["opencode"]);
        metadata["aq:route"]["p"] = json!(["ollama"]);
    }
    let opencode_only = super::holds::work(&c, task).await;
    assert_eq!(opencode_only["state"], "held", "{opencode_only}");
    let mut labelled = stored.clone();
    labelled["label"] = json!("Required tool unavailable");
    labelled["ends_when"] = json!("AQ retries when a suitable worker provides the required tool.");
    assert_eq!(opencode_only["reasons"], json!([labelled]));
    *c.metadata.lock().unwrap() = owner_route;
    limits(&c, 1, 1).await;
    c.request.operation_id = Uuid::new_v4();
    provider_offer(&c, "fixture-a", "model-a").await;
    assert!(refusals::shown(&c.env.env.pool, task).await.is_none());
}

/// Self-repair R11: a provider limit takes its account out of selection until the reset.
/// The next offer goes to the other account; past the reset the account is offered again
/// by itself.
#[tokio::test]
async fn a_provider_limit_sends_the_next_offer_to_another_account_until_its_reset() {
    use crate::common::native_offer::post;
    let c = two_provider_capacity_case().await;
    limits(&c, 2, 2).await;
    let pool = &c.env.env.pool;
    let free = |attempt: Uuid| {
        let c = &c;
        async move {
            // The node gives the offer back, so the task is ready for the next poll.
            let body =
                json!({"attempt_id": attempt, "stage": "preparation", "error": "gave it back"});
            let (state, credential) = (&c.env.env.state, &c.env.env.credential);
            let body = serde_json::to_vec(&body).unwrap();
            let r = post(state, credential, "/v2/worker/launch-failure", body).await;
            assert_eq!(r.status(), 200);
        }
    };
    let first = provider_offer(&c, "fixture-a", "model-a").await;
    let first = first.offered.offer.binding.attempt_id;
    let now = (c.env.env.state.clock)().timestamp_millis();
    let mut conn = pool.acquire().await.unwrap();
    let limited =
        aq_machine_control::provider_limit::record(&mut conn, first, (now + 60_000, true), now)
            .await
            .unwrap()
            .expect("the attempt has a sealed selection");
    drop(conn);
    assert_eq!(limited.provider, "fixture-a");
    assert!(limited.newly && limited.text(first).contains(&limited.account));
    free(first).await;
    let second = provider_offer(&c, "anthropic", "model-b").await;
    // The reset passes: nothing else has to happen for the account to be offered again.
    sqlx::query("UPDATE provider_account_limits SET unavailable_until_ms=$1")
        .bind(now)
        .execute(pool)
        .await
        .unwrap();
    free(second.offered.offer.binding.attempt_id).await;
    provider_offer(&c, "fixture-a", "model-a").await;
}

#[tokio::test]
async fn provider_capacity_waits_for_the_secondary_without_consuming_attempts() {
    use crate::common::native_offer::prepare_request;
    use aq_server::{profiled_execution::initial_grant, worker_api};

    let mut c = two_provider_capacity_case().await;
    limits(&c, 0, 0).await;
    assert_capacity_wait(&c).await;
    limits(&c, 0, 1).await;
    let offer = provider_offer(&c, "anthropic", "model-b").await;
    assert_eq!(offer.offered.offer.binding.assignment_generation, 1);
    assert_eq!(attempts(&c).await, 1);
    assert_eq!(skips(&c).await, 0);
    assert_eq!(holds(&c).await, 0);
    let (_, _, request, _) = prepare_request(&mut c, &offer).await;
    limits(&c, 1, 1).await;
    let mut headers = axum::http::HeaderMap::new();
    headers.insert(
        "authorization",
        format!("Bearer {}", c.env.env.credential).parse().unwrap(),
    );
    let auth = worker_api::authenticate_context(&c.env.env.state, &headers)
        .await
        .unwrap();
    initial_grant::prepare(&c.env.env.state, &auth, &request, Uuid::new_v4())
        .await
        .expect("the sealed secondary selection succeeds after preferred capacity reopens");
    let _: uuid::Uuid = sqlx::query_scalar(
        "SELECT attempt_id FROM profiled_authority_hot WHERE attempt_id=$1 AND state->>'status'='granted'",
    )
    .bind(offer.offered.offer.binding.attempt_id)
    .fetch_one(&c.env.env.pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn provider_capacity_can_use_an_alternate_for_legacy_owner_and_playbook_routes() {
    for source in ["owner", "router"] {
        let c = two_provider_capacity_case().await;
        let legacy = json!({"c":"standard-high","h":[roles::HARNESS],"p":["fixture-a"],"pf":[],
            "l":null,"i":"pinned","d":null,"s":source,"n":1});
        *c.metadata.lock().unwrap() = json!({"aq:route": legacy});
        limits(&c, 0, 1).await;
        provider_offer(&c, "anthropic", "model-b").await;
        assert_eq!(stored_route(&c), Some(legacy));
        assert_eq!(holds(&c).await, 0);
        assert_eq!(skips(&c).await, 0);
    }
}

#[tokio::test]
async fn owner_harness_order_agrees_with_admission_wait_and_uses_open_capacity() {
    let mut c = two_provider_capacity_case().await;
    let mut decisions = aq_server::test_support::scheduling_decisions(&mut c.env.env.state);
    let (project, task) = (c.env.lineage.project_id, c.env.lineage.task_id);
    let owner_route = json!({"c":"standard-high","h":["claude",roles::HARNESS],"p":[],
        "pf":[],"l":null,"i":"any","d":null,"s":"owner","n":2});
    *c.metadata.lock().unwrap() = json!({"aq:route": owner_route});

    // The profile lists the alternate harness first. With both cells full, the
    // capacity wait names the first otherwise eligible harness on the owner route.
    limits(&c, 0, 0).await;
    assert_capacity_wait(&c).await;
    assert!(decisions().contains(&(Some(task), "admission_wait".into())));
    let (status, body) = crate::common::selection::call(
        &c.env.env.app,
        &format!("/api/human/projects/{project}/tasks/{task}/work"),
        None,
        "owner@localhost",
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let readiness = &body["data"]["readiness"];
    assert_eq!(readiness["state"], "waiting", "{body}");
    let reason = &readiness["reasons"][0];
    assert_eq!(reason["code"], aq_swarm_settings::admission::CEILING);
    assert_eq!(reason["provider"], "anthropic");
    assert_eq!(reason["intelligence_class"], "standard-high");

    // Open capacity for the first harness only. The other full cell must not
    // leave a readiness wait or an admission_wait decision on the new poll.
    limits(&c, 0, 1).await;
    c.request.operation_id = Uuid::new_v4();
    provider_offer(&c, "anthropic", "model-b").await;
    assert!(!decisions().contains(&(Some(task), "admission_wait".into())));
    let waiting: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM swarm_waiting WHERE task_id=$1)")
            .bind(task)
            .fetch_one(&c.env.env.pool)
            .await
            .unwrap();
    assert!(!waiting, "placement clears the previous readiness wait");
}

/// A current owner route (`task.route.set` stores `i: any`) limits the harnesses: the
/// scheduler uses the routed harness when it has room, waits for its full cell, or
/// reports that no node advertises the harnesses the route requires.
#[tokio::test]
async fn provider_capacity_honors_a_current_owner_harness_route() {
    use aq_swarm_settings::admission::{CEILING, HARNESS_UNAVAILABLE};

    let owner = |harnesses: &[&str]| json!({"c":"standard-high","h":harnesses,"p":[],"pf":[],"l":null,"i":"any","d":null,"s":"owner","n":1});
    let c = two_provider_capacity_case().await;
    *c.metadata.lock().unwrap() = json!({"aq:route": owner(&["claude"])});
    limits(&c, 1, 1).await;
    provider_offer(&c, "anthropic", "model-b").await;
    drop(c);

    let mut c = two_provider_capacity_case().await;
    let mut decisions = aq_server::test_support::scheduling_decisions(&mut c.env.env.state);
    let (project, task) = (c.env.lineage.project_id, c.env.lineage.task_id);
    let pool = &c.env.env.pool;
    let work = format!("/api/human/projects/{project}/tasks/{task}/work");
    let admission = format!("/api/human/projects/{project}/tasks/{task}/admission");
    let capacity = format!("/api/projects/{project}/admission-capacity");
    let read = async |path: &str| {
        let (status, body) =
            crate::common::selection::call(&c.env.env.app, path, None, "owner@localhost").await;
        assert_eq!(status, 200, "{body}");
        body
    };

    // Occupy the only slot in the Gemini provider/class cell from a separate node.
    limits(&c, 1, 1).await;
    let node = crate::common::sealed::node(pool).await;
    let reservation = Uuid::new_v4();
    sqlx::query("INSERT INTO manual_agent_sessions(id,actor_id,node_id,project_id,spec,status,stage,created_at_ms,updated_at_ms) VALUES($1,$2,$3,$4,$5,'preparing','Preparing',1,1)")
        .bind(reservation).bind(c.env.actor).bind(node).bind(project)
        .bind(json!({"provider":"fixture-a","intelligence_class":"standard-high"}))
        .execute(pool).await.unwrap();

    *c.metadata.lock().unwrap() = json!({"aq:route": owner(&["opencode", "antigravity"])});
    #[cfg(feature = "project_environments")]
    {
        let before = read(&work).await;
        let ready = &before["data"]["readiness"];
        assert_eq!(ready["state"], "waiting", "{ready}");
        assert_eq!(ready["reasons"][0]["code"], HARNESS_UNAVAILABLE);
        assert_eq!(ready["reasons"][0]["intelligence_class"], "standard-high");
    }
    let (status, body) = poll(&c).await;
    assert_eq!(status, 200, "{body}");
    assert!(offered(&body).is_empty(), "{body}");
    assembled(&c).await;
    assert_eq!(attempts(&c).await, 0);
    let missing = read(&work).await;
    assert_eq!(
        missing["data"]["readiness"]["state"], "waiting",
        "{missing}"
    );
    let reason = &missing["data"]["readiness"]["reasons"][0];
    assert_eq!(reason["code"], HARNESS_UNAVAILABLE);
    assert_eq!(reason["harnesses"], json!(["antigravity", "opencode"]));
    assert_eq!(read(&capacity).await["candidate_count"], 0);
    assert!(decisions().contains(&(Some(task), "route_all_excluded".into())));
    c.mode.store(READY_WITHOUT_BLOCKERS, Ordering::SeqCst);
    let inspection = read(&admission).await;
    let schema: Value = serde_json::from_str(include_str!(
        "../../../../../protocol/human-graph/v1/schema.json"
    ))
    .unwrap();
    assert!(
        aq_agent_api::check(&schema, &schema, &inspection),
        "{inspection}"
    );
    assert_eq!(inspection["data"]["graph_ready"], true, "{inspection}");
    assert_eq!(
        inspection["data"]["admission"],
        json!({"state":"excluded","reason":{"code":HARNESS_UNAVAILABLE,
            "harnesses":["antigravity","opencode"]}}),
    );
    let machine = aq_server::build_worker_router_with_owner_app(
        c.env.env.state.clone(),
        c.env.env.app.clone(),
    );
    use crate::common::supervisor::{supervised, supervisor_token};
    for scope in [Some(project), None] {
        let token = supervisor_token(&c.env.env.state, pool, scope).await;
        let (status, view) = supervised(
            &machine,
            &token,
            "task.admission.inspect",
            json!({"project_id":project,"task_id":task}),
        )
        .await;
        assert_eq!(status, 200, "{view}");
        assert_eq!(view["data"]["admission"], inspection["data"]["admission"]);
    }
    c.mode.store(0, Ordering::SeqCst);

    let wait = async || {
        sqlx::query_as::<_, (i64, i64)>(
            "SELECT observed_at_ms,expires_at_ms FROM swarm_waiting WHERE task_id=$1",
        )
        .bind(task)
        .fetch_one(pool)
        .await
        .unwrap()
    };
    let parked = wait().await;
    assert_eq!(parked.1, i64::MAX);
    for _ in 0..3 {
        c.request.operation_id = Uuid::new_v4();
        let (status, body) = poll(&c).await;
        assert_eq!(status, 200, "{body}");
        assert!(offered(&body).is_empty(), "{body}");
        assembled(&c).await;
        assert_eq!(wait().await, parked);
        assert_eq!(decisions(), [(Some(task), HARNESS_UNAVAILABLE.into())]);
    }

    *c.metadata.lock().unwrap() = json!({"aq:route": owner(&[roles::HARNESS])});
    c.request.operation_id = Uuid::new_v4();
    assert_capacity_wait(&c).await;
    let full = read(&work).await;
    assert_eq!(full["data"]["readiness"]["reasons"][0]["code"], CEILING);
    assert!(decisions().contains(&(Some(task), "admission_wait".into())));

    sqlx::query("UPDATE manual_agent_sessions SET status='stopped',stopped_at_ms=2 WHERE id=$1")
        .bind(reservation)
        .execute(pool)
        .await
        .unwrap();
    c.request.operation_id = Uuid::new_v4();
    provider_offer(&c, "fixture-a", "model-a").await;
    let wait: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM swarm_waiting WHERE task_id=$1)")
            .bind(task)
            .fetch_one(pool)
            .await
            .unwrap();
    assert!(!wait, "placement clears the previous capacity wait");
}

#[tokio::test]
async fn routed_harness_wait_wakes_when_enrolled_node_advertises_harness() {
    let mut c = two_provider_capacity_case().await;
    let mut decisions = aq_server::test_support::scheduling_decisions(&mut c.env.env.state);
    let (pool, node, task) = (&c.env.env.pool, c.env.env.node, c.env.lineage.task_id);
    let expected = vec![roles::HARNESS.to_owned()];
    let route = json!({"c":"standard-high","h":expected,"p":[],"pf":[],"l":null,"i":"any","d":null,"s":"owner","n":1});
    *c.metadata.lock().unwrap() = json!({"aq:route": route});

    let read_inventory = "SELECT snapshot FROM intelligence_node_snapshots WHERE node_id=$1";
    let inventory: Value = sqlx::query_scalar(read_inventory)
        .bind(node)
        .fetch_one(pool)
        .await
        .unwrap();
    let mut unrelated = inventory.clone();
    unrelated["harnesses"]
        .as_array_mut()
        .unwrap()
        .retain(|h| h["harness"] != roles::HARNESS);
    let advertise = async |snapshot: &Value| {
        sqlx::query("UPDATE intelligence_node_snapshots SET snapshot=$2 WHERE node_id=$1")
            .bind(node)
            .bind(snapshot)
            .execute(pool)
            .await
            .unwrap();
    };
    let mut empty = inventory.clone();
    empty["harnesses"] = json!([]);
    advertise(&empty).await;
    let (status, body) = poll(&c).await;
    assert_eq!(status, 200, "{body}");
    assert!(offered(&body).is_empty(), "{body}");
    assembled(&c).await;
    let parked = async || {
        aq_swarm_settings::admission::parked_harnesses(pool, &[task])
            .await
            .unwrap()
    };
    assert_eq!(parked().await.get(&task), Some(&expected));

    advertise(&unrelated).await;
    assert_eq!(
        parked().await.get(&task),
        Some(&expected),
        "unrelated inventory leaves the task parked"
    );

    // Enrollment: a new node's first inventory advertises the harness.
    let enrolled = crate::common::sealed::node(pool).await;
    sqlx::query("INSERT INTO intelligence_node_snapshots(node_id,boot_id,sequence,revision,snapshot) VALUES($1,$2,1,1,$3)")
        .bind(enrolled).bind(Uuid::new_v4()).bind(&inventory)
        .execute(pool).await.unwrap();
    assert!(
        parked().await.is_empty(),
        "a newly enrolled node's matching inventory wakes the task at commit"
    );
    // Woken, the task is evaluated again. This node cannot serve it, but the
    // enrolled node can, so it is not parked again.
    decisions();
    c.request.operation_id = Uuid::new_v4();
    let (status, body) = poll(&c).await;
    assert_eq!(status, 200, "{body}");
    assembled(&c).await;
    let polled = decisions();
    assert!(polled.iter().any(|(id, _)| *id == Some(task)), "{polled:?}");
    assert!(parked().await.is_empty(), "{polled:?}");
    // Once the enrolled node is revoked no node advertises the harness again.
    sqlx::query("UPDATE nodes SET revoked_at=now() WHERE id=$1")
        .bind(enrolled)
        .execute(pool)
        .await
        .unwrap();
    c.request.operation_id = Uuid::new_v4();
    let (status, body) = poll(&c).await;
    assert_eq!(status, 200, "{body}");
    assert!(offered(&body).is_empty(), "{body}");
    assembled(&c).await;
    assert_eq!(parked().await.get(&task), Some(&expected));

    // A capability update of an enrolled node wakes the task and admits it.
    advertise(&inventory).await;
    assert!(
        parked().await.is_empty(),
        "matching inventory wakes the task at commit"
    );
    c.request.operation_id = Uuid::new_v4();
    provider_offer(&c, "fixture-a", "model-a").await;
}

#[tokio::test]
async fn provider_capacity_wait_does_not_charge_a_blocked_successor() {
    let c = two_provider_capacity_case().await;
    limits(&c, 1, 1).await;
    let first = provider_offer(&c, "fixture-a", "model-a").await;
    fail_and_release(&c, first.offered.offer.binding.attempt_id).await;
    limits(&c, 0, 0).await;
    for _ in 0..2 {
        let (status, body) = poll(&c).await;
        assert_eq!(status, 200, "{body}");
        assert!(offered(&body).is_empty(), "{body}");
        assembled(&c).await;
    }
    assert_eq!(attempts(&c).await, 1, "only the stopped predecessor exists");
    assert_eq!(skips(&c).await, 0);
    assert_eq!(holds(&c).await, 0);
    limits(&c, 0, 1).await;
    let successor = provider_offer(&c, "anthropic", "model-b").await;
    assert_eq!(successor.offered.offer.binding.assignment_generation, 2);
    assert_eq!(attempts(&c).await, 2);
}

#[tokio::test]
async fn provider_capacity_lost_at_publication_leaves_the_rest_of_the_poll_eligible() {
    use std::time::Duration;

    let c = two_provider_capacity_case().await;
    limits(&c, 1, 1).await;
    c.mode.store(13, Ordering::SeqCst);
    let fill = async {
        tokio::time::timeout(Duration::from_secs(15), c.observation_entered.acquire())
            .await
            .expect("the first task reached its final retention inspection")
            .unwrap()
            .forget();
        // This class can lose its provider slot while the second task's
        // default class remains available.
        limits(&c, 0, 1).await;
        c.mode.store(7, Ordering::SeqCst);
        c.observation_resume.add_permits(1);
    };
    let ((status, body), ()) = tokio::join!(poll(&c), fill);
    assert_eq!(status, 200, "{body}");
    // The request can return before its background assembler. Do not poll
    // again: only continuation of this assembly can publish the second task.
    assembled(&c).await;
    let claimed: Vec<Uuid> = sqlx::query_scalar("SELECT task_id FROM execution_attempts")
        .fetch_all(&c.env.env.pool)
        .await
        .unwrap();
    assert_eq!(claimed, [c.second_task]);
    let exports: i64 = sqlx::query_scalar("SELECT count(*) FROM profiled_source_exports")
        .fetch_one(&c.env.env.pool)
        .await
        .unwrap();
    assert_eq!(
        exports, 1,
        "the second task adopted the first task's verified export"
    );
    assert_eq!(holds(&c).await, 0);
    assert_eq!(skips(&c).await, 0);
}

/// The saved automatic route predates the opt-out. An owner can explicitly
/// choose the same class while the automatic router remains enabled.
#[tokio::test]
async fn automatic_opt_out_rejects_an_old_router_route_and_allows_an_owner_route() {
    let mut c = setup().await;
    let level = roles::open_level("standard-high", &[("fixture-a", CLASS_MODEL, "high")]).replace(
        "---\n## Candidates",
        "automatic_routing: false\n---\n## Candidates",
    );
    let pool = &c.env.env.pool;
    roles::save(
        pool,
        c.env.actor,
        Kind::Intelligence,
        "standard-high",
        &level,
    )
    .await;
    c.env.snapshot = roles::active(pool).await;
    routing(&c, true).await;
    let state = &c.env.env.state;
    let class = "standard-high".parse().unwrap();
    assert!(
        aq_server::routing::class_assigned(state, class)
            .await
            .unwrap()
    );
    let options = aq_server::routing::options(state).await.unwrap();
    assert!(!options.classes.contains_key(&class));
    assert!(!options.described.contains_key(&class));
    route(&c, "standard-high", &[]);
    not_offered(&c).await;
    let refusal: String =
        sqlx::query_scalar("SELECT refusal->>'code' FROM task_offer_refusals WHERE task_id=$1")
            .bind(c.env.lineage.task_id)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(refusal, "route_approval_missing");
    c.metadata.lock().unwrap()["aq:route"]["s"] = json!("owner");
    c.request.operation_id = Uuid::new_v4();
    let offered = tokio::time::timeout(std::time::Duration::from_secs(30), offered_on(&c))
        .await
        .expect("the explicit owner route must be admitted");
    assert_eq!(offered, LEVEL);
}
