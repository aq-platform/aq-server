//! The central aq-git's admission limits: the Setting
//! `global.git_admission_limits` and its hand-over with `service.limits`.
//! aq-git keeps the limits in memory only, so [`run`] sends them at server
//! start, when the Setting changes, and whenever aq-git reports other limits
//! in `capabilities.limits.admission` (it restarted).
use super::{Runtime, git_reply};
use crate::AppState;
use aq_settings::{
    Backend, Class, Error, Member, Pattern, Read, Receipt, Shape, Unit, WriteRequest, journal,
};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::PgPool;
use std::{sync::Arc, time::Duration};
use tokio::sync::watch;
use uuid::Uuid;

const KEY: &str = "global.git_admission_limits";
pub static PATTERNS: &[Pattern] = &[Pattern {
    key: KEY,
    shape: Shape::Unit,
    fields: true,
    class: Class::Global,
    value_type: "object",
    summary: "Admission limits the server hands to the central aq-git",
    grammar: "Seven non-negative integers; 0 means no limit. max_child_waiters: callers queued for a Git child. \
max_connections: socket connections. max_admitted_requests: requests admitted at once, of any kind. \
max_read_requests: admitted reads. max_sync_requests: admitted repo.sync and ref-retention requests. \
max_mutation_requests: admitted other mutations. max_heavy_operations: fetches, received pushes, gc and \
LFS hydration running at once.",
    replaces: None,
}];

/// The `params` of `service.limits` and the object aq-git answers with.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    pub max_child_waiters: u32,
    pub max_connections: u32,
    pub max_admitted_requests: u32,
    pub max_read_requests: u32,
    pub max_sync_requests: u32,
    pub max_mutation_requests: u32,
    pub max_heavy_operations: u32,
}
/// aq-git's own defaults (its `docs/operations.md`).
impl Default for Limits {
    fn default() -> Self {
        Self {
            max_child_waiters: 64,
            max_connections: 64,
            max_admitted_requests: 64,
            max_read_requests: 32,
            max_sync_requests: 32,
            max_mutation_requests: 4,
            max_heavy_operations: 4,
        }
    }
}

fn parse(value: &Value) -> Result<Limits, Error> {
    serde_json::from_value(value.clone()).map_err(|e| {
        Error::invalid(
            KEY,
            format!("Supply the seven limits as non-negative integers: {e}"),
        )
    })
}

/// What one pass found or did.
#[derive(Debug, PartialEq, Eq)]
pub enum Pass {
    /// aq-git already reports the Setting.
    InForce,
    /// aq-git reported other limits and now has the Setting.
    Sent,
    /// An aq-git from before `service.limits`: it keeps its own limits.
    Unsupported,
}

/// One root request: aq-git's `result`, or its `error` object.
async fn call(
    rt: &Runtime,
    operation: &str,
    params: Value,
) -> anyhow::Result<Result<Value, Value>> {
    let id = Uuid::new_v4().to_string();
    let request =
        json!({"protocol_version":1,"request_id":id,"operation":operation,"params":params});
    let mut reply = git_reply(rt, &request).await?;
    anyhow::ensure!(
        reply["protocol_version"] == 1 && reply["request_id"] == id,
        "uncorrelated aq-git reply to {operation}"
    );
    Ok(match reply["ok"].as_bool() {
        Some(true) => Ok(reply["result"].take()),
        _ => Err(reply["error"].take()),
    })
}

/// Hand the Setting to aq-git unless it already reports it.
pub async fn reconcile(state: &AppState) -> anyhow::Result<Pass> {
    let rt = (state.source_retention.as_deref())
        .ok_or_else(|| anyhow::anyhow!("no aq-git is configured"))?;
    let stored: Value =
        sqlx::query_scalar("SELECT value FROM git_admission_settings WHERE singleton")
            .fetch_one(&state.store.pool)
            .await?;
    let wanted = json!(parse(&stored).map_err(|_| anyhow::anyhow!("stored {KEY} is invalid"))?);
    let refused = |operation: &str, error: &Value| {
        anyhow::anyhow!("aq-git refused {operation}: {}", error["code"])
    };
    let capabilities = (call(rt, "capabilities", json!({})).await?)
        .map_err(|error| refused("capabilities", &error))?;
    if capabilities["limits"]["admission"] == wanted {
        return Ok(Pass::InForce);
    }
    match call(rt, "service.limits", wanted.clone()).await? {
        Ok(in_force) if in_force == wanted => Ok(Pass::Sent),
        Ok(in_force) => {
            anyhow::bail!("aq-git answered service.limits with other limits: {in_force}")
        }
        Err(error) if error["code"] == "unsupported_feature" => Ok(Pass::Unsupported),
        Err(error) => Err(refused("service.limits", &error)),
    }
}

