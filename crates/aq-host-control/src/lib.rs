//! Host integration for `server.restart` and `server.deploy`.
//!
//! The AQ server never restarts itself and never touches the host's service
//! manager. It writes a request file into a spool directory, as it does for the
//! host updater, and a host program (the `aq-host-control` binary, run by
//! systemd or a compose service) carries it out and writes a receipt. The
//! server settles the operation from the receipt after it is back up, so a
//! restart that kills the server loses nothing.
//!
//! - [`protocol`]: operation kinds, typed errors, the request and receipt files.
//! - [`config`]: the server file's `[host_control]` section.
//! - [`guard`]: the refusals before a request is written (Settings off, an
//!   operation in progress, the cool-down).
//! - [`settle`]: a receipt, or none by the deadline, as an outcome.
//! - [`spool`]: the files.
//! - [`ancestry`]: a deploy commit must be an ancestor of `origin/main`.
//! - [`executor`]: the host's sequence, including rollback on a failed health check.
//! - [`host`]: the executor's steps as configured commands and an HTTP health check.
//! - [`logs`]: `server.logs`, a bounded, redacted tail of a log the host file names.
//! - [`output`]: a failed command's receipt detail: command, exit, redacted output tail.
//! - [`rollout`]: a failed supervisor rollout's probe and redacted log tail.
//! - [`scripts`]: which release's host scripts and daemon the next operation uses.
//! - [`reclaim`]: a disk reclaim order: what the host may delete, and its answer.
pub mod ancestry;
pub mod config;
pub mod exec;
pub mod executor;
pub mod guard;
pub mod host;
pub mod logs;
pub mod output;
pub mod protocol;
#[cfg(unix)]
pub mod reclaim;
pub mod repositories;
pub mod rollout;
pub mod scripts;
pub mod settle;
pub mod spool;

pub use protocol::{ErrorCode, Kind, Outcome, Receipt, Request, valid_commit};
