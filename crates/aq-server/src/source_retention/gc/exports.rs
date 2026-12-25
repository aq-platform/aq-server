//! Release input-export transfer refs only after the settlement owner releases
//! their SQL reservation. This is independent of checkpoint history retention.
use super::*;
use crate::profiled_execution::source_exports::Request;
use serde::Serialize;

const PAGE: i64 = 8;
const RETRY_MS: i64 = 60_000;

#[derive(Default, Serialize)]
pub struct Report {
    pub candidates: Vec<Uuid>,
    pub released: usize,
    pub deferred: usize,
}

/// Also used by the owner's existing source-export reconciliation command.
/// Dry runs do no Git I/O. An unavailable handle cannot starve the next page.
pub async fn reconcile(state: &AppState, dry_run: bool) -> Result<Report> {
    let mut report = Report::default();
    if state.source_retention.is_none() {
        return Ok(report);
    }
    #[cfg(feature = "test-support")]
    if state
        .store
        .fixture_profile
        .is_some_and(|version| version < 312)
    {
        return Ok(report);
    }
    let now = (state.clock)().timestamp_millis();
    report.candidates = sqlx::query_scalar(
        "SELECT r.export_operation_id FROM source_export_retention_releases r
         JOIN profiled_source_exports e ON e.operation_id=r.export_operation_id
         WHERE e.state='released' AND r.released_at IS NULL AND r.retry_at_ms<=$1
         ORDER BY r.retry_at_ms,r.export_operation_id LIMIT $2",
    )
    .bind(now)
    .bind(PAGE)
    .fetch_all(&state.store.pool)
    .await
    .map_err(internal)?;
    if !dry_run {
        let rt = runtime(state)?;
        let mut tick = Tick::read(state).await?;
        for &operation in &report.candidates {
            tick.failure = None;
            match release(state, &rt, &mut tick, operation).await {
                Ok(true) => report.released += 1,
                Ok(false) => report.deferred += 1,
                Err(error) => {
                    report.deferred += 1;
                    let facts = tick.facts();
                    tracing::warn!(
                        %operation,
                        git_operation = facts.operation,
                        handle = %facts.handle,
                        stage = facts.stage,
                        cause = facts.cause,
                        call_elapsed_ms = %facts.call_elapsed,
                        configured_deadline_ms = tick.deadline_ms(),
                        retryable = retryable(&error),
                        ?error,
                        "source export retention release deferred"
                    );
                }
            }
            sqlx::query("UPDATE source_export_retention_releases SET retry_at_ms=$2 WHERE export_operation_id=$1 AND released_at IS NULL")
                .bind(operation).bind(now.saturating_add(RETRY_MS))
                .execute(&state.store.pool).await.map_err(internal)?;
        }
    }
    Ok(report)
}

