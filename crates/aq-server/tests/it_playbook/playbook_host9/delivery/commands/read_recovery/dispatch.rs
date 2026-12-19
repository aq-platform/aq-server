//! Task b4c5d6e7: the publication dispatcher (the `aq.work.result_ready`
//! emitter of each driver quantum) consumes a result recorded after the
//! server started and a queued `result.publication.redispatch`, even when
//! results ahead of them cannot be announced. Before the fix one such result
//! rolled back every pass (its own bookkeeping too, so it stayed first) and
//! a result that was never sent was never marked as looked at, and nothing
//! was logged: the dispatcher looked idle.
//!
//! Real here, as in the parent module: the driver's quanta, the engine on
//! protected PostgreSQL, the host's `work.read` and `branch.publish`, the
//! retained-publication fence and `result.publication.redispatch`.
use super::*;
use aq_delivery::retained_publication as publication;
use aq_server::platform_diagnostics::{LogRing, collect, ring_layer};
use tracing_subscriber::layer::SubscriberExt;

/// The server's diagnostics ring, installed as the server installs it: as
/// the process's subscriber (once per process). A subscriber scoped to this
/// thread is not enough: other tests' scoped subscribers in the same process
/// change tracing's cached callsite interest, and DEBUG ticks were then lost.
fn diagnostics() {
    static INSTALLED: std::sync::Once = std::sync::Once::new();
    INSTALLED.call_once(|| {
        let subscriber = tracing_subscriber::registry().with(ring_layer());
        tracing::subscriber::set_global_default(subscriber).unwrap();
    });
}

/// Two results recorded ahead of the others: one whose event cannot be built
/// (its Graph task has no usable version) and one whose Graph task is no
/// longer active. Neither is ever announced.
fn unannounceable(h: &D) -> (Pending, Pending) {
    let (broken, b) = h.stopped(h.scope.project_id, "success");
    let (closed, c) = h.stopped(h.scope.project_id, "success");
    let mut nodes = h.graph.nodes.lock().unwrap();
    nodes.get_mut(&broken).unwrap()["version"] = json!("not a version");
    nodes.get_mut(&closed).unwrap()["task_state"] = json!("completed");
    (b, c)
}

/// The driver is up before any result is recorded.
async fn started() -> (Recovery, (Pending, Pending)) {
    let (h, fake) = harness().await;
    let driver = start(&h).await;
    let blocked = unannounceable(&h);
    let (task, original) = h.stopped(h.scope.project_id, "success");
    h.seed_publication_result(&identity(task, &original, &oid('a')))
        .await;
    let r = Recovery {
        h,
        fake,
        driver,
        task,
        original,
    };
    (r, blocked)
}

impl Recovery {
    /// Quanta at the current time until `result` has a published publication.
    pub(super) async fn until_published(&self, result: Uuid) -> Publication {
        for _ in 0..40 {
            self.driver.quantum().await.unwrap();
            let mut publications = self.publications().await;
            publications.retain(|p| {
                p.request["result_ready"]["result_id"] == result.to_string()
                    && p.status == "published"
            });
            if let Some(publication) = publications.pop() {
                return publication;
            }
        }
        panic!("no publication of {result}: {:?}", self.runs().await);
    }
    async fn checked_at(&self, task: Uuid) -> Option<i64> {
        let sql = "SELECT checked_at_ms FROM delivery_tasks WHERE task_id=$1";
        let query = sqlx::query_scalar(sql).bind(task);
        query.fetch_optional(&self.h.pool().await).await.unwrap()
    }
    /// The checks every test makes once its result published: exactly one
    /// publication, through the fence, with one push and no force; nothing
    /// of the blocked results; both blocked results went behind the others.
    async fn published_once(&self, publication: &Publication, blocked: (Pending, Pending)) {
        let all = self.publications().await;
        assert_eq!(all.len(), 1, "{all:?}");
        assert_eq!(all[0].operation, publication.operation);
        assert_eq!(publication.request["result_head"], oid('a'));
        let original = self.names(&self.original);
        let frozen = named(&publication.request["result_ready"], &original);
        assert_eq!(frozen, original);
        let dispatched = self.dispatched(self.original.result_id).await;
        assert_eq!(dispatched, [publication.operation]);
        let branch = format!("refs/heads/aq/{}", self.task);
        assert_eq!(self.pushes(), [format!("publish {branch} lease absent")]);
        for p in [blocked.0, blocked.1] {
            assert!(self.dispatched(p.result_id).await.is_empty());
            let checked = self.checked_at(p.task_id).await;
            assert!(checked.is_some_and(|at| at > 0), "{p:?} goes behind");
        }
        // More quanta change nothing: no second push.
        for _ in 0..3 {
            self.driver.quantum().await.unwrap();
        }
        assert_eq!(self.pushes().len(), 1);
        assert_eq!(self.publications().await.len(), 1);
    }
    /// The dispatcher's lines as `platform.diagnostics` returns them.
    async fn dispatch_diagnostics(&self) -> Value {
        let limits = aq_role_settings::supervisor::SupervisorLimits::default();
        let pool = self.h.pool().await;
        let now = (self.h.f.state.clock)();
        let out = collect(&pool, LogRing::global(), &limits, now).await;
        out.unwrap()["delivery_dispatch"].clone()
    }
}