/// Keeps aq-git on the Setting. A pass that fails (aq-git is down, or answers
/// `overloaded`) is tried again by the next one.
pub async fn run(state: AppState, mut stop: watch::Receiver<bool>) {
    let Some(rt) = state.source_retention.clone() else {
        return;
    };
    // How soon a restarted aq-git, which is back on its defaults, has the Setting again.
    let mut ticks = tokio::time::interval(Duration::from_secs(60));
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            biased;
            _ = stop.wait_for(|value| *value) => return,
            _ = rt.admission_changed.notified() => {}
            _ = ticks.tick() => {}
        }
        match reconcile(&state).await {
            Ok(Pass::Sent) => tracing::info!("aq-git has the admission limits of {KEY}"),
            Ok(_) => {}
            Err(error) => tracing::warn!(%error, "aq-git admission limits not handed over"),
        }
    }
}

pub struct Store {
    pub pool: PgPool,
    /// Woken after a write, so [`run`] sends the new value at once.
    pub git: Option<Arc<Runtime>>,
}
#[async_trait]
impl Backend for Store {
    fn patterns(&self) -> &'static [Pattern] {
        PATTERNS
    }
    async fn list(&self, pattern: &Pattern, _: Option<Uuid>) -> Result<Vec<Unit>, Error> {
        let revision: i64 =
            sqlx::query_scalar("SELECT revision FROM git_admission_settings WHERE singleton")
                .fetch_one(&self.pool)
                .await?;
        Ok(vec![Unit::new(pattern.key.into(), revision)])
    }
    async fn read(&self, _: Member<'_>) -> Result<Option<Read>, Error> {
        let (value, revision): (Value, i64) =
            sqlx::query_as("SELECT value,revision FROM git_admission_settings WHERE singleton")
                .fetch_one(&self.pool)
                .await?;
        Ok(Some(Read {
            value,
            revision: revision.to_string(),
            default: Some(json!(Limits::default())),
            ..Read::default()
        }))
    }
    async fn write(&self, request: WriteRequest<'_>) -> Result<Receipt, Error> {
        let digest = journal::request_digest(&request);
        let mut tx = self.pool.begin().await?;
        journal::lock_operation(&mut tx, request.set.operation_id).await?;
        let (before, revision): (Value, i64) = sqlx::query_as(
            "SELECT value,revision FROM git_admission_settings WHERE singleton FOR UPDATE",
        )
        .fetch_one(&mut *tx)
        .await?;
        if let Some(receipt) = journal::replay(&mut tx, request.set.operation_id, &digest).await? {
            return Ok(receipt);
        }
        if request.set.expected_revision != revision.to_string() {
            return Err(Error::Stale {
                key: request.set.key.clone(),
                unit: request.member.key.into(),
                current_revision: revision.to_string(),
            });
        }
        let after = aq_settings::merged(&request, &before, false)?;
        parse(&after)?;
        let changed = aq_settings::changed_fields(request.member.key, &before, &after);
        aq_settings::authorize_changes(request.actor.caller, Class::Global, None, &changed)?;
        sqlx::query(
            "UPDATE git_admission_settings SET value=$1,revision=revision+1 WHERE singleton",
        )
        .bind(after)
        .execute(&mut *tx)
        .await?;
        let receipt = Receipt {
            key: request.set.key.clone(),
            unit: request.member.key.into(),
            previous_revision: revision.to_string(),
            revision: (revision + 1).to_string(),
            replayed: false,
            digest: None,
        };
        let kept = journal::kept(&mut tx).await?;
        journal::record(&mut tx, &request, &digest, &receipt, &changed, kept).await?;
        tx.commit().await?;
        if let Some(rt) = &self.git {
            rt.admission_changed.notify_one();
        }
        Ok(receipt)
    }
}
