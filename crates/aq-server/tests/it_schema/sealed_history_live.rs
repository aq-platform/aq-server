//! Spec 0008 phase A: the live definition, usage, limits and holds (migration 0103).
use crate::common::sealed;
use uuid::Uuid;

const NOW: i64 = 1_800_000_000_000;

#[tokio::test]
async fn attempt_live_follows_the_hold_and_the_status() {
    let db = aq_server::test_support::TestDb::create().await;
    let _store = db.store().await;
    let pool = db.pool().await;
    let mut tx = sealed::replica(&pool).await;
    let held = sealed::attempt(&mut tx, true, None).await;
    let held_finished = sealed::attempt(&mut tx, true, Some("finished")).await;
    let released_granted = sealed::attempt(&mut tx, false, Some("granted")).await;
    let released_finished = sealed::attempt(&mut tx, false, Some("finished")).await;
    let released_never = sealed::attempt(&mut tx, false, Some("never_granted")).await;
    tx.commit().await.unwrap();
    let mut got = Vec::new();
    for id in [
        held,
        held_finished,
        released_granted,
        released_finished,
        released_never,
        Uuid::new_v4(),
    ] {
        let live: bool = sqlx::query_scalar("SELECT sealed_attempt_live($1)")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
        got.push(live);
    }
    assert_eq!(got, vec![true, true, true, false, false, false]);
}

#[tokio::test]
async fn artifact_usage_counts_live_links_and_pending_rows_only() {
    let db = aq_server::test_support::TestDb::create().await;
    let _store = db.store().await;
    let pool = db.pool().await;
    let (p, q) = (Uuid::new_v4(), Uuid::new_v4());
    let mut tx = sealed::replica(&pool).await;
    let live = sealed::attempt(&mut tx, true, None).await;
    let settled = sealed::attempt(&mut tx, false, Some("finished")).await;
    let a1 = sealed::artifact(&mut tx, p, NOW - 5_000_000).await;
    sealed::link_artifact(&mut tx, settled, a1).await;
    sealed::link_artifact(&mut tx, live, a1).await;
    let a2 = sealed::artifact(&mut tx, p, NOW - 5_000_000).await;
    sealed::link_artifact(&mut tx, settled, a2).await;
    sealed::artifact(&mut tx, p, NOW - 1_000).await;
    sealed::artifact(&mut tx, p, NOW - 700_000).await;
    sealed::artifact(&mut tx, q, NOW - 1_000).await;
    tx.commit().await.unwrap();
    assert_eq!(
        sealed::usage(&pool, "admission_artifacts", Some(p), NOW, None).await,
        (3, 3, 2, 2)
    );
}

#[tokio::test]
async fn admission_release_and_unattached_expiry_clear_pressure_without_deleting_retention() {
    let db = aq_server::test_support::TestDb::create().await;
    let _store = db.store().await;
    let pool = db.pool().await;
    let project = Uuid::new_v4();
    let mut tx = sealed::replica(&pool).await;
    let released = sealed::attempt(&mut tx, true, Some("finished")).await;
    let owner_held = sealed::attempt(&mut tx, true, Some("finished")).await;
    // Even an old artifact stays charged while its owner holds the attempt.
    let preserved = sealed::artifact(&mut tx, project, NOW - 700_000).await;
    sealed::link_artifact(&mut tx, owner_held, preserved).await;
    let linked = sealed::artifact(&mut tx, project, NOW).await;
    sealed::link_artifact(&mut tx, released, linked).await;
    // Unattached uploads from offer assembly age from creation, not release.
    for _ in 0..447 {
        sealed::artifact(&mut tx, project, NOW).await;
    }
    tx.commit().await.unwrap();

    for (at, charged, needed, recent) in [
        (NOW, 449, 1, 447),
        (NOW + 1, 448, 0, 447),
        (NOW + 600_000, 448, 0, 447),
        (NOW + 600_001, 1, 0, 0),
    ] {
        if at == NOW + 1 {
            let mut tx = sealed::replica(&pool).await;
            sqlx::query("UPDATE execution_attempts SET holds_task=false WHERE attempt_id=$1")
                .bind(released)
                .execute(&mut *tx)
                .await
                .unwrap();
            tx.commit().await.unwrap();
        }
        let cap =
            aq_swarm::admission::read(&mut pool.acquire().await.unwrap(), &[project], at, true)
                .await
                .unwrap()
                .pop()
                .expect("capacity must stay numeric after the last hold clears");
        assert_eq!(cap.project.charged_artifacts, charged, "at {at}");
        assert_eq!(cap.project.artifacts_needed, needed, "at {at}");
        assert_eq!(cap.recent_unattached, recent, "at {at}");
        assert_eq!(
            cap.recent_unattached_expires_at_ms,
            (recent > 0).then_some(NOW + 600_001)
        );
        let usage = sealed::usage(&pool, "admission_artifacts", Some(project), at, None).await;
        assert_eq!((cap.server.charged_artifacts, charged), (usage.0, usage.2));
        let held = aq_history_caps::holds(
            &mut pool.acquire().await.unwrap(),
            &[],
            &[project],
            aq_history_caps::Snapshot::new(at as u64, None),
        )
        .await
        .unwrap();
        assert_eq!(held.is_empty(), needed == 0);
        if needed == 0 {
            assert_eq!(cap.candidate_count, 0);
            assert!(cap.candidates.is_empty());
        }
    }
    let retained: (i64, i64) = sqlx::query_as(
        "SELECT count(*),min(retain_until_ms-created_at_ms) FROM admission_artifacts WHERE owner_key=$1",
    )
    .bind(project.to_string())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(retained, (449, 86_400_000));
}

