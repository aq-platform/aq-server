//! Keep the exact source receipts in the same snapshot as the database dump.

use super::{BACKUP_TIMEOUT, CMD_TIMEOUT, DB_ADMIN, DockerCli, SERVER_DB, SERVICE_POSTGRES};
use super::{RuntimeResult, digest_ref, failed};
use std::io::Write;
use std::path::Path;
use uuid::Uuid;

const HAS_LFS: &str = r"
SELECT to_regclass('public.lfs_source_receipts') IS NOT NULL AS aq_has_lfs \gset
\if :aq_has_lfs
    SELECT EXISTS(SELECT 1 FROM public.lfs_source_receipts WHERE released_at_ms IS NULL);
\else
    SELECT false;
\endif
";

const DUMP: &str = r#"
BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY;
SELECT to_regclass('public.lfs_source_receipts') IS NOT NULL AS aq_has_lfs \gset
\if :aq_has_lfs
    SELECT EXISTS(
        SELECT 1 FROM public.lfs_source_receipts r WHERE r.released_at_ms IS NULL
    ) AS aq_has_live_lfs \gset
    \if :aq_has_live_lfs
        SELECT NOT EXISTS(
            SELECT 1 FROM public.lfs_source_receipts r WHERE r.released_at_ms IS NULL
            AND NOT EXISTS(
                SELECT 1 FROM public.lfs_backup_references b
                WHERE b.receipt_id = r.receipt_id AND b.backup_id = :'aq_backup'
                  AND b.released_at_ms IS NULL
                  AND b.expires_at_ms > extract(epoch FROM now()) * 1000
            )
        ) AS aq_covered \gset
        \if :aq_covered
        \else
            DO $$ BEGIN RAISE EXCEPTION 'live LFS receipts changed during backup capture; retry the update'; END $$;
        \endif
    \endif
\endif
SELECT pg_export_snapshot() AS aq_snapshot \gset
\setenv AQ_UPGRADE_SNAPSHOT :aq_snapshot
\! pg_dump -w -Fc --snapshot="$AQ_UPGRADE_SNAPSHOT"
\if :SHELL_ERROR
    SELECT 1/0;
\endif
ROLLBACK;
"#;

const RELEASE: &str = r"
BEGIN;
SELECT pg_advisory_xact_lock(hashtextextended(:'aq_backup', 21012)) AS aq_backup_lock \gset
SELECT to_regclass('public.lfs_backup_references') IS NOT NULL AS aq_has_backups \gset
\if :aq_has_backups
    UPDATE public.lfs_backup_references SET released_at_ms = extract(epoch FROM now()) * 1000
    WHERE backup_id = :'aq_backup' AND released_at_ms IS NULL;
\endif
COMMIT;
";

const CAPTURE: &str = r#"
export PGPASSWORD="$(cat /run/secrets/server_database_password)"
export DATABASE_URL="postgres://aq_server@postgres:5432/aq_server"
exec aq-server capture-upgrade-sources --backup "$1"
"#;

/// The name is journaled before capture starts, so recovery can find and
/// release partial captures without a second journal or a sidecar file.
fn backup_id(path: &Path) -> Option<Uuid> {
    let name = path.file_name()?.to_str()?;
    let rest = name.get(16..)?.strip_prefix("-lfs-")?;
    Uuid::try_parse(rest.split_once('-')?.0).ok()
}

impl DockerCli {
    fn lfs_psql_argv(&self, sql: &str, backup: Uuid) -> Vec<std::ffi::OsString> {
        self.compose_argv(&[
            "exec",
            "-T",
            SERVICE_POSTGRES,
            "sh",
            "-ec",
            // psql keeps the snapshot open while its shell command runs.
            // Quiet mode leaves stdout entirely to pg_dump.
            "export PGUSER=\"$1\" PGDATABASE=\"$2\"; printf '%s\\n' \"$3\" | \
             psql -XwqtA -v ON_ERROR_STOP=1 -v aq_backup=\"$4\"",
            "aq-upgrade-backup",
            DB_ADMIN,
            SERVER_DB,
            sql,
            &backup.to_string(),
        ])
    }

    pub(super) async fn back_up_database_and_sources(
        &self,
        dest: &Path,
        helper_image: &str,
    ) -> RuntimeResult<u64> {
        let backup = backup_id(dest).ok_or_else(|| failed("missing LFS backup ID in dump name"))?;
        let has_lfs = self
            .compose(
                "check LFS receipts",
                self.lfs_psql_argv(HAS_LFS, backup),
                CMD_TIMEOUT,
            )
            .await?;
        match has_lfs.as_slice() {
            b"t\n" => self.capture_lfs_backup(backup, helper_image).await?,
            b"f\n" => {}
            _ => return Err(failed("unexpected output checking for LFS source receipts")),
        }
        self.dump(dest, self.lfs_psql_argv(DUMP, backup)).await
    }

    async fn capture_lfs_backup(&self, backup: Uuid, helper_image: &str) -> RuntimeResult<()> {
        let image = digest_ref(helper_image)?;
        // Run the already verified image with the server service's mounts
        // and network, without changing release.env or starting a listener.
        let mut compose = tempfile::NamedTempFile::new()
            .map_err(|e| failed(format!("cannot create backup Compose override: {e}")))?;
        writeln!(compose, "services:\n  server:\n    image: {image}")
            .map_err(|e| failed(format!("cannot write backup Compose override: {e}")))?;
        let mut argv = self.compose_argv(&["-f"]);
        argv.push(compose.path().into());
        argv.extend(super::os(&[
            "run",
            "--rm",
            "--no-deps",
            "--pull",
            "never",
            "-T",
            "--entrypoint",
            "/bin/sh",
            "server",
            "-ec",
            CAPTURE,
            "aq-upgrade-backup",
            &backup.to_string(),
        ]));
        self.compose("capture upgrade LFS sources", argv, BACKUP_TIMEOUT)
            .await
            .map(drop)
    }

    pub(super) async fn release_lfs_backup(&self, path: &Path) -> RuntimeResult<()> {
        let Some(backup) = backup_id(path) else {
            return Ok(());
        };
        self.compose(
            "release upgrade LFS sources",
            self.lfs_psql_argv(RELEASE, backup),
            CMD_TIMEOUT,
        )
        .await
        .map(drop)
    }
}
