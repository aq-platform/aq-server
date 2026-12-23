//! PostgreSQL delivery operations with deterministic central journal replies.
//! These are fault tests of server recovery, not proof of real-peer LFS upload.
use super::*;
use aq_delivery::commands::FrozenCommand;
use aq_server::test_support::lfs_publication_wait;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

struct Publication {
    h: D,
    fake: Arc<Fake>,
    operation: Uuid,
    request: Value,
    dir: tempfile::TempDir,
}

pub(super) async fn retain_fixture(pool: &sqlx::PgPool, attempt: Uuid, task: Uuid) {
    sqlx::query("INSERT INTO lfs_source_receipts(receipt_id,kind,attempt_id,task_id,repository_id,binding_generation,operation_id,task_ref,base,head,object_count,object_bytes,recorded_at_ms) VALUES($1,'checkpoint',$2,$3,$4,1,$5,$6,$7,$8,1,1048576,0)")
        .bind(Uuid::new_v4()).bind(attempt).bind(task).bind(default_target().git.repository_id)
        .bind(Uuid::new_v4()).bind(aq_delivery::commands::task_branch(task)).bind(oid('b')).bind(oid('a'))
        .execute(pool).await.unwrap();
}

impl Publication {
    async fn new() -> Self {
        let (h, fake) = harness().await;
        let (task, _) = h.stopped(h.scope.project_id, "success");
        let operation = h
            .accepted("branch.publish", json!({"task":task}))
            .await
            .parse()
            .unwrap();
        let request: Value = sqlx::query_scalar(
            "SELECT request FROM playbook_host_operations WHERE operation_id=$1",
        )
        .bind(operation)
        .fetch_one(&h.pool().await)
        .await
        .unwrap();
        h.seed_publication_result(&request).await;
        // A retained LFS range belongs to this exact attempt and generation.
        let attempt: Uuid = request["result_ready"]["attempt_id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        retain_fixture(&h.pool().await, attempt, task).await;
        Self {
            h,
            fake,
            operation,
            request,
            dir: tempfile::tempdir().unwrap(),
        }
    }

    /// The journal aq-git 71a9f7bd3 keeps after a failed upload: pending at
    /// `lfs_range_validated`, with no error. Only the failed `publish` reply
    /// carries the code.
    fn journal(&self) -> Value {
        let target = default_target();
        let branch = aq_delivery::commands::task_branch(
            self.request["task"].as_str().unwrap().parse().unwrap(),
        );
        let mut payload = json!({"operation":"publish","repository_id":target.git.repository_id,
            "expected_binding_generation":1,"params":{"source_ref":branch,"target":branch,
            "expected_source":{"algorithm":"sha1","hex":self.request["result_head"]},
            "expected_old":{"algorithm":"sha1","hex":"0".repeat(40)}}});
        payload.sort_all_objects();
        let digest = aq_admission::Digest::of(&serde_json::to_vec(&payload).unwrap());
        json!({"version":1,"id":self.operation,"generation":2,"status":"pending","phase":"lfs_range_validated",
            "payload_hash":digest.as_str(),"payload":payload,"result":null,
            "error":null,"metadata":{}})
    }

    /// No mutations are allowed: the gate reads only this original journal
    /// and the peer's capability advertisement. Return every request for scope checks.
    async fn check(
        &self,
        journal: Value,
        request: &Value,
        failure: Option<&str>,
        at: i64,
    ) -> (bool, Vec<Value>) {
        let socket = self.dir.path().join("git.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let observed = seen.clone();
        let server = tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let mut reader = BufReader::new(stream);
                let mut line = String::new();
                reader.read_line(&mut line).await.unwrap();
                let request: Value = serde_json::from_str(&line).unwrap();
                let result = match request["operation"].as_str().unwrap() {
                    "operation.show" => journal.clone(),
                    "capabilities" => json!({}),
                    other => panic!("unexpected mutation {other}"),
                };
                let reply = json!({"protocol_version":1,"request_id":request["request_id"],"ok":true,"result":result});
                observed.lock().unwrap().push(request);
                reader
                    .get_mut()
                    .write_all(format!("{reply}\n").as_bytes())
                    .await
                    .unwrap();
            }
        });
        let result = lfs_publication_wait(
            &self.h.pool().await,
            &socket,
            &default_target(),
            FrozenCommand::new(self.operation, "branch.publish", request),
            failure,
            at,
        )
        .await
        .unwrap();
        // A rejected binding stops after the first journal. Drop the listener
        // task explicitly; it must never mask a hung production call.
        server.abort();
        let seen = seen.lock().unwrap().clone();
        std::fs::remove_file(socket).unwrap();
        (result, seen)
    }

    async fn request(&self) -> Value {
        sqlx::query_scalar("SELECT request FROM playbook_host_operations WHERE operation_id=$1")
            .bind(self.operation)
            .fetch_one(&self.h.pool().await)
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn lfs_failed_checks_and_changed_pr_head_keep_custody_without_merge_or_settlement() {
    let f = Publication::new().await;
    let task: Uuid = f.request["task"].as_str().unwrap().parse().unwrap();
    let attempts: i64 = sqlx::query_scalar("SELECT count(*) FROM execution_attempts")
        .fetch_one(&f.h.pool().await)
        .await
        .unwrap();
    assert_eq!(f.h.pass().await, 1);
    f.h.accepted("pull_request.open", json!({"task":task}))
        .await;
    assert_eq!(f.h.pass().await, 1);
    *f.fake.checks.lock().unwrap() = (ChecksState::Failed, vec!["asset verification".into()]);
    f.h.accepted(
        "pull_request.await_checks",
        json!({"task":task,"deadline_ms":600_000}),
    )
    .await;
    assert_eq!(f.h.pass().await, 1);
    let completion = f.h.completions().await;
    assert_eq!(completion.last().unwrap().1["outcome"], "failed");
    assert!(f.h.settle.calls.lock().unwrap().is_empty());
    // A green answer for a different PR head does not authorize the retained
    // result's protected merge or release its object custody.
    *f.fake.checks.lock().unwrap() = (ChecksState::Passed, vec![]);
    *f.fake.pr_head.lock().unwrap() = oid('c');
    f.h.accepted(
        "pull_request.merge",
        json!({"task":task,"method":"merge","expected_head_sha":oid('a')}),
    )
    .await;
    assert_eq!(f.h.pass().await, 1);
    assert!(
        f.fake
            .log
            .lock()
            .unwrap()
            .iter()
            .all(|line| !line.starts_with("merge ") && !line.starts_with("delete "))
    );
    assert!(f.h.settle.calls.lock().unwrap().is_empty());
    let pool = f.h.pool().await;
    let retained: i64 =
        sqlx::query_scalar("SELECT count(*) FROM lfs_source_receipts WHERE released_at_ms IS NULL")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(retained, 1);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM execution_attempts")
            .fetch_one(&pool)
            .await
            .unwrap(),
        attempts
    );
}

