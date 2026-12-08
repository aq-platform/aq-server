//! Server #465: retained head 6319d6fe created migration
//! `0220_terminal_retention_confirmations.sql`; main took 0220 to 0230 first,
//! and the task branch reached protected main through reviewed head ae4832dc
//! with the migration renumbered to 0231 (its `state_format_version` stamp
//! 220 to 231, nothing else). `result.delivery.merged` refused that the
//! created file moved, so the result stayed charged and the playbook kept
//! publishing and waiting for checks on the merged pull request. A verified
//! renumbering is a surviving change: the merge is recorded once and the
//! playbook's replayed delivery completes the task.
use super::*;

const DIR: &str = "crates/aq-server/migrations";
const NAME: &str = "terminal_retention_confirmations";

fn migration(number: u32, name: &str) -> String {
    format!("{DIR}/{number:04}_{name}.sql")
}
fn sql(number: u32) -> String {
    format!(
        "CREATE TABLE profiled_terminal_retention_confirmations (\n \
         attempt_id UUID PRIMARY KEY,\n \
         node_id UUID NOT NULL,\n \
         operation_id UUID NOT NULL,\n \
         UNIQUE(node_id,operation_id)\n);\n\n\
         UPDATE meta SET value='{number}' WHERE key='state_format_version';\n"
    )
}
fn other(number: u32) -> String {
    format!(
        "ALTER TABLE t{number} ADD c INT;\nUPDATE meta SET value='{number}' WHERE key='state_format_version';\n"
    )
}

/// The reviewed head that merged, and a synced main older than the merge.
fn reviewed() -> String {
    "ae4832dc".repeat(5)
}
fn stale() -> String {
    "c".repeat(40)
}

/// base (main up to 0219) -> the retained head (adds 0220, edits `lib.rs`)
/// -> the reviewed head (main's 0220 to 0230 merged in, the result's
/// migration as `renamed` to 0231, plus `extra`) -> the merge.
fn history(head: &str, renamed: Option<&str>, extra: &[(&str, &str)]) -> Scratch {
    let s = Scratch::new();
    std::fs::create_dir_all(s.dir.path().join(DIR)).unwrap();
    s.commit(
        "base",
        &[
            (&migration(219, "earlier"), &other(219)),
            ("lib.rs", "one\n"),
        ],
    );
    let before = s.real("base");
    s.alias.lock().unwrap().insert(stale(), before);
    s.commit(
        head,
        &[(&migration(220, NAME), &sql(220)), ("lib.rs", "two\n")],
    );
    std::fs::remove_file(s.dir.path().join(migration(220, NAME))).unwrap();
    let main: Vec<(String, String)> = (220..=230)
        .map(|n| (migration(n, &format!("main_{n}")), other(n)))
        .chain(renamed.map(|text| (migration(231, NAME), text.to_owned())))
        .chain(extra.iter().map(|(p, t)| (p.to_string(), t.to_string())))
        .collect();
    let files: Vec<(&str, &str)> = main.iter().map(|(p, t)| (p.as_str(), t.as_str())).collect();
    s.commit(&reviewed(), &files);
    s.commit(&"42c80caf".repeat(5), &[]);
    s
}

impl Case {
    async fn verify_synced(&self, synced: &str, lineage: &dyn Lineage) -> Verdict {
        let claim = Claim {
            identity: &self.id,
            source_base: Some("base"),
            synced_main: Some(synced),
            pull_request: Some(32),
        };
        merge::verify(&self.forge(&reviewed()), &self.target, &claim, lineage)
            .await
            .unwrap()
    }
}

fn refusal(verdict: Verdict) -> (&'static str, Value) {
    match verdict {
        Verdict::Refused { reason, detail } => (reason, detail),
        Verdict::Merged(m) => panic!("{m:?}"),
    }
}

