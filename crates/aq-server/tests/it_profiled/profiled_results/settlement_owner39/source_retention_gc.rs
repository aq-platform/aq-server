use super::*;
use aq_server::source_retention::{Runtime, SourceRetentionConfig, gc::Sweep};
use aq_worker_protocol::TransferManifest;
use sqlx::Row;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

/// Actual acceptance/completion owners, with a fake local aq-git peer. No Git
/// processes, large bundles, elapsed-time sleeps or external services.
#[tokio::test]
async fn source_retention_gc_acceptance_and_max_age() {
    let c = Box::pin(setup()).await;
    let pool = c.env.f.db.pool().await;
    seed_history(&pool, c.env.operation).await;
    let dir = tempfile::tempdir().unwrap();
    let config: SourceRetentionConfig = toml::from_str(&format!(
        "staging_root='{}'\ngit_root='{}'\ngit_socket='{}'",
        dir.path().join("staging").display(),
        dir.path().join("git").display(),
        dir.path().join("git.sock").display(),
    ))
    .unwrap();
    let mut state = c.env.f.state.clone();
    state.source_retention = Some(Arc::new(Runtime::new(config.clone()).unwrap()));
    let listener = tokio::net::UnixListener::bind(&config.git_socket).unwrap();
    let mut git = RetentionPeer::new(&pool).await;
    let requests = git.requests.clone();
    let peer = tokio::spawn(async move { git.serve(listener).await });
    check_protected_until_confirmation(&c, &state, &requests).await;
    check_excess_released(&pool, &state, &requests, config.keep_per_task as i64).await;
    let settled_at: i64 = sqlx::query_scalar(
        "SELECT max(created_at_ms) FROM profiled_task_completions WHERE state='confirmed'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    state.clock = Arc::new(move || {
        chrono::DateTime::from_timestamp_millis(settled_at + config.max_age as i64 * 1000 + 1)
            .unwrap()
    });
    let lfs = seed_lfs_custody(&pool, c.env.operation).await;
    // Two checkpoints and the one LFS object only this task retained.
    assert_eq!(Sweep::default().tick(&state).await.unwrap(), 3);
    assert_eq!(Sweep::default().tick(&state).await.unwrap(), 0);
    check_release_audit(&pool).await;
    check_lfs_custody(&pool, &requests, &lfs).await;
    peer.abort();
    c.env.peer.abort();
    c._graph.abort();
}

async fn seed_history(pool: &sqlx::PgPool, operation: Uuid) {
    let original: Value =
        sqlx::query_scalar("SELECT manifest FROM source_transfers WHERE import_operation_id=$1")
            .bind(operation)
            .fetch_one(pool)
            .await
            .unwrap();
    for index in 1..5 {
        let mut manifest: TransferManifest = serde_json::from_value(original.clone()).unwrap();
        manifest.transfer_id = Uuid::new_v4();
        manifest.artifact_id = Uuid::new_v4();
        sqlx::query("INSERT INTO source_transfers(transfer_id,attempt_id,node_id,repository_id,artifact_id,import_operation_id,manifest,state,receipt,central_receipt,created_at) SELECT $2,attempt_id,node_id,repository_id,$3,$4,$5,'retained',receipt,central_receipt,created_at+($6::bigint * interval '1 second') FROM source_transfers WHERE import_operation_id=$1")
            .bind(operation).bind(manifest.transfer_id).bind(manifest.artifact_id)
            .bind(Uuid::new_v4()).bind(json!(manifest)).bind(index as i64)
            .execute(pool).await.unwrap();
    }
}

/// LFS custody of the settled task: one receipt names an object only it
/// needs and one shared with an unsettled consumer of the same repository.
struct LfsCustody {
    repository: Uuid,
    exclusive: String,
    shared: String,
}

async fn seed_lfs_custody(pool: &sqlx::PgPool, operation: Uuid) -> LfsCustody {
    let (attempt, task): (Uuid, Uuid) = sqlx::query_as(
        "SELECT a.attempt_id,a.task_id FROM source_transfers t JOIN execution_attempts a USING(attempt_id) WHERE t.import_operation_id=$1",
    )
    .bind(operation)
    .fetch_one(pool)
    .await
    .unwrap();
    let custody = LfsCustody {
        repository: Uuid::new_v4(),
        exclusive: "e".repeat(64),
        shared: "5".repeat(64),
    };
    // The second consumer belongs to another, still open task.
    for (task, objects) in [
        (task, vec![&custody.exclusive, &custody.shared]),
        (Uuid::new_v4(), vec![&custody.shared]),
    ] {
        let receipt = Uuid::new_v4();
        sqlx::query("INSERT INTO lfs_source_receipts(receipt_id,kind,attempt_id,task_id,repository_id,binding_generation,operation_id,task_ref,base,head,object_count,object_bytes,recorded_at_ms) VALUES($1,'checkpoint',$2,$3,$4,1,$5,'refs/heads/aq/x',$6,$7,$8,$9,1)")
            .bind(receipt).bind(attempt).bind(task).bind(custody.repository).bind(Uuid::new_v4())
            .bind("a".repeat(40)).bind("b".repeat(40)).bind(objects.len() as i32).bind(objects.len() as i64 * 10)
            .execute(pool).await.unwrap();
        for sha in objects {
            sqlx::query("INSERT INTO lfs_source_objects(receipt_id,repository_id,sha256,size) VALUES($1,$2,$3,10)")
                .bind(receipt).bind(custody.repository).bind(sha)
                .execute(pool).await.unwrap();
        }
    }
    custody
}

