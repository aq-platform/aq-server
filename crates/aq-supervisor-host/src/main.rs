use anyhow::{Context, Result, ensure};
#[tokio::main(worker_threads = 2)]
async fn main() {
    // Do not print nested IO/config/provider errors: they can contain placement.
    if let Err(error) = run().await {
        // AQ's refusal of a tool command names only the command and its
        // code; print that, so the caller sees why (e.g. `owner_only`).
        match error.downcast_ref::<aq_supervisor_host::tool::Refused>() {
            Some(refused) => eprintln!("{refused}"),
            None => {
                eprintln!("supervisor host refused or failed; retained state requires inspection")
            }
        }
        std::process::exit(1);
    }
}
async fn run() -> Result<()> {
    let args: Vec<_> = std::env::args().collect();

    if args.get(1).is_some_and(|s| s == "github") {
        return aq_supervisor_host::github::client(&args[2..]).await;
    }
    if args.len() == 4 && args[1] == "codex-idle" {
        return aq_supervisor_host::session::launch::codex_idle(
            std::path::Path::new(&args[2]),
            args[3].as_bytes(),
        );
    }
    if args.len() == 3 && args[1] == "session-native" {
        return aq_supervisor_host::session::launch::native(std::path::Path::new(&args[2]));
    }
    if args.get(1).is_some_and(|s| s == "tool") {
        return aq_supervisor_host::tool::run(&args[2..]).await;
    }
    if args.len() == 2 && args[1] == "mcp" {
        return aq_supervisor_host::mcp::run().await;
    }
    #[cfg(feature = "supervisor_full_access")]
    if args.len() == 4 && args[1] == "repo" && args[2] == "sync" {
        let project = args[3]
            .parse()
            .context("usage: aq-supervisor-host repo sync PROJECT_ID")?;
        // repo sync errors are built for the agent (token masked, no placement), so show them.
        if let Err(error) =
            aq_supervisor_host::repo::sync(project, std::path::Path::new("/workspace")).await
        {
            eprintln!("repo sync failed: {error:#}");
            std::process::exit(1);
        }
        return Ok(());
    }
    if args.len() == 3 && args[1] == "serve" {
        return aq_supervisor_host::service::run(std::path::Path::new(&args[2])).await;
    }
    ensure!(
        args.len() == 3 && args[1] == "internal",
        "usage: aq-supervisor-host serve|internal CONFIG"
    );
    ensure!(
        unsafe { libc::geteuid() } == 0,
        "host requires separated root and native identities"
    );
    aq_supervisor_host::internal::run(std::path::Path::new(&args[2])).await
}
