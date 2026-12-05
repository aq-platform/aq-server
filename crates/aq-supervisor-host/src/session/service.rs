//! Persistent session controller entry point.
pub use crate::service_config::{NativeInstallation, ServiceConfig};
use crate::session::Controller;
use anyhow::Result;
use sqlx::Connection;
use std::{path::Path, time::Duration};

pub async fn run(path: &Path) -> Result<()> {
    let config = ServiceConfig::load(path)?;
    crate::service_config::prepare_runtime(&config)?;
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(aq_machine_control::connections::SUPERVISOR_SERVICE_POOL)
        .idle_timeout(aq_machine_control::connections::SECONDARY_IDLE)
        .connect_lazy(&config.database_url)?;
    let _github = crate::github::start(config.clone(), pool.clone()).await?;
    let database_url = config.database_url.clone();
    let lease_key = format!("central-service:{}", config.conversation_id);
    let mut lease = None;
    let mut controller = Controller::new(config, pool)?;
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
    let mut interval = tokio::time::interval(Duration::from_millis(750));
    loop {
        tokio::select! {
            _ = terminate.recv() => break,
            _ = interrupt.recv() => break,
            _ = interval.tick() => {
                match holds_lease(&mut lease, &database_url, &lease_key).await {
                    Ok(true) => (),
                    Ok(false) => anyhow::bail!("supervisor controller already running"),
                    Err(_) => {
                        controller.report_error("lease", now()).await;
                        eprintln!("Supervisor controller lease check failed; retrying");
                        continue;
                    }
                }
                // A failed step records its stage itself (Controller::step).
                // Never print provider/config/SQL error chains, which can
                // contain secrets: only the fixed stage name.
                if controller.step(now()).await.is_err() {
<<<<<<< HEAD
                    // Never print provider/config/SQL error chains, which can contain secrets.
                    controller.report_error(now()).await;
                    eprintln!("Supervisor controller step failed; retrying");
                } else if controller.report_success(now()).await.is_err() {
                    controller.report_error(now()).await;
=======
                    eprintln!(
                        "Supervisor controller step failed at the {} stage ({} in a row); retrying",
                        controller.stage(),
                        controller.consecutive_failures()
                    );
>>>>>>> refs/remotes/central/main
                }
            }
        }
    }
    // Retain proof and revoke even if a database outage overlaps shutdown.
    loop {
        match holds_lease(&mut lease, &database_url, &lease_key).await {
            Ok(true) => (),
            Ok(false) => anyhow::bail!("supervisor controller lease transferred"),
            Err(_) => {
                tokio::time::sleep(Duration::from_millis(750)).await;
                continue;
            }
        }
        match controller.stop(now()).await {
            Ok(true) => return Ok(()),
            _ => tokio::time::sleep(Duration::from_millis(750)).await,
        }
    }
}
fn now() -> u64 {
    chrono::Utc::now().timestamp_millis().max(1) as u64
}

// A database restart also drops advisory locks. Reacquire before reconciliation
// or shutdown, so a surviving controller cannot race a newly adopted one.
async fn holds_lease(
    connection: &mut Option<sqlx::PgConnection>,
    url: &str,
    key: &str,
) -> Result<bool> {
    if let Some(held) = connection.as_mut()
        && sqlx::query("SELECT 1").execute(held).await.is_ok()
    {
        return Ok(true);
    }
    *connection = None;
    let mut acquired = sqlx::PgConnection::connect(url).await?;
    let held: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock(hashtextextended($1,109))")
        .bind(key)
        .fetch_one(&mut acquired)
        .await?;
    if held {
        *connection = Some(acquired);
    }
    Ok(held)
}