#[tokio::test]
async fn admission_capacity_under_another_history_hold_returns_zero_budgets_instead_of_null() {
    let db = aq_server::test_support::TestDb::create().await;
    let _store = db.store().await;
    let pool = db.pool().await;
    let project = Uuid::new_v4();
    // The poll's project_history_capacity_hold also covers source-export caps.
    // No admission artifacts are charged, so this used to return no row/null.
    let mut tx = sealed::replica(&pool).await;
    for _ in 0..16 {
        sealed::export(&mut tx, project, "pending", 1_048_577).await;
    }
    tx.commit().await.unwrap();
    let held = aq_history_caps::holds(
        &mut pool.acquire().await.unwrap(),
        &[],
        &[project],
        aq_history_caps::Snapshot::new(NOW as u64, None),
    )
    .await
    .unwrap();
    assert!(held.iter().any(|hold| hold.kind == "source_exports"));
    assert!(held.iter().all(|hold| hold.kind != "admission_artifacts"));
    let rows = aq_swarm::admission::read(&mut pool.acquire().await.unwrap(), &[project], NOW, true)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    let cap = serde_json::to_value(&rows[0]).unwrap();
    assert_eq!(cap["project_id"], serde_json::json!(project));
    for scope in ["project", "server"] {
        for field in [
            "charged_artifacts",
            "charged_bytes",
            "artifacts_needed",
            "bytes_needed",
        ] {
            assert_eq!(cap[scope][field], 0);
        }
    }
    assert_eq!(cap["recent_unattached"], 0);
    assert_eq!(cap["candidate_count"], 0);
    assert_eq!(cap["candidates"], serde_json::json!([]));
}

#[tokio::test]
async fn admission_diagnostic_counts_only_last_pins_in_the_cap_snapshot() {
    let db = aq_server::test_support::TestDb::create().await;
    let _store = db.store().await;
    let pool = db.pool().await;
    let (p, q) = (Uuid::new_v4(), Uuid::new_v4());
    let mut tx = sealed::replica(&pool).await;
    let stopped = sealed::attempt(&mut tx, true, Some("finished")).await;
    let unsettled = sealed::attempt(&mut tx, false, Some("granted")).await;
    let other = sealed::attempt(&mut tx, true, None).await;
    let shared = sealed::artifact(&mut tx, p, NOW - 700_000).await;
    let exclusive = sealed::artifact(&mut tx, p, NOW - 700_000).await;
    let staged = sealed::artifact(&mut tx, p, NOW - 700_000).await;
    let other_pin = sealed::artifact(&mut tx, q, NOW - 700_000).await;
    let stage_only = sealed::artifact(&mut tx, q, NOW).await;
    sqlx::query("UPDATE admission_artifacts SET offer_staged=true WHERE artifact_id=$1")
        .bind(stage_only)
        .execute(&mut *tx)
        .await
        .unwrap();
    sealed::link_artifact(&mut tx, stopped, shared).await;
    sealed::link_artifact(&mut tx, unsettled, shared).await;
    sealed::link_artifact(&mut tx, stopped, exclusive).await;
    sealed::link_artifact(&mut tx, stopped, staged).await;
    sealed::link_artifact(&mut tx, other, other_pin).await;
    for (project, artifact) in [(p, staged), (p, staged), (q, stage_only)] {
        let stage = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO admission_offer_stages(stage_id,attempt_id,project_id,expires_at_ms)
                     VALUES($1,gen_random_uuid(),$2,$3)",
        )
        .bind(stage)
        .bind(project)
        .bind(NOW + 60_000)
        .execute(&mut *tx)
        .await
        .unwrap();
        sqlx::query("INSERT INTO admission_offer_stage_pins VALUES($1,$2)")
            .bind(stage)
            .bind(artifact)
            .execute(&mut *tx)
            .await
            .unwrap();
    }
    for (project, count) in [(p, 456_i64), (q, 447)] {
        sqlx::query("INSERT INTO admission_artifacts(artifact_id,descriptor,content_digest,byte_length,owner_kind,owner_key,body,created_at_ms,retain_until_ms)
                     SELECT id,'{}',encode(sha256(uuid_send(id)),'hex'),1,'graph_snapshot',$1,decode('78','hex'),$2,$2+86400000
                     FROM (SELECT gen_random_uuid() AS id FROM generate_series(1,$3::bigint)) fresh")
            .bind(project.to_string()).bind(NOW).bind(count).execute(&mut *tx).await.unwrap();
    }
    tx.commit().await.unwrap();

    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .execute(&mut *tx)
        .await
        .unwrap();
    let rows = aq_swarm::admission::read(&mut tx, &[p, q], NOW, true)
        .await
        .unwrap();
    assert_eq!(rows.len(), 2);
    let summary = aq_swarm::admission::read(&mut tx, &[p, q], NOW, false)
        .await
        .unwrap();
    assert_eq!(summary.len(), rows.len());
    for (summary, detail) in summary.iter().zip(&rows) {
        assert_eq!(summary.project_id, detail.project_id);
        assert_eq!(summary.candidate_count, detail.candidate_count);
        assert!(summary.candidates.is_empty());
    }
    for cap in &rows {
        let expected: (i64, i64, i64, i64) = sqlx::query_as(
            "SELECT total_rows,total_bytes,scope_rows,scope_bytes FROM sealed_history_usage('admission_artifacts',$1,$2)",
        ).bind(cap.project_id).bind(NOW).fetch_one(&mut *tx).await.unwrap();
        assert_eq!(
            (
                cap.server.charged_artifacts,
                cap.server.charged_bytes,
                cap.project.charged_artifacts,
                cap.project.charged_bytes
            ),
            expected
        );
    }
    let first = rows.iter().find(|cap| cap.project_id == p).unwrap();
    assert_eq!(first.project.charged_artifacts, 459);
    assert_eq!(first.project.artifacts_needed, 11);
    assert_eq!(first.recent_unattached, 456);
    assert_eq!(first.live_offer_stage, 1);
    assert_eq!(first.shared_between_attempts, 1);
    assert_eq!(first.candidate_count, 2);
    let stopped_candidate = first
        .candidates
        .iter()
        .find(|c| c.attempt_id == stopped)
        .unwrap();
    assert_eq!(stopped_candidate.charged_artifacts, 3);
    assert_eq!(stopped_candidate.releasable_artifacts, 1);
    let unsettled_candidate = first
        .candidates
        .iter()
        .find(|c| c.attempt_id == unsettled)
        .unwrap();
    assert!(!unsettled_candidate.holds_task && !unsettled_candidate.stopped);
    assert_eq!(unsettled_candidate.releasable_artifacts, 0);
    let second = rows.iter().find(|cap| cap.project_id == q).unwrap();
    assert_eq!(second.candidates.len(), 1);
    assert_eq!(second.candidates[0].attempt_id, other);
    assert_eq!(second.project.artifacts_needed, 1);
    assert_eq!(second.live_offer_stage, 1);
    assert_eq!(second.recent_unattached, 447);
    assert_eq!(
        aq_swarm::admission::read(&mut tx, &[q], NOW, true)
            .await
            .unwrap()
            .len(),
        1
    );
    tx.commit().await.unwrap();

    let mut tx = sealed::replica(&pool).await;
    sqlx::query("UPDATE execution_attempts SET holds_task=false WHERE attempt_id=$1")
        .bind(stopped)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(
        sealed::usage(&pool, "admission_artifacts", Some(p), NOW, None)
            .await
            .2,
        458
    );
}

