//! P5: launch health belongs to the node and harness. Launch failures in a row on one
//! pair stop back-to-back offers to it; the task itself is never held for them.
use super::*;
use crate::common::native_offer::{Case, post};
use aq_server::profiled_execution::no_grant;

async fn decline(c: &Case, attempt: Uuid) {
    let body = serde_json::json!({"attempt_id": attempt, "stage": "preparation",
        "error": "docker image pull failed"});
    let r = post(
        &c.env.env.state,
        &c.env.env.credential,
        "/v2/worker/launch-failure",
        serde_json::to_vec(&body).unwrap(),
    )
    .await;
    assert_eq!(r.status(), 200);
}

#[tokio::test]
async fn legacy_admission_races_do_not_count_as_harness_failures() {
    let c = setup().await;
    let (status, body) = poll_offered(&c).await;
    assert_eq!(status, 200, "{body}");
    decline(&c, poll_offers(&body)[0].offered.offer.binding.attempt_id).await;
    let before = health(&c).await;
    for reason in [
        "pinned phase execution inputs changed",
        "capability snapshot changed",
        "installed capability snapshot changed",
    ] {
        let (status, body) = poll_offered(&c).await;
        assert_eq!(status, 200, "{body}");
        let attempt = poll_offers(&body)[0].offered.offer.binding.attempt_id;
        let error =
            format!("reserve_with_workspaces: {reason}: native endpoint returned 409 Conflict");
        let body =
            serde_json::json!({"attempt_id": attempt, "stage": "preparation", "error": error});
        let response = post(
            &c.env.env.state,
            &c.env.env.credential,
            "/v2/worker/launch-failure",
            serde_json::to_vec(&body).unwrap(),
        )
        .await;
        assert_eq!(response.status(), 200);
        let detail: String = sqlx::query_scalar(
            "SELECT detail FROM profiled_never_granted_closures WHERE attempt_id=$1 AND reason='worker_declined'",
        ).bind(attempt).fetch_one(&c.env.env.pool).await.unwrap();
        assert_eq!(detail, format!("admission_race: preparation: {error}"));
        assert_eq!(health(&c).await, before, "{reason}");
        // Replaying a decline must not change the classification or streak.
        let replay = post(
            &c.env.env.state,
            &c.env.env.credential,
            "/v2/worker/launch-failure",
            serde_json::to_vec(&body).unwrap(),
        )
        .await;
        assert_eq!(replay.status(), 200);
        assert_eq!(health(&c).await, before);
    }
}

/// Agreed aq-worker 626def77 contract: the existing decline adds `reason: admission_race`.
#[tokio::test]
async fn typed_admission_races_are_recorded_without_harness_failures() {
    let c = setup().await;
    for index in 0..4 {
        let stage = if index == 3 {
            "s".repeat(64)
        } else {
            "preparation".into()
        };
        let error = if index == 3 {
            "é".repeat(512)
        } else {
            "admission retry limit reached".into()
        };
        let (status, body) = poll_offered(&c).await;
        assert_eq!(status, 200, "{body}");
        let attempt = poll_offers(&body)[0].offered.offer.binding.attempt_id;
        let body = serde_json::json!({
            "attempt_id": attempt,
            "stage": stage,
            "error": error,
            "reason": "admission_race",
        });
        let response = post(
            &c.env.env.state,
            &c.env.env.credential,
            "/v2/worker/launch-failure",
            serde_json::to_vec(&body).unwrap(),
        )
        .await;
        assert_eq!(response.status(), 200);
        let detail: String = sqlx::query_scalar(
            "SELECT detail FROM profiled_never_granted_closures WHERE attempt_id=$1 AND reason='worker_declined'",
        ).bind(attempt).fetch_one(&c.env.env.pool).await.unwrap();
        if index == 3 {
            assert_eq!(
                detail,
                format!("admission_race: {}: {}", "s".repeat(64), "é".repeat(509))
            );
        } else {
            assert_eq!(
                detail,
                "admission_race: preparation: admission retry limit reached"
            );
        }
        let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM node_harness_launch_health")
            .fetch_one(&c.env.env.pool)
            .await
            .unwrap();
        assert_eq!(rows, 0);
    }
    // The race never puts a healthy pair into backoff.
    let (status, body) = poll_offered(&c).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(poll_offers(&body).len(), 1);
}

