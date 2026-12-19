//! Retain followed branches and refresh the cached head under the configured limits.
use super::retain_state::{self, GitRefusal, Park};
use super::{MainSync, Retained, Scope, bound, latest, limits, record};
use crate::{DeliveryError, OperationContext, OperationStatus, Result, protocol};
use aq_role_settings::delivery::DeliveryLimits;
use aq_role_settings::refusals::SourceFailure;
use serde_json::json;
use sqlx::PgPool;
use std::{path::Path, time::Duration};
use tokio::sync::watch;
use uuid::Uuid;

/// What a refresh is doing with one retain operation, for diagnostics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RetainProgress {
    Reading,
    Recording,
    Retrying(SourceFailure),
    /// aq-git refused the operation; the bounded code and operation state.
    Refused(GitRefusal),
    /// The scope is parked after a spent busy budget. This operation is
    /// replayed once the park ends; no Git request was sent for this refresh
    /// when it found the park still in force.
    Parked(Park),
}

/// The database, Git service and clock for following a project's named refs.
pub struct MainFollower<'a, F> {
    pub(super) pool: &'a PgPool,
    pub(super) socket: &'a Path,
    now_ms: F,
    progress: Option<&'a (dyn Fn(Uuid, RetainProgress) + Sync)>,
}
impl<'a, F: Fn() -> u64> MainFollower<'a, F> {
    pub fn new(pool: &'a PgPool, socket: &'a Path, now_ms: F) -> Self {
        Self {
            pool,
            socket,
            now_ms,
            progress: None,
        }
    }

    /// Observes the Git read and receipt write, with a bounded cause on retry.
    pub fn with_progress(mut self, progress: &'a (dyn Fn(Uuid, RetainProgress) + Sync)) -> Self {
        self.progress = Some(progress);
        self
    }

    fn report(&self, operation: Uuid, progress: RetainProgress) {
        if let Some(report) = &self.progress {
            report(operation, progress);
        }
    }

    /// Sync and retain one exact operation, then record its validated receipt.
    /// The process-local retain state follows the operation; a recorded retain
    /// ends any busy park of its scope.
    async fn retain(
        &self,
        scope: &Scope,
        operation_id: Uuid,
        deadline_ms: u64,
        wait: Duration,
    ) -> Result<MainSync> {
        scope.validate()?;
        retain_state::sending(scope, operation_id, (self.now_ms)());
        let retained = self
            .retain_once(scope, operation_id, deadline_ms, wait)
            .await;
        let now = (self.now_ms)();
        match &retained {
            Ok(synced) => {
                retain_state::completed(operation_id, &synced.head, now);
                retain_state::clear(self.socket, scope);
            }
            Err(error) => retain_state::failed(operation_id, error, now),
        }
        retained
    }

    async fn retain_once(
        &self,
        scope: &Scope,
        operation_id: Uuid,
        deadline_ms: u64,
        wait: Duration,
    ) -> Result<MainSync> {
        let context = OperationContext {
            operation_id,
            repository_id: scope.repository_id,
            binding_generation: scope.binding_generation,
        };
        context.validate()?;
        let params = json!({"ref": scope.reference});
        let mut request = serde_json::to_vec(&json!({"protocol_version":1,
        "request_id":context.operation_id,"operation":"repo.retain_ref",
        "repository_id":scope.repository_id,"operation_id":context.operation_id,
        "expected_binding_generation":scope.binding_generation,"params":params,
        "deadline_ms":deadline_ms}))?;
        request.push(b'\n');
        let raw = protocol::exchange_within(self.socket, &request, wait).await?;
        let receipt = protocol::decode::<Retained>(raw, &context, "repo.retain_ref", &params)?;
        let retained = receipt.outcome.map_err(|error| {
            let operation_state = receipt.operation_state;
            let retryable = matches!(operation_state, None | Some(OperationStatus::Pending))
                && error.retryable_candidate();
            // The envelope accepts arbitrary strings. Keep only short code identifiers.
            let failure_class = super::remote_failure_class(&error);
            let code = retain_state::bounded_code(&error.code).then_some(error.code);
            if retryable {
                DeliveryError::GitReadBusy {
                    code,
                    operation_state,
                    failure_class,
                }
            } else {
                DeliveryError::GitReadRefused {
                    code,
                    operation_state,
                    failure_class,
                }
            }
        })?;
        let synced = MainSync {
            schema_version: 1,
            project_id: scope.project_id,
            repository_id: scope.repository_id,
            binding_generation: scope.binding_generation,
            reference: retained.reference,
            head: retained.head.hex,
            retention_handle: retained.retention_handle,
            synced_at_ms: retained.synced_at_ms,
        };
        let now = (self.now_ms)();
        if !synced.validate() || synced.synced_at_ms > now {
            return Err(DeliveryError::Protocol);
        }
        self.report(operation_id, RetainProgress::Recording);
        record(self.pool, &synced, now).await?;
        Ok(synced)
    }