async fn check_lfs_custody(pool: &sqlx::PgPool, requests: &Requests, custody: &LfsCustody) {
    let releases: Vec<Value> = requests
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r["operation"] == "source.lfs_release")
        .cloned()
        .collect();
    assert_eq!(releases.len(), 1);
    assert_eq!(releases[0]["repository_id"], json!(custody.repository));
    assert_eq!(
        releases[0]["params"],
        json!({"objects":[{"sha256":custody.exclusive,"size":10}]})
    );
    let open: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM lfs_source_receipts WHERE repository_id=$1 AND released_at_ms IS NULL",
    )
    .bind(custody.repository)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(open, 1, "the other task's consumer keeps the shared bytes");
    let released: Vec<String> = sqlx::query_scalar(
        "SELECT sha256 FROM lfs_object_releases WHERE repository_id=$1 AND state='released'",
    )
    .bind(custody.repository)
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(released, std::slice::from_ref(&custody.exclusive));
}

type Requests = Arc<std::sync::Mutex<Vec<Value>>>;
struct RetentionPeer {
    pool: sqlx::PgPool,
    requests: Requests,
    handles: std::collections::HashMap<String, Value>,
    replies: std::collections::HashMap<String, Value>,
    /// The next release is applied and its reply lost (the connection closes).
    lose_first_release: Arc<AtomicBool>,
    /// A maintenance hold on one repository: aq-git reads that repository's
    /// requests and answers none of them while the hold lasts, as its
    /// per-repository serialization does. Other repositories are answered.
    hold: Arc<std::sync::Mutex<Option<Uuid>>>,
    parked: Vec<BufReader<tokio::net::UnixStream>>,
    /// aq-git's release cost (its journal scan): a release whose budget is
    /// shorter answers `deadline_exceeded` and stays pending, as aq-git 0.2.0 does.
    release_cost_ms: u64,
    /// Releases answered `deadline_exceeded` (pending) whatever their budget.
    overruns: usize,
}
impl RetentionPeer {
    async fn new(pool: &sqlx::PgPool) -> Self {
        let manifests: Vec<Value> = sqlx::query_scalar("SELECT manifest FROM source_transfers")
            .fetch_all(pool)
            .await
            .unwrap();
        let mut handles = std::collections::HashMap::new();
        for manifest in manifests {
            let m: TransferManifest = serde_json::from_value(manifest).unwrap();
            handles.insert(m.artifact_id.to_string(), json!({"version":1,"id":m.artifact_id,
            "repository_id":m.source.repository_id,"binding_generation":m.source.binding_generation,
            "generation":7,"resource":"transfer","state":"active",
            "refs":[{"name":format!("refs/aq-git/transfers/{}",m.artifact_id),"oid":m.checkpoint.hex}],
            "release_operation":null,"release_reason":null}));
        }
        Self {
            pool: pool.clone(),
            requests: Requests::default(),
            handles,
            replies: Default::default(),
            lose_first_release: Arc::new(AtomicBool::new(true)),
            hold: Default::default(),
            parked: Vec::new(),
            release_cost_ms: 0,
            overruns: 0,
        }
    }
    async fn serve(&mut self, listener: tokio::net::UnixListener) {
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let mut line = String::new();
            stream.read_line(&mut line).await.unwrap();
            let req: Value = serde_json::from_str(&line).unwrap();
            if req["operation"] == "capabilities" {
                // A legacy peer: no registered LFS source protocol.
                let reply = json!({"protocol_version":1,"request_id":req["request_id"],"ok":true,"result":{}});
                let mut bytes = serde_json::to_vec(&reply).unwrap();
                bytes.push(b'\n');
                stream.get_mut().write_all(&bytes).await.unwrap();
                continue;
            }
            self.requests.lock().unwrap().push(req.clone());
<<<<<<< HEAD
=======
            let held = *self.hold.lock().unwrap();
            if held.is_none() {
                self.parked.clear();
            }
            if held.is_some_and(|r| req["repository_id"] == json!(r)) {
                self.parked.push(stream);
                continue;
            }
>>>>>>> refs/remotes/central/main
            if req["operation"] == "source.lfs_release" {
                let reply = json!({"protocol_version":1,"request_id":req["request_id"],"ok":true,
                    "operation_id":req["operation_id"],"result":{"released":req["params"]["objects"]}});
                let mut bytes = serde_json::to_vec(&reply).unwrap();
                bytes.push(b'\n');
                stream.get_mut().write_all(&bytes).await.unwrap();
                continue;
            }
            let handle = req["params"]["handle_id"].as_str().unwrap();
            let mut reply = json!({"protocol_version":1,"request_id":req["request_id"],"ok":true});
            if req["operation"] == "retention.inspect" {
                reply["result"] = self.handles[handle].clone();
            } else {
                assert_eq!(req["operation"], "retention.release");
                reply["operation_id"] = req["operation_id"].clone();
                let budget = req["deadline_ms"].as_u64().unwrap();
                if budget < self.release_cost_ms || self.overruns > 0 {
                    self.overruns = self.overruns.saturating_sub(1);
                    reply["ok"] = json!(false);
                    reply["error"] = json!({"code":"deadline_exceeded"});
                    reply["operation_state"] = json!("pending");
                } else {
                    reply["result"] = self.release(&req, handle).await;
                    reply["operation_state"] = json!("complete");
                    if self.lose_first_release.swap(false, Ordering::SeqCst) {
                        continue; // Release succeeded; its response was lost.
                    }
                }
            }
            let mut bytes = serde_json::to_vec(&reply).unwrap();
            bytes.push(b'\n');
            stream.get_mut().write_all(&bytes).await.unwrap();
        }
    }
    async fn release(&mut self, req: &Value, handle: &str) -> Value {
        let op = req["operation_id"].as_str().unwrap().to_string();
        let stored: Value = sqlx::query_scalar(
            "SELECT request FROM source_retention_releases WHERE operation_id=$1",
        )
        .bind(Uuid::parse_str(&op).unwrap())
        .fetch_one(&self.pool)
        .await
        .unwrap();
        let mut sent = req.clone();
        sent["deadline_ms"] = stored["deadline_ms"].clone();
        assert_eq!(stored, sent, "intent is committed before aq-git dispatch");
        assert_eq!(req["deadline_ms"], 10_000, "aq-git's whole release budget");
        assert_eq!(req["params"]["expected_generation"], 7);
        assert_eq!(req["params"]["refs"], self.handles[handle]["refs"]);
        self.replies
            .entry(op)
            .or_insert_with(|| {
                let record = self.handles.get_mut(handle).unwrap();
                assert_eq!(record["state"], "active");
                record["state"] = json!("released");
                record["generation"] = json!(9);
                record["release_operation"] = req["operation_id"].clone();
                record["release_reason"] = req["params"]["reason"].clone();
                record.clone()
            })
            .clone()
    }
}
async fn check_protected_until_confirmation(
    c: &Case,
    state: &aq_server::AppState,
    requests: &Requests,
) {
    assert_eq!(Sweep::default().tick(state).await.unwrap(), 0);
    assert!(
        requests.lock().unwrap().is_empty(),
        "open task source is untouched"
    );
    let accepted = Box::pin(c.service.evaluate(&c.actor, &c.request))
        .await
        .unwrap();
    assert_eq!(accepted.disposition, EvaluationDisposition::Accepted);
    assert_eq!(Sweep::default().tick(state).await.unwrap(), 0);
    assert!(
        requests.lock().unwrap().is_empty(),
        "uncertain completion remains protected"
    );
    let done = Box::pin(
        c.service
            .complete(&c.actor, accepted.completion_operation_id.unwrap()),
    )
    .await
    .unwrap();
    assert_eq!(done.state, "confirmed");
}
async fn check_excess_released(
    pool: &sqlx::PgPool,
    state: &aq_server::AppState,
    requests: &Requests,
    keep: i64,
) {
    assert_eq!(Sweep::default().tick(state).await.unwrap(), 0); // lost response
    assert_eq!(Sweep::default().tick(state).await.unwrap(), 3);
    let retained: i64 = sqlx::query_scalar("SELECT count(*) FROM source_transfers t LEFT JOIN source_retention_releases r USING(transfer_id) WHERE r.released_at IS NULL")
        .fetch_one(pool).await.unwrap();
    assert_eq!(retained, keep);
    let newest: Vec<bool> = sqlx::query_scalar("SELECT r.released_at IS NULL FROM source_transfers t LEFT JOIN source_retention_releases r USING(transfer_id) ORDER BY t.created_at DESC,t.transfer_id DESC LIMIT 2")
        .fetch_all(pool).await.unwrap();
    assert_eq!(newest, vec![true, true]);
    {
        let all = requests.lock().unwrap();
        let releases: Vec<_> = all
            .iter()
            .filter(|r| r["operation"] == "retention.release")
            .collect();
        assert_eq!(releases.len(), 4);
        assert_eq!(
            releases[0], releases[1],
            "uncertainty replays the same exact operation"
        );
    }
}
async fn check_release_audit(pool: &sqlx::PgPool) {
    let audit = sqlx::query("SELECT reason,handle_generation,response FROM source_retention_releases WHERE released_at IS NOT NULL")
        .fetch_all(pool).await.unwrap();
    assert_eq!(audit.len(), 5);
    assert_eq!(
        audit
            .iter()
            .filter(|r| r.get::<String, _>("reason") == "source_retention.max_age")
            .count(),
        2
    );
    for row in audit {
        assert_eq!(row.get::<i64, _>("handle_generation"), 7);
        assert_eq!(row.get::<Value, _>("response")["state"], "released");
    }
}