#[tokio::test]
async fn offer_stage_pins_charge_once_and_release_independently() {
    use aq_history_caps::offer_stage;

    let db = aq_server::test_support::TestDb::create().await;
    let _store = db.store().await;
    let pool = db.pool().await;
    let project = Uuid::new_v4();
    let mut tx = sealed::replica(&pool).await;
    let artifact = sealed::artifact(&mut tx, project, NOW).await;
    sqlx::query("UPDATE admission_artifacts SET offer_staged=true WHERE artifact_id=$1")
        .bind(artifact)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let use_at = |at| sealed::usage(&pool, "admission_artifacts", Some(project), at, None);
    let first = Uuid::new_v4();
    let sibling = Uuid::new_v4();
    for stage in [first, sibling] {
        offer_stage::open(&pool, stage, Uuid::new_v4(), project, NOW as u64)
            .await
            .unwrap();
        assert!(
            offer_stage::pin(
                &mut pool.acquire().await.unwrap(),
                stage,
                artifact,
                NOW as u64
            )
            .await
            .unwrap()
        );
    }
    assert_eq!(use_at(NOW).await, (1, 1, 1, 1));
    offer_stage::close(&pool, first, NOW as u64 + 1)
        .await
        .unwrap();
    assert_eq!(use_at(NOW + 1).await, (1, 1, 1, 1));
    assert!(
        !offer_stage::pin(
            &mut pool.acquire().await.unwrap(),
            first,
            artifact,
            NOW as u64 + 1
        )
        .await
        .unwrap()
    );
    assert_eq!(use_at(NOW + 600_000).await, (0, 0, 0, 0));

    // Committed attempt links take over the charge when the stage closes.
    let mut tx = sealed::replica(&pool).await;
    let live = sealed::attempt(&mut tx, true, None).await;
    sealed::link_artifact(&mut tx, live, artifact).await;
    tx.commit().await.unwrap();
    offer_stage::close(&pool, sibling, NOW as u64 + 2)
        .await
        .unwrap();
    assert_eq!(use_at(NOW + 2).await, (1, 1, 1, 1));
}

#[tokio::test]
async fn decision_usage_counts_linked_live_and_pending_only() {
    let db = aq_server::test_support::TestDb::create().await;
    let _store = db.store().await;
    let pool = db.pool().await;
    let (node, p) = (Uuid::new_v4(), Uuid::new_v4());
    let mut tx = sealed::replica(&pool).await;
    let live = sealed::attempt(&mut tx, true, None).await;
    let settled = sealed::attempt(&mut tx, false, Some("finished")).await;
    let d1 = sealed::decision(&mut tx, NOW - 5_000_000).await;
    sealed::offer(&mut tx, live, d1, node, p, NOW - 5_000_000).await;
    let d2 = sealed::decision(&mut tx, NOW - 5_000_000).await;
    sealed::offer(&mut tx, settled, d2, node, p, NOW - 5_000_000).await;
    sealed::decision(&mut tx, NOW - 1_000).await;
    sealed::decision(&mut tx, NOW - 700_000).await;
    tx.commit().await.unwrap();
    let u = sealed::usage(&pool, "intelligence_decisions", None, NOW, None).await;
    assert_eq!((u.0, u.2), (2, 2));
}