    /// The head an offer for `scope` starts from: the latest record while it is
    /// younger than `main_freshness_ms`, otherwise one synced now.
    pub async fn current(&self, scope: &Scope) -> Result<MainSync> {
        let limits = limits(self.pool).await?;
        if let Some(synced) = self.cached(scope, &limits).await? {
            return Ok(synced);
        }
        self.refresh(scope, &limits).await
    }

    pub(super) async fn cached(
        &self,
        scope: &Scope,
        limits: &DeliveryLimits,
    ) -> Result<Option<MainSync>> {
        Ok(latest(self.pool, scope)
            .await?
            .filter(|synced| synced.fresh((self.now_ms)(), limits.main_freshness_ms)))
    }

    /// Retain the remote head now, bypassing the freshness cache.
    ///
    /// A busy refusal replays the same operation with a doubling delay for at
    /// most [`retain_state::BUSY_BUDGET`] (and the transfer budget). When that
    /// budget is spent the scope is parked: later refreshes refuse at once with
    /// the same bounded refusal and send nothing to Git until the park ends,
    /// then replay the parked operation. A recorded retain of the scope, by any
    /// caller or the background sync, ends the park.
    pub async fn refresh(&self, scope: &Scope, limits: &DeliveryLimits) -> Result<MainSync> {
        if let Some(park) = retain_state::parked(self.socket, scope, (self.now_ms)()) {
            let error = park.error();
            self.report(park.operation_id, RetainProgress::Parked(park));
            return Err(error);
        }
        let started = tokio::time::Instant::now();
        let budget = Duration::from_millis(limits.git_transfer_timeout_ms);
        let busy_budget = budget.min(retain_state::BUSY_BUDGET);
        let mut operation = retain_state::replay(self.socket, scope).unwrap_or_else(Uuid::new_v4);
        let mut deadline_ms = limits.git_transfer_timeout_ms;
        let mut wait = budget;
        let mut delay = retain_state::FIRST_RETRY_DELAY;
        let mut renewed = false;
        loop {
            self.report(operation, RetainProgress::Reading);
            let error = match self.retain(scope, operation, deadline_ms, wait).await {
                Ok(synced) => {
                    let now = (self.now_ms)();
                    if synced.fresh(now, limits.main_freshness_ms) {
                        return Ok(synced);
                    }
                    let Some(age_ms) = now.checked_sub(synced.synced_at_ms) else {
                        return Err(DeliveryError::Protocol);
                    };
                    tracing::warn!(
                        project = %scope.project_id, repository = %scope.repository_id, %operation,
                        age_ms, freshness_ms = limits.main_freshness_ms,
                        "retained main observation expired before use"
                    );
                    DeliveryError::ObservationExpired
                }
                Err(error) => error,
            };
            if let Some(refusal) = GitRefusal::of(&error) {
                self.report(operation, RetainProgress::Refused(refusal));
            }
            let remaining = budget.saturating_sub(started.elapsed());
            let retried = operation;
            let reason = super::source_failure(&error);
            match error {
                // A completed pin is immutable. A new operation observes the remote again, once.
                DeliveryError::ObservationExpired if !renewed && !remaining.is_zero() => {
                    renewed = true;
                    operation = Uuid::new_v4();
                    deadline_ms = remaining.as_millis() as u64;
                    wait = Duration::from_millis(deadline_ms);
                }
                // Transient Git refusal permits replaying the exact request only.
                DeliveryError::GitReadBusy { .. }
                    if busy_budget.saturating_sub(started.elapsed()) > delay =>
                {
                    tokio::time::sleep(delay).await;
                    delay = (delay * 2).min(retain_state::MAX_RETRY_DELAY);
                    wait = budget.saturating_sub(started.elapsed());
                    if wait.is_zero() {
                        return Err(self.park(scope, operation, &error));
                    }
                }
                DeliveryError::GitReadBusy { .. } => {
                    return Err(self.park(scope, operation, &error));
                }
                // A terminal refusal cannot be replayed: the next refresh starts afresh.
                DeliveryError::GitReadRefused { .. } => {
                    retain_state::clear(self.socket, scope);
                    return Err(error);
                }
                _ => return Err(error),
            }
            self.report(retried, RetainProgress::Retrying(reason));
        }
    }

