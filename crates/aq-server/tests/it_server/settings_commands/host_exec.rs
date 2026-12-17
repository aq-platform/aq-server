use super::*;
use aq_host_control::exec::{self, Request as HostRequest, Result as Outcome, Status};
use std::path::Path;
use tokio::{
    io::AsyncReadExt,
    net::UnixListener,
    time::{Duration, timeout},
};

const KEY: &str = "global.supervisor_limits.host_exec_enabled";
const ROUTE: &str = "/api/v1/commands/host.exec";

fn payload(id: Uuid, command: &str) -> Value {
    json!({"operation_id":id,"reason":"Inspect host health","params":{"command":command,"cwd":"/tmp"}})
}

async fn fixture(socket: &Path) -> (Fixture, String) {
    let f = Fixture::with_config(|config| {
        config.host_control = Some(
            toml::from_str(&format!(
                "spool_dir='/tmp'\nexec_socket={:?}",
                socket.to_string_lossy(),
            ))
            .unwrap(),
        );
    })
    .await;
    let token = supervisor_token(&f.state, &f.pool, None).await;
    (f, token)
}

async fn switch(f: &Fixture, enabled: bool) {
    let revision = f.get(None, KEY).await["revision"].clone();
    let (status, result) = f
        .command(
            None,
            "set",
            set(
                KEY,
                json!(u64::from(enabled)),
                &revision,
                "Owner host access",
            ),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{result}");
}

#[tokio::test]
async fn only_global_supervisor_discovers_or_invokes_host_exec() {
    let f = Fixture::new().await;
    let global = supervisor_token(&f.state, &f.pool, None).await;
    let project = f.project("standard-high").await;
    let scoped = supervisor_token(&f.state, &f.pool, Some(project)).await;
    for (token, allowed) in [
        (Some(global.as_str()), true),
        (Some(scoped.as_str()), false),
        (None, false),
    ] {
        let (status, catalog) = f
            .request(token, "GET", "/api/v1/commands?all=true", Value::Null)
            .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            catalog["commands"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c["name"] == "host.exec"),
            allowed
        );
        if !allowed {
            assert_refusal(
                f.request(token, "POST", ROUTE, payload(Uuid::new_v4(), "pwd"))
                    .await,
                StatusCode::FORBIDDEN,
                "scope_denied",
            );
        }
    }
}

#[tokio::test]
async fn defaults_off_and_supervisor_cannot_enable_through_field_or_unit() {
    let f = Fixture::new().await;
    let token = supervisor_token(&f.state, &f.pool, None).await;
    let config = f.get(Some(&token), KEY).await;
    assert_eq!(config["value"], 0);
    assert_eq!(config["class"], "owner_write");
    let op = Uuid::new_v4();
    let body = payload(op, "pwd");
    let disabled = f.request(Some(&token), "POST", ROUTE, body.clone()).await;
    assert_eq!(disabled.0, StatusCode::FORBIDDEN);
    assert_eq!(disabled.1["status"], "disabled");
    let unit_key = "global.supervisor_limits";
    let unit = f.get(Some(&token), unit_key).await;
    let mut whole = unit["value"].clone();
    whole["host_exec_enabled"] = json!(1);
    for (key, value) in [(KEY, json!(1)), (unit_key, whole)] {
        let refusal = assert_refusal(
            f.command(
                Some(&token),
                "set",
                set(key, value, &unit["revision"], "Enable host access"),
            )
            .await,
            StatusCode::FORBIDDEN,
            "setting_forbidden",
        );
        assert_eq!(refusal["key"], KEY);
    }
    switch(&f, true).await;
    assert_eq!(f.request(Some(&token), "POST", ROUTE, body).await, disabled);
    let refused = f
        .request(
            Some(&token),
            "POST",
            ROUTE,
            payload(Uuid::new_v4(), "cat /home/aq/.codex/auth.json"),
        )
        .await;
    assert_eq!(refused.0, StatusCode::FORBIDDEN);
    assert_eq!(refused.1["status"], "credential_path");
}