#[derive(Clone, Default)]
struct Captured(Arc<std::sync::Mutex<Vec<u8>>>);
impl std::io::Write for Captured {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Captured {
    type Writer = Captured;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}
impl Captured {
    /// Evidence lines written since the last call.
    fn take(&self) -> (String, Vec<String>) {
        let log = String::from_utf8(std::mem::take(&mut *self.0.lock().unwrap())).unwrap();
        let lines = log
            .lines()
            .filter(|l| l.contains(aq_server::source_retention::gc::evidence::TARGET))
            .map(str::to_owned)
            .collect();
        (log, lines)
    }
}
fn field<'a>(line: &'a str, name: &str) -> &'a str {
    let start = line
        .find(&format!(" {name}="))
        .unwrap_or_else(|| panic!("{name} missing from {line}"))
        + name.len()
        + 2;
    let value = line[start..].split(' ').next().unwrap();
    value.trim_matches('"')
}
fn millis(line: &str, name: &str) -> bool {
    field(line, name).parse::<u64>().is_ok()
}

/// Correlated lifecycle evidence across a lost release reply and the replay of
/// its saved intent, through the actual sweep, SQL intent and fake aq-git peer.
/// Real elapsed values are only checked for presence; their exact values are
/// covered with a paused clock in `source_retention::gc::evidence::tests`.
#[tokio::test]
async fn source_retention_gc_evidence_correlates_intent_and_git_calls() {
    let c = Box::pin(setup()).await;
    let pool = c.env.f.db.pool().await;
    seed_history(&pool, c.env.operation).await;
    let dir = tempfile::tempdir().unwrap();
    let config: SourceRetentionConfig = toml::from_str(&format!(
        "staging_root='{}'\ngit_root='{}'\ngit_socket='{}'",
        dir.path().join("staging").display(),
        dir.path().join("git").display(),
        dir.path().join("git.sock").display(),
    ))
    .unwrap();
    let mut state = c.env.f.state.clone();
    state.source_retention = Some(Arc::new(Runtime::new(config.clone()).unwrap()));
    let listener = tokio::net::UnixListener::bind(&config.git_socket).unwrap();
    let mut git = RetentionPeer::new(&pool).await;
    let requests = git.requests.clone();
    let peer = tokio::spawn(async move { git.serve(listener).await });
    check_protected_until_confirmation(&c, &state, &requests).await;

    let captured = Captured::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(captured.clone())
        .with_ansi(false)
        .with_max_level(tracing::Level::INFO)
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);

    // Lost release reply: inspection and intent complete, the reply never arrives.
    assert_eq!(Sweep::default().tick(&state).await.unwrap(), 0);
    let (first_log, first) = captured.take();
    assert_eq!(first.len(), 3, "{first_log}");
    let [inspect, release, checkpoint] = [&first[0], &first[1], &first[2]];
    let sweep = field(checkpoint, "sweep");
    let transfer = field(checkpoint, "transfer");
    let operation = field(checkpoint, "operation_id");
    for line in &first {
        assert_eq!(
            (field(line, "sweep"), field(line, "transfer")),
            (sweep, transfer)
        );
        assert_eq!(field(line, "task"), field(checkpoint, "task"));
    }
    assert_eq!(
        [inspect, release].map(|l| field(l, "operation")),
        ["retention.inspect", "retention.release"]
    );
    assert_eq!(
        [inspect, release].map(|l| field(l, "outcome")),
        ["confirmed", "closed"]
    );
    assert_eq!(
        [inspect, release].map(|l| field(l, "reply")),
        ["complete", "none"]
    );
    assert_eq!(field(release, "operation_id"), operation);
    assert!(release.contains(" WARN ") && millis(release, "dispatched_ms"));
    assert!(
        millis(release, "replied_ms"),
        "aq-git closed without a reply"
    );
    assert_eq!(field(release, "first_byte_ms"), "-");
    assert_eq!(
        ["intent", "step", "disposition", "release_replied_ms"].map(|f| field(checkpoint, f)),
        ["created", "release", "deferred", "-"]
    );
    for mark in [
        "inspected_ms",
        "intent_recorded_ms",
        "intent_confirmed_ms",
        "authority_checked_ms",
        "elapsed_ms",
    ] {
        assert!(millis(checkpoint, mark), "{mark} in {checkpoint}");
    }
    let recorded: Uuid = sqlx::query_scalar(
        "SELECT operation_id FROM source_retention_releases WHERE transfer_id=$1",
    )
    .bind(Uuid::parse_str(transfer).unwrap())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        recorded.to_string(),
        operation,
        "evidence names the durable intent"
    );
    let deferred = first_log
        .lines()
        .find(|l| l.contains("source retention GC deferred"))
        .unwrap();
    assert!(deferred.contains(sweep) && deferred.contains("elapsed_ms="));

    // The next sweep replays the saved intent, then releases two more.
    assert_eq!(Sweep::default().tick(&state).await.unwrap(), 3);
    let (log, second) = captured.take();
    let checkpoints: Vec<_> = second
        .iter()
        .filter(|l| field(l, "event") == "checkpoint")
        .collect();
    assert_eq!(checkpoints.len(), 3, "{log}");
    assert_eq!(
        second.len(),
        3 + 1 + 2 * 2,
        "replay skips inspection: {log}"
    );
    let replay = checkpoints[0];
    assert_ne!(field(replay, "sweep"), sweep);
    assert_eq!(
        ["transfer", "operation_id", "intent", "step", "disposition"].map(|f| field(replay, f)),
        [transfer, operation, "saved", "done", "released"]
    );
    assert_eq!(field(replay, "inspected_ms"), "-");
    assert!(millis(replay, "release_replied_ms") && millis(replay, "recorded_ms"));
    for line in &checkpoints[1..] {
        assert_eq!(
            ["intent", "disposition"].map(|f| field(line, f)),
            ["created", "released"]
        );
    }
    for line in second.iter().filter(|l| field(l, "event") == "git_call") {
        assert_eq!(
            ["outcome", "reply", "stage"].map(|f| field(line, f)),
            ["confirmed", "complete", "confirm"]
        );
    }
    let socket_dir = dir.path().display().to_string();
    for text in [&first_log, &log] {
        assert!(!text.contains(&socket_dir), "no filesystem paths: {text}");
        assert!(!text.contains("refs/aq-git"), "no refs: {text}");
    }
    peer.abort();
    c.env.peer.abort();
    c._graph.abort();
}