#[tokio::test]
async fn export_usage_counts_pending_and_live_linked_exports() {
    let db = aq_server::test_support::TestDb::create().await;
    let _store = db.store().await;
    let pool = db.pool().await;
    let p = Uuid::new_v4();
    let mut tx = sealed::replica(&pool).await;
    let live = sealed::attempt(&mut tx, true, None).await;
    let settled = sealed::attempt(&mut tx, false, Some("finished")).await;
    let e1 = sealed::export(&mut tx, p, "pending", 1_048_577).await;
    let e2 = sealed::export(&mut tx, p, "verified", 5000).await;
    sealed::link_export(&mut tx, live, e2).await;
    let e3 = sealed::export(&mut tx, p, "verified", 7000).await;
    sealed::link_export(&mut tx, settled, e3).await;
    sealed::export(&mut tx, p, "verified", 9000).await;
    tx.commit().await.unwrap();
    assert_eq!(
        sealed::usage(&pool, "source_exports", Some(p), 0, None).await,
        (2, 4_194_310, 2, 4_194_310)
    );
    assert_eq!(
        sealed::usage(&pool, "staging_exports", None, 0, None)
            .await
            .1,
        1_053_577
    );
    assert_eq!(
        sealed::usage(&pool, "source_exports", Some(p), 0, Some(e1))
            .await
            .2,
        1
    );
    let staging: i64 = sqlx::query_scalar("SELECT sealed_staging_live_bytes()")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(staging, 1_053_577);
}

#[tokio::test]
async fn phase_terminal_and_registration_usage_count_live_attempts() {
    let db = aq_server::test_support::TestDb::create().await;
    let _store = db.store().await;
    let pool = db.pool().await;
    let n = Uuid::new_v4();
    let mut tx = sealed::replica(&pool).await;
    let live = sealed::attempt(&mut tx, true, None).await;
    let settled = sealed::attempt(&mut tx, false, Some("finished")).await;
    sealed::phase_capacity(&mut tx, live, n).await;
    sealed::phase_capacity(&mut tx, settled, n).await;
    sealed::registration(&mut tx, live, n).await;
    sealed::registration(&mut tx, settled, n).await;
    tx.commit().await.unwrap();
    assert_eq!(
        sealed::usage(&pool, "phase_terminal", Some(n), 0, None).await,
        (1, 1_048_576, 1, 1_048_576)
    );
    assert_eq!(
        sealed::usage(&pool, "launch_registrations", Some(n), 0, None).await,
        (1, 64, 1, 64)
    );
}

#[tokio::test]
async fn presence_usage_counts_unexpired_reports_and_the_hour() {
    let db = aq_server::test_support::TestDb::create().await;
    let _store = db.store().await;
    let pool = db.pool().await;
    let (n, b) = (Uuid::new_v4(), Uuid::new_v4());
    let mut tx = sealed::replica(&pool).await;
    sealed::inventory(&mut tx, n, b, 1, NOW - 1_000).await;
    sealed::inventory(&mut tx, n, b, 2, NOW - 60_000).await;
    sealed::inventory(&mut tx, n, b, 3, NOW - 60_000).await;
    sealed::inventory(&mut tx, n, b, 4, NOW - 3_700_000).await;
    tx.commit().await.unwrap();
    assert_eq!(
        sealed::usage(&pool, "presence_operations", Some(n), NOW, None).await,
        (1, 1028, 1, 1028)
    );
    // The report rate was removed (0124): its kind counts nothing.
    assert_eq!(
        sealed::usage(&pool, "presence_rate", Some(n), NOW, None).await,
        (0, 0, 0, 0)
    );
}

/// The offer rate limits were removed (0124): the two offer kinds count nothing, so a
/// 0105 fence that a migrating role could not drop never refuses.
#[tokio::test]
async fn offer_kinds_count_nothing() {
    let db = aq_server::test_support::TestDb::create().await;
    let _store = db.store().await;
    let pool = db.pool().await;
    let (n, p) = (Uuid::new_v4(), Uuid::new_v4());
    sealed::offers(&pool, n, p, NOW - 1_000, 31).await;
    for (kind, scope) in [("offers", n), ("project_offers", p)] {
        assert_eq!(
            sealed::usage(&pool, kind, Some(scope), NOW, None).await,
            (0, 0, 0, 0),
            "{kind}"
        );
    }
}

