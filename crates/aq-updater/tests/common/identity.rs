//! Whether this process can prepare the spool the way the updater does.
//!
//! As root, `spool::ensure_dirs` gives `requests/` the server's group
//! (`REQUESTS_GID`), which needs `CAP_CHOWN`. A rootless sandbox that runs as
//! UID 0 with no capabilities refuses that with EPERM, so the tests that
//! prepare the spool cannot run there. Everywhere else (a non-root runner,
//! which skips the chown, or real root) they run with all their assertions.
#![allow(dead_code)]

use aq_updater::spool::REQUESTS_GID;

/// `Some(reason)` when this process is UID 0 but may not give a directory
/// the requests group, `None` when the spool can be prepared. Probes with
/// the same `chown` the updater makes; any error other than EPERM panics.
pub fn spool_group_unsettable() -> Option<String> {
    if !nix::unistd::geteuid().is_root() {
        return None;
    }
    let t = tempfile::tempdir().unwrap();
    match nix::unistd::chown(
        t.path(),
        None,
        Some(nix::unistd::Gid::from_raw(REQUESTS_GID)),
    ) {
        Ok(()) => None,
        Err(nix::errno::Errno::EPERM) => Some(format!(
            "running as UID 0 without CAP_CHOWN: chown to group {REQUESTS_GID} is refused (EPERM), so the spool cannot be prepared"
        )),
        Err(e) => panic!("probing chown to group {REQUESTS_GID}: {e}"),
    }
}

/// Returns early from the calling test, with the reason on stderr, when the
/// spool cannot be prepared (see `spool_group_unsettable`).
#[macro_export]
macro_rules! skip_without_spool_group {
    () => {
        if let Some(reason) = $crate::common::identity::spool_group_unsettable() {
            eprintln!("SKIPPED: {reason}");
            return;
        }
    };
}
