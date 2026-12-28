//! A session still at work at its execution deadline (task 40cab3fa, attempt
//! fdf607b4) was cut off with no warning and settled as a stopped attempt with
//! no result report. The server now mails it a notice before the deadline
//! (`profiled_execution::deadline_report`), and a run its deadline ends
//! without a report settles with the typed result `deadline_expired`, which
//! the replacement reads on the task thread in its startup text.
//!
//! Time is the server's injected clock, set to exact instants. Paused Tokio
//! time cannot drive these tests: while a query waits on PostgreSQL the paused
//! clock jumps to the pool's acquire timeout (`PoolTimedOut`). The notice
//! window itself is checked under paused time in `aq_stall_ladder::deadline`.
use super::*;
use aq_server::profiled_execution::{
    deadline_report::{self, Notice},
    stopped_settlement::{self, Settlement},
};

/// The default `global.stall_limits.deadline_notice_secs`, in milliseconds.
const LEAD: u64 = aq_server::stall::settings::DEFAULT_DEADLINE_NOTICE_SECS * 1000;

/// A granted, Started attempt on slot 1 that is still running.
async fn running(c: &mut Case) -> aq_admission::started::Request {
    super::super::holds::owner_actions(c).await;
    set_max_agents(c, 2).await;
    register(c, 2, None).await;
    let offer = offered(c, 1).await;
    super::super::lost::running_started(c, &offer).await
}

fn at(c: &Case, ms: u64) -> aq_server::AppState {
    let mut state = c.env.env.state.clone();
    state.clock =
        std::sync::Arc::new(move || chrono::DateTime::from_timestamp_millis(ms as i64).unwrap());
    state
}

async fn deadline(c: &Case, attempt: Uuid) -> u64 {
    authority_state(c, attempt).await["execution_deadline_ms"]
        .as_u64()
        .unwrap()
}