/// A release intent saved before the fix with a 5 s budget, against an aq-git
/// whose release needs 6 s (its journal scan): the 5 s budget can never
/// converge. After a restart the saved intent replays as the same operation
/// with aq-git's whole release budget. An ambiguous `deadline_exceeded` stays
/// unacknowledged, and the next sweep completes it without a manual replay.
#[tokio::test]
async fn source_retention_gc_slow_release_replays_saved_intent_after_restart() {
    let c = Box::pin(setup()).await;
    let pool = c.env.f.db.pool().await;
    seed_history(&pool, c.env.operation).await;
    let dir = tempfile::tempdir().unwrap();
    let config: SourceRetentionConfig = toml::from_str(&format!(
        "staging_root='{}'\ngit_root='{}'\ngit_socket='{}'",
        dir.path().join("staging").display(),
        dir.path().join("git").display(),
        dir.path().join("git.sock").display(),
    ))
    .unwrap();
    let mut state = c.env.f.state.clone();
    state.source_retention = Some(Arc::new(Runtime::new(config.clone()).unwrap()));
    let listener = tokio::net::UnixListener::bind(&config.git_socket).unwrap();
    let mut git = RetentionPeer::new(&pool).await;
    git.lose_first_release.store(false, Ordering::SeqCst);
    git.release_cost_ms = 6_000;
    git.overruns = 1;
    let legacy = legacy_intent(&pool, &git.handles).await;
    let requests = git.requests.clone();
    let peer = tokio::spawn(async move { git.serve(listener).await });
    check_protected_until_confirmation(&c, &state, &requests).await;

    // Ambiguous outcome: aq-git overran even the whole budget; nothing is
    // acknowledged and the task's later checkpoints wait behind it.
    assert_eq!(Sweep::default().tick(&state).await.unwrap(), 0);
    let released: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM source_retention_releases WHERE released_at IS NOT NULL",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(released, 0, "no release is acknowledged without aq-git");
    {
        let all = requests.lock().unwrap();
        assert_eq!(
            all.len(),
            1,
            "the saved intent is replayed, not re-inspected"
        );
        assert_eq!(all[0]["operation_id"], legacy["operation_id"]);
        assert_eq!(all[0]["request_id"], legacy["request_id"]);
        assert_eq!(all[0]["deadline_ms"], 10_000);
    }

    // Restart: a new runtime and sweep, with only the database carried over.
    state.source_retention = Some(Arc::new(Runtime::new(config.clone()).unwrap()));
    assert_eq!(Sweep::default().tick(&state).await.unwrap(), 3);
    let row = sqlx::query("SELECT operation_id,request,response,released_at FROM source_retention_releases WHERE request->>'operation_id'=$1")
        .bind(legacy["operation_id"].as_str().unwrap())
        .fetch_one(&pool).await.unwrap();
    assert_eq!(
        row.get::<Value, _>("request"),
        legacy,
        "saved intent is never rewritten"
    );
    assert_eq!(
        row.get::<Value, _>("response")["release_operation"],
        legacy["operation_id"]
    );
    assert!(
        row.get::<Option<chrono::DateTime<chrono::Utc>>, _>("released_at")
            .is_some()
    );
    let replays = requests
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r["operation_id"] == legacy["operation_id"])
        .count();
    assert_eq!(replays, 2, "one operation across the restart");
    check_newest_retained(&pool, config.keep_per_task as i64).await;

    // Converged: later sweeps make no aq-git call and release nothing again.
    let calls = requests.lock().unwrap().len();
    assert_eq!(Sweep::default().tick(&state).await.unwrap(), 0);
    assert_eq!(requests.lock().unwrap().len(), calls);
    peer.abort();
    c.env.peer.abort();
    c._graph.abort();
}