#[tokio::test]
async fn limits_are_the_spec_values() {
    let db = aq_server::test_support::TestDb::create().await;
    let _store = db.store().await;
    let pool = db.pool().await;
    type Limit = (String, String, i64, Option<i64>, i64, i64);
    let got: Vec<Limit> = sqlx::query_as(
        "SELECT kind,scope,max_rows,max_bytes,headroom_rows,headroom_bytes FROM sealed_history_limits() ORDER BY kind,scope",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    let want = vec![
        (
            "admission_artifacts",
            "global",
            4096,
            Some(268_435_456),
            64,
            4_194_304,
        ),
        (
            "admission_artifacts",
            "project",
            512,
            Some(67_108_864),
            64,
            4_194_304,
        ),
        (
            "intelligence_decisions",
            "global",
            1024,
            Some(67_108_864),
            2,
            16_777_216,
        ),
        ("launch_registrations", "global", 4096, Some(262_144), 1, 64),
        ("launch_registrations", "node", 256, Some(16_384), 1, 64),
        (
            "native_preparation",
            "global",
            4096,
            Some(67_108_864),
            1,
            262_144,
        ),
        (
            "native_preparation",
            "node",
            256,
            Some(4_194_304),
            1,
            262_144,
        ),
        (
            "phase_terminal",
            "global",
            256,
            Some(268_435_456),
            1,
            1_048_576,
        ),
        ("phase_terminal", "node", 16, Some(16_777_216), 1, 1_048_576),
        (
            "presence_operations",
            "global",
            65536,
            Some(268_435_456),
            1,
            0,
        ),
        ("presence_operations", "node", 4096, Some(16_777_216), 1, 0),
        (
            "source_exports",
            "global",
            4096,
            Some(268_435_456),
            1,
            4_202_496,
        ),
        (
            "source_exports",
            "project",
            256,
            Some(67_108_864),
            1,
            4_202_496,
        ),
        ("v2_proposals", "global", 4096, None, 1, 0),
        ("v2_proposals", "node", 256, None, 1, 0),
    ];
    let want: Vec<_> = want
        .into_iter()
        .map(|(k, s, r, b, hr, hb)| (k.to_string(), s.to_string(), r, b, hr, hb))
        .collect();
    assert_eq!(got, want);
}

type HoldRow = (String, String, String, String, i64, i64);

async fn holds(pool: &sqlx::PgPool, nodes: &[Uuid], projects: &[Uuid]) -> Vec<HoldRow> {
    let rows: Vec<(String, String, String, String, i64, i64)> = sqlx::query_as(
        "SELECT hold_code,hold_kind,hold_scope,hold_unit,hold_used,hold_limit FROM sealed_history_holds($1,$2,$3)",
    )
    .bind(nodes)
    .bind(projects)
    .bind(NOW)
    .fetch_all(pool)
    .await
    .unwrap();
    rows
}

fn row(code: &str, kind: &str, scope: &str, unit: &str, used: i64, limit: i64) -> HoldRow {
    (
        code.into(),
        kind.into(),
        scope.into(),
        unit.into(),
        used,
        limit,
    )
}

#[tokio::test]
async fn holds_report_the_project_artifact_cap_and_never_an_offer_rate() {
    let db = aq_server::test_support::TestDb::create().await;
    let _store = db.store().await;
    let pool = db.pool().await;
    let (n, p) = (Uuid::new_v4(), Uuid::new_v4());
    sealed::offers(&pool, n, p, NOW - 1_000, 31).await;
    let mut tx = sealed::replica(&pool).await;
    for _ in 0..449 {
        sealed::artifact(&mut tx, p, NOW - 1_000).await;
    }
    tx.commit().await.unwrap();
    assert_eq!(holds(&pool, &[n], &[]).await, vec![]);
    assert_eq!(
        holds(&pool, &[], &[p]).await,
        vec![row(
            "history_cap_reached",
            "admission_artifacts",
            "project",
            "rows",
            449,
            512
        )]
    );
}

/// The offer rate limits were removed (owner, 2026-11-13). More offers in an hour than
/// they allowed (30 per node, 240 per project, 960 in all) hold nothing, and the insert
/// that the 0105 fence refused goes on to fail only on the decision FK (23503).
#[tokio::test]
async fn no_offer_rate_holds_or_fences_a_node_a_project_or_the_server() {
    let db = aq_server::test_support::TestDb::create().await;
    let _store = db.store().await;
    let pool = db.pool().await;
    let (n, p) = (Uuid::new_v4(), Uuid::new_v4());
    sealed::offers(&pool, n, p, NOW - 1_000, 31).await;
    assert_eq!(holds(&pool, &[n], &[p]).await, vec![]);
    assert_eq!(sealed::try_offer(&pool, n, p, NOW).await, "23503");
    // Project: 241 over distinct nodes.
    sealed::spread_offers(&pool, Some(p), 210, NOW - 1_000).await;
    assert_eq!(holds(&pool, &[n], &[p]).await, vec![]);
    assert_eq!(
        sealed::try_offer(&pool, Uuid::new_v4(), p, NOW).await,
        "23503"
    );
    // Server: 961 over distinct projects and nodes.
    sealed::spread_offers(&pool, None, 720, NOW - 1_000).await;
    let m = Uuid::new_v4();
    assert_eq!(holds(&pool, &[n, m], &[p]).await, vec![]);
    assert_eq!(
        sealed::try_offer(&pool, m, Uuid::new_v4(), NOW).await,
        "23503"
    );
    let fence: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM pg_trigger WHERE tgname='profiled_launch_offer_rate')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(!fence, "the 0105 fence is gone");
}

