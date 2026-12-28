use super::*;

#[tokio::test]
async fn failures_name_the_command_and_keep_stderr() {
    use std::os::unix::fs::PermissionsExt;
    let t = tempfile::tempdir().unwrap();
    let fake = t.path().join("docker");
    crate::test_support::write_stub(&fake, "#!/bin/sh\necho \"boom: $1\" >&2\nexit 7\n");
    let c = cli().with_docker_binary(fake.clone());
    let e = c.pull(IMAGE).await.unwrap_err();
    let RuntimeError::Failed(m) = e else {
        panic!("{e:?}")
    };
    assert!(m.contains("docker pull") && m.contains("boom: pull"), "{m}");
    let e = c.pull("nginx:latest").await.unwrap_err();
    assert!(matches!(e, RuntimeError::Failed(_)), "{e:?}");

    // backup streams stdout into a new 0600 file and fsyncs it.
    crate::test_support::write_stub(
        &fake,
        "#!/bin/sh\ncase \"$*\" in\n         *'SELECT EXISTS(SELECT 1 FROM public.lfs_source_receipts'*) echo f ;;\n         *pg_export_snapshot*) printf 'PGDMP-data' ;;\nesac\n",
    );
    let dest = t.path().join(backup_name());
    let c = DockerCli {
        release_env: t.path().join("release.env"),
        ..cli().with_docker_binary(fake.clone())
    };
    assert_eq!(c.backup(&dest, IMAGE).await.unwrap(), 10);
    assert_eq!(std::fs::read(&dest).unwrap(), b"PGDMP-data");
    let mode = std::fs::metadata(&dest).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600, "{mode:o}");
    // ...and never touches an existing file.
    assert!(c.backup(&dest, IMAGE).await.is_err());
    assert_eq!(std::fs::read(&dest).unwrap(), b"PGDMP-data");
    // A failing dump removes the partial file it created.
    crate::test_support::write_stub(
        &fake,
        "#!/bin/sh\ncase \"$*\" in\n         *'SELECT EXISTS(SELECT 1 FROM public.lfs_source_receipts'*) echo f ;;\n         *pg_export_snapshot*) printf 'partial'; echo 'pg_dump: error: disk full' >&2; exit 1 ;;\nesac\n",
    );
    let dest2 = t.path().join(backup_name());
    let e = c.backup(&dest2, IMAGE).await.unwrap_err();
    assert!(
        e.to_string().contains("pg_dump") && e.to_string().contains("disk full"),
        "{e}"
    );
    assert!(!dest2.exists());
}

fn backup_name() -> String {
    format!(
        "20261228T000000Z-lfs-{}-0.1.0-0.1.1.dump",
        uuid::Uuid::new_v4().simple()
    )
}

#[tokio::test]
async fn live_receipts_require_successful_source_capture_before_dumping() {
    let t = tempfile::tempdir().unwrap();
    let fake = t.path().join("docker");
    crate::test_support::write_stub(
        &fake,
        "#!/bin/sh\ncase \"$*\" in\n         *'SELECT EXISTS(SELECT 1 FROM public.lfs_source_receipts'*) echo t ;;\n         *capture-upgrade-sources*) echo 'error: LFS source is missing' >&2; exit 2 ;;\n         *pg_export_snapshot*) printf 'PGDMP-without-source-custody' ;;\nesac\n",
    );
    let c = DockerCli {
        release_env: t.path().join("release.env"),
        ..cli().with_docker_binary(fake)
    };
    let path = t.path().join(backup_name());
    let error = c.backup(&path, IMAGE).await.unwrap_err();
    assert!(error.to_string().contains("LFS source is missing"));
    assert!(!path.exists());
}