/// Record a release intent as the sweep did before the fix (a 5 s budget) for
/// the newest checkpoint beyond the kept window, as for the stopped attempts.
async fn legacy_intent(
    pool: &sqlx::PgPool,
    handles: &std::collections::HashMap<String, Value>,
) -> Value {
    let row = sqlx::query("SELECT transfer_id,manifest FROM source_transfers WHERE state='retained' ORDER BY created_at DESC,transfer_id DESC OFFSET 2 LIMIT 1")
        .fetch_one(pool).await.unwrap();
    let m: TransferManifest = serde_json::from_value(row.get("manifest")).unwrap();
    let record = &handles[&m.artifact_id.to_string()];
    let operation = Uuid::new_v4();
    let request = json!({"protocol_version":1,"request_id":operation,"operation_id":operation,
        "operation":"retention.release","repository_id":m.source.repository_id,
        "expected_binding_generation":m.source.binding_generation,"params":{"handle_id":m.artifact_id,
        "expected_generation":record["generation"],"refs":record["refs"],
        "reason":"source_retention.keep_per_task"},"deadline_ms":5000});
    sqlx::query("INSERT INTO source_retention_releases(transfer_id,operation_id,handle_generation,reason,request) VALUES($1,$2,7,'source_retention.keep_per_task',$3)")
        .bind(row.get::<Uuid, _>("transfer_id")).bind(operation).bind(&request)
        .execute(pool).await.unwrap();
    request
}

async fn check_newest_retained(pool: &sqlx::PgPool, keep: i64) {
    let unreleased: Vec<bool> = sqlx::query_scalar("SELECT r.released_at IS NULL FROM source_transfers t LEFT JOIN source_retention_releases r USING(transfer_id) ORDER BY t.created_at DESC,t.transfer_id DESC")
        .fetch_all(pool).await.unwrap();
    let kept = unreleased.iter().take_while(|kept| **kept).count() as i64;
    assert_eq!(kept, keep, "{unreleased:?}");
    assert!(unreleased[keep as usize..].iter().all(|kept| !kept));
}

const LIMITS: &str = "/api/settings/source-retention-limits";
/// UUIDs above any generated task ID, so these tasks follow the fixture's
/// task in the sweep's task-ID order (asserted below).
const SIBLING_TASK: &str = "ffffffff-ffff-4fff-8fff-fffffffffffe";
const UNRELATED_TASK: &str = "ffffffff-ffff-4fff-8fff-ffffffffffff";