/// The session's deadline notices: (message ID, sender, body).
async fn notices(c: &Case, attempt: Uuid) -> Vec<(Uuid, Value, String)> {
    sqlx::query_as(
        "SELECT m.message_id,m.sender,m.body FROM execution_deadline_notices n
         JOIN mailbox_messages m USING(message_id) WHERE n.attempt_id=$1 ORDER BY n.deadline_ms",
    )
    .bind(attempt)
    .fetch_all(&c.env.env.pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn a_live_session_is_mailed_one_notice_before_its_execution_deadline() {
    let mut c = setup().await;
    let start = running(&mut c).await;
    let attempt = start.binding.attempt_id;
    let deadline = deadline(&c, attempt).await;

    // Before the lead time nothing is sent.
    let mut sweep = deadline_report::Sweep::default();
    assert_eq!(sweep.tick(&at(&c, deadline - LEAD - 1)).await.unwrap(), 0);
    assert!(notices(&c, attempt).await.is_empty());

    // From the lead time on, one notice to the session's own mailbox.
    let mut sweep = deadline_report::Sweep::default();
    assert_eq!(sweep.tick(&at(&c, deadline - LEAD)).await.unwrap(), 1);
    let sent = notices(&c, attempt).await;
    assert_eq!(sent.len(), 1, "{sent:?}");
    let (message, sender, body) = &sent[0];
    assert_eq!(*message, deadline_report::notice_message(attempt, deadline));
    assert_eq!(
        *sender,
        json!({"kind": "system", "component": deadline_report::NOTICE_COMPONENT})
    );
    for part in [
        "execution deadline",
        "in about 15 min",
        "push",
        "partial result",
    ] {
        assert!(body.contains(part), "{part}: {body}");
    }
    let recipient: Value =
        sqlx::query_scalar("SELECT recipient FROM mailbox_messages WHERE message_id=$1")
            .bind(message)
            .fetch_one(&c.env.env.pool)
            .await
            .unwrap();
    assert_eq!(recipient["kind"], "session", "{recipient}");
    assert_eq!(recipient["attempt_id"], json!(attempt), "{recipient}");
    // It stays in the inbox: the pinned worker refuses a batch with a system sender.
    let handed = aq_server::stall::ports::injectable(&c.env.env.pool, attempt)
        .await
        .unwrap();
    assert!(!handed.contains(message), "{handed:?}");

    // Later passes send nothing more, and none after the deadline.
    for now in [deadline - LEAD, deadline - 1, deadline] {
        let mut sweep = deadline_report::Sweep::default();
        assert_eq!(sweep.tick(&at(&c, now)).await.unwrap(), 0, "{now}");
    }
    assert_eq!(
        deadline_report::notify(&at(&c, deadline - 1), attempt, (deadline - 1, LEAD))
            .await
            .unwrap(),
        Notice::Unchanged
    );
    assert_eq!(notices(&c, attempt).await.len(), 1);

    // A lead time of 0 switches the notice off.
    sqlx::query(
        "INSERT INTO stall_settings(singleton,value) VALUES(true,'{\"deadline_notice_secs\":0}')
         ON CONFLICT(singleton) DO UPDATE SET value=stall_settings.value||EXCLUDED.value",
    )
    .execute(&c.env.env.pool)
    .await
    .unwrap();
    sqlx::query("DELETE FROM execution_deadline_notices WHERE attempt_id=$1")
        .bind(attempt)
        .execute(&c.env.env.pool)
        .await
        .unwrap();
    let mut sweep = deadline_report::Sweep::default();
    assert_eq!(sweep.tick(&at(&c, deadline - 1)).await.unwrap(), 0);
}

/// The health check's findings about `attempt` at `now`.
async fn health_causes(c: &Case, now: u64, attempt: Uuid) -> Vec<String> {
    let limits = aq_role_settings::supervisor::SupervisorLimits::default();
    let mut conn = c.env.env.pool.acquire().await.unwrap();
    let now = now as i64;
    let found =
        aq_playbook_domain::supervisor_digest::health::read(&mut conn, now, &limits, now - 60_000)
            .await
            .unwrap();
    found
        .into_iter()
        .filter(|f| f.subject == attempt.to_string())
        .map(|f| f.cause)
        .collect()
}

#[tokio::test]
async fn an_expiry_after_the_notice_settles_as_deadline_expired_and_the_replacement_reads_it() {
    let mut c = setup().await;
    let start = running(&mut c).await;
    let attempt = start.binding.attempt_id;
    let deadline = deadline(&c, attempt).await;
    let mut sweep = deadline_report::Sweep::default();
    assert_eq!(sweep.tick(&at(&c, deadline - LEAD)).await.unwrap(), 1);

    // The session is still at work at the deadline; the worker stops it and
    // its stop is recorded after the deadline, with no result report.
    let stopped_at = deadline + 69_000;
    aq_server::profiled_execution::stopped::record(
        &at(&c, stopped_at),
        &auth(&c).await,
        &common::native_started::stop_request(&start),
    )
    .await
    .unwrap();
    let machine = machine_report(c.env.env.node, c.request.identity.boot_id, stopped_at, [1]);
    aq_swarm::machine::record(&c.env.env.pool, c.env.env.node, &machine, stopped_at)
        .await
        .unwrap();

    let now = stopped_at + 1_000;
    let state = at(&c, now);
    let progress = stopped_settlement::Sweep::default()
        .tick(&state)
        .await
        .unwrap();
    assert_eq!(
        (progress.inspected, progress.closed),
        (1, 1),
        "{progress:?}"
    );
    let mut conn = c.env.env.pool.acquire().await.unwrap();
    let view = aq_profiled_state::replacement_sql::inspect(&mut conn, attempt, now)
        .await
        .unwrap()
        .unwrap();
    drop(conn);
    assert_eq!(view["retention"]["kind"], "retained", "{view}");
    let settled = &view["stopped_settlement"];
    assert_eq!(settled["trigger"], "execution_deadline_expired", "{view}");
    let typed = &settled["evidence"]["deadline_expired"];
    assert_eq!(typed["outcome"], deadline_report::OUTCOME, "{view}");
    assert_eq!(typed["execution_deadline_ms"], deadline, "{view}");
    assert_eq!(typed["stopped_at_ms"], stopped_at, "{view}");
    assert_eq!(
        typed["source"]["disposition"], settled["source_disposition"],
        "{view}"
    );
    assert_eq!(
        typed["notice"]["message_id"],
        json!(deadline_report::notice_message(attempt, deadline)),
        "{view}"
    );
    assert_eq!(typed["notice"]["sent_at_ms"], deadline - LEAD, "{view}");
    assert_eq!(typed["last_progress"]["progress_events"], 0, "{view}");
    let (source, comment): (String, Option<Uuid>) = sqlx::query_as(
        "SELECT source_disposition,comment_id FROM deadline_expired_settlements WHERE attempt_id=$1",
    )
    .bind(attempt)
    .fetch_one(&c.env.env.pool)
    .await
    .unwrap();
    assert_eq!(json!(source), settled["source_disposition"]);
    assert_eq!(comment, Some(deadline_report::report_comment(attempt)));
    assert_eq!(
        stopped_settlement::settle(&state, attempt).await.unwrap(),
        Settlement::Unchanged
    );

    // The owner's retry replaces the attempt; the health check does not count
    // it as a run with no result report, which it would without the typed result.
    super::stopped_settlement::retried(&c, attempt).await;
    assert_eq!(health_causes(&c, now, attempt).await, Vec::<String>::new());
    let mut tx = c.env.env.pool.begin().await.unwrap();
    sqlx::query("DELETE FROM deadline_expired_settlements WHERE attempt_id=$1")
        .bind(attempt)
        .execute(&mut *tx)
        .await
        .unwrap();
    let limits = aq_role_settings::supervisor::SupervisorLimits::default();
    let untyped = aq_playbook_domain::supervisor_digest::health::read(
        &mut tx,
        now as i64,
        &limits,
        now as i64 - 60_000,
    )
    .await
    .unwrap();
    tx.rollback().await.unwrap();
    assert!(
        untyped
            .iter()
            .any(|f| f.subject == attempt.to_string()
                && f.cause == "run ended with no result report"),
        "{untyped:#?}"
    );

    // The replacement's startup text carries the typed result on the task thread.
    let successor = offered(&c, 2).await;
    assert_ne!(successor.offered.offer.binding.attempt_id, attempt);
    let text = super::super::launches::startup_text(&c, &successor).await;
    for part in [
        "Execution deadline expired",
        "`deadline_expired`",
        &attempt.to_string(),
        "Deadline notice: sent",
    ] {
        assert!(text.contains(part), "{part}: {text}");
    }
}
