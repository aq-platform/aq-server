//! Disposable source custody drills use the same custom-format PostgreSQL dump
//! and restore as aq-updater, plus a quiescent archive of the central Git root.
use aq_server::test_support::TestDb;
use serde_json::{Value, json};
use sqlx::ConnectOptions;
use std::{path::Path, process::Stdio, time::Instant};
use tokio::process::Command;

async fn pg(tool: &str, db: &TestDb, args: &[&str], dump: &Path) {
    let mut url = db.options().to_url_lossy();
    let mut command = if let Ok(container) = std::env::var("AQ_TEST_POSTGRES_CONTAINER") {
        // Use the CI service's PG17 client against its loopback database.
        let mut command = Command::new("docker");
        command.args(["exec", "-i", "--env", "PGPASSWORD", &container, tool]);
        command
    } else {
        Command::new(tool)
    };
    if let Some(encoded) = url.password() {
        // Decode the URI userinfo before handing it to libpq as a password.
        let query = reqwest::Url::parse(&format!(
            "http://localhost/?p={}",
            encoded.replace('+', "%2B")
        ))
        .unwrap();
        let (_, password) = query.query_pairs().next().unwrap();
        command.env("PGPASSWORD", password.as_ref());
    }
    url.set_password(None).unwrap();
    let options: Vec<_> = url
        .query_pairs()
        .filter(|(key, _)| key != "statement-cache-capacity")
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    url.query_pairs_mut().clear().extend_pairs(options);
    if tool == "pg_dump" {
        command.stdout(std::fs::File::create_new(dump).unwrap());
    } else {
        command
            .stdin(std::fs::File::open(dump).unwrap())
            .stdout(Stdio::null());
    }
    let result = command
        .arg("--no-password")
        .arg("--dbname")
        .arg(url.as_str())
        .args(args)
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
        .wait_with_output()
        .await
        .unwrap();
    assert!(
        result.status.success(),
        "{tool} failed: {}\n{}",
        result.status,
        String::from_utf8_lossy(&result.stderr)
    );
}

/// Replace the local source store from the saved archive and restore into an
/// empty database. The caller stops its private Git service before this call.
pub async fn restore_backup(db: &TestDb, source: &Path) -> (TestDb, Value) {
    let scratch = tempfile::tempdir().unwrap();
    let dump = scratch.path().join("database.dump");
    pg("pg_dump", db, &["--format=custom"], &dump).await;
    let database_bytes = tokio::fs::metadata(&dump).await.unwrap().len();
    assert!(database_bytes > 0, "pg_dump did not produce an archive");
    let archive = scratch.path().join("source.tar");
    let parent = source.parent().unwrap();
    let tar = Command::new("tar")
        .arg("-cf")
        .arg(&archive)
        .arg("-C")
        .arg(parent)
        .arg(source.file_name().unwrap())
        .status()
        .await
        .unwrap();
    assert!(tar.success());
    let restored = TestDb::create().await;
    let started = Instant::now();
    tokio::fs::remove_dir_all(source).await.unwrap();
    let tar = Command::new("tar")
        .arg("-xf")
        .arg(&archive)
        .arg("-C")
        .arg(parent)
        .status()
        .await
        .unwrap();
    assert!(tar.success());
    pg("pg_restore", &restored, &["--exit-on-error"], &dump).await;
    let metrics = json!({
        "database_bytes": database_bytes,
        "source_archive_bytes": tokio::fs::metadata(&archive).await.unwrap().len(),
        "restore_ms": started.elapsed().as_millis(),
    });
    (restored, metrics)
}

pub fn record(case: &str, metrics: Value, facts: Value) {
    let report = json!({
        "schema": "aq-git-custody-drill-1", "mode": "disposable_fixture",
        "case": case, "status": "pass", "metrics": metrics, "facts": facts,
        "aq_git_binary_sha256": std::env::var("AQ_TEST_GIT_CANDIDATE_SHA256").unwrap(),
    });
    println!("{report}");
    if let Some(directory) = std::env::var_os("AQ_GIT_CUSTODY_EVIDENCE_DIR") {
        let directory = Path::new(&directory);
        std::fs::create_dir_all(directory).unwrap();
        let path = directory.join(format!("{case}.json"));
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(&report).unwrap()).unwrap();
        std::fs::rename(tmp, path).unwrap();
    }
}
