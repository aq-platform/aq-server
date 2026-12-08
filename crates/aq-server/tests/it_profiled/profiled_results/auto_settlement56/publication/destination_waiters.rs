//! 580f5674: two accepted local results (no Git grant) of one project publish to
//! the same destination. While one owns the publication, the other is refused
//! with `destination_blocked` before anything is frozen or sent. The server
//! remembers it and resumes it once the destination is released, through the
//! ordinary acceptance fence, destination ownership and compare-and-set
//! publication path, without another worker POST or owner retry.
use super::*;
use aq_server::profiled_execution::settlement::publication;
use std::collections::HashMap;
use tokio::sync::Notify;

/// The second result of the same project, admitted on the same repository and
/// base, with its own task, attempt, retained checkpoint and Graph peer.
async fn sibling(first: &AutoEnv) -> AutoEnv {
    let mut lineage = first.f.selection.lineage.clone();
    lineage.task_id = Uuid::new_v4();
    let mut f = Box::pin(common::profiled::fixture_on(
        first.f.db.clone(),
        Some((first.f.actor, lineage)),
    ))
    .await;
    f.state.config = first.f.state.config.clone();
    f.profiled.source = first.f.profiled.source.clone();
    let (f, _, report) = Box::pin(prepare_on(
        f,
        true,
        true,
        None,
        false,
        Some(default_policy("required")),
        true,
    ))
    .await;
    Box::pin(finish_auto_env(
        f,
        report,
        axum::http::StatusCode::OK,
        ReportSource::Legacy { changed: true },
    ))
    .await
}

/// Two accepted results, each held only on delivery, for one destination.
async fn siblings() -> (PublishEnv, AutoEnv) {
    let first = Box::pin(auto_env_with(
        "required",
        axum::http::StatusCode::OK,
        true,
        None,
    ))
    .await;
    let second = Box::pin(sibling(&first)).await;
    assert_ne!(first.report.report_id, second.report.report_id);
    assert_ne!(
        first.report.binding.attempt_id,
        second.report.binding.attempt_id
    );
    assert_eq!(
        admitted(&first).await.repository_id,
        admitted(&second).await.repository_id,
        "one repository, so one destination"
    );
    accept(&first, true).await;
    accept(&second, true).await;
    (Box::pin(publish_on(first)).await, second)
}