/// Two-worker recovery (task 5b943b35): on a loaded runner the selection an offer rests on
/// (fresh for 30 s) expired before the node's `/v1/worker/profiled-v2/proposal`, whose
/// admission fence answered a redacted `409 Conflict`. The node declined each attempt with
/// that 409 and the pair was excluded as `node_harness_launch_failing` after three, so the
/// task never started. A 409 the fence still gives the attempt is an admission race: it is
/// recorded but never counts toward the streak, and the pair keeps getting offers.
#[tokio::test]
async fn preparation_conflicts_the_admission_fence_still_refuses_are_not_launch_failures() {
    let c = setup().await;
    // One more than the streak limit (3): counted, these would stop offers to the pair.
    for _ in 0..4 {
        let (status, body) = poll_offered(&c).await;
        assert_eq!(status, 200, "{body}");
        let attempt = poll_offers(&body)[0].offered.offer.binding.attempt_id;
        c.env.env.time.fetch_add(30_001, Ordering::SeqCst);
        // What the node sends after the fence refused its proposal (aq-node-service
        // `LaunchFailure::decline` of "attempt .. failed at preparation: <error>").
        let body = serde_json::json!({"attempt_id": attempt, "stage": "preparation",
            "error": "native endpoint returned 409 Conflict"});
        let response = post(
            &c.env.env.state,
            &c.env.env.credential,
            "/v2/worker/launch-failure",
            serde_json::to_vec(&body).unwrap(),
        )
        .await;
        assert_eq!(response.status(), 200);
        c.env.env.time.fetch_sub(30_001, Ordering::SeqCst);
        let detail: String = sqlx::query_scalar(
            "SELECT detail FROM profiled_never_granted_closures WHERE attempt_id=$1 AND reason='worker_declined'",
        ).bind(attempt).fetch_one(&c.env.env.pool).await.unwrap();
        assert_eq!(
            detail,
            "admission_race: preparation: native endpoint returned 409 Conflict"
        );
        let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM node_harness_launch_health")
            .fetch_one(&c.env.env.pool)
            .await
            .unwrap();
        assert_eq!(rows, 0, "an admission refusal is not a launch failure");
    }
    let (status, body) = poll_offered(&c).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(poll_offers(&body).len(), 1, "the pair is not excluded");
}

/// Two-worker recovery, failed-handoff (task cf4810ab, run 51580828204): the node declined
/// eight preparations in a row with the fence's 409. Each was kept out of the pair's launch
/// health, but its never-granted closure still counted toward `max_never_granted_offers` (8),
/// so the task was held as `never_granted_retry_bound_exhausted` and never started. Races do
/// not count toward that bound; real launch failures of the same task still exhaust it.
#[tokio::test]
async fn admission_races_do_not_exhaust_the_never_granted_bound_but_launch_failures_do() {
    let mut c = setup().await;
    // A small task bound, and the pair's launch health off, so only the task bound decides.
    common::native_offer::pin_policy(&mut c, |d| {
        d.max_never_granted_offers = 2;
        d.launch_failure_streak_limit = 0;
    })
    .await;
    let tasks = [c.env.lineage.task_id, c.second_task];
    let pool = c.env.env.pool.clone();
    let counts = |task| {
        let pool = pool.clone();
        async move { no_grant::attempt_counts(&pool, task).await.unwrap() }
    };
    // Five races, more than the bound of two: the task keeps getting offers.
    for race in 1..=5 {
        let (status, body) = poll_offered(&c).await;
        assert_eq!(status, 200, "{body}");
        let attempt = poll_offers(&body)[0].offered.offer.binding.attempt_id;
        c.env.env.time.fetch_add(30_001, Ordering::SeqCst);
        let body = serde_json::json!({"attempt_id": attempt, "stage": "preparation",
            "error": "native endpoint returned 409 Conflict"});
        let response = post(
            &c.env.env.state,
            &c.env.env.credential,
            "/v2/worker/launch-failure",
            serde_json::to_vec(&body).unwrap(),
        )
        .await;
        assert_eq!(response.status(), 200);
        c.env.env.time.fetch_sub(30_001, Ordering::SeqCst);
        let mut races = 0;
        for task in tasks {
            let n = counts(task).await;
            assert_eq!(n.never_granted, 0, "a race is not a never-granted offer");
            assert!(
                !n.never_granted_bound_exhausted(),
                "a race excluded the task"
            );
            races += n.admission_races;
        }
        assert_eq!(races, race);
    }
    // Real launch failures: the task offered is excluded at its bound of two.
    let mut failed = std::collections::BTreeSet::new();
    for _ in 0..2 {
        let (status, body) = poll_offered(&c).await;
        assert_eq!(status, 200, "{body}");
        let attempt = poll_offers(&body)[0].offered.offer.binding.attempt_id;
        let task: Uuid =
            sqlx::query_scalar("SELECT task_id FROM execution_attempts WHERE attempt_id=$1")
                .bind(attempt)
                .fetch_one(&pool)
                .await
                .unwrap();
        failed.insert(task);
        decline(&c, attempt).await;
    }
    // The fixture offers its first ready task only, so both failures are of that one.
    assert_eq!(failed.len(), 1, "{failed:?}");
    let task = *failed.first().unwrap();
    let n = counts(task).await;
    assert_eq!(n.never_granted, 2, "only real launch failures count");
    assert!(n.admission_races > 0, "the task also had the races");
    assert!(n.never_granted_bound_exhausted());
    not_offered(&c).await;
}