#[tokio::test]
async fn lfs_publication_failure_keeps_the_original_operation_and_redacted_recovery_across_restart()
{
    let f = Publication::new().await;
    let original = f.request.clone();
    let at = f.h.clock();
    for (index, code) in [
        "lfs_object_unavailable",
        "lfs_object_corrupt",
        "lfs_remote_denied",
        "lfs_grant_revoked",
    ]
    .into_iter()
    .enumerate()
    {
        let journal = f.journal();
        let request = f.request().await;
        let (held, seen) = f
            .check(
                journal.clone(),
                &request,
                Some(code),
                at + index as i64 * 10_000,
            )
            .await;
        assert!(held);
        assert_eq!(seen.len(), 3);
        for call in seen {
            assert_eq!(
                call["repository_id"],
                json!(default_target().git.repository_id)
            );
            assert_eq!(call["expected_binding_generation"], 1);
            if call["operation"] == "operation.show" {
                assert_eq!(call["params"]["target_operation_id"], json!(f.operation));
            }
        }
        let saved = f.request().await;
        let wait = &saved["lfs_publication_wait"];
        assert_eq!(wait["cause"], code);
        assert_eq!(wait["head"], original["result_head"]);
        assert_eq!(wait["responsible_service"], "aq-git");
        assert!(wait["next_action"].as_str().unwrap().len() > 20);
        assert!(wait["next_check_at_ms"].as_i64().unwrap() > at);
        assert!(!saved.to_string().contains("private"));
        // A lost reply names no cause: the wait keeps the one it has.
        // Reconstructing the gate uses durable state and preserves unchanged
        // escalation identity and the original publication payload.
        assert!(
            f.check(journal, &saved, None, at + index as i64 * 10_000 + 5000)
                .await
                .0
        );
        let mut replay = f.request().await;
        assert_eq!(
            replay["lfs_publication_wait"]["last_change_at_ms"],
            wait["last_change_at_ms"]
        );
        replay
            .as_object_mut()
            .unwrap()
            .remove("lfs_publication_wait");
        assert_eq!(replay, original);
    }
    let pool = f.h.pool().await;
    let (status, completed): (String, Option<i64>) = sqlx::query_as(
        "SELECT status,completed_at_ms FROM playbook_host_operations WHERE operation_id=$1",
    )
    .bind(f.operation)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((status.as_str(), completed), ("running", None));
    assert!(f.h.completions().await.is_empty());
    assert!(f.h.settle.calls.lock().unwrap().is_empty());
    let saved = f.request().await;
    assert!(
        lfs_publication_wait(
            &pool,
            &f.dir.path().join("unavailable.sock"),
            &default_target(),
            FrozenCommand::new(f.operation, "branch.publish", &saved),
            None,
            at + 100_000,
        )
        .await
        .unwrap()
    );
    let resumed = f.request().await;
    assert_eq!(
        resumed["lfs_publication_wait"]["last_change_at_ms"],
        saved["lfs_publication_wait"]["last_change_at_ms"]
    );
    assert_eq!(
        resumed["lfs_publication_wait"]["next_check_at_ms"],
        at + 105_000
    );
    // An empty process log after restart still exposes the durable source,
    // cause and next action through the existing diagnostics surface.
    let diagnostics = aq_server::platform_diagnostics::collect(
        &pool,
        &Default::default(),
        &Default::default(),
        (f.h.f.state.clock)(),
    )
    .await
    .unwrap();
    let waits = diagnostics["delivery_dispatch"]["lfs_publication_waits"]
        .as_array()
        .unwrap();
    assert_eq!(waits.len(), 1);
    assert_eq!(waits[0]["operation_id"], json!(f.operation));
    assert_eq!(waits[0]["cause"], "lfs_grant_revoked");
    assert!(!waits[0].to_string().contains("private"));
}