/// The report rate limits were removed (owner, 2026-11-13). A node past the old 720
/// reports an hour, and the server past the old 11,520, still report and hold nothing.
/// The seeded reports are expired (recorded a minute ago) so only the rate could count them.
#[tokio::test]
async fn no_report_rate_refuses_or_holds_a_node_or_the_server() {
    let db = aq_server::test_support::TestDb::create().await;
    let _store = db.store().await;
    let pool = db.pool().await;
    // The 0029 lifetime counters are not charged either: a node at their old
    // ceiling (4096) still reports.
    let n = sealed::node(&pool).await;
    sqlx::query("INSERT INTO profiled_presence_node_storage(node_id,operations) VALUES($1,4096) ON CONFLICT(node_id) DO UPDATE SET operations=4096")
        .bind(n).execute(&pool).await.unwrap();
    sealed::inventories(&pool, n, 721, NOW - 60_000).await;
    assert_eq!(sealed::report(&pool, n, 10_001, NOW).await, Ok(()));
    assert_eq!(sealed::report(&pool, n, 10_002, NOW).await, Ok(()));
    assert_eq!(holds(&pool, &[n], &[]).await, vec![]);
    // Server: 16 more nodes of 720 make 12,243 reports in the hour.
    for _ in 0..16 {
        sealed::inventories(&pool, Uuid::new_v4(), 720, NOW - 60_000).await;
    }
    let m = sealed::node(&pool).await;
    assert_eq!(sealed::report(&pool, m, 1, NOW).await, Ok(()));
    assert_eq!(sealed::report(&pool, n, 10_003, NOW).await, Ok(()));
    assert_eq!(holds(&pool, &[n, m], &[]).await, vec![]);
}

/// The live-row presence cap stays: 4096 unexpired reports on a node refuse the next
/// one (54000) and hold the node as a live cap.
#[tokio::test]
async fn the_live_presence_cap_still_refuses_and_holds() {
    let db = aq_server::test_support::TestDb::create().await;
    let _store = db.store().await;
    let pool = db.pool().await;
    let n = sealed::node(&pool).await;
    sealed::inventories(&pool, n, 4095, NOW - 1_000).await;
    assert_eq!(holds(&pool, &[n], &[]).await, vec![]);
    assert_eq!(sealed::report(&pool, n, 10_001, NOW).await, Ok(()));
    assert_eq!(
        sealed::report(&pool, n, 10_002, NOW).await,
        Err("54000".to_string())
    );
    assert_eq!(
        holds(&pool, &[n], &[]).await,
        vec![row(
            "history_cap_reached",
            "presence_operations",
            "node",
            "rows",
            4096,
            4096
        )]
    );
}

#[tokio::test]
async fn live_caps_hold_at_the_limit_and_allow_below_it() {
    let db = aq_server::test_support::TestDb::create().await;
    let _store = db.store().await;
    let pool = db.pool().await;
    let (n, p) = (Uuid::new_v4(), Uuid::new_v4());
    let mut tx = sealed::replica(&pool).await;
    // 255 live registrations, 255 live exports, 255 live proposals: one below each cap of 256.
    for _ in 0..255 {
        let live = sealed::attempt(&mut tx, true, None).await;
        sealed::registration(&mut tx, live, n).await;
        sealed::proposal(&mut tx, live, n).await;
        let export = sealed::export(&mut tx, p, "verified", 5_000).await;
        sealed::link_export(&mut tx, live, export).await;
    }
    // 1,022 pending decisions: one below the cap of 1,024 less its headroom of 2.
    for _ in 0..1_022 {
        sealed::decision(&mut tx, NOW - 1_000).await;
    }
    tx.commit().await.unwrap();
    assert_eq!(holds(&pool, &[n], &[p]).await, vec![]);
    let mut tx = sealed::replica(&pool).await;
    let live = sealed::attempt(&mut tx, true, None).await;
    sealed::registration(&mut tx, live, n).await;
    sealed::proposal(&mut tx, live, n).await;
    let export = sealed::export(&mut tx, p, "verified", 5_000).await;
    sealed::link_export(&mut tx, live, export).await;
    sealed::decision(&mut tx, NOW - 1_000).await;
    tx.commit().await.unwrap();
    let got = holds(&pool, &[n], &[p]).await;
    assert_eq!(
        got,
        vec![
            row(
                "history_cap_reached",
                "intelligence_decisions",
                "global",
                "rows",
                1023,
                1024
            ),
            row(
                "history_cap_reached",
                "launch_registrations",
                "node",
                "rows",
                256,
                256
            ),
            row(
                "history_cap_reached",
                "source_exports",
                "project",
                "rows",
                256,
                256
            ),
            row(
                "history_cap_reached",
                "v2_proposals",
                "node",
                "rows",
                256,
                256
            ),
        ]
    );
}

#[tokio::test]
async fn unlinked_verified_exports_stay_live_for_the_pending_window() {
    let db = aq_server::test_support::TestDb::create().await;
    let _store = db.store().await;
    let pool = db.pool().await;
    let p = Uuid::new_v4();
    let mut tx = sealed::replica(&pool).await;
    sealed::export_created(&mut tx, p, "verified", 5_000, NOW - 1_000).await;
    sealed::export_created(&mut tx, p, "verified", 7_000, NOW - 700_000).await;
    tx.commit().await.unwrap();
    assert_eq!(
        sealed::usage(&pool, "staging_exports", None, NOW, None)
            .await
            .1,
        5_000
    );
    assert_eq!(
        sealed::usage(&pool, "source_exports", Some(p), NOW, None)
            .await
            .2,
        1
    );
    // Without a clock (0) the window is off, as for rows written before 0103.
    assert_eq!(
        sealed::usage(&pool, "staging_exports", None, 0, None)
            .await
            .1,
        0
    );
    let staging: i64 = sqlx::query_scalar("SELECT sealed_staging_live_bytes($1)")
        .bind(NOW)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(staging, 5_000);
}