/// A fast-forward-only central `refs/heads/main`. Every connection is answered
/// in its own task, so one publication can wait while another proceeds. The
/// first publish is held (not answered) until the test releases it.
struct Remote {
    sent: Arc<Mutex<Vec<Value>>>,
    held: Arc<Notify>,
    release: Arc<Notify>,
}
struct Main {
    base: String,
    head: String,
    candidates: HashMap<String, String>,
    minted: u32,
    gated: bool,
    /// Candidates on a moved head conflict with what landed there.
    conflicts: bool,
}
impl Main {
    fn answer(&mut self, request: &Value) -> Value {
        let params = &request["params"];
        match request["operation"].as_str().unwrap() {
            "candidate.create" => {
                let base = params["base"]["hex"].as_str().unwrap();
                if self.conflicts && base != self.base {
                    return conflicted(base);
                }
                self.minted += 1;
                let oid = format!("{:x}", 0xb + self.minted).repeat(40);
                let op = request["operation_id"].as_str().unwrap().to_owned();
                self.candidates.insert(op, oid.clone());
                ready_candidate(&oid)
            }
            "publish" => {
                // Fast-forward only: a stale expected head is refused, never forced.
                let expected = params["expected_old"]["hex"].as_str().unwrap();
                if expected != self.head {
                    return moved(&self.head);
                }
                let candidate = params["candidate_id"].as_str().unwrap();
                let new = self.candidates[candidate].clone();
                let old = std::mem::replace(&mut self.head, new.clone());
                json!({"ok":true,"operation_state":"complete","result":{"outcome":"applied","target":"refs/heads/main",
                    "old":{"algorithm":"sha1","hex":old},"new":{"algorithm":"sha1","hex":new},
                    "acknowledged_at":"2026-12-07T17:28:52Z"}})
            }
            other => panic!("unexpected aq-git operation {other}"),
        }
    }
}
fn moved(observed: &str) -> Value {
    json!({"ok":true,"operation_state":"complete","result":{"outcome":"rejected","reason":"target_moved",
        "observed_target":{"algorithm":"sha1","hex":observed},"observed_at":"2026-12-07T17:28:52Z"}})
}
fn conflicted(base: &str) -> Value {
    json!({"ok":true,"result":{"candidate_id":"OP","state":"conflicted","candidate":null,
        "clean_prefix":{"algorithm":"sha1","hex":base},"retention_handle":"OP","conflict_step":0,
        "conflicting_paths":[{"encoding":"hex","value":"7372632f6c69622e7273"}],
        "conflict_path_count":1,"conflict_paths_truncated":false}})
}
fn remote(socket: &std::path::Path, base: &str, conflicts: bool) -> Remote {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let listener = tokio::net::UnixListener::bind(socket).unwrap();
    let remote = Remote {
        sent: Arc::default(),
        held: Arc::new(Notify::new()),
        release: Arc::new(Notify::new()),
    };
    let main = Arc::new(Mutex::new(Main {
        base: base.into(),
        head: base.into(),
        candidates: HashMap::new(),
        minted: 0,
        gated: false,
        conflicts,
    }));
    let (sent, held, release) = (
        remote.sent.clone(),
        remote.held.clone(),
        remote.release.clone(),
    );
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let (sent, held, release, main) =
                (sent.clone(), held.clone(), release.clone(), main.clone());
            tokio::spawn(async move {
                let mut reader = BufReader::new(stream);
                let mut line = String::new();
                reader.read_line(&mut line).await.unwrap();
                let request: Value = serde_json::from_str(&line).unwrap();
                sent.lock().unwrap().push(request.clone());
                let gate = request["operation"] == "publish"
                    && !std::mem::replace(&mut main.lock().unwrap().gated, true);
                if gate {
                    held.notify_one();
                    release.notified().await;
                }
                let mut reply = main.lock().unwrap().answer(&request);
                if reply["result"]["candidate_id"] == "OP" {
                    reply["result"]["candidate_id"] = request["operation_id"].clone();
                    reply["result"]["retention_handle"] = request["operation_id"].clone();
                }
                reply["protocol_version"] = json!(1);
                reply["request_id"] = request["request_id"].clone();
                reply["operation_id"] = request["operation_id"].clone();
                reader
                    .get_mut()
                    .write_all(format!("{reply}\n").as_bytes())
                    .await
                    .unwrap();
            });
        }
    });
    remote
}
impl Remote {
    fn sent(&self) -> Vec<Value> {
        self.sent.lock().unwrap().clone()
    }
    fn publishes(&self) -> Vec<Value> {
        self.sent()
            .into_iter()
            .filter(|r| r["operation"] == "publish")
            .collect()
    }
    fn candidates(&self, base: &str) -> Vec<Value> {
        self.sent()
            .into_iter()
            .filter(|r| r["operation"] == "candidate.create")
            .filter(|r| r["params"]["base"]["hex"] == base)
            .map(|r| r["operation_id"].clone())
            .collect()
    }
}

type Waiter = (Uuid, String, Option<Uuid>, i64, i32);
async fn waiter(env: &AutoEnv) -> Option<Waiter> {
    sqlx::query_as(
        "SELECT repository_id,target,blocking_operation_id,next_check_ms,wakes
         FROM profiled_publication_waiters WHERE report_id=$1",
    )
    .bind(env.report.report_id)
    .fetch_optional(&env.f.db.pool().await)
    .await
    .unwrap()
}
async fn destinations(env: &AutoEnv) -> Vec<Uuid> {
    sqlx::query_scalar("SELECT operation_id FROM delivery_destinations")
        .fetch_all(&env.f.db.pool().await)
        .await
        .unwrap()
}

