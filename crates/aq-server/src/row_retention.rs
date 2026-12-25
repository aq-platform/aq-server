//! DEP6 row retention. Each statement deletes at most `BATCH` rows; dependent
//! facts/receipts are removed before their parents. See docs/operations/row-retention.md
//! for the age, authority and idempotency predicates for every table.
pub use aq_row_retention::*;

pub async fn run(state: crate::AppState, mut stop: tokio::sync::watch::Receiver<bool>) {
    let mut dependency_waits = crate::agent_access::dependency_waits::Scan::default();
    let mut notices = tokio::time::interval(std::time::Duration::from_secs(60));
    notices.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut interval = tokio::time::interval(INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        if *stop.borrow() {
            break;
        }
        tokio::select! {
            _ = notices.tick() => {
                // Worker checks record this server's wall clock, not the test clock.
                let at = chrono::Utc::now().timestamp_millis();
                if let Err(error) = aq_manual_sessions::worker_checks::sweep(&state.store.pool, at).await {
                    tracing::warn!(%error, job = "worker_check_expiry", "worker check expiry deferred");
                }
                let repairs = crate::recovery_repairs::tick(&state);
                let start = std::time::Instant::now();
                let telemetry_grace_ms = crate::stall::settings::windows(&state).await.grace_ms;
                let now = (state.clock)().timestamp_millis();
                let pool = &state.store.report_pool;
                let findings = crate::agent_access::dependency_findings::deliver(pool, now);
                let degraded = state.store.admission.telemetry_degraded(telemetry_grace_ms);
                #[cfg(feature = "project_environments")]
                let boot = crate::profiled_execution::definitions::boot_environments(&state);
                let digest = aq_playbook_domain::supervisor_digest::store::tick(
                    pool,
                    now,
                    aq_playbook_domain::supervisor_digest::WorkerScope {
                        #[cfg(feature = "project_environments")]
                        boot: Some(&boot),
                        projects: &state.config.projects,
                        offline_after_secs: state.config.workers.offline_after_secs,
                    },
                    degraded,
                    state.store.admission.quota_refused_nodes(telemetry_grace_ms),
                    async |threshold| {
                        match tokio::time::timeout(
                            std::time::Duration::from_secs(5),
                            dependency_waits.observe(&state, pool, now, threshold),
                        ).await {
                            Ok(Ok(waits)) => waits,
                            error => {
                                tracing::debug!(?error, "dependency wait scan deferred");
                                Vec::new()
                            }
                        }
                    },
                    crate::agent_access::supervisor_conversation::digest_in,
                );
                let (result, repairs, findings) = tokio::join!(
                    tokio::time::timeout(std::time::Duration::from_secs(15), digest),
                    repairs,
                    findings,
                );
                if let Err(error) = findings {
                    tracing::debug!(?error, "dependency finding delivery deferred");
                }
                if let Err(error) = repairs {
                    tracing::warn!(?error, "recovery repair tick deferred");
                }
                if !matches!(&result, Ok(Ok(_))) || start.elapsed().as_secs() >= 2 {
                    tracing::warn!(?result, telemetry_degraded = degraded, elapsed_ms = start.elapsed().as_millis(),
                        job = "supervisor_digest", "supervisor digest slow or deferred");
                }
                // R10: a pause or delivery hold ends when the merge, deploy or task it
                // names has happened, and a question closes with its task.
                let ends = crate::hold_ends::sweep(&state);
                if tokio::time::timeout(std::time::Duration::from_secs(15), ends).await.is_err() {
                    tracing::warn!(job = "hold_ends", "hold end sweep deferred");
                }
            },
            changed = stop.changed() => {
                if changed.is_err() || *stop.borrow() {
                    break;
                }
            }
            _ = interval.tick() => retain_rows(&state).await,
        }
    }
}

async fn retain_rows(state: &crate::AppState) {
    match collect(
        &state.store.pool,
        &state.agent_access,
        (state.clock)().timestamp_millis(),
        BATCH,
    )
    .await
    {
        Ok(report) => {
            for (table, rows_deleted) in report {
                tracing::info!(table, rows_deleted, "row retention completed");
            }
        }
        Err(error) => tracing::warn!(%error, "row retention deferred; retained rows will retry"),
    }
    match presence_operations(
        &state.store.pool,
        (state.clock)().timestamp_millis(),
        &state.config.workers.heartbeat_log,
    )
    .await
    {
        Ok(rows_deleted) => tracing::info!(rows_deleted, "heartbeat log retention completed"),
        Err(error) => tracing::warn!(%error, "heartbeat log retention deferred"),
    }
    match registration_history(
        &state.store.pool,
        (state.clock)().timestamp_millis(),
        &state.config.workers.registration_history,
    )
    .await
    {
        Ok(rows_deleted) => {
            tracing::info!(rows_deleted, "registration history retention completed")
        }
        Err(error) => tracing::warn!(%error, "registration history retention deferred"),
    }

    supervisor_mail(state).await;
    // R6: a held task closed or retired in Graph is no longer held.
    if let Err(error) =
        aq_machine_control::holds::sweep(&state.store.pool, &state.agent_access, (state.clock)())
            .await
    {
        tracing::warn!(?error, "task hold sweep deferred");
    }
}

/// Rolling retention of supervisor mail: each conversation and inbox thread
/// keeps its newest `mail_retained_messages` and loses the rest, so mail is
/// never refused for want of room. Read at the point of use, so an owner edit
/// applies at the next tick.
async fn supervisor_mail(state: &crate::AppState) {
    let keep = match aq_role_settings::supervisor_limits(&state.store.pool).await {
        Ok((limits, _)) => limits.mail_retained_messages,
        Err(error) => {
            tracing::warn!(%error, "supervisor mail retention deferred");
            return;
        }
    };
    match roll_supervisor_mail(&state.store.pool, keep, BATCH).await {
        Ok(rows_deleted) => tracing::info!(rows_deleted, "supervisor mail retention completed"),
        Err(error) => tracing::warn!(%error, "supervisor mail retention deferred"),
    }
}

/// Deletes up to `batch` messages per thread beyond the newest `keep`, oldest
/// first, and answers how many went. A message a turn reserved, or that an
/// attempt received or read, stays: other rows still name it.
pub async fn roll_supervisor_mail(
    pool: &sqlx::PgPool,
    keep: u64,
    batch: i64,
) -> Result<u64, sqlx::Error> {
    let keep = i64::try_from(keep).unwrap_or(i64::MAX);
    let threads: Vec<uuid::Uuid> = sqlx::query_scalar(
        "SELECT conversation_id FROM supervisor_conversation_ids UNION ALL SELECT inbox_id FROM supervisor_conversation_ids",
    )
    .fetch_all(pool)
    .await?;
    let mut deleted = 0;
    for thread in threads {
        let mut tx = pool.begin().await?;
        sqlx::query("SELECT set_config('statement_timeout','10s',true),set_config('aq.supervisor_retention','on',true)")
            .execute(&mut *tx)
            .await?;
        deleted += sqlx::query(
            "DELETE FROM mailbox_messages m WHERE m.message_id IN (SELECT message_id FROM mailbox_messages WHERE thread_id=$1 ORDER BY created_at_ms DESC,cursor DESC,message_id DESC OFFSET $2 LIMIT $3) AND NOT EXISTS(SELECT 1 FROM mailbox_receipts r WHERE r.message_id=m.message_id) AND NOT EXISTS(SELECT 1 FROM mailbox_deliveries d WHERE d.message_id=m.message_id)",
        )
        .bind(thread)
        .bind(keep)
        .bind(batch)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
    }
    Ok(deleted)
}
