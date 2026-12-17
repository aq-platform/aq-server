//! Retain followed branches and refresh the cached head under the configured limits.
use super::{MainSync, Retained, Scope, bound, latest, limits, record};
use crate::{DeliveryError, OperationContext, OperationStatus, Result, protocol};
use aq_role_settings::delivery::DeliveryLimits;
use aq_role_settings::refusals::SourceFailure;
use serde_json::json;
use sqlx::PgPool;
use std::{path::Path, time::Duration};
use tokio::sync::watch;
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetainProgress {
    Reading,
    Recording,
    Retrying(SourceFailure),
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

    /// Sync and retain one exact operation, then record its validated receipt.
    async fn retain(
        &self,
        scope: &Scope,
        operation_id: Uuid,
        deadline_ms: u64,
        wait: Duration,
    ) -> Result<MainSync> {
        scope.validate()?;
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
            let code = (error.code.len() <= 64
                && error
                    .code
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'))
            .then_some(error.code);
            if retryable {
                DeliveryError::GitReadBusy {
                    code,
                    operation_state,
                }
            } else {
                DeliveryError::GitReadRefused {
                    code,
                    operation_state,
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
        if let Some(progress) = &self.progress {
            progress(operation_id, RetainProgress::Recording);
        }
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
    pub async fn refresh(&self, scope: &Scope, limits: &DeliveryLimits) -> Result<MainSync> {
        let started = tokio::time::Instant::now();
        let budget = Duration::from_millis(limits.git_transfer_timeout_ms);
        let mut operation = Uuid::new_v4();
        let mut deadline_ms = limits.git_transfer_timeout_ms;
        let mut wait = budget;
        for attempt in 1..=2 {
            if let Some(progress) = &self.progress {
                progress(operation, RetainProgress::Reading);
            }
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
                        attempt, age_ms, freshness_ms = limits.main_freshness_ms,
                        "retained main observation expired before use"
                    );
                    DeliveryError::ObservationExpired
                }
                Err(error) => error,
            };
            let remaining = budget.saturating_sub(started.elapsed());
            if attempt == 2 || remaining.as_millis() == 0 {
                return Err(error);
            }
            let retried = operation;
            let reason = super::source_failure(&error);
            match error {
                // A completed pin is immutable. A new operation observes the remote again.
                DeliveryError::ObservationExpired => {
                    operation = Uuid::new_v4();
                    deadline_ms = remaining.as_millis() as u64;
                    wait = Duration::from_millis(deadline_ms);
                }
                // Transient Git refusal permits replaying the exact request only.
                DeliveryError::GitReadBusy { .. } if remaining > Duration::from_millis(50) => {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    wait = budget.saturating_sub(started.elapsed());
                    if wait.is_zero() {
                        return Err(error);
                    }
                }
                _ => return Err(error),
            }
            if let Some(progress) = &self.progress {
                progress(retried, RetainProgress::Retrying(reason));
            }
        }
        unreachable!("the final retain attempt returns")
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
        let operation = Uuid::new_v4();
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
            Err(error) => warn_deferred(scope.project_id, operation, &error),
        }
    }
    Ok(synced)
}

fn warn_deferred(project: Uuid, operation: Uuid, error: &DeliveryError) {
    let (git_error_code, git_operation_state) = match error {
        DeliveryError::GitReadBusy {
            code,
            operation_state,
        }
        | DeliveryError::GitReadRefused {
            code,
            operation_state,
        } => (
            code.as_deref(),
            operation_state.as_ref().map(|state| match state {
                OperationStatus::Pending => "pending",
                OperationStatus::Complete => "complete",
                OperationStatus::Failed => "failed",
            }),
        ),
        _ => (None, None),
    };
    tracing::warn!(%project, %operation, reason = super::source_failure(error).code(),
        git_error_code, git_operation_state, "main sync deferred");
}

#[cfg(test)]
mod tests {
    use super::*;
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
                    RetainProgress::Retrying(SourceFailure::GitReadBusy)
                ),
                (operation, RetainProgress::Reading),
            ]
        );
        let error = follower.refresh(&scope, &limits).await.unwrap_err();
        assert_eq!(
            super::super::source_failure(&error),
            SourceFailure::GitTransport
        );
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
                },
                SourceFailure::GitReadBusy,
            ),
        ] {
            assert_eq!(super::super::source_failure(&error), failure);
        }
    }
}