#[tokio::test]
async fn lfs_publication_wait_does_not_authorize_dispatched_stale_or_other_source_journals() {
    let f = Publication::new().await;
    for (field, value) in [
        ("phase", json!("dispatched")),
        ("status", json!("complete")),
        ("payload_hash", json!("b".repeat(64))),
        ("id", json!(Uuid::new_v4())),
    ] {
        let mut journal = f.journal();
        journal[field] = value;
        assert!(
            !f.check(journal, &f.request, Some("lfs_remote_denied"), f.h.clock())
                .await
                .0,
            "{field}"
        );
    }
    // Neither an unnamed first failure nor an unlisted code starts a wait.
    for failure in [None, Some("unrecognized_private_error")] {
        assert!(
            !f.check(f.journal(), &f.request, failure, f.h.clock())
                .await
                .0
        );
    }
    assert!(f.request().await.get("lfs_publication_wait").is_none());
    let mut moved = f.request.clone();
    moved["result_head"] = json!(oid('c'));
    let socket = f.dir.path().join("absent.sock");
    assert!(
        lfs_publication_wait(
            &f.h.pool().await,
            &socket,
            &default_target(),
            FrozenCommand::new(f.operation, "branch.publish", &moved),
            Some("lfs_remote_denied"),
            f.h.clock()
        )
        .await
        .is_err()
    );
}
