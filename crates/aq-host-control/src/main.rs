//! `aq-host-control`: the host side of `server.restart` and `server.deploy`.
//! It reads the spool the AQ server writes, carries each request out with the
//! host's own commands and writes a receipt. Run it as a service next to the
//! server; see docs/operations/host-control.md.
use aq_host_control::{
    ErrorCode, Outcome, Receipt,
    executor::execute,
    host::{CommandHost, HostConfig},
    protocol::{RECEIPT_SCHEMA, bounded},
    spool::Spool,
};
use clap::Parser;
use std::{path::PathBuf, time::Duration};

#[derive(Parser)]
#[command(about = "Carries out the AQ server's restart and deploy requests on this host")]
struct Args {
    /// The host file (TOML).
    #[arg(long, env = "AQ_HOST_CONTROL_CONFIG")]
    config: PathBuf,
    /// Handle the requests now waiting, then exit.
    #[arg(long)]
    once: bool,
    /// Serve only the private host.exec socket (Linux system service).
    #[arg(long, conflicts_with = "once")]
    exec_only: bool,
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// A request claimed by an earlier run that stopped before it wrote a receipt:
/// the host does not know what state it left, so it says so rather than
/// running it again.
fn settle_abandoned(spool: &Spool) {
    for id in spool.claimed_without_receipt().unwrap_or_default() {
        tracing::error!(operation = %id, "claimed by an earlier run and never finished");
        let receipt = Receipt {
            schema: RECEIPT_SCHEMA.into(),
            operation_id: id,
            outcome: Outcome::Failed,
            error: Some(ErrorCode::ActivationFailed),
            detail: bounded("the host stopped while carrying this out; check the server"),
            commit: None,
            finished_at_ms: now_ms(),
            rollout: None,
        };
        if let Err(error) = spool.write_receipt(&receipt) {
            tracing::error!(%error, "cannot write a receipt");
        }
    }
}

async fn handle_waiting(spool: &Spool, host: &CommandHost) {
    let waiting = match spool.pending() {
        Ok(waiting) => waiting,
        Err(error) => return tracing::error!(%error, "cannot read the spool"),
    };
    for request in waiting {
        if matches!(spool.receipt(request.operation_id), Ok(Some(_))) {
            spool.withdraw(request.operation_id);
            continue;
        }
        match spool.claim(request.operation_id) {
            Ok(true) => {}
            Ok(false) => continue,
            Err(error) => {
                tracing::error!(%error, "cannot claim a request");
                continue;
            }
        }
        tracing::info!(operation = %request.operation_id, kind = request.kind.as_str(), reason = %request.reason, "carrying out");
        let receipt = execute(host, &request, &now_ms).await;
        tracing::info!(operation = %request.operation_id, outcome = receipt.outcome.as_str(), error = ?receipt.error, detail = %receipt.detail, "finished");
        if let Err(error) = spool.write_receipt(&receipt) {
            tracing::error!(%error, "cannot write the receipt");
        }
    }
}

#[tokio::main]
async fn main() -> std::process::ExitCode {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .init();
    let args = Args::parse();
    let config = match std::fs::read_to_string(&args.config)
        .map_err(|e| e.to_string())
        .and_then(|text| HostConfig::from_toml(&text))
    {
        Ok(config) => config,
        Err(error) => {
            eprintln!("aq-host-control: {}: {error}", args.config.display());
            return std::process::ExitCode::from(2);
        }
    };
    if args.exec_only {
        return serve_exec(config.exec).await;
    }
    let (spool, poll) = (Spool::new(&config.spool_dir), config.poll_secs);
    let owner = config.private_repository_owner.clone();
    #[cfg(unix)]
    let (reclaim, command_timeout) = (
        config.reclaim.clone(),
        Duration::from_secs(config.command_timeout_secs),
    );
    let host = match CommandHost::new(config) {
        Ok(host) => host,
        Err(error) => {
            eprintln!("aq-host-control: {error}");
            return std::process::ExitCode::from(2);
        }
    };
    settle_abandoned(&spool);
    loop {
        handle_waiting(&spool, &host).await;
        if let Some(owner) = &owner
            && let Err(error) = aq_host_control::repositories::create_waiting(&spool, owner).await
        {
            tracing::error!(%error, "private repository request failed");
        }
        #[cfg(unix)]
        if let Err(error) =
            aq_host_control::reclaim::reclaim_waiting(&spool, reclaim.as_ref(), command_timeout)
                .await
        {
            tracing::error!(%error, "disk reclaim order failed");
        }
        if args.once {
            return std::process::ExitCode::SUCCESS;
        }
        tokio::time::sleep(Duration::from_secs(poll)).await;
    }
}

async fn serve_exec(config: Option<aq_host_control::exec::Config>) -> std::process::ExitCode {
    #[cfg(target_os = "linux")]
    if let Some(config) = config {
        let error = match aq_host_control::exec::Listener::bind(config) {
            Ok(listener) => listener.serve().await.err(),
            Err(error) => Some(error),
        };
        if let Some(error) = error {
            tracing::error!(%error, "host exec socket unavailable");
        }
        return std::process::ExitCode::FAILURE;
    }
    #[cfg(not(target_os = "linux"))]
    drop(config);
    eprintln!("aq-host-control: --exec-only requires Linux and an [exec] section");
    std::process::ExitCode::from(2)
}
