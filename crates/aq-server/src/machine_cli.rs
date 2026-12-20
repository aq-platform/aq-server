//! Machine-scoped CLI bundle requests. The receipt is also the durable outbox:
//! schema-3 control replies deliver its catalog pin until an installed report acknowledges it.
use crate::{
    AppState,
    admin_api::ApiJson,
    authz::RequireOwner,
    error::{AppError, db},
};
use aq_dashboard_contract::{CliFetchProgress, CliFetchState, Swarm};
use aq_protocol::{DesiredHarness, DesiredHarnessSet, HarnessBundleStatus};
use axum::{
    Json, Router,
    extract::{Path, State},
    routing::post,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, Row};
use std::collections::BTreeMap;
use uuid::Uuid;

#[cfg(feature = "test-support")]
const MACHINE_CLI_FORMAT: u32 = 338;

// Historical-store fixtures must keep their original control/read behavior.
async fn available(conn: &mut PgConnection) -> Result<bool, AppError> {
    #[cfg(feature = "test-support")]
    {
        aq_machine_control::slots::schema_version(conn)
            .await
            .map(|v| v >= MACHINE_CLI_FORMAT)
            .map_err(crate::machine_api::mapped)
    }
    #[cfg(not(feature = "test-support"))]
    {
        let _ = conn;
        Ok(true)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CliUpdateRequest {
    pub operation_id: Uuid,
    /// CLI name in the server's compiled harness catalog.
    pub cli: String,
}
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CliUpdateReceipt {
    pub operation_id: Uuid,
    pub machine: String,
    pub cli: String,
    pub version: String,
    pub bundle_digest: String,
    pub requested_by: Uuid,
    pub requested_at_ms: i64,
}

pub fn routes() -> Router<AppState> {
    Router::new().route("/api/v1/machines/{machine}/cli-update", post(request))
}

fn receipt(row: &sqlx::postgres::PgRow) -> CliUpdateReceipt {
    CliUpdateReceipt {
        operation_id: row.get("operation_id"),
        machine: row.get("machine_key"),
        cli: row.get("cli"),
        version: row.get("version"),
        bundle_digest: row.get("bundle_digest"),
        requested_by: row.get("requested_by"),
        requested_at_ms: row.get("requested_at_ms"),
    }
}
async fn request(
    State(state): State<AppState>,
    RequireOwner(user): RequireOwner,
    Path(machine): Path<String>,
    ApiJson(body): ApiJson<CliUpdateRequest>,
) -> Result<Json<CliUpdateReceipt>, AppError> {
    if !aq_protocol::valid_machine_key(&machine) {
        return Err(AppError::BadRequest("service machine key required".into()));
    }
    let mut tx = state.store.pool.begin().await.map_err(db)?;
    if !available(&mut tx).await? {
        return Err(AppError::UpdatesUnavailable(
            "machine CLI updates require a schema upgrade".into(),
        ));
    }
    // Serialize against machine revocation and other requests for this machine.
    aq_machine_control::lock_machine(&mut tx, &machine)
        .await
        .map_err(crate::machine_api::mapped)?;
    let old = sqlx::query("SELECT * FROM machine_cli_updates WHERE operation_id=$1")
        .bind(body.operation_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
    if let Some(old) = old {
        let old = receipt(&old);
        if old.machine != machine || old.cli != body.cli || old.requested_by != user.id {
            return Err(AppError::Conflict(
                "operation_id already used for another request".into(),
            ));
        }
        return Ok(Json(old));
    }
    if !aq_machine_control::machine_exists(&mut tx, &machine)
        .await
        .map_err(crate::machine_api::mapped)?
    {
        return Err(AppError::NotFound("service machine".into()));
    }
    let catalog = aq_harness_catalog::catalog();
    let cli = catalog
        .harnesses
        .iter()
        .find(|h| h.name == body.cli)
        .ok_or_else(|| AppError::BadRequest("unknown CLI".into()))?;
    let now = (state.clock)().timestamp_millis();
    let row = sqlx::query("INSERT INTO machine_cli_updates(operation_id,machine_key,cli,version,bundle_digest,requested_by,requested_at_ms) VALUES($1,$2,$3,$4,$5,$6,$7) ON CONFLICT(operation_id) DO NOTHING RETURNING *")
        .bind(body.operation_id).bind(&machine).bind(&body.cli).bind(&cli.cli_version)
        .bind(&cli.bundle.archive_sha256).bind(user.id).bind(now)
        .fetch_optional(&mut *tx).await.map_err(db)?;
    // A concurrent request on a different machine can claim the same operation id.
    let row = row.ok_or_else(|| AppError::Conflict("operation_id already used".into()))?;
    let response = receipt(&row);
    tx.commit().await.map_err(db)?;
    Ok(Json(response))
}

/// A matching authenticated report acknowledges only requests made before it.
pub(crate) async fn acknowledge(
    conn: &mut PgConnection,
    machine: &str,
    now: i64,
    report: &[HarnessBundleStatus],
) -> Result<(), AppError> {
    if !available(conn).await? || report.is_empty() {
        return Ok(());
    }
    let report = serde_json::to_value(report).map_err(|_| AppError::Internal)?;
    sqlx::query("UPDATE machine_cli_updates r SET completed_at_ms=$2 FROM jsonb_to_recordset($3) AS h(name text, version text, installed boolean, bundle_digest text) WHERE r.machine_key=$1 AND r.cli=h.name AND r.version=h.version AND h.installed AND r.bundle_digest=h.bundle_digest AND r.requested_at_ms <= $2 AND r.completed_at_ms IS NULL")
        .bind(machine).bind(now).bind(report).execute(conn).await.map_err(db)?;
    Ok(())
}

/// Add pending pins to the ordinary provider-derived desired set. Nothing is
/// changed for machines without requests; no fleet settings are written.
pub(crate) async fn desired(
    conn: &mut PgConnection,
    machine: &str,
    set: &mut Option<DesiredHarnessSet>,
) -> Result<(), AppError> {
    if !available(conn).await? {
        return Ok(());
    }
    let rows = sqlx::query("SELECT * FROM (SELECT DISTINCT ON (cli) cli,version,bundle_digest,completed_at_ms FROM machine_cli_updates WHERE machine_key=$1 ORDER BY cli,request_seq DESC) latest WHERE completed_at_ms IS NULL")
        .bind(machine).fetch_all(&mut *conn).await.map_err(db)?;
    if rows.is_empty() {
        return Ok(());
    }
    let limits = aq_role_settings::node_limits(conn).await.map_err(db)?.0;
    let set = set.get_or_insert_with(|| DesiredHarnessSet {
        harnesses: vec![],
        fetch_timeout_ms: limits.harness_fetch_timeout_ms,
        max_bundle_bytes: limits.harness_max_bundle_bytes,
    });
    for row in rows {
        let pin = DesiredHarness {
            name: row.get("cli"),
            version: row.get("version"),
            bundle_digest: row.get("bundle_digest"),
        };
        set.harnesses.retain(|h| h.name != pin.name);
        set.harnesses.push(pin);
    }
    Ok(())
}

/// Read only the machines admitted to the owner-authorized swarm page.
pub(crate) async fn annotate(
    conn: &mut PgConnection,
    swarm: &mut Swarm,
    now: u64,
) -> Result<(), AppError> {
    if !available(conn).await? {
        return Ok(());
    }
    let keys: Vec<_> = swarm.machines.iter().map(|m| m.id.clone()).collect();
    let reports = sqlx::query("SELECT DISTINCT ON (COALESCE(n.machine_key,'node:'||n.id::text)) COALESCE(n.machine_key,'node:'||n.id::text) AS machine,b.reported_at_ms,b.harnesses FROM node_harness_bundles b JOIN nodes n ON n.id=b.node_id WHERE n.revoked_at IS NULL AND COALESCE(n.machine_key,'node:'||n.id::text)=ANY($1) AND b.reported_at_ms <= $2 ORDER BY COALESCE(n.machine_key,'node:'||n.id::text),b.reported_at_ms DESC,n.id")
        .bind(&keys).bind(now as i64).fetch_all(&mut *conn).await.map_err(db)?;
    let requests = sqlx::query("SELECT DISTINCT ON (machine_key,cli) * FROM machine_cli_updates WHERE machine_key=ANY($1) ORDER BY machine_key,cli,request_seq DESC")
        .bind(&keys).fetch_all(&mut *conn).await.map_err(db)?;
    let mut progress: BTreeMap<(String, String), CliFetchProgress> = BTreeMap::new();
    for row in reports {
        let machine: String = row.get("machine");
        let updated: i64 = row.get("reported_at_ms");
        let report: Vec<HarnessBundleStatus> =
            serde_json::from_value(row.get("harnesses")).map_err(|_| AppError::Internal)?;
        for h in report {
            let state = if h.installed {
                CliFetchState::Installed
            } else if h.waiting.is_some() {
                CliFetchState::Failed
            } else {
                CliFetchState::Pending
            };
            progress.insert(
                (machine.clone(), h.name.clone()),
                CliFetchProgress {
                    cli: h.name,
                    version: h.version,
                    state,
                    bundle_digest: h.bundle_digest,
                    phase: if h.installed {
                        "installed"
                    } else if h.waiting.is_some() {
                        "waiting"
                    } else {
                        "awaiting_report"
                    }
                    .into(),
                    started_at: None,
                    updated_at: stamp(updated)?,
                    last_error: h.waiting.map(|w| w.to_string()),
                    fresh: (now as i64).saturating_sub(updated)
                        <= aq_machine_control::limits::current().inventory_freshness_ms as i64,
                },
            );
        }
    }
    for row in requests {
        let completed: Option<i64> = row.get("completed_at_ms");
        let r = receipt(&row);
        let key = (r.machine, r.cli.clone());
        let start = stamp(r.requested_at_ms)?;
        if let Some(p) = progress.get_mut(&key).filter(|p| {
            p.updated_at.0 >= start.0
                && p.version == r.version
                && (p.state != CliFetchState::Installed
                    || p.bundle_digest.as_deref() == Some(r.bundle_digest.as_str()))
        }) {
            p.started_at = Some(start);
        } else if completed.is_none() {
            progress.insert(
                key,
                CliFetchProgress {
                    cli: r.cli,
                    version: r.version,
                    state: CliFetchState::Pending,
                    phase: "requested".into(),
                    bundle_digest: None,
                    started_at: Some(start.clone()),
                    updated_at: start,
                    last_error: None,
                    fresh: false,
                },
            );
        }
    }
    for machine in &mut swarm.machines {
        machine.cli_fetch_progress = progress
            .iter()
            .filter(|((key, _), _)| key == &machine.id)
            .map(|(_, p)| p.clone())
            .collect();
    }
    Ok(())
}
fn stamp(ms: i64) -> Result<aq_dashboard_contract::Timestamp, AppError> {
    aq_swarm::timestamp(u64::try_from(ms).map_err(|_| AppError::Internal)?)
        .map_err(|_| AppError::Internal)
}