    /// Park `scope` after its busy budget, keeping `operation` for replay.
    fn park(&self, scope: &Scope, operation: Uuid, error: &DeliveryError) -> DeliveryError {
        let refusal = GitRefusal::of(error).unwrap_or(GitRefusal {
            code: None,
            operation_state: None,
        });
        let park = retain_state::park_busy(self.socket, scope, operation, refusal, (self.now_ms)());
        tracing::warn!(
            project = %scope.project_id, repository = %scope.repository_id, %operation,
            git_error_code = park.refusal.code.as_deref(),
            git_operation_state = park.refusal.operation_state,
            failures = park.failures, parked_until_ms = park.until_ms,
            "main retain busy; scope parked until backoff ends or a retain succeeds"
        );
        let error = park.error();
        self.report(operation, RetainProgress::Parked(park));
        error
    }

    /// The background loop: a pass now, then one every `main_sync_interval_ms`
    /// (read from Settings before each wait), until `stop`.
    pub async fn run(&self, projects: Vec<(Uuid, String)>, mut stop: watch::Receiver<bool>) {
        if projects.is_empty() {
            return;
        }
        loop {
            tokio::select! {
                biased;
                _ = stop.wait_for(|stop| *stop) => return,
                result = sync_bound(self.pool, self.socket, &projects, &self.now_ms) => {
                    if let Err(error) = result { tracing::warn!(%error, "main sync pass deferred"); }
                }
            }
            let interval = limits(self.pool)
                .await
                .unwrap_or_default()
                .main_sync_interval_ms;
            tokio::select! {
                biased;
                _ = stop.wait_for(|stop| *stop) => return,
                _ = tokio::time::sleep(Duration::from_millis(interval)) => {}
            }
        }
    }
}

/// One pass of the sync loop: sync every bound scope; returns how many
/// synced. One project's failure does not stop the others.
pub async fn sync_bound(
    pool: &PgPool,
    socket: &Path,
    projects: &[(Uuid, String)],
    now_ms: impl Fn() -> u64,
) -> Result<usize> {
    let follower = MainFollower::new(pool, socket, now_ms);
    let limits = limits(pool).await?;
    let mut synced = 0;
    for scope in bound(pool, projects).await? {
        // The periodic pass is the scope's readiness probe: it replays a parked
        // operation, and its success ends the park.
        let operation = retain_state::replay(socket, &scope).unwrap_or_else(Uuid::new_v4);
        match follower
            .retain(
                &scope,
                operation,
                limits.git_transfer_timeout_ms,
                Duration::from_millis(limits.git_transfer_timeout_ms),
            )
            .await
        {
            Ok(_) => synced += 1,
            Err(error) => {
                if matches!(error, DeliveryError::GitReadBusy { .. }) {
                    follower.park(&scope, operation, &error);
                }
                warn_deferred(scope.project_id, operation, &error)
            }
        }
    }
    Ok(synced)
}

fn warn_deferred(project: Uuid, operation: Uuid, error: &DeliveryError) {
    let refusal = GitRefusal::of(error);
    let git_error_code = refusal.as_ref().and_then(|r| r.code.as_deref());
    let git_operation_state = refusal.as_ref().and_then(|r| r.operation_state);
    let git_failure_class = git_failure_class(error);
    tracing::warn!(%project, %operation, reason = super::source_failure(error).code(),
        git_error_code, git_operation_state, git_failure_class, "main sync deferred");
}