#[tokio::test]
async fn concurrent_replay_runs_once_and_records_owner_visible_activity() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("host.sock");
    let host = UnixListener::bind(&socket).unwrap();
    let (f, token) = fixture(&socket).await;
    switch(&f, true).await;
    let op = Uuid::new_v4();
    let body = payload(op, "printf 'check'");
    let called = async {
        let (mut stream, _) = timeout(Duration::from_secs(3), host.accept())
            .await
            .unwrap()
            .unwrap();
        let actual: HostRequest = exec::read_frame(&mut stream).await.unwrap();
        assert_eq!(actual.command, "printf 'check'");
        assert_eq!(actual.cwd.as_deref(), Some("/tmp"));
        let mut outcome = Outcome::empty(Status::Exited, actual.cwd);
        outcome.exit_code = Some(7);
        outcome.duration_ms = 35;
        outcome.stdout = "check".into();
        exec::write_frame(&mut stream, &outcome).await.unwrap();
    };
    let (a, b, ()) = tokio::join!(
        f.request(Some(&token), "POST", ROUTE, body.clone()),
        f.request(Some(&token), "POST", ROUTE, body.clone()),
        called,
    );
    assert_eq!(a, b);
    assert_eq!(a.0, StatusCode::OK, "{a:?}");
    assert_eq!(a.1["exit_code"], 7);
    assert_eq!(a.1["stdout"], "check");
    assert_eq!(f.request(Some(&token), "POST", ROUTE, body).await, a);
    assert!(
        timeout(Duration::from_millis(30), host.accept())
            .await
            .is_err()
    );
    let conflict = f
        .request(Some(&token), "POST", ROUTE, payload(op, "pwd"))
        .await;
    assert_refusal(conflict, StatusCode::CONFLICT, "operation_conflict");
    let records: Vec<Value> = sqlx::query_scalar("SELECT target FROM command_audit WHERE command='host.exec' AND operation_id=$1 AND decision='allow'")
        .bind(op).fetch_all(&f.pool).await.unwrap();
    assert_eq!(records.len(), 3);
    for record in records {
        assert_eq!(record["command"], "printf 'check'");
        assert_eq!(record["reason"], "Inspect host health");
        assert_eq!(record["cwd"], "/tmp");
        assert_eq!(record["exit_code"], 7);
        assert_eq!(record["duration_ms"], 35);
        assert_eq!(
            record["output_digest"],
            aq_command_registry::digest(&json!(["check", ""]))
        );
        assert!(record.get("stdout").is_none());
    }
    let conversation: Uuid = sqlx::query_scalar(
        "SELECT conversation_id FROM global_supervisor_conversation WHERE singleton",
    )
    .fetch_one(&f.pool)
    .await
    .unwrap();
    let path = format!("/api/supervisors/{conversation}/activity");
    let (status, activity) = f.request(None, "GET", &path, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{activity}");
    assert!(
        activity["recent_actions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["command_name"] == "host.exec" && a["outcome"] == "failed")
    );
}

#[tokio::test]
async fn disabling_cancels_an_active_call_even_after_reenable() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("host.sock");
    let host = UnixListener::bind(&socket).unwrap();
    let (f, token) = fixture(&socket).await;
    switch(&f, true).await;
    let operation = Uuid::new_v4();
    let running = f.request(Some(&token), "POST", ROUTE, payload(operation, "sleep 30"));
    let host_and_owner = async {
        let (mut stream, _) = timeout(Duration::from_secs(3), host.accept())
            .await
            .unwrap()
            .unwrap();
        let request: HostRequest = exec::read_frame(&mut stream).await.unwrap();
        switch(&f, false).await;
        switch(&f, true).await;
        assert_eq!(
            timeout(Duration::from_secs(3), stream.read_u8())
                .await
                .unwrap()
                .unwrap(),
            1
        );
        exec::write_frame(&mut stream, &Outcome::empty(Status::Cancelled, request.cwd))
            .await
            .unwrap();
    };
    let (result, ()) = tokio::join!(running, host_and_owner);
    assert_eq!(result.0, StatusCode::OK, "{result:?}");
    assert_eq!(result.1["status"], "cancelled");
    let latched: bool = sqlx::query_scalar(
        "SELECT cancel_requested FROM host_exec_operations WHERE operation_id=$1",
    )
    .bind(operation)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert!(latched);
}
