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
    assert_eq!(Sweep::default().tick(&state).await.unwrap(), 2);
    assert_eq!(Sweep::default().tick(&state).await.unwrap(), 0);
    check_release_audit(&pool).await;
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

type Requests = Arc<std::sync::Mutex<Vec<Value>>>;
struct RetentionPeer {
    pool: sqlx::PgPool,
    requests: Requests,
    handles: std::collections::HashMap<String, Value>,
    replies: std::collections::HashMap<String, Value>,
    lose_first_release: bool,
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
            lose_first_release: true,
        }
    }
    async fn serve(&mut self, listener: tokio::net::UnixListener) {
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let mut line = String::new();
            stream.read_line(&mut line).await.unwrap();
            let req: Value = serde_json::from_str(&line).unwrap();
            self.requests.lock().unwrap().push(req.clone());
            let handle = req["params"]["handle_id"].as_str().unwrap();
            let mut reply = json!({"protocol_version":1,"request_id":req["request_id"],"ok":true});
            if req["operation"] == "retention.inspect" {
                reply["result"] = self.handles[handle].clone();
            } else {
                assert_eq!(req["operation"], "retention.release");
                reply["result"] = self.release(&req, handle).await;
                reply["operation_id"] = req["operation_id"].clone();
                reply["operation_state"] = json!("complete");
                if std::mem::take(&mut self.lose_first_release) {
                    continue; // Release succeeded; its response was lost.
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
        assert_eq!(&stored, req, "intent is committed before aq-git dispatch");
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
