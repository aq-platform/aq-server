use super::*;

#[tokio::test]
async fn a_refreshed_login_is_copied_back_when_nothing_else_changed_it() {
    let f = Fixture::new(&refreshing()).await;
    let id = f.submit(&[codex_candidate()]).await;
    let other = async {
        f.started().await;
        std::fs::write(f.rec("go"), b"").unwrap();
    };
    let (claimed, ()) = tokio::join!(f.tick(), other);
    assert!(claimed);
    assert_eq!(f.row(id).await.status, "answered");
    assert_eq!(std::fs::read_to_string(f.secret()).unwrap(), login("B"));
    let entries: Vec<_> = std::fs::read_dir(f.root().join("login"))
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(entries, ["auth.json"], "the lock creates nothing on disk");
}

#[tokio::test]
async fn a_login_in_a_read_only_directory_serves_a_run_that_does_not_refresh_it() {
    let f = Fixture::new(&answering()).await;
    let _read_only = ReadOnly::new(f.root().join("login"));
    let id = f.submit(&[codex_candidate()]).await;
    assert!(f.tick().await);
    let row = f.row(id).await;
    assert_eq!(row.status, "answered", "{:?}", row.attempts);
    assert_eq!(std::fs::read_to_string(f.secret()).unwrap(), login("A"));
}

#[tokio::test]
async fn codex_killed_at_the_candidate_budget_is_deadline_exceeded() {
    // A grandchild holds stdout open: only killing the session ends the run.
    let f = Fixture::new("sleep 30\nprintf '%s' 'late' > \"$out\"").await;
    let short = Request {
        deadline_ms: 1_000,
        ..request()
    };
    let id = f.submit_request(&short, &[codex_candidate()]).await;
    assert!(f.tick().await);
    let row = f.row(id).await;
    assert_eq!(row.status, "failed");
    assert_eq!(row.reason, Some(aq_internal_work::Reason::DeadlineExceeded));
    let left: Vec<_> = std::fs::read_dir(f.root().join("scratch"))
        .unwrap()
        .collect();
    assert!(left.is_empty(), "scratch keeps {left:?}");
}

/// The runner reports both silent natives at their stop, before the sweep
/// can take them. The fallback gets only the remainder, including subsecond
/// budgets, without depending on subprocess startup or database wall time.
#[tokio::test]
async fn a_native_that_never_answers_is_reported_by_the_runner_before_the_sweep() {
    // Stay alive until killed, even if the host stalls while time is paused.
    let f = Fixture::with_claude(
        "touch \"$rec/started\"\nwhile :; do sleep 30; done",
        "touch \"$rec/claude-started\"\nwhile :; do sleep 30; done",
    )
    .await;
    let short = Request {
        deadline_ms: 4_000,
        ..request()
    };
    let id = f
        .submit_request(&short, &[codex_candidate(), claude_candidate()])
        .await;
    let deadline = f.row(id).await.deadline_at_ms;
    let mut claimed_at = deadline - 4_000;

    tokio::time::pause();
    // Keep the runtime runnable so it cannot auto-advance time while real
    // PostgreSQL and subprocess I/O are pending. Only advance() moves it.
    let clock_guard = tokio::spawn(async {
        loop {
            tokio::task::yield_now().await;
        }
    });
    let mut claims = Vec::new();
    for (index, marker) in ["started", "claude-started"].into_iter().enumerate() {
        let (config, pool) = (f.config.clone(), f.pool.clone());
        let run = tokio::spawn(async move { tick(&config, &pool, RUNNER, claimed_at).await });
        while !f.rec(marker).exists() {
            assert!(
                !run.is_finished(),
                "candidate {index} ended before starting"
            );
            tokio::task::yield_now().await;
        }
        let budget = aq_internal_work::candidate_budget_ms(deadline, claimed_at, index as u32, 2);
        let stop = budget - budget / 10;
        tokio::time::advance(Duration::from_millis((stop - 1) as u64)).await;
        // A sweep before the stop must leave the running candidate alone.
        assert_eq!(
            store::sweep(&f.pool, claimed_at + stop - 1).await.unwrap(),
            0
        );
        let row = f.row(id).await;
        assert_eq!(
            (row.status.as_str(), row.candidate_index),
            ("running", index as u32)
        );
        assert_eq!(row.attempts.len(), index);
        // Tokio's timer wheel has millisecond granularity: cross the stop
        // by one millisecond, then hold time still until reporting finishes.
        tokio::time::advance(Duration::from_millis(2)).await;
        assert!(run.await.unwrap().unwrap());
        claims.push((claimed_at, deadline));
        claimed_at += stop + 1;
        if index == 0 {
            let row = f.row(id).await;
            assert_eq!((row.status.as_str(), row.candidate_index), ("queued", 1));
        }
    }
    let row = f.row(id).await;
    assert_runner_deadlines(&row, &claims);
    // Even a sweep after both budgets and grace cannot replace the reports.
    assert_eq!(
        store::sweep(&f.pool, deadline + aq_internal_work::SWEEP_GRACE_MS + 1)
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        serde_json::to_value(f.row(id).await.attempts).unwrap(),
        serde_json::to_value(row.attempts).unwrap(),
    );
    tokio::time::resume();
    clock_guard.abort();
    for dir in ["scratch", "homes"] {
        let left: Vec<_> = std::fs::read_dir(f.root().join(dir)).unwrap().collect();
        assert!(left.is_empty(), "{dir} keeps {left:?}");
    }
}

fn assert_runner_deadlines(row: &store::Row, claims: &[(i64, i64)]) {
    use aq_internal_work::{Reason, candidate_budget_ms};
    for (index, (attempt, harness)) in row.attempts.iter().zip(["codex", "claude"]).enumerate() {
        let (claimed_at, deadline) = claims[index];
        let budget = candidate_budget_ms(deadline, claimed_at, index as u32, 2);
        if index == 1 {
            // The last candidate gets all that is left.
            assert_eq!(budget, deadline - claimed_at);
        }
        // The rule spelled out (budgets under 10 s): a tenth before the end.
        let stop = budget - budget / 10;
        assert_eq!(attempt.reason, Some(Reason::DeadlineExceeded));
        // The second candidate deliberately has less than a second left.
        let duration = if stop < 1000 {
            format!("{stop} ms")
        } else {
            format!("{} s", (stop + 999) / 1000)
        };
        let detail = format!("{harness} did not answer within {duration}");
        // The runner's detail, not the sweep's "runner did not report".
        assert_eq!(attempt.detail, detail, "candidate {index}");
        // Virtual time is held at precisely one millisecond past the stop.
        assert_eq!(attempt.elapsed_ms as i64, stop + 1, "candidate {index}");
    }
    assert_eq!(row.attempts.len(), 2, "{:?}", row.attempts);
    assert_eq!(row.status, "failed");
}
