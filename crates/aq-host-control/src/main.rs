//! `aq-host-control`: the host side of `server.restart` and `server.deploy`.
//! It reads the spool the AQ server writes, carries each request out with the
//! host's own commands and writes a receipt. Run it as a service next to the
//! server; see docs/operations/host-control.md.
use aq_host_control::{
    ErrorCode, Outcome, Receipt,
    executor::execute,
    host::{CommandHost, HostConfig},
    logs, output,
    protocol::{RECEIPT_SCHEMA, bounded},
    scripts::Scripts,
    spool::Spool,
};
use clap::Parser;
use std::{
    path::{Path, PathBuf},
    time::Duration,
};

#[derive(Parser)]
#[command(about = "Carries out the AQ server's restart and deploy requests on this host")]
struct Args {
    /// The host file (TOML).
    #[arg(long, env = "AQ_HOST_CONTROL_CONFIG")]
    config: PathBuf,
    /// Handle the requests now waiting, then exit.
    #[arg(long)]
    once: bool,
    /// Read the host file and exit: 0 when this build can serve it.
    #[arg(long, conflicts_with_all = ["once", "exec_only"])]
    check: bool,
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

/// Replaces this process with the current copy's daemon when that is another
/// one. The process ID stays, so the service manager sees no restart.
fn hand_over(scripts: &Scripts) {
    use std::os::unix::process::CommandExt;
    let Some(daemon) = std::env::current_exe()
        .ok()
        .and_then(|running| scripts.other_daemon(&running))
    else {
        return;
    };
    tracing::info!(daemon = %daemon.display(), "handing over to the current release's daemon");
    let error = std::process::Command::new(&daemon)
        .args(std::env::args_os().skip(1))
        .exec();
    tracing::error!(%error, "cannot start it; this one stays");
}

async fn handle_waiting(
    spool: &Spool,
    host: &CommandHost,
    scripts: Option<&Scripts>,
    config: &Path,
) {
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
        let mut receipt = execute(host, &request, &now_ms).await;
        host.refresh_scripts(&request, &mut receipt).await;
        tracing::info!(operation = %request.operation_id, outcome = receipt.outcome.as_str(), error = ?receipt.error, detail = %receipt.detail, "finished");
        if let Err(error) = spool.write_receipt(&receipt) {
            tracing::error!(%error, "cannot write the receipt");
            continue;
        }
        // Only now: until its receipt is on disk the operation is open.
        if let Some(scripts) = scripts
            && let Err(error) = scripts.settle(&request, &receipt, config)
        {
            tracing::error!(%error, "cannot choose the scripts for the next operation");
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
    if args.check {
        return std::process::ExitCode::SUCCESS;
    }
    if args.exec_only {
        return serve_exec(config.exec).await;
    }
    let (spool, poll) = (Spool::new(&config.spool_dir), config.poll_secs);
    let scripts = config.scripts_dir.as_ref().map(Scripts::new);
    let owner = config.private_repository_owner.clone();
    let (log_sources, secrets) = (config.server_logs.clone(), output::env_secrets());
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
    // Beside the operations: a deploy's log is wanted while it runs.
    if args.once {
        if let Err(error) = logs::answer_waiting(&spool, &log_sources, &secrets).await {
            tracing::error!(%error, "cannot answer a log request");
        }
    } else {
        tokio::spawn(logs::serve(spool.clone(), log_sources, secrets));
    }
    loop {
        handle_waiting(&spool, &host, scripts.as_ref(), &args.config).await;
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
        if let Some(scripts) = &scripts {
            hand_over(scripts);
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