#[tokio::test]
async fn unrelated_preparation_conflicts_still_count_as_harness_failures() {
    let c = setup().await;
    for (index, error) in [
        "native endpoint returned 409 Conflict",
        "execution cancelled: native endpoint returned 409 Conflict",
        "not pinned phase execution inputs changed: native endpoint returned 409 Conflict",
    ]
    .into_iter()
    .enumerate()
    {
        let (status, body) = poll_offered(&c).await;
        assert_eq!(status, 200, "{body}");
        let attempt = poll_offers(&body)[0].offered.offer.binding.attempt_id;
        let body =
            serde_json::json!({"attempt_id": attempt, "stage": "preparation", "error": error});
        let response = post(
            &c.env.env.state,
            &c.env.env.credential,
            "/v2/worker/launch-failure",
            serde_json::to_vec(&body).unwrap(),
        )
        .await;
        assert_eq!(response.status(), 200);
        assert_eq!(health(&c).await.0, index as i32 + 1);
    }
    not_offered(&c).await;
}

async fn attempts(c: &Case) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM execution_attempts")
        .fetch_one(&c.env.env.pool)
        .await
        .unwrap()
}

/// A poll, after its assembly ended, published no attempt.
async fn not_offered(c: &Case) {
    let before = attempts(c).await;
    let (status, body) = poll(c).await;
    assert_eq!(status, 200, "{body}");
    assembled(c).await;
    assert!(poll_offers(&body).is_empty(), "{body}");
    assert_eq!(attempts(c).await, before, "no attempt published");
}