async fn release(state: &AppState, rt: &Runtime, tick: &mut Tick, operation: Uuid) -> Result<bool> {
    // Serialize with other drainers and export owners. Keep the advisory lock
    // across I/O, but commit the intent on a separate connection before dispatch.
    let Some(mut owner) =
        crate::profiled_execution::source_exports::orphans::try_own_operation(state, operation)
            .await?
    else {
        return Ok(false);
    };
    let row = sqlx::query(
        "SELECT e.request_bytes,e.request_digest,e.project_id,r.request,
           (SELECT a.task_id FROM profiled_launch_source_exports l
            JOIN execution_attempts a USING(attempt_id)
            WHERE l.operation_id=e.operation_id ORDER BY a.attempt_id LIMIT 1) AS task_id
         FROM source_export_retention_releases r
         JOIN profiled_source_exports e ON e.operation_id=r.export_operation_id
         WHERE e.operation_id=$1 AND e.state='released' AND r.released_at IS NULL
           AND NOT profiled_source_export_protected(e.operation_id)",
    )
    .bind(operation)
    .fetch_optional(&mut *owner)
    .await
    .map_err(internal)?;
    let Some(row) = row else { return Ok(false) };
    let export: Request =
        serde_json::from_slice(&row.get::<Vec<u8>, _>("request_bytes")).map_err(internal)?;
    if export.operation_id != operation
        || export.project_id != row.get::<Uuid, _>("project_id")
        || export
            .digest()
            .map_err(|_| conflict("invalid export request"))?
            .as_str()
            != row.get::<String, _>("request_digest")
    {
        return Err(conflict("source export identity mismatch"));
    }
    let correlation = Correlation {
        sweep: Uuid::new_v4(),
        task: row.get::<Option<Uuid>, _>("task_id").unwrap_or(Uuid::nil()),
        transfer: Some(operation),
        handle: Some(operation),
    };
    let saved = row.get::<Option<Value>, _>("request");
    let next = match saved {
        Some(_) => "retention.release",
        None => "retention.inspect",
    };
    tick.skip_held(export.repository_id, next, Some(operation))?;
    let request = match saved {
        Some(request) => request,
        None => {
            // shortcut: a saved request keeps its generation; re-freeze it here if additions strand one.
            let generation = aq_delivery::git_grant::current_binding_generation(
                &state.store.pool,
                export.repository_id,
                export.binding_generation,
            )
            .await
            .map_err(internal)?;
            // An export can finish after its SQL reservation was released.
            // Neither a missing nor a pending journal entry proves completion.
            let receipt = super::super::profiled_base::export_receipt(
                state,
                operation,
                export.repository_id,
                generation,
            )
            .await;
            if !matches!(receipt, super::super::profiled_base::GitReceipt::Recorded {
                status, phase, error: None
            } if status == "complete" && phase != "indeterminate")
            {
                return Ok(false);
            }
            let inspect = json!({"protocol_version":1,"request_id":Uuid::new_v4(),
                "operation":"retention.inspect","repository_id":export.repository_id,
                "expected_binding_generation":generation,
                "params":{"handle_id":operation,"limit":1},"deadline_ms":tick.deadline.as_millis() as u64});
            let record = exchange(rt, tick, &inspect, correlation).await?;
            let observed = RetentionRecord(&record);
            if !(observed.matches_handle(
                operation,
                export.repository_id,
                export.binding_generation,
            ) && observed.active_transfer()
                && observed.unreleased()
                && observed.matches_ref(operation, &export.base.hex))
            {
                return Err(conflict("source export retention inspection mismatch"));
            }
            let id = Uuid::new_v4();
            let request = json!({"protocol_version":1,"request_id":id,"operation_id":id,
                "operation":"retention.release","repository_id":export.repository_id,
                "expected_binding_generation":generation,
                "params":{"handle_id":operation,"expected_generation":record["generation"],
                    "refs":record["refs"],"reason":"source_export.settled"},"deadline_ms":10000});
            sqlx::query("UPDATE source_export_retention_releases SET request=$2 WHERE export_operation_id=$1 AND request IS NULL")
                .bind(operation).bind(&request).execute(&state.store.pool).await.map_err(internal)?;
            request
        }
    };
    // SQL release is terminal and cannot be linked to a new launch. Recheck
    // all existing consumers immediately before the Git mutation as well.
    let protected: bool = sqlx::query_scalar("SELECT profiled_source_export_protected($1)")
        .bind(operation)
        .fetch_one(&mut *owner)
        .await
        .map_err(internal)?;
    if protected {
        return Ok(false);
    }
    let response = exchange(rt, tick, &with_release_deadline(&request), correlation).await?;
    if !aq_delivery::source_transport::release_confirmed(&request, &response) {
        return Err(conflict("source export retention release not confirmed"));
    }
    sqlx::query("UPDATE source_export_retention_releases SET response=$2,released_at=now() WHERE export_operation_id=$1 AND released_at IS NULL")
        .bind(operation).bind(response).execute(&state.store.pool).await.map_err(internal)?;
    owner.commit().await.map_err(internal)?;
    Ok(true)
}