/// The first result owns the destination (its publish is dispatched and
/// unanswered). The second is refused before anything is sent for it and is
/// remembered as a waiter that names the owning operation. A duplicate run
/// (the replay a duplicate result POST makes) neither sends nor forgets.
async fn second_waits(p: &PublishEnv, second: &AutoEnv, remote: &Remote) -> Uuid {
    let first = &p.env;
    let (state, delivery, report) = (
        first.f.state.clone(),
        p.delivery.clone(),
        first.report.report_id,
    );
    let owning = tokio::spawn(async move {
        Box::pin(publication::deliver_then_settle(&state, &delivery, report)).await
    });
    remote.held.notified().await;
    let owner = remote.publishes()[0]["operation_id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    assert_eq!(destinations(second).await, vec![owner]);
    for _ in 0..2 {
        let s = Box::pin(publication::deliver_then_settle(
            &second.f.state,
            &p.delivery,
            second.report.report_id,
        ))
        .await
        .unwrap()
        .unwrap();
        second
            .assert_not_completed(&s, AutoDisposition::Held, "delivery_evidence_missing")
            .await;
    }
    let base = admitted(second).await.resolved_object.hex;
    assert_eq!(
        remote.candidates(&base).len(),
        2,
        "one candidate per result, never rebuilt"
    );
    assert_eq!(
        remote.publishes().len(),
        1,
        "only the owner's publish reached aq-git"
    );
    assert!(evidence_rows(second).await.is_empty(), "no fence is left");
    let (repository, target, blocking, _, wakes) = waiter(second).await.expect("remembered");
    assert_eq!(repository, admitted(second).await.repository_id);
    assert_eq!(target, "refs/heads/main");
    assert_eq!(
        blocking,
        Some(owner),
        "the supervisor sees the owning operation"
    );
    assert_eq!(wakes, 0);
    // A held destination wakes nobody.
    let resumed = publication::resume_waiters(&second.f.state, &p.delivery)
        .await
        .unwrap();
    assert!(resumed.is_empty());
    // The owner completes; its conclusive receipt releases the destination.
    remote.release.notify_one();
    let s = owning.await.unwrap().unwrap().unwrap();
    assert_eq!(s.disposition, AutoDisposition::Confirmed, "{s:?}");
    assert_eq!(first.writes.load(Ordering::SeqCst), 1);
    assert!(destinations(second).await.is_empty());
    let (.., next_check, _) = waiter(second).await.unwrap();
    assert_eq!(next_check, 0, "the release makes the waiter due at once");
    owner
}

/// The daemon's reconciliation after a restart: a new store and delivery
/// owner, nothing in process memory, only the durable waiter.
async fn reconcile_after_restart(p: &PublishEnv, second: &AutoEnv) -> Vec<(Uuid, AutoSettlement)> {
    let restarted = aq_server::AppState {
        store: second.f.db.store().await,
        ..second.f.state.clone()
    };
    let delivery = aq_server::delivery::DeliveryService::new(second.f.db.pool().await, &p.socket);
    let mut settled = Vec::new();
    for (report, resumed) in publication::resume_waiters(&restarted, &delivery)
        .await
        .unwrap()
    {
        settled.push((report, resumed.await.unwrap().unwrap().unwrap()));
    }
    settled
}

#[tokio::test]
async fn waiting_sibling_publishes_on_updated_main_once_after_the_destination_is_released() {
    let (p, second) = Box::pin(siblings()).await;
    let base = admitted(&second).await.resolved_object.hex;
    let remote = remote(&p.socket, &base, false);
    let owner = Box::pin(second_waits(&p, &second, &remote)).await;
    let published = head_of(&p.env).await.expect("first result published").oid;

    let settled = Box::pin(reconcile_after_restart(&p, &second)).await;
    assert_eq!(settled.len(), 1);
    let (report, s) = &settled[0];
    assert_eq!(*report, second.report.report_id);
    assert_eq!(s.disposition, AutoDisposition::Confirmed, "{s:?}");
    assert_eq!(s.evidence["delivery"]["state"], "published", "{s:?}");
    assert_eq!(
        second.writes.load(Ordering::SeqCst),
        1,
        "one Graph completion"
    );
    assert!(!second.holds_task().await);
    assert!(
        waiter(&second).await.is_none(),
        "the waiter ends with its settlement"
    );

    // The original retained checkpoint is re-applied on the updated main and
    // published by compare-and-set from that head: nothing is forced.
    let sent = remote.sent();
    let ours = remote.candidates(&published);
    assert_eq!(ours.len(), 1, "rebuilt once on the updated main");
    let rebuilt = sent.iter().find(|r| r["operation_id"] == ours[0]).unwrap();
    assert_eq!(
        rebuilt["params"]["sources"][0]["oid"]["hex"],
        json!(second.checkpoint)
    );
    let publishes = remote.publishes();
    assert_eq!(publishes.len(), 3, "owner, refused stale head, rebased");
    assert_eq!(publishes[0]["operation_id"], json!(owner));
    assert_eq!(publishes[1]["params"]["expected_old"]["hex"], json!(base));
    assert_eq!(
        publishes[2]["params"]["expected_old"]["hex"],
        json!(published)
    );
    assert_eq!(publishes[2]["params"]["candidate_id"], ours[0]);
    let head = head_of(&second).await.expect("source head");
    assert_eq!(head.previous, published, "the first result is kept");
    assert_eq!(head.sequence, 2);
    let rows = evidence_rows(&second).await;
    assert_eq!(rows.len(), 1, "exactly one delivery evidence row");
    assert_eq!(rows[0].0, "published");

    // Replays (another sweep, a duplicate POST) settle nothing again and send nothing.
    std::fs::remove_file(&p.socket).unwrap();
    let calls = silent_git(&p.socket);
    assert!(
        Box::pin(reconcile_after_restart(&p, &second))
            .await
            .is_empty()
    );
    let again = Box::pin(publication::deliver_then_settle(
        &second.f.state,
        &p.delivery,
        second.report.report_id,
    ))
    .await
    .unwrap()
    .unwrap();
    assert_eq!(again.disposition, AutoDisposition::Confirmed);
    assert_eq!(second.writes.load(Ordering::SeqCst), 1);
    assert_eq!(p.env.writes.load(Ordering::SeqCst), 1);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(evidence_rows(&second).await.len(), 1);
}

/// The waiting result conflicts with what the owner published: it is recorded
/// unpublished once (rework), the first result stays on main and nothing is forced.
#[tokio::test]
async fn waiting_sibling_that_conflicts_with_the_owner_is_unpublished_once() {
    let (p, second) = Box::pin(siblings()).await;
    let base = admitted(&second).await.resolved_object.hex;
    let remote = remote(&p.socket, &base, true);
    Box::pin(second_waits(&p, &second, &remote)).await;
    let published = head_of(&p.env).await.expect("first result published").oid;

    let settled = Box::pin(reconcile_after_restart(&p, &second)).await;
    assert_eq!(settled.len(), 1);
    second
        .assert_not_completed(
            &settled[0].1,
            AutoDisposition::ReworkRequired,
            "delivery_unpublished",
        )
        .await;
    assert!(waiter(&second).await.is_none());
    let rows = evidence_rows(&second).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].0, "unpublished");
    assert_eq!(rows[0].1["result"]["reason"], "conflicted");
    let publishes = remote.publishes();
    assert_eq!(
        publishes.len(),
        2,
        "owner and the refused stale head; no push of a conflict"
    );
    assert_eq!(publishes[1]["params"]["expected_old"]["hex"], json!(base));
    assert_eq!(
        head_of(&p.env).await.unwrap().oid,
        published,
        "main is not rewritten"
    );
    assert_eq!(head_of(&second).await.unwrap().oid, published);

    // Replay never builds or pushes again.
    std::fs::remove_file(&p.socket).unwrap();
    let calls = silent_git(&p.socket);
    assert!(
        Box::pin(reconcile_after_restart(&p, &second))
            .await
            .is_empty()
    );
    let again = Box::pin(publication::deliver_then_settle(
        &second.f.state,
        &p.delivery,
        second.report.report_id,
    ))
    .await
    .unwrap()
    .unwrap();
    assert_eq!(again.reason.as_deref(), Some("delivery_unpublished"));
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(second.writes.load(Ordering::SeqCst), 0);
}