/// `platform.diagnostics` shows a tick, the claim of `result` and the
/// failure and skip of the blocked results.
fn assert_dispatch_lines(out: &Value, result: Uuid, blocked: (Pending, Pending)) -> Vec<String> {
    let texts = |part: &str| -> Vec<String> {
        let lines = out[part].as_array().unwrap();
        let text = |l: &Value| format!("{} {}", l["level"], l["text"]);
        lines.iter().map(text).collect()
    };
    let ticks = texts("ticks");
    assert!(
        ticks.iter().any(|t| t.contains("delivery dispatch tick")),
        "{out}"
    );
    let lines = texts("lines");
    let line = |level: &str, what: &str, id: Uuid| {
        lines
            .iter()
            .find(|l| l.contains(level) && l.contains(what) && l.contains(&id.to_string()))
            .cloned()
            .unwrap_or_else(|| panic!("no {level} {what} line for {id}: {out}"))
    };
    let claim = line("INFO", "claimed a result", result);
    line("WARN", "could not", blocked.0.result_id);
    line("INFO", "skipped a result", blocked.1.result_id);
    vec![claim]
}

/// Criterion 1, first half: a result recorded after the server started is
/// announced and gets its publication operation within the quanta of one
/// drive interval's work, past results that cannot be announced.
#[tokio::test]
async fn a_result_recorded_after_start_is_published_past_results_that_cannot_be_announced() {
    diagnostics();
    let (r, blocked) = started().await;
    let publication = r.until_published(r.original.result_id).await;
    r.published_once(&publication, blocked).await;
    let out = r.dispatch_diagnostics().await;
    assert_dispatch_lines(&out, r.original.result_id, blocked);
    r.driver.stop().await.unwrap();
}

/// The eligibility `result.publication.redispatch` checks: the attempt still
/// holds the task, stopped, with this result as its head.
pub(super) async fn eligible(h: &D, p: &Pending) {
    let pool = h.pool().await;
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    let hot =
        json!({"schema_version":1,"status":"finished","revoked":false,"stop":{"kind":"stopped"}});
    sqlx::query("INSERT INTO profiled_authority_hot(attempt_id,state,record_revision,authority_revision,grant_revision) VALUES($1,$2,1,1,0)")
        .bind(p.attempt_id).bind(hot).execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO profiled_result_heads(attempt_id,report_id) VALUES($1,$2)")
        .bind(p.attempt_id)
        .bind(p.result_id)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

/// Criterion 1, second half: a result announced before whose run left no
/// publication operation (`operations=[]`) stays so until an owner queues
/// `result.publication.redispatch`; the queued request is then consumed past
/// results that cannot be announced, gets its publication operation, and
/// `result.publication.show` names that operation for the request.
#[tokio::test]
async fn a_queued_redispatch_gets_its_publication_past_results_that_cannot_be_announced() {
    use aq_server::playbooks::domain::host10::facts_digest;
    diagnostics();
    let (r, blocked) = started().await;
    eligible(&r.h, &r.original).await;
    // Announced at this time under the current facts; no run is on record.
    let sql = "INSERT INTO delivery_tasks(task_id,emitted_result_id,emitted_at_ms,emitted_facts) VALUES($1,$2,$3,$4)";
    sqlx::query(sql)
        .bind(r.task)
        .bind(r.original.result_id)
        .bind(r.h.clock())
        .bind(facts_digest("", None))
        .execute(&r.h.pool().await)
        .await
        .unwrap();
    for _ in 0..3 {
        r.driver.quantum().await.unwrap();
    }
    assert!(r.publications().await.is_empty());
    assert!(r.announced().await.is_empty());

    let pool = r.h.pool().await;
    let revision: String =
        sqlx::query_scalar("SELECT report_digest FROM profiled_result_reports WHERE report_id=$1")
            .bind(r.original.result_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    let (project, report) = (r.original.project_id, r.original.result_id);
    let mut conn = pool.acquire().await.unwrap();
    let id = publication::identity(&mut conn, project, report, &revision, Uuid::from_u128(1));
    let id = id.await.unwrap();
    drop(conn);
    let operation = Uuid::new_v4();
    let authorize =
        |operation| publication::authorize_redispatch(&pool, &id, operation, r.h.f.actor);
    let receipt = authorize(operation).await.unwrap();
    assert_eq!(receipt["state"], "queued");
    assert!(receipt["publication_operation_id"].is_null(), "{receipt}");
    let shown = publication::inspect(&pool, &id, None).await.unwrap();
    assert_eq!(shown["operations"], json!([]));
    assert_eq!(shown["redispatches"][0]["state"], "queued");
    assert!(shown["redispatches"][0]["publication_operation_id"].is_null());

    let publication = r.until_published(r.original.result_id).await;
    r.published_once(&publication, blocked).await;
    let shown = publication::inspect(&pool, &id, None).await.unwrap();
    assert_eq!(
        shown["redispatches"],
        json!([{"operation_id": operation, "requested": "queued", "state": "dispatched",
            "fence_operation_id": null, "publication_operation_id": publication.operation}])
    );
    assert_eq!(
        shown["operations"][0]["operation_id"],
        json!(publication.operation)
    );
    // The request itself is immutable: a replay returns the same receipt.
    assert_eq!(authorize(operation).await.unwrap(), receipt);
    let out = r.dispatch_diagnostics().await;
    let claim = assert_dispatch_lines(&out, r.original.result_id, blocked);
    assert!(claim[0].contains(&operation.to_string()), "{claim:?}");
    r.driver.stop().await.unwrap();
}