/// The sanitized remote failure class an aq-git refusal carried, if any.
fn git_failure_class(error: &DeliveryError) -> Option<&'static str> {
    match error {
        DeliveryError::GitReadBusy { failure_class, .. }
        | DeliveryError::GitReadRefused { failure_class, .. } => *failure_class,
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::main_sync::RetainState;
    use std::io::{Read, Seek};
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        net::UnixListener,
    };

    #[tokio::test]
    async fn main_refresh_retries_only_a_transient_refusal_with_the_same_request() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("git.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let peer = tokio::spawn(async move {
            let mut requests = Vec::new();
            for code in ["overloaded", "binding_changed"] {
                let mut stream = BufReader::new(listener.accept().await.unwrap().0);
                let mut request = String::new();
                stream.read_line(&mut request).await.unwrap();
                let body: serde_json::Value = serde_json::from_str(&request).unwrap();
                requests.push(request);
                let mut reply = json!({
                    "protocol_version": 1, "request_id": body["request_id"],
                    "operation_id": body["operation_id"], "ok": false,
                    "error": {"code": code, "message": "private adapter message",
                              "details": {"private_detail": "private adapter detail"},
                              "retry": "safe_same_operation"}
                });
                if code == "binding_changed" {
                    reply["operation_state"] = json!("failed");
                }
                stream
                    .get_mut()
                    .write_all(format!("{reply}\n").as_bytes())
                    .await
                    .unwrap();
            }
            requests
        });
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy_with(sqlx::postgres::PgConnectOptions::new());
        let observations = std::sync::Mutex::new(Vec::new());
        let progress = |operation, cause| observations.lock().unwrap().push((operation, cause));
        let follower = MainFollower::new(&pool, &socket, || 10_000).with_progress(&progress);
        let scope = Scope::new(Uuid::new_v4(), Uuid::new_v4(), 1, "refs/heads/main");
        let limits = DeliveryLimits {
            git_transfer_timeout_ms: 1500,
            ..Default::default()
        };
        let error = follower.refresh(&scope, &limits).await.unwrap_err();
        assert!(matches!(error, DeliveryError::GitReadRefused { .. }));
        let requests = tokio::time::timeout(Duration::from_secs(2), peer)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(requests[0], requests[1]);
        let request: serde_json::Value = serde_json::from_str(&requests[0]).unwrap();
        let operation = serde_json::from_value(request["operation_id"].clone()).unwrap();

        let mut log = tempfile::tempfile().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(log.try_clone().unwrap())
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            warn_deferred(scope.project_id, operation, &error);
        });
        log.rewind().unwrap();
        let mut warning = String::new();
        log.read_to_string(&mut warning).unwrap();
        assert!(warning.contains("main sync deferred"), "{warning}");
        assert!(
            warning.contains("reason=\"source_git_operation_failed\""),
            "{warning}"
        );
        assert!(
            warning.contains("git_error_code=\"binding_changed\""),
            "{warning}"
        );
        assert!(
            warning.contains("git_operation_state=\"failed\""),
            "{warning}"
        );
        assert!(!warning.contains("private adapter"), "{warning}");
        assert!(!warning.contains("private_detail"), "{warning}");

        assert_eq!(
            *observations.lock().unwrap(),
            [
                (operation, RetainProgress::Reading),
                (
                    operation,
                    RetainProgress::Refused(GitRefusal {
                        code: Some("overloaded".into()),
                        operation_state: None,
                    })
                ),
                (
                    operation,
                    RetainProgress::Retrying(SourceFailure::GitReadBusy)
                ),
                (operation, RetainProgress::Reading),
                (
                    operation,
                    RetainProgress::Refused(GitRefusal {
                        code: Some("binding_changed".into()),
                        operation_state: Some("failed"),
                    })
                ),
            ]
        );
        // A terminal refusal leaves no park: the next refresh asks Git again.
        assert_eq!(retain_state::park(&socket, &scope), None);
        let error = follower.refresh(&scope, &limits).await.unwrap_err();
        assert_eq!(
            super::super::source_failure(&error),
            SourceFailure::GitTransport
        );
    }

    /// The b47d6b62 shape: aq-git refuses every `repo.retain_ref` before it
    /// journals the operation (socket admission `overloaded`, no operation
    /// state), or keeps a journaled one `pending`. Replies with `state` in the
    /// queue are answered in order; `None` answers success.
    async fn busy_peer(
        replies: Vec<Option<Option<&'static str>>>,
    ) -> (
        tempfile::TempDir,
        std::path::PathBuf,
        tokio::task::JoinHandle<Vec<serde_json::Value>>,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("git.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let peer = tokio::spawn(async move {
            let mut requests = Vec::new();
            for reply in replies {
                let mut stream = BufReader::new(listener.accept().await.unwrap().0);
                let mut request = String::new();
                stream.read_line(&mut request).await.unwrap();
                let body: serde_json::Value = serde_json::from_str(&request).unwrap();
                let mut answer = json!({
                    "protocol_version": 1, "request_id": body["request_id"],
                    "operation_id": body["operation_id"],
                });
                match reply {
                    Some(state) => {
                        answer["ok"] = json!(false);
                        answer["error"] = json!({"code": if state.is_some() {"state_busy"} else {"overloaded"},
                            "message": "Admission limit reached", "details": {},
                            "retry": "safe_same_operation"});
                        if let Some(state) = state {
                            answer["operation_state"] = json!(state);
                        }
                    }
                    None => {
                        answer["ok"] = json!(true);
                        answer["result"] = json!({"ref": "refs/heads/main",
                            "head": {"algorithm": "sha1", "hex": "a".repeat(40)},
                            "retention_handle": body["operation_id"], "synced_at_ms": 10_000});
                    }
                }
                requests.push(body);
                stream
                    .get_mut()
                    .write_all(format!("{answer}\n").as_bytes())
                    .await
                    .unwrap();
            }
            requests
        });
        (dir, socket, peer)
    }

    #[tokio::test]
    async fn persistent_busy_retain_replays_one_operation_then_parks_without_new_operations() {
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicU64, Ordering},
        };
        // Four busy replies fill the bounded budget below; the fifth is the
        // replay after the park ends, also busy; the last request is the
        // replay that records (and fails without a database).
        let (_dir, socket, peer) = busy_peer(vec![
            Some(None),
            Some(Some("pending")),
            Some(None),
            Some(None),
            Some(None),
            Some(None),
            Some(None),
            Some(None),
            None,
        ])
        .await;
        // No database: a port nothing listens on, so recording cannot succeed.
        let pool = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(Duration::from_millis(200))
            .connect_lazy_with(
                sqlx::postgres::PgConnectOptions::new()
                    .host("127.0.0.1")
                    .port(1),
            );
        let clock = Arc::new(AtomicU64::new(10_000));
        let observations = Arc::new(Mutex::new(Vec::new()));
        let seen = observations.clone();
        let progress = move |operation, cause| seen.lock().unwrap().push((operation, cause));
        let now = clock.clone();
        let follower = MainFollower::new(&pool, &socket, move || now.load(Ordering::SeqCst))
            .with_progress(&progress);
        let scope = Scope::new(Uuid::new_v4(), Uuid::new_v4(), 1, "refs/heads/main");
        let limits = DeliveryLimits {
            git_transfer_timeout_ms: 400,
            ..Default::default()
        };

        let started = std::time::Instant::now();
        let error = follower.refresh(&scope, &limits).await.unwrap_err();
        let elapsed = started.elapsed();
        assert!(
            matches!(&error, DeliveryError::GitReadBusy { code: Some(code), operation_state: None, .. } if code == "overloaded"),
            "{error:?}"
        );
        // Bounded: delays of 50, 100 and 200 ms fit the 400 ms budget, 400 does not.
        assert!(elapsed >= Duration::from_millis(350), "{elapsed:?}");
        assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
        let park = retain_state::parked(&socket, &scope, 10_000).expect("parked");
        assert_eq!(park.until_ms, 10_000 + retain_state::FIRST_PARK_MS);
        assert_eq!(park.refusal.code.as_deref(), Some("overloaded"));
        let operation = park.operation_id;
        let shown = retain_state::operation(operation).unwrap();
        assert_eq!(shown.state, RetainState::Parked);
        assert_eq!(shown.attempts, 4);
        assert_eq!(shown.project_id, scope.project_id);
        {
            let observed = observations.lock().unwrap();
            assert!(observed.iter().all(|(op, _)| *op == operation));
            assert!(observed.contains(&(
                operation,
                RetainProgress::Refused(GitRefusal {
                    code: Some("state_busy".into()),
                    operation_state: Some("pending"),
                })
            )));
            assert!(
                matches!(observed.last(), Some((_, RetainProgress::Parked(p))) if p.until_ms == park.until_ms)
            );
        }

        // Offers while parked send nothing to Git and get the same bounded refusal.
        observations.lock().unwrap().clear();
        for _ in 0..3 {
            let again = follower.refresh(&scope, &limits).await.unwrap_err();
            assert!(matches!(again, DeliveryError::GitReadBusy { .. }));
        }
        assert_eq!(retain_state::operation(operation).unwrap().attempts, 4);
        assert!(
            observations
                .lock()
                .unwrap()
                .iter()
                .all(|(op, p)| *op == operation && matches!(p, RetainProgress::Parked(_)))
        );

        // After the backoff the same operation is replayed, still busy: the
        // park doubles and still names the same operation.
        clock.fetch_add(retain_state::FIRST_PARK_MS, Ordering::SeqCst);
        follower.refresh(&scope, &limits).await.unwrap_err();
        let park = retain_state::park(&socket, &scope).unwrap();
        assert_eq!(park.operation_id, operation);
        assert_eq!(park.failures, 2);
        assert_eq!(
            park.until_ms,
            clock.load(Ordering::SeqCst) + 2 * retain_state::FIRST_PARK_MS
        );

        // Ready again: the replay succeeds at Git. Recording needs a database,
        // which this unit test has none of, so the park is kept; the
        // integration test covers the recorded success and its admission.
        clock.fetch_add(2 * retain_state::FIRST_PARK_MS, Ordering::SeqCst);
        let error = follower.refresh(&scope, &limits).await.unwrap_err();
        assert_eq!(
            super::super::source_failure(&error),
            SourceFailure::SourceDatabase
        );
        let requests = tokio::time::timeout(Duration::from_secs(2), peer)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(requests.len(), 9);
        let ids: std::collections::BTreeSet<_> = requests
            .iter()
            .map(|r| r["operation_id"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(ids.len(), 1, "one Git operation throughout: {ids:?}");
        assert_eq!(ids.first().unwrap(), &operation.to_string());
    }

    #[test]
    fn main_refresh_failure_categories_exclude_adapter_payloads() {
        for (error, failure) in [
            (DeliveryError::Transport, SourceFailure::GitTransport),
            (DeliveryError::Protocol, SourceFailure::GitProtocol),
            (
                DeliveryError::Database(sqlx::Error::PoolClosed),
                SourceFailure::SourceDatabase,
            ),
            (
                DeliveryError::ObservationExpired,
                SourceFailure::ObservationExpired,
            ),
            (
                DeliveryError::GitReadBusy {
                    code: Some("overloaded".into()),
                    operation_state: Some(OperationStatus::Pending),
                    failure_class: None,
                },
                SourceFailure::GitReadBusy,
            ),
        ] {
            assert_eq!(super::super::source_failure(&error), failure);
        }
    }

    #[tokio::test]
    async fn a_remote_unavailable_deferral_logs_the_sanitized_failure_class() {
        // Built at runtime so no credential-shaped literal is in the source.
        let token = format!("{}{}", "ghs_", "0123456789abcdefghijABCDEFGHIJ");
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("git.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let stderr = format!(
            "fatal: unable to access 'https://x-access-token:{token}@github.com/o/r.git/': \
             Could not resolve host: github.com"
        );
        let peer = tokio::spawn(async move {
            let mut stream = BufReader::new(listener.accept().await.unwrap().0);
            let mut request = String::new();
            stream.read_line(&mut request).await.unwrap();
            let body: serde_json::Value = serde_json::from_str(&request).unwrap();
            let reply = json!({
                "protocol_version": 1, "request_id": body["request_id"],
                "operation_id": body["operation_id"], "ok": false,
                "operation_state": "failed",
                "error": {"code": "remote_unavailable", "message": "git fetch exited with 128",
                          "details": {"stderr": stderr}, "retry": "manual"}
            });
            stream
                .get_mut()
                .write_all(format!("{reply}\n").as_bytes())
                .await
                .unwrap();
        });
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy_with(sqlx::postgres::PgConnectOptions::new());
        let follower = MainFollower::new(&pool, &socket, || 10_000);
        let scope = Scope::new(Uuid::new_v4(), Uuid::new_v4(), 1, "refs/heads/main");
        let operation = Uuid::new_v4();
        let error = follower
            .retain(&scope, operation, 1500, Duration::from_millis(1500))
            .await
            .unwrap_err();
        peer.await.unwrap();
        assert!(
            matches!(&error, DeliveryError::GitReadRefused { code: Some(code), failure_class: Some("dns"), .. } if code == "remote_unavailable"),
            "{error:?}"
        );
        assert!(!format!("{error:?}").contains(&token));

        let mut log = tempfile::tempfile().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(log.try_clone().unwrap())
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            warn_deferred(scope.project_id, operation, &error);
        });
        log.rewind().unwrap();
        let mut warning = String::new();
        log.read_to_string(&mut warning).unwrap();
        assert!(warning.contains("main sync deferred"), "{warning}");
        assert!(
            warning.contains("git_error_code=\"remote_unavailable\""),
            "{warning}"
        );
        assert!(warning.contains("git_failure_class=\"dns\""), "{warning}");
        assert!(!warning.contains(&token), "{warning}");
        assert!(!warning.contains("x-access-token"), "{warning}");
        assert!(!warning.contains("github.com"), "{warning}");
    }
}