#[tokio::test]
async fn holds_cover_only_the_listed_projects_and_nodes() {
    let db = aq_server::test_support::TestDb::create().await;
    let _store = db.store().await;
    let pool = db.pool().await;
    let (p, q) = (Uuid::new_v4(), Uuid::new_v4());
    let mut tx = sealed::replica(&pool).await;
    for project in [p, q] {
        for _ in 0..449 {
            sealed::artifact(&mut tx, project, NOW - 1_000).await;
        }
    }
    tx.commit().await.unwrap();
    assert_eq!(holds(&pool, &[], &[p]).await.len(), 1);
    assert_eq!(holds(&pool, &[], &[p, q]).await.len(), 2);
    assert!(holds(&pool, &[], &[Uuid::new_v4()]).await.is_empty());
}

#[tokio::test]
async fn settled_history_does_not_change_the_holds_or_the_usage() {
    let db = aq_server::test_support::TestDb::create().await;
    let _store = db.store().await;
    let pool = db.pool().await;
    let (n, p) = (Uuid::new_v4(), Uuid::new_v4());
    sealed::offers(&pool, n, p, NOW - 1_000, 30).await;
    let mut tx = sealed::replica(&pool).await;
    for _ in 0..449 {
        sealed::artifact(&mut tx, p, NOW - 1_000).await;
    }
    let live = sealed::attempt(&mut tx, true, None).await;
    sealed::registration(&mut tx, live, n).await;
    tx.commit().await.unwrap();
    let kinds = [
        "admission_artifacts",
        "intelligence_decisions",
        "source_exports",
        "staging_exports",
        "native_preparation",
        "v2_proposals",
        "launch_registrations",
        "phase_terminal",
        "presence_operations",
    ];
    let mut before = Vec::new();
    for k in kinds {
        before.push(sealed::usage(&pool, k, Some(n), NOW, None).await);
    }
    let held = holds(&pool, &[n], &[p]).await;
    assert!(!held.is_empty());
    sealed::settled_history(&pool, 2_000, 2_000, NOW, 86_400_000).await;
    let mut after = Vec::new();
    for k in kinds {
        after.push(sealed::usage(&pool, k, Some(n), NOW, None).await);
    }
    assert_eq!(before, after, "settled history is not counted");
    assert_eq!(held, holds(&pool, &[n], &[p]).await);
    let gate = aq_history_caps::holds(
        &mut pool.acquire().await.unwrap(),
        &[n],
        &[p],
        aq_history_caps::Snapshot::new(NOW as u64, Some((1 << 40, 1 << 20))),
    )
    .await
    .unwrap();
    assert_eq!(gate.len(), held.len());
}

/// The statements of `sealed_history_scoped`, as the poll gate runs them, with
/// the parameters replaced by literals.
fn scoped_statements(src: &str, live: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for kind in [
        "admission_artifacts",
        "intelligence_decisions",
        "source_exports",
        "staging_exports",
        "native_preparation",
        "v2_proposals",
        "launch_registrations",
        "phase_terminal",
        "presence_operations",
    ] {
        let at = if kind.ends_with("_exports") {
            src.find("p_kind IN ('source_exports','staging_exports')")
        } else {
            src.find(&format!("p_kind='{kind}'"))
        }
        .unwrap();
        let rest = &src[at..];
        let start = rest.find("RETURN QUERY").unwrap() + "RETURN QUERY".len();
        let end = start + rest[start..].find(";\n ELS").unwrap();
        let sql = rest[start..end]
            .replace("p_now_ms", &NOW.to_string())
            .replace("p_exclude", "NULL::uuid")
            .replace("p_kind", &format!("'{kind}'"))
            .replace("ANY(live)", &format!("ANY('{live}'::uuid[])"));
        out.push((kind.to_string(), sql));
    }
    out
}