/// An owner cancels the waiting result. Its wake re-checks acceptance first:
/// nothing more reaches aq-git and the waiter ends.
#[tokio::test]
async fn cancelled_waiter_is_never_published() {
    let (p, second) = Box::pin(siblings()).await;
    let base = admitted(&second).await.resolved_object.hex;
    let remote = remote(&p.socket, &base, false);
    Box::pin(second_waits(&p, &second, &remote)).await;
    let before = remote.sent().len();
    let receipt = aq_server::profiled_execution::cancellation::cancel(
        &second.f.state,
        second.report.binding.attempt_id,
        Uuid::new_v4(),
        "owner cancel while waiting for the destination",
    )
    .await
    .unwrap();
    assert_eq!(json!(receipt.disposition), "requested");

    let settled = Box::pin(reconcile_after_restart(&p, &second)).await;
    assert_eq!(settled.len(), 1);
    second
        .assert_not_completed(
            &settled[0].1,
            AutoDisposition::ReworkRequired,
            "not_accepted",
        )
        .await;
    assert_eq!(remote.sent().len(), before, "nothing more reached aq-git");
    assert_eq!(remote.publishes().len(), 1, "only the owner's publish");
    assert!(evidence_rows(&second).await.is_empty());
    assert!(waiter(&second).await.is_none());
    assert!(
        Box::pin(reconcile_after_restart(&p, &second))
            .await
            .is_empty()
    );
}