/// Edited or reverted SQL, an ambiguous copy and a stale synced main record
/// nothing.
#[tokio::test]
async fn a_renumbering_that_is_not_exact_or_not_on_synced_main_is_refused() {
    let c = Box::pin(Case::new()).await;
    let head = c.id.head.clone();
    let path = json!(migration(220, NAME));
    let main = "42c80caf".repeat(5);
    let edited = sql(231).replace("node_id UUID NOT NULL", "node_id UUID");
    let twin = migration(232, NAME);
    for (history, reason, why) in [
        (
            history(&head, Some(&edited), &[]),
            merge::UNVERIFIABLE,
            "a renumbered migration changed more than its stamp",
        ),
        (
            history(&head, Some(&sql(232)), &[]),
            merge::UNVERIFIABLE,
            "a renumbered migration changed more than its stamp",
        ),
        (
            history(&head, Some(&sql(220)), &[]),
            merge::UNVERIFIABLE,
            "a renumbered migration kept its old stamp",
        ),
        (
            history(&head, Some(&sql(231)), &[(&twin, &sql(232))]),
            merge::UNVERIFIABLE,
            "another migration with the same name appears later",
        ),
    ] {
        let (r, detail) = refusal(c.verify_synced(&main, &history).await);
        assert_eq!(
            (r, &detail["path"], &detail["why"]),
            (reason, &path, &json!(why))
        );
    }
    // The migration deleted on the way to main: the creation is reverted.
    let (r, detail) = refusal(c.verify_synced(&main, &history(&head, None, &[])).await);
    assert_eq!((r, &detail["path"]), (merge::REVERTED, &path));
    // A renumbered migration does not excuse another reverted path.
    let reverted = history(&head, Some(&sql(231)), &[("lib.rs", "one\n")]);
    let (r, detail) = refusal(c.verify_synced(&main, &reverted).await);
    assert_eq!((r, &detail["path"]), (merge::REVERTED, &json!("lib.rs")));
    // Main synced before the merge: its protected CI does not cover it yet.
    let exact = history(&head, Some(&sql(231)), &[]);
    let (r, _) = refusal(c.verify_synced(&stale(), &exact).await);
    assert_eq!(r, merge::NOT_IN_SYNCED_MAIN);
    assert_eq!(c.evidence().await, 0, "a refusal records nothing");
    assert!(c.env.holds_task().await);
    assert_eq!(c.env.writes.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_verified_migration_renumbering_is_recorded_once_and_completes_its_task() {
    let c = Box::pin(Case::new()).await;
    assert!(c.env.holds_task().await);
    let head = c.id.head.clone();
    let main = "42c80caf".repeat(5);
    let scratch = history(&head, Some(&sql(231)), &[("other.rs", "from main\n")]);
    let Verdict::Merged(merged) = c.verify_synced(&main, &scratch).await else {
        panic!("the renumbered migration is the retained change")
    };
    // The original task's exact retained head, the reviewed head that merged
    // into protected main and its required checks.
    assert_eq!(
        (
            merged.fit,
            merged.pull_request,
            merged.pull_request_head.as_str()
        ),
        (Fit::Updated, 32, reviewed().as_str())
    );
    assert_eq!(
        (merged.merge_sha.as_str(), merged.base_branch.as_str()),
        (main.as_str(), "main")
    );
    assert_eq!(merged.required_checks, vec!["tests".to_owned()]);
    let patches = merged.patches.clone().unwrap();
    assert_eq!(
        patches["renumbered_migrations"],
        json!([{"from":migration(220, NAME),"to":migration(231, NAME),
            "from_number":220,"to_number":231}])
    );

    let dependent = Uuid::new_v4();
    let offer = || {
        aq_delivery::main_sync::OfferAncestry::of_completed(
            &c.pool,
            c.target.git.clone(),
            dependent,
            vec![c.id.task_id],
        )
    };
    assert!(offer().await.unwrap().pending_delivery().is_some());

    // Two supervisors record concurrently: one merge, one receipt.
    let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
    let (a, b) = tokio::join!(c.record(first, &merged), c.record(second, &merged));
    let receipt = a.unwrap();
    assert_eq!(b.unwrap(), receipt);
    assert_eq!(c.evidence().await, 1);
    let winner: Uuid = serde_json::from_value(receipt["operation_id"].clone()).unwrap();
    assert!([first, second].contains(&winner));
    assert_eq!(receipt["identity"], json!(c.id));
    assert_eq!(
        receipt["merged"]["patches"]["renumbered_migrations"][0]["to_number"],
        231
    );
    // The merged pull request carries protected main's passed checks at the
    // reviewed head; the evidence names the exact retained head.
    let (expected, checks, checks_head): (String, String, String) = sqlx::query_as(
        "SELECT m.expected_head_sha,p.checks_state,p.checks_head FROM delivery_merge_evidence m
         JOIN delivery_pull_requests p ON p.task_id=m.task_id WHERE m.operation_id=$1",
    )
    .bind(winner)
    .fetch_one(&c.pool)
    .await
    .unwrap();
    assert_eq!(
        (expected, checks.as_str(), checks_head),
        (head.clone(), "passed", reviewed())
    );
    // A replay after a restart answers the receipt and records nothing.
    assert_eq!(c.record(Uuid::new_v4(), &merged).await.unwrap(), receipt);
    assert_eq!(c.evidence().await, 1);

    // The playbook's publish and check wait replay the merge: no push (NoGit
    // panics on one), no publication dispatch, no second check wait.
    let mut conn = c.pool.acquire().await.unwrap();
    let recorded = merge::replay(&mut conn, c.ids(), &c.target)
        .await
        .unwrap()
        .unwrap();
    drop(conn);
    assert_eq!(
        (recorded.result_head.as_str(), recorded.pull_request),
        (head.as_str(), 32)
    );
    let published = merge::replay_completion("branch.publish", &recorded).unwrap();
    assert_eq!(
        (published.outcome, &published.output["head"]),
        ("published", &json!(head))
    );
    let checks = merge::replay_completion("pull_request.await_checks", &recorded).unwrap();
    assert_eq!(checks.outcome, "passed");
    let dispatches: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM retained_publication_dispatches WHERE report_id=$1",
    )
    .bind(c.id.report_id)
    .fetch_one(&c.pool)
    .await
    .unwrap();
    assert_eq!(dispatches, 0);

    // The successor no longer waits for this delivery.
    assert!(offer().await.unwrap().pending_delivery().is_none());
    // work.complete settles once and releases the claim; a replay writes nothing.
    assert_eq!(complete(&c.env).await, Settled::Completed);
    assert_eq!(c.env.writes.load(Ordering::SeqCst), 1);
    assert!(!c.env.holds_task().await);
    assert_eq!(complete(&c.env).await, Settled::Completed);
    assert_eq!(c.env.writes.load(Ordering::SeqCst), 1);
}