/// Save the GC socket deadline through the owner's Settings route on the
/// running server; returns the status and body.
async fn save_gc_deadline(state: &aq_server::AppState, revision: &Value, ms: u64) -> (u16, Value) {
    use axum::{body::Body, http::Request};
    use http_body_util::BodyExt;
    use tower::ServiceExt;
    let body = json!({"limits": {"max_staging_bytes": 68_719_476_736_u64,
        "max_bundle_bytes": 1_073_741_824_u64, "gc_socket_deadline_ms": ms},
        "expected_revision": revision, "operation_id": Uuid::new_v4()});
    let request = Request::put(LIMITS)
        .header("x-aq-dev-email", "owner@localhost")
        .header("x-aq-request", "1")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = aq_server::build_admin_router(state.clone())
        .oneshot(request)
        .await
        .unwrap();
    let status = response.status().as_u16();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// Another settled task with `count` retained checkpoints in `repository`: a
/// stopped and released attempt of the fixture's node whose result was
/// published `settled_at`.
async fn seed_settled_task(
    pool: &sqlx::PgPool,
    operation: Uuid,
    task: Uuid,
    repository: Uuid,
    count: i64,
    settled_at: i64,
) {
    let attempt = Uuid::new_v4();
    let stopped = json!({"status":"finished","stopped":true,
        "disposition":{"retention_release":true},"report":{"pending_operation_ids":[]}});
    sqlx::query("INSERT INTO execution_attempts SELECT (jsonb_populate_record(NULL::execution_attempts, to_jsonb(a) || jsonb_build_object('attempt_id',$2::uuid,'task_id',$3::uuid,'offer_id',gen_random_uuid(),'session_id',gen_random_uuid(),'holds_task',false,'kind','legacy_fixture','state',$4::jsonb))).* FROM execution_attempts a JOIN source_transfers t USING(attempt_id) WHERE t.import_operation_id=$1")
        .bind(operation).bind(attempt).bind(task).bind(&stopped)
        .execute(pool).await.unwrap();
    sqlx::query("INSERT INTO profiled_delivery_evidence(attempt_id,source_operation_id,state,evidence,recorded_at_ms) VALUES($1,gen_random_uuid(),'published','{}',$2)")
        .bind(attempt).bind(settled_at)
        .execute(pool).await.unwrap();
    let original: Value =
        sqlx::query_scalar("SELECT manifest FROM source_transfers WHERE import_operation_id=$1")
            .bind(operation)
            .fetch_one(pool)
            .await
            .unwrap();
    for index in 0..count {
        let mut manifest: TransferManifest = serde_json::from_value(original.clone()).unwrap();
        manifest.transfer_id = Uuid::new_v4();
        manifest.artifact_id = Uuid::new_v4();
        manifest.source.repository_id = repository;
        sqlx::query("INSERT INTO source_transfers SELECT (jsonb_populate_record(NULL::source_transfers, to_jsonb(t) || jsonb_build_object('transfer_id',$2::uuid,'attempt_id',$3::uuid,'repository_id',$4::uuid,'artifact_id',$5::uuid,'import_operation_id',gen_random_uuid(),'manifest',$6::jsonb,'state','retained','created_at',t.created_at+($7::bigint * interval '1 second')))).* FROM source_transfers t WHERE t.import_operation_id=$1")
            .bind(operation).bind(manifest.transfer_id).bind(attempt).bind(repository)
            .bind(manifest.artifact_id).bind(json!(manifest)).bind(index)
            .execute(pool).await.unwrap();
    }
}

/// Retained checkpoints of `task`, newest first: (transfer, handle, released).
async fn checkpoints(pool: &sqlx::PgPool, task: Uuid) -> Vec<(Uuid, Uuid, bool)> {
    sqlx::query_as("SELECT t.transfer_id,t.artifact_id,r.released_at IS NOT NULL FROM source_transfers t JOIN execution_attempts a USING(attempt_id) LEFT JOIN source_retention_releases r USING(transfer_id) WHERE a.task_id=$1 AND t.state='retained' ORDER BY t.created_at DESC,t.transfer_id DESC")
        .bind(task).fetch_all(pool).await.unwrap()
}

fn deferrals(log: &str) -> Vec<&str> {
    log.lines()
        .filter(|l| l.contains("source retention GC deferred"))
        .collect()
}

/// The production signature after deploy e876afa7: `source retention failure
/// error=deadline has elapsed` paired with `source retention GC deferred
/// task=<id> error=Internal`, one candidate per deadline in ascending task
/// order. aq-git serializes one repository's operations, so a maintenance hold
/// there makes every call for it wait out the GC socket deadline. Reproduced
/// with the live Settings deadline at its 1 s floor against a peer that reads
/// and never answers the held repository while it answers another at once.
///
/// The sweep defers the held repository with a typed retryable error whose log
/// names the operation, task, handle, stage, elapsed time and the configured
/// deadline; skips the held repository's later candidates in that tick
/// instead of waiting out the deadline once for each; completes the unrelated
/// repository's inspection and release in the same tick; retries next tick;
/// records nothing for an unanswered call; and after the hold, replays an
/// ambiguous (applied, reply lost) release as the same operation across a
/// restart.
#[tokio::test]
async fn source_retention_gc_deadline_under_a_repository_hold_defers_and_recovers() {
    let c = Box::pin(setup()).await;
    let pool = c.env.f.db.pool().await;
    seed_history(&pool, c.env.operation).await;
    let accepted = Box::pin(c.service.evaluate(&c.actor, &c.request))
        .await
        .unwrap();
    let done = Box::pin(
        c.service
            .complete(&c.actor, accepted.completion_operation_id.unwrap()),
    )
    .await
    .unwrap();
    assert_eq!(done.state, "confirmed");
    let (task, held, settled_at): (Uuid, Uuid, i64) = sqlx::query_as("SELECT a.task_id,t.repository_id,(SELECT max(created_at_ms) FROM profiled_task_completions WHERE state='confirmed') FROM source_transfers t JOIN execution_attempts a USING(attempt_id) WHERE t.import_operation_id=$1")
        .bind(c.env.operation).fetch_one(&pool).await.unwrap();
    let sibling = Uuid::parse_str(SIBLING_TASK).unwrap();
    let unrelated = Uuid::parse_str(UNRELATED_TASK).unwrap();
    assert!(task < sibling && sibling < unrelated, "sweep order");
    let other = Uuid::new_v4();
    seed_settled_task(&pool, c.env.operation, sibling, held, 3, settled_at).await;
    seed_settled_task(&pool, c.env.operation, unrelated, other, 3, settled_at).await;

    let dir = tempfile::tempdir().unwrap();
    let config: SourceRetentionConfig = toml::from_str(&format!(
        "staging_root='{}'\ngit_root='{}'\ngit_socket='{}'",
        dir.path().join("staging").display(),
        dir.path().join("git").display(),
        dir.path().join("git.sock").display(),
    ))
    .unwrap();
    let mut state = c.env.f.state.clone();
    state.source_retention = Some(Arc::new(Runtime::new(config.clone()).unwrap()));

    // The live Setting: validated, then saved on the running server.
    let shown = aq_role_settings::http::read(&pool, LIMITS).await.unwrap();
    assert_eq!(shown["limits"]["gc_socket_deadline_ms"], 5_000, "default");
    let (status, refused) = save_gc_deadline(&state, &shown["revision"], 999).await;
    assert_eq!(status, 400, "{refused}");
    assert!(
        refused.to_string().contains("gc_socket_deadline_ms"),
        "{refused}"
    );
    let (status, saved) = save_gc_deadline(&state, &shown["revision"], 1_000).await;
    assert_eq!(status, 200, "{saved}");

    let listener = tokio::net::UnixListener::bind(&config.git_socket).unwrap();
    let git = RetentionPeer::new(&pool).await;
    git.lose_first_release.store(false, Ordering::SeqCst);
    *git.hold.lock().unwrap() = Some(held);
    let (requests, hold, lose) = (
        git.requests.clone(),
        git.hold.clone(),
        git.lose_first_release.clone(),
    );
    let mut git = git;
    let peer = tokio::spawn(async move { git.serve(listener).await });
    let to = |repository: Uuid| {
        let requests = requests.lock().unwrap();
        requests
            .iter()
            .filter(|r| r["repository_id"] == json!(repository))
            .cloned()
            .collect::<Vec<_>>()
    };

    let captured = Captured::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(captured.clone())
        .with_ansi(false)
        .with_max_level(tracing::Level::INFO)
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);

    // Tick 1, held: one inspection of the held repository waits out the
    // deadline; its sibling task is deferred without a call; the unrelated
    // repository is inspected and released in the same tick.
    let candidate = checkpoints(&pool, task).await[2].1;
    assert_eq!(Sweep::default().tick(&state).await.unwrap(), 1);
    let (log, events) = captured.take();
    let held_calls = to(held);
    assert_eq!(
        held_calls.len(),
        1,
        "one held call per tick: {held_calls:?}"
    );
    assert_eq!(held_calls[0]["operation"], "retention.inspect");
    assert_eq!(held_calls[0]["deadline_ms"], 1_000, "the saved Setting");
    assert_eq!(
        to(other)
            .iter()
            .map(|r| r["operation"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["retention.inspect", "retention.release"]
    );
    let timed_out: Vec<_> = events
        .iter()
        .filter(|l| l.contains(" outcome=\"timed_out\""))
        .collect();
    assert_eq!(timed_out.len(), 1, "{log}");
    let call = timed_out[0];
    assert!(call.contains(" WARN "), "{call}");
    assert_eq!(
        [
            "event",
            "task",
            "handle",
            "operation",
            "stage",
            "reply",
            "deadline_ms",
            "git_deadline_ms",
            "configured_deadline_ms"
        ]
        .map(|f| field(call, f)),
        [
            "git_call",
            &task.to_string(),
            &candidate.to_string(),
            "retention.inspect",
            "reply",
            "none",
            "2000",
            "1000",
            "1000"
        ]
    );
    assert!(field(call, "elapsed_ms").parse::<u64>().unwrap() >= 2_000);
    let deferred = deferrals(&log);
    assert_eq!(deferred.len(), 2, "{log}");
    let [first, skipped] = [deferred[0], deferred[1]];
    assert_eq!(
        [
            "task",
            "operation",
            "handle",
            "stage",
            "cause",
            "configured_deadline_ms",
            "retryable"
        ]
        .map(|f| field(first, f)),
        [
            &task.to_string(),
            "retention.inspect",
            &candidate.to_string(),
            "reply",
            "timed_out",
            "1000",
            "true"
        ]
    );
    assert!(field(first, "call_elapsed_ms").parse::<u64>().unwrap() >= 2_000);
    assert!(
        first.contains("Maintenance(") && !first.contains("Internal"),
        "{first}"
    );
    let sibling_candidate = checkpoints(&pool, sibling).await[2].1;
    assert_eq!(
        ["task", "handle", "stage", "cause"].map(|f| field(skipped, f)),
        [
            &sibling.to_string(),
            &sibling_candidate.to_string(),
            "admission",
            "repository_held"
        ]
    );
    let held_checkpoint = events
        .iter()
        .find(|l| field(l, "event") == "checkpoint" && field(l, "task") == sibling.to_string())
        .unwrap();
    assert_eq!(
        ["step", "disposition"].map(|f| field(held_checkpoint, f)),
        ["held", "deferred"]
    );
    assert!(
        !log.contains("source retention failure"),
        "no context-free failure line: {log}"
    );
    let intents: i64 = sqlx::query_scalar("SELECT count(*) FROM source_retention_releases r JOIN source_transfers t USING(transfer_id) WHERE t.repository_id=$1")
        .bind(held).fetch_one(&pool).await.unwrap();
    assert_eq!(intents, 0, "an unanswered inspection records nothing");
    assert_eq!(
        checkpoints(&pool, unrelated)
            .await
            .iter()
            .map(|c| c.2)
            .collect::<Vec<_>>(),
        [false, false, true]
    );

    // Tick 2, still held, after a Settings change on the same running server:
    // the retry uses the new deadline at once and still records nothing.
    let (status, saved) = save_gc_deadline(&state, &saved["revision"], 1_500).await;
    assert_eq!(status, 200, "{saved}");
    assert_eq!(Sweep::default().tick(&state).await.unwrap(), 0);
    let (log, events) = captured.take();
    let held_calls = to(held);
    assert_eq!(held_calls.len(), 2, "retried once: {held_calls:?}");
    assert_eq!(
        held_calls[1]["deadline_ms"], 1_500,
        "changed without restart"
    );
    assert_eq!(to(other).len(), 2, "the unrelated repository converged");
    let call = events
        .iter()
        .find(|l| l.contains(" outcome=\"timed_out\""))
        .unwrap();
    assert_eq!(
        ["deadline_ms", "git_deadline_ms", "configured_deadline_ms"].map(|f| field(call, f)),
        ["3000", "1500", "1500"]
    );
    assert!(field(call, "elapsed_ms").parse::<u64>().unwrap() >= 3_000);
    assert_eq!(field(deferrals(&log)[0], "configured_deadline_ms"), "1500");
    assert_eq!(deferrals(&log).len(), 2, "{log}");

    // The hold ends. The first release is applied but its reply is lost:
    // ambiguous, so it is not acknowledged. That is not a deadline, so the
    // sibling task in the same repository proceeds in the same tick.
    *hold.lock().unwrap() = None;
    lose.store(true, Ordering::SeqCst);
    assert_eq!(Sweep::default().tick(&state).await.unwrap(), 1);
    let (log, _) = captured.take();
    let ambiguous = deferrals(&log);
    assert_eq!(ambiguous.len(), 1, "{log}");
    assert_eq!(
        ["task", "operation", "cause", "stage"].map(|f| field(ambiguous[0], f)),
        [&task.to_string(), "retention.release", "closed", "confirm"]
    );
    let lost: Value = sqlx::query_scalar("SELECT r.request FROM source_retention_releases r JOIN source_transfers t USING(transfer_id) WHERE t.artifact_id=$1 AND r.released_at IS NULL")
        .bind(candidate).fetch_one(&pool).await.unwrap();
    assert!(
        checkpoints(&pool, task).await.iter().all(|c| !c.2),
        "not acknowledged"
    );
    assert_eq!(
        checkpoints(&pool, sibling)
            .await
            .iter()
            .map(|c| c.2)
            .collect::<Vec<_>>(),
        [false, false, true]
    );

    // Restart: a new runtime and sweep. The saved intent replays as the same
    // operation and the task's remaining excess checkpoints are released.
    state.source_retention = Some(Arc::new(Runtime::new(config.clone()).unwrap()));
    assert_eq!(Sweep::default().tick(&state).await.unwrap(), 3);
    let replays: Vec<Value> = requests
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r["operation_id"] == lost["operation_id"])
        .cloned()
        .collect();
    assert_eq!(replays.len(), 2, "one operation across the restart");
    assert_eq!(replays[0], replays[1]);
    let calls = requests.lock().unwrap().len();
    assert_eq!(Sweep::default().tick(&state).await.unwrap(), 0);
    assert_eq!(requests.lock().unwrap().len(), calls, "converged");

    // No source lost or falsely acknowledged: per task exactly the newest two
    // are kept and never named in a release; each recorded release is aq-git's
    // confirmation of that row's own operation; every release aq-git applied
    // is recorded.
    let mut excess = std::collections::HashSet::new();
    for (owner, count) in [(task, 5), (sibling, 3), (unrelated, 3)] {
        let rows = checkpoints(&pool, owner).await;
        assert_eq!(rows.len(), count);
        let released: Vec<bool> = rows.iter().map(|c| c.2).collect();
        assert!(!released[0] && !released[1] && released[2..].iter().all(|r| *r));
        excess.extend(rows[2..].iter().map(|c| c.1.to_string()));
    }
    let applied: std::collections::HashSet<String> = requests
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r["operation"] == "retention.release")
        .map(|r| r["params"]["handle_id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(applied, excess);
    let audit = sqlx::query(
        "SELECT operation_id,response FROM source_retention_releases WHERE released_at IS NOT NULL",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(audit.len(), excess.len());
    for row in audit {
        let response: Value = row.get("response");
        assert_eq!(response["state"], "released");
        assert_eq!(
            response["release_operation"],
            json!(row.get::<Uuid, _>("operation_id"))
        );
    }
    peer.abort();
    c.env.peer.abort();
    c._graph.abort();
}