#[tokio::test]
async fn the_gate_and_the_presence_guard_do_not_scan_history() {
    let db = aq_server::test_support::TestDb::create().await;
    let _store = db.store().await;
    let pool = db.pool().await;
    let (n, p) = (Uuid::new_v4(), Uuid::new_v4());
    sealed::offers(&pool, n, p, NOW - 1_000, 5).await;
    // A few live runs with history of their own, so the live set is not empty.
    let mut tx = sealed::replica(&pool).await;
    for _ in 0..40 {
        let live = sealed::attempt(&mut tx, true, None).await;
        sealed::registration(&mut tx, live, n).await;
        let artifact = sealed::artifact(&mut tx, p, NOW - 5_000_000).await;
        sealed::link_artifact(&mut tx, live, artifact).await;
    }
    tx.commit().await.unwrap();
    sealed::settled_history(&pool, 5_000, 50_000, NOW, 86_400_000).await;
    let live: String = sqlx::query_scalar(
        "SELECT COALESCE(array_agg(attempt_id),'{}')::text FROM sealed_live_attempt_ids",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(live.len() > 40, "the live set is not empty");
    let src: String =
        sqlx::query_scalar("SELECT prosrc FROM pg_proc WHERE proname='sealed_history_scoped'")
            .fetch_one(&pool)
            .await
            .unwrap();
    let history = [
        "admission_artifacts",
        "intelligence_decisions",
        "profiled_source_exports",
        "profiled_launches",
        "profiled_launch_artifacts",
        "profiled_launch_source_exports",
        "admission_material_leases",
        "profiled_v2_proposals",
        "profiled_launch_registrations",
        "profiled_phase_terminal_capacity",
        "profiled_presence_operations",
        "admission_source_observations",
        "execution_attempts",
        "profiled_authority_hot",
    ];
    let mut report = String::new();
    for (kind, sql) in scoped_statements(&src, &live) {
        let plan: Vec<String> =
            sqlx::query_scalar(&format!("EXPLAIN (ANALYZE, BUFFERS, COSTS OFF) {sql}"))
                .fetch_all(&pool)
                .await
                .unwrap_or_else(|e| {
                    panic!(
                        "{kind}: {e}
{sql}"
                    )
                });
        let text = plan.join(
            "
",
        );
        report.push_str(&format!(
            "== {kind}
{text}
"
        ));
        for table in history {
            assert!(
                !text.contains(&format!("Seq Scan on {table}")),
                "{kind} scans {table}:
{text}"
            );
        }
    }
    if let Ok(path) = std::env::var("AQ_SEALED_PLANS") {
        std::fs::write(path, report).unwrap();
    }
}
#[tokio::test]
async fn phase_a_guards_call_the_live_usage() {
    let db = aq_server::test_support::TestDb::create().await;
    let _store = db.store().await;
    let pool = db.pool().await;
    for (function, kind) in [
        ("admission_artifact_insert_guard", "admission_artifacts"),
        ("profiled_source_export_guard", "source_exports"),
        ("profiled_launch_registration_guard", "launch_registrations"),
        ("profiled_phase_terminal_capacity_guard", "phase_terminal"),
        ("profiled_presence_operation_guard", "presence_operations"),
    ] {
        let src: String = sqlx::query_scalar("SELECT prosrc FROM pg_proc WHERE proname=$1")
            .bind(function)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(
            src.contains(&format!("sealed_history_usage('{kind}'")),
            "{function}"
        );
        assert!(!src.contains("presence_rate"), "{function}: no report rate");
    }
    let triggers: i64 = sqlx::query_scalar("SELECT count(*) FROM pg_trigger WHERE NOT tgisinternal AND tgname IN ('admission_artifact_insert','profiled_source_export_guard','profiled_launch_registration_guard','profiled_phase_terminal_capacity_guard','profiled_presence_operation_guard')")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(triggers, 5);
}

#[tokio::test]
async fn an_unexpected_sealed_index_on_an_attested_table_fails_the_catalog_attestation() {
    let db = aq_server::test_support::TestDb::create().await;
    drop(db.store().await);
    let pool = db.pool().await;
    sqlx::query("CREATE INDEX sealed_foo ON execution_attempts(node_id)")
        .execute(&pool)
        .await
        .unwrap();
    assert!(
        aq_server::store::Store::connect_with(db.options())
            .await
            .is_err()
    );
    sqlx::query("DROP INDEX sealed_foo")
        .execute(&pool)
        .await
        .unwrap();
    drop(
        aq_server::store::Store::connect_with(db.options())
            .await
            .unwrap(),
    );
    // A missing expected index fails too.
    sqlx::query("DROP INDEX sealed_attempt_held")
        .execute(&pool)
        .await
        .unwrap();
    assert!(
        aq_server::store::Store::connect_with(db.options())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn released_profiled_attempt_is_live_only_while_its_hot_status_is_unsettled_and_never_without_hot()
 {
    let db = aq_server::test_support::TestDb::create().await;
    let _store = db.store().await;
    let pool = db.pool().await;
    // (hot status, live): a released profiled_v1 attempt (holds_task = false) takes its
    // liveness from the hot row; with no hot row it is settled whatever its snapshot says.
    let cases = [
        (Some("granted"), true),
        (Some("cancelling"), true),
        (Some("finished"), false),
        (Some("never_granted"), false),
        (None, false),
    ];
    for (hot, live) in cases {
        let attempt = Uuid::new_v4();
        let mut tx = sealed::replica(&pool).await;
        sqlx::query("INSERT INTO execution_attempts(attempt_id,task_id,node_id,offer_id,session_id,holds_task,kind,state) VALUES($1,gen_random_uuid(),gen_random_uuid(),gen_random_uuid(),gen_random_uuid(),FALSE,'profiled_v1',jsonb_build_object('schema_version','1','status','offered'))")
            .bind(attempt).execute(&mut *tx).await.unwrap();
        if let Some(status) = hot {
            sqlx::query("INSERT INTO profiled_authority_hot(attempt_id,state,record_revision,authority_revision,grant_revision) VALUES($1,jsonb_build_object('schema_version','1','status',$2::text),1,1,0)")
                .bind(attempt).bind(status).execute(&mut *tx).await.unwrap();
        }
        tx.commit().await.unwrap();
        let by_function: bool = sqlx::query_scalar("SELECT sealed_attempt_live($1)")
            .bind(attempt)
            .fetch_one(&pool)
            .await
            .unwrap();
        let by_view: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM sealed_live_attempt_ids WHERE attempt_id=$1)",
        )
        .bind(attempt)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!((hot, by_function, by_view), (hot, live, live));
    }
}