async fn health(c: &Case) -> (i32, bool, String, String) {
    sqlx::query_as(
        "SELECT streak,notified,harness,last_error FROM node_harness_launch_health
          WHERE node_id=$1 AND harness<>'other'",
    )
    .bind(c.env.env.node)
    .fetch_one(&c.env.env.pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn launch_failures_in_a_row_stop_offers_to_their_node_and_harness_until_it_changes() {
    let mut c = setup().await;
    let pool = c.env.env.pool.clone();
    // Each failed launch frees its task at once: no per-task wait between them.
    let mut harness = String::new();
    for streak in 1..=3 {
        let (status, body) = poll_offered(&c).await;
        assert_eq!(status, 200, "{body}");
        let offer = poll_offers(&body).remove(0);
        harness = offer.offered.offer.manifest.harness.harness.as_str().into();
        decline(&c, offer.offered.offer.binding.attempt_id).await;
        let (counted, notified, _, error) = health(&c).await;
        assert_eq!(counted, streak);
        assert_eq!(notified, streak == 3, "told once the limit is reached");
        assert_eq!(error, "preparation: docker image pull failed");
    }
    // The pair is inside its backoff: no offer to it, though the task is ready.
    not_offered(&c).await;
    // Another harness's streak does not hold this one; the pair's own does.
    sqlx::query("UPDATE node_harness_launch_health SET harness='other' WHERE node_id=$1")
        .bind(c.env.env.node)
        .execute(&pool)
        .await
        .unwrap();
    let (status, body) = poll_offered(&c).await;
    assert_eq!(status, 200, "{body}");
    let offer = poll_offers(&body).remove(0);
    decline(&c, offer.offered.offer.binding.attempt_id).await;
    sqlx::query("UPDATE node_harness_launch_health SET streak=3 WHERE node_id=$1 AND harness=$2")
        .bind(c.env.env.node)
        .bind(&harness)
        .execute(&pool)
        .await
        .unwrap();
    not_offered(&c).await;
    // A new worker build ends the streak.
    sqlx::query("DELETE FROM node_harness_launch_health WHERE harness='other'")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE node_harness_launch_health SET worker_build='older' WHERE node_id=$1")
        .bind(c.env.env.node)
        .execute(&pool)
        .await
        .unwrap();
    let (status, body) = poll_offered(&c).await;
    assert_eq!(status, 200, "{body}");
    decline(&c, poll_offers(&body)[0].offered.offer.binding.attempt_id).await;
    // A failure under the new build starts the streak again at one.
    assert_eq!(health(&c).await.0, 1);
    // A new boot ends it too.
    let build: String = sqlx::query_scalar("SELECT worker_version FROM nodes WHERE id=$1")
        .bind(c.env.env.node)
        .fetch_one(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE node_harness_launch_health SET streak=3,boot_id=$2,worker_build=$3 WHERE node_id=$1")
        .bind(c.env.env.node)
        .bind(Uuid::new_v4())
        .bind(&build)
        .execute(&pool)
        .await
        .unwrap();
    let (status, body) = poll_offered(&c).await;
    assert_eq!(status, 200, "{body}");
    let attempt = poll_offers(&body)[0].offered.offer.binding.attempt_id;
    // A launch that reaches the agent's first turn makes the pair healthy again.
    let mut conn = pool.acquire().await.unwrap();
    aq_machine_control::launch_health::succeeded(&mut conn, attempt)
        .await
        .unwrap();
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM node_harness_launch_health")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(rows, 0);
    decline(&c, attempt).await;
    drop(conn);
    // With the limit Setting at 0 a streak never stops offers.
    sqlx::query("UPDATE node_harness_launch_health SET streak=5,boot_id=$2 WHERE node_id=$1")
        .bind(c.env.env.node)
        .bind(c.request.identity.boot_id)
        .execute(&pool)
        .await
        .unwrap();
    not_offered(&c).await;
    common::native_offer::pin_policy(&mut c, |d| d.launch_failure_streak_limit = 0).await;
    let (status, body) = poll_offered(&c).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(poll_offers(&body).len(), 1);
}

async fn report(c: &Case, attempt: Uuid, stage: &str, error: &str) -> Value {
    let body = serde_json::json!({"attempt_id": attempt, "stage": stage, "error": error});
    let r = post(
        &c.env.env.state,
        &c.env.env.credential,
        "/v2/worker/launch-failure",
        serde_json::to_vec(&body).unwrap(),
    )
    .await;
    assert_eq!(r.status(), 200);
    serde_json::from_slice(&r.into_body().collect().await.unwrap().to_bytes()).unwrap()
}

async fn streaks(c: &Case) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM node_harness_launch_health")
        .fetch_one(&c.env.env.pool)
        .await
        .unwrap()
}

/// Self-repair R12: the worker's own admission-race path declines with the stage
/// `admission_race` or `admission_race_exhausted` and no reason field. Neither adds to the
/// pair's streak, and neither is a never-granted offer of the task's bound.
#[tokio::test]
async fn the_workers_admission_race_stages_add_nothing_to_the_streak() {
    let c = setup().await;
    for (stage, detail) in [
        ("admission_race", "admission_race: admission inputs changed"),
        (
            "admission_race_exhausted",
            "admission_race: admission_race_exhausted: admission inputs changed",
        ),
    ] {
        let (status, body) = poll_offered(&c).await;
        assert_eq!(status, 200, "{body}");
        let attempt = poll_offers(&body)[0].offered.offer.binding.attempt_id;
        report(&c, attempt, stage, "admission inputs changed").await;
        let recorded: String = sqlx::query_scalar(
            "SELECT detail FROM profiled_never_granted_closures WHERE attempt_id=$1",
        )
        .bind(attempt)
        .fetch_one(&c.env.env.pool)
        .await
        .unwrap();
        assert_eq!(recorded, detail);
        assert_eq!(streaks(&c).await, 0, "{stage}");
    }
    for task in [c.env.lineage.task_id, c.second_task] {
        let n = no_grant::attempt_counts(&c.env.env.pool, task)
            .await
            .unwrap();
        assert_eq!(n.never_granted, 0, "a race is not a never-granted offer");
    }
}

/// Self-repair R12: a node that could not reach the server, or whose sandbox disk was
/// below its headroom, says nothing about its harness: no streak. The decline is still
/// recorded with the worker's error.
#[tokio::test]
async fn transport_errors_and_low_sandbox_disk_add_nothing_to_the_streak() {
    let c = setup().await;
    for error in [
        "phase transport failed; disposition unknown",
        "reserve_with_workspaces: native request transport failed; disposition unknown",
        "native grant withheld: sandbox_disk_headroom_unavailable: 1 available, 9 required",
    ] {
        let (status, body) = poll_offered(&c).await;
        assert_eq!(status, 200, "{body}");
        let attempt = poll_offers(&body)[0].offered.offer.binding.attempt_id;
        let reply = report(&c, attempt, "preparation", error).await;
        assert_eq!(reply["reason"], "worker_declined", "{reply}");
        assert_eq!(streaks(&c).await, 0, "{error}");
    }
    // A real launch failure of the same pair still counts.
    let (status, body) = poll_offered(&c).await;
    assert_eq!(status, 200, "{body}");
    decline(&c, poll_offers(&body)[0].offered.offer.binding.attempt_id).await;
    assert_eq!(health(&c).await.0, 1);
}

/// Self-repair R12: an offer window that runs out keeps what the worker last reported as
/// the closure's detail in `task.work`.
#[tokio::test]
async fn an_expired_offer_window_records_what_the_worker_last_reported() {
    let c = setup().await;
    let (status, body) = poll_offered(&c).await;
    assert_eq!(status, 200, "{body}");
    let attempt = poll_offers(&body)[0].offered.offer.binding.attempt_id;
    c.env.env.time.fetch_add(30_001, Ordering::SeqCst);
    let closed = no_grant::close_expired(&c.env.env.state, c.env.env.node, attempt)
        .await
        .unwrap()
        .expect("the window ran out");
    assert_eq!(closed.proof.reason, "offer_expired");
    let mut conn = c.env.env.pool.acquire().await.unwrap();
    let shown = aq_profiled_state::replacement_sql::early_closure(&mut conn, (Some(attempt), None))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(shown["reason"], "offer_expired");
    let detail = shown["detail"].as_str().unwrap();
    assert!(
        detail.starts_with(
            "the worker never accepted the offer; the server last heard from its node at "
        ),
        "{detail}"
    );
}

/// Self-repair R12: the streak ends at the first agent turn the server observes on the
/// pair, without waiting for that attempt's result.
#[tokio::test]
async fn the_streak_clears_at_the_first_observed_agent_turn() {
    use aq_machine_control::launch_health::{Limits, backing_off};
    let c = setup().await;
    let pool = c.env.env.pool.clone();
    for _ in 0..3 {
        let (status, body) = poll_offered(&c).await;
        assert_eq!(status, 200, "{body}");
        decline(&c, poll_offers(&body)[0].offered.offer.binding.attempt_id).await;
    }
    not_offered(&c).await;
    // Past the backoff the pair gets its one launch; while it runs, no other task.
    sqlx::query("UPDATE node_harness_launch_health SET last_failed_at_ms=last_failed_at_ms-30001")
        .execute(&pool)
        .await
        .unwrap();
    let (status, body) = poll_offered(&c).await;
    assert_eq!(status, 200, "{body}");
    let attempt = poll_offers(&body)[0].offered.offer.binding.attempt_id;
    let now = c.env.env.time.load(Ordering::SeqCst);
    let harness = health(&c).await.2;
    let other_task = || async {
        let pair = (c.env.env.node, harness.as_str(), c.request.identity.boot_id);
        let limits = Limits {
            streak_limit: 3,
            initial_delay_ms: 30_000,
            max_delay_ms: 300_000,
        };
        let mut conn = pool.acquire().await.unwrap();
        backing_off(&mut conn, pair, Uuid::new_v4(), now, limits)
            .await
            .unwrap()
    };
    assert!(other_task().await.is_some(), "one launch at a time");
    sqlx::query("INSERT INTO observation_nodes(node_id) VALUES($1) ON CONFLICT DO NOTHING")
        .bind(c.env.env.node)
        .execute(&pool)
        .await
        .unwrap();
    let event = |sequence: i64, kind: &'static str| {
        let (pool, node, lineage) = (pool.clone(), c.env.env.node, c.env.lineage.task_id);
        async move {
            sqlx::query("INSERT INTO observation_events(event_id,node_id,sequence,lineage_id,attempt_id,recorded_at_ms,record,decision) VALUES($1,$2,$3,$4,$5,$6,$7,'{}')")
                .bind(Uuid::new_v4()).bind(node).bind(sequence).bind(lineage).bind(attempt).bind(now + sequence)
                .bind(serde_json::json!({"body":{"kind":{"kind":kind}}}))
                .execute(&pool).await.unwrap();
        }
    };
    let streak: (Uuid, String, Uuid, String, Uuid) = sqlx::query_as(
        "SELECT node_id,harness,boot_id,worker_build,last_attempt_id FROM node_harness_launch_health",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    // Token usage is not a turn.
    event(1, "usage").await;
    assert!(other_task().await.is_some());
    assert_eq!(health(&c).await.0, 3);
    event(2, "turn_boundary").await;
    assert_eq!(other_task().await, None, "the pair is healthy again");
    assert_eq!(streaks(&c).await, 0);
    // A later streak on the pair is not ended by the further turns of that attempt: it
    // was already taking turns before the failure, so they say nothing about a launch now.
    sqlx::query("INSERT INTO node_harness_launch_health(node_id,harness,boot_id,worker_build,streak,last_attempt_id,last_error,last_failed_at_ms) VALUES($1,$2,$3,$4,3,$5,'docker image pull failed',$6)")
        .bind(streak.0).bind(&streak.1).bind(streak.2).bind(&streak.3).bind(streak.4).bind(now + 3)
        .execute(&pool).await.unwrap();
    event(4, "tool_started").await;
    assert!(other_task().await.is_some(), "an older attempt's turn");
    assert_eq!(health(&c).await.0, 3);
}

async fn repair(c: &Case) {
    for (n, task) in [c.env.lineage.task_id, c.second_task]
        .into_iter()
        .enumerate()
    {
        sqlx::query(
            "INSERT INTO delivery_repairs(repair_task,original_task,original_result,project_id,
               repository_id,repository_generation,pull_request,failing_head,failure,graph_request,
               created_at_ms,linked)
             VALUES($1,$2,$3,$4,$5,1,$6,$7,'{}','{}',1,TRUE)",
        )
        .bind(task)
        .bind(Uuid::new_v4())
        .bind(Uuid::new_v4())
        .bind(c.env.lineage.project_id)
        .bind(Uuid::new_v4())
        .bind(n as i64 + 1)
        .bind("a".repeat(40))
        .execute(&c.env.env.pool)
        .await
        .unwrap();
    }
}

/// P9: a repair task starts on another task's branch, so only a node whose worker registers
/// `leased_branch_v1` is offered it; the refusal names the capability.
#[tokio::test]
async fn a_repair_task_is_not_offered_to_a_worker_without_leased_branches() {
    let c = setup().await;
    repair(&c).await;
    not_offered(&c).await;
    let refusal: Value = sqlx::query_scalar(
        "SELECT refusal FROM task_offer_refusals WHERE task_id=$1 OR task_id=$2 LIMIT 1",
    )
    .bind(c.env.lineage.task_id)
    .bind(c.second_task)
    .fetch_one(&c.env.env.pool)
    .await
    .unwrap();
    assert_eq!(refusal["code"], "node_lacks_capability", "{refusal}");
    assert_eq!(refusal["capability"], "leased_branch_v1");
    assert_eq!(refusal["node_id"], serde_json::json!(c.env.env.node));
}

#[tokio::test]
async fn a_repair_task_is_offered_to_a_worker_that_registers_leased_branches() {
    let c = common::native_offer::setup_source_features().await;
    repair(&c).await;
    let (status, body) = poll_offered(&c).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(poll_offers(&body).len(), 1, "{body}");
}
