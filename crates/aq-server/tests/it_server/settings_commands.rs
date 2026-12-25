//! S1: real command and listener routes over the role store and journal.
mod controls;
mod credentials;
mod git_admission;
mod host_exec;
mod removal;
mod stall;
mod stores;
mod values;
use crate::common::supervisor::supervisor_token;
use aq_server::{AppState, config::Config, identity::verifier_from_config, test_support::TestDb};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use chrono::{TimeZone, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;
use std::sync::Arc;
use tower::ServiceExt;
use uuid::Uuid;

const LEVEL: &str = "global.intelligence.profiles.standard-high";
const PILOT: &str = "global.intelligence.profiles.settings-pilot";
const JOURNAL: &str = "global.settings_journal";
const NOW: i64 = 1_000_000;

struct Fixture {
    _db: TestDb,
    state: AppState,
    pool: PgPool,
    admin: Router,
    machine: Router,
    owner: Uuid,
}

impl Fixture {
    async fn new() -> Self {
        Self::with_config(|_| {}).await
    }

    async fn with_config(configure: impl FnOnce(&mut Config)) -> Self {
        let db = TestDb::create().await;
        let store = db.store().await;
        let pool = db.pool().await;
        let now = Utc.timestamp_millis_opt(NOW).unwrap();
        let owner = store
            .bootstrap_owner("owner@localhost", "dev", "owner@localhost", now)
            .await
            .unwrap()
            .unwrap()
            .id;
        let mut config: Config = toml::from_str(
            r#"
format_version=1
environment="development"
[server]
admin_bind="127.0.0.1:0"
worker_bind="127.0.0.1:0"
public_origin="http://127.0.0.1:8080"
[auth]
mode="dev"
dev_email="owner@localhost"
[bootstrap]
owner_email="owner@localhost"
enabled=true
"#,
        )
        .unwrap();
        configure(&mut config);
        let state = AppState {
            internal_work: Default::default(),
            identity: verifier_from_config(&config.auth, reqwest::Client::new()),
            config: Arc::new(config),
            store,
            clock: Arc::new(move || now),
            agent_access: None,
            source_retention: None,
        };
        let admin = aq_server::build_admin_router(state.clone());
        let machine = aq_server::build_worker_router_with_owner_app(state.clone(), admin.clone());
        Self {
            _db: db,
            state,
            pool,
            admin,
            machine,
            owner,
        }
    }

    async fn request(
        &self,
        token: Option<&str>,
        method: &str,
        uri: &str,
        body: Value,
    ) -> (StatusCode, Value) {
        let (router, request) = match token {
            None => (&self.admin, Request::builder().header("X-AQ-Request", "1")),
            Some(token) => (
                &self.machine,
                Request::builder().header("authorization", format!("Bearer {token}")),
            ),
        };
        let response = router
            .clone()
            .oneshot(
                request
                    .method(method)
                    .uri(uri)
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body(), 1 << 20).await.unwrap();
        (
            status,
            serde_json::from_slice(&body)
                .unwrap_or_else(|_| panic!("{status} {uri}: {}", String::from_utf8_lossy(&body))),
        )
    }

    async fn command(
        &self,
        token: Option<&str>,
        name: &str,
        request: Value,
    ) -> (StatusCode, Value) {
        self.request(
            token,
            "POST",
            &format!("/api/v1/commands/settings.{name}"),
            request,
        )
        .await
    }

    async fn get(&self, token: Option<&str>, key: &str) -> Value {
        let (status, body) = self
            .command(token, "get", json!({"params":{"key":key}}))
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["key"], key);
        body
    }

    async fn snapshot(&self) -> aq_role_settings::Active {
        aq_role_settings::active_snapshot(&self.pool)
            .await
            .unwrap()
            .unwrap()
    }

    async fn project(&self, level: &str) -> Uuid {
        let project = Uuid::new_v4();
        let binding = json!({
            "schema_version": 1, "project_id": project, "name": "Settings project", "enabled": true,
            "repository_id": Uuid::new_v4(), "repository_binding_generation": 1,
            "repository_adapter_reference": "aq.git.configured",
            "graph_adapter_reference": "aq.graph.configured", "graph_workspace_id": Uuid::new_v4(),
            "default_intelligence": level,
            "allowed_node_ids": [], "allowed_worker_groups": [], "allowed_environments": [],
            "policy": {"identity":"policy", "revision":"1", "digest":"b".repeat(64)}, "context": [],
            "ceilings": {"permissions":[],"context_bytes":8192,"wall_time_ms":60000,
                "memory_bytes":268435456,"cpu_millis":60000,"process_limit":8,
                "cost_limit_microunits":null,"currency":null,"require_hard_cost_enforcement":false}
        });
        let binding: aq_server::project_bindings::domain::ProjectBinding =
            serde_json::from_value(binding).unwrap();
        sqlx::query("INSERT INTO project_execution_bindings(project_id,revision,binding,validated_at_ms,binding_observation) VALUES($1,1,$2,1,'{}')")
            .bind(project).bind(json!(binding)).execute(&self.pool).await.unwrap();
        project
    }
}

fn set(key: &str, value: Value, revision: &Value, reason: &str) -> Value {
    json!({"params":{"key":key,"value":value,"expected_revision":revision},
        "operation_id":Uuid::new_v4(),"reason":reason})
}

fn change_model(read: &Value, model: &str) -> String {
    let old = read["parsed"]["candidates"][0]["model"].as_str().unwrap();
    read["value"].as_str().unwrap().replace(old, model)
}

fn assert_refusal(response: (StatusCode, Value), status: StatusCode, code: &str) -> Value {
    assert_eq!(response.0, status, "{}", response.1);
    assert_eq!(response.1["code"], code);
    assert_eq!(response.1["effect"], "not_applied");
    let protocol: Value =
        serde_json::from_str(include_str!("../../../../protocol/commands/v1/schema.json")).unwrap();
    assert!(
        aq_agent_api::check(&protocol, &protocol["$defs"]["Refusal"], &response.1),
        "{}",
        response.1
    );
    response.1
}

#[tokio::test]
async fn owner_and_global_supervisor_activate_snapshots_and_journal_the_actual_caller() {
    let f = Fixture::new().await;
    let token = supervisor_token(&f.state, &f.pool, None).await;
    let first = f.get(None, LEVEL).await;
    assert!(first["value"].as_str().unwrap().contains("## Candidates"));
    assert_eq!(first["parsed"]["id"], "standard-high");
    assert_eq!(first, f.get(Some(&token), LEVEL).await);
    let before = f.snapshot().await.snapshot.digest().to_owned();
    let owner_set = set(
        LEVEL,
        json!(change_model(&first, "owner-model")),
        &first["revision"],
        "Owner edit",
    );
    let (status, owner) = f.command(None, "set", owner_set).await;
    assert_eq!(status, StatusCode::OK, "{owner}");
    assert_eq!(owner["previous_revision"], first["revision"]);
    assert_ne!(owner["revision"], first["revision"]);
    assert_ne!(owner["digest"], before);
    assert_eq!(owner["digest"], f.snapshot().await.snapshot.digest());
    let read = f.get(Some(&token), LEVEL).await;
    assert_eq!(read["parsed"]["candidates"][0]["model"], "owner-model");
    let supervisor_set = set(
        LEVEL,
        json!(change_model(&read, "supervisor-model")),
        &read["revision"],
        "Supervisor edit",
    );

    // A simultaneous retry sees the atomic receipt and cannot write a second journal row.
    let (a, b) = tokio::join!(
        f.command(Some(&token), "set", supervisor_set.clone()),
        f.command(Some(&token), "set", supervisor_set.clone()),
    );
    assert_eq!(a.0, StatusCode::OK, "{}", a.1);
    assert_eq!(b.0, StatusCode::OK, "{}", b.1);
    assert_ne!(a.1["replayed"], b.1["replayed"]);
    let mut original = a.1;
    original["replayed"] = b.1["replayed"].clone();
    assert_eq!(original, b.1);
    assert_ne!(original["revision"], owner["revision"]);
    assert_ne!(original["digest"], owner["digest"]);
    let active = f.snapshot().await;
    assert_eq!(original["digest"], active.snapshot.digest());
    assert_eq!(original["revision"], active.revision.to_string());
    assert_eq!(
        f.get(None, LEVEL).await["parsed"]["candidates"][0]["model"],
        "supervisor-model"
    );

    let operation: Uuid = serde_json::from_value(supervisor_set["operation_id"].clone()).unwrap();
    let actor: Uuid = sqlx::query_scalar("SELECT c.actor_id FROM supervisor_controls c JOIN global_supervisor_conversation g USING(conversation_id)")
        .fetch_one(&f.pool).await.unwrap();
    let journal = f.get(None, JOURNAL).await;
    let entries = journal["value"].as_array().unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[1]["caller_kind"], "owner");
    assert_eq!(entries[1]["caller_id"], json!(f.owner));
    assert!(entries[1]["on_behalf_of"].is_null());
    let first = &entries[0];
    for (field, value) in [
        ("caller_kind", json!("supervisor")),
        ("caller_id", json!(actor)),
        ("on_behalf_of", json!(f.owner)),
        ("operation_id", json!(operation)),
        ("reason", json!("Supervisor edit")),
        ("key", json!(LEVEL)),
        ("unit", json!(LEVEL)),
        ("previous_revision", read["revision"].clone()),
        ("revision", original["revision"].clone()),
        ("changed_fields", json!([LEVEL])),
        ("value", supervisor_set["params"]["value"].clone()),
    ] {
        assert_eq!(first[field], value, "{field}");
    }
    assert!(
        first["value_digest"]
            .as_str()
            .unwrap()
            .starts_with("sha256:")
    );
    let audit: Vec<(String, Uuid, String)> = sqlx::query_as(
        "SELECT caller_kind,caller_id,decision FROM command_audit WHERE command='settings.set' AND operation_id=$1",
    ).bind(operation).fetch_all(&f.pool).await.unwrap();
    assert_eq!(audit, vec![("supervisor".into(), actor, "allow".into()); 2]);
}

#[tokio::test]
async fn stale_conflicting_and_invalid_sets_leave_the_active_snapshot_unchanged() {
    let f = Fixture::new().await;
    let token = supervisor_token(&f.state, &f.pool, None).await;
    let level = f.get(None, LEVEL).await;
    let request = set(
        LEVEL,
        json!(change_model(&level, "updated-model")),
        &level["revision"],
        "Edit",
    );
    let (status, saved) = f.command(None, "set", request.clone()).await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    let active = f.snapshot().await;
    let stale = f
        .command(
            None,
            "set",
            set(
                LEVEL,
                request["params"]["value"].clone(),
                &level["revision"],
                "Stale",
            ),
        )
        .await;
    let stale = assert_refusal(stale, StatusCode::CONFLICT, "stale_revision");
    assert_eq!(stale["current_revision"], saved["revision"]);
    assert_eq!(stale["key"], LEVEL);
    assert_eq!(stale["unit"], LEVEL);

    let (status, replay) = f.command(None, "set", request.clone()).await;
    assert_eq!(status, StatusCode::OK, "{replay}");
    let mut expected = saved.clone();
    expected["replayed"] = json!(true);
    assert_eq!(replay, expected);

    let mut changed = request.clone();
    changed["params"]["value"] = json!("different content");
    let conflict = assert_refusal(
        f.command(None, "set", changed).await,
        StatusCode::CONFLICT,
        "operation_conflict",
    );
    assert_eq!(conflict["operation_id"], request["operation_id"]);
    let mut changed_reason = request.clone();
    changed_reason["reason"] = json!("Different reason");
    assert_refusal(
        f.command(None, "set", changed_reason).await,
        StatusCode::CONFLICT,
        "operation_conflict",
    );
    assert_refusal(
        f.command(Some(&token), "set", request).await,
        StatusCode::CONFLICT,
        "operation_conflict",
    );

    let invalid_markdown = level["value"]
        .as_str()
        .unwrap()
        .replace("| claude |", "| unknown-harness |");
    let invalid = f
        .command(
            None,
            "set",
            set(
                LEVEL,
                json!(invalid_markdown),
                &saved["revision"],
                "Invalid",
            ),
        )
        .await;
    let invalid = assert_refusal(invalid, StatusCode::BAD_REQUEST, "invalid_setting");
    let problems = invalid["problems"].as_array().unwrap();
    assert!(problems.iter().all(|p| p["key"] == LEVEL), "{problems:?}");
    assert!(
        problems
            .iter()
            .any(|p| p["message"].as_str().unwrap().contains("unknown harness")),
        "{problems:?}"
    );
    assert_eq!(f.snapshot().await, active);
    assert_eq!(f.get(None, LEVEL).await["revision"], saved["revision"]);
    assert_eq!(
        f.get(None, JOURNAL).await["value"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let operations: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM role_settings_operations")
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(operations, 1);
}

#[tokio::test]
async fn create_delete_listing_and_project_scope_use_the_normal_listener_routes() {
    let f = Fixture::new().await;
    let original = f.get(None, LEVEL).await;
    let markdown = original["value"]
        .as_str()
        .unwrap()
        .replace("id: standard-high", "id: settings-pilot");
    let request = set(PILOT, json!(markdown), &json!("0"), "Create pilot");
    let mut rest = request["params"].clone();
    rest["operation_id"] = request["operation_id"].clone();
    rest["reason"] = request["reason"].clone();
    let (status, created) = f.request(None, "PUT", "/api/v1/settings/value", rest).await;
    assert_eq!(status, StatusCode::OK, "{created}");
    assert_eq!(created["previous_revision"], "0");
    let project = f.project("settings-pilot").await;
    let global = supervisor_token(&f.state, &f.pool, None).await;
    let scoped = supervisor_token(&f.state, &f.pool, Some(project)).await;

    assert_refusal(
        f.request(
            Some(&global),
            "GET",
            &format!("/v1/supervisor/owner/api/v1/settings/value?key={PILOT}"),
            Value::Null,
        )
        .await,
        StatusCode::FORBIDDEN,
        "not_available",
    );

    let (status, read) = f
        .request(
            Some(&global),
            "GET",
            &format!("/v1/supervisor/settings/value?key={PILOT}"),
            Value::Null,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{read}");
    assert_eq!(read["value"], markdown);
    let drop = set(PILOT, Value::Null, &created["revision"], "Remove pilot");
    let refused = assert_refusal(
        f.command(None, "set", drop.clone()).await,
        StatusCode::BAD_REQUEST,
        "invalid_setting",
    );
    assert_eq!(refused["problems"][0]["key"], PILOT);
    assert!(
        refused["problems"][0]["message"]
            .as_str()
            .unwrap()
            .contains("project `Settings project`")
    );
    assert_eq!(f.get(None, PILOT).await["revision"], created["revision"]);

    let (status, page) = f
        .command(Some(&global), "list", json!({"params":{"prefix":"global"}}))
        .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    let entries = page["entries"].as_array().unwrap();
    let stored: Vec<(String, String, i64)> =
        sqlx::query_as("SELECT kind,id,revision FROM role_documents")
            .fetch_all(&f.pool)
            .await
            .unwrap();
    for (kind, id, revision) in stored {
        let collection = match kind.as_str() {
            "role" => "global.roles",
            "intelligence" => "global.intelligence.profiles",
            "execution" => "global.execution.profiles",
            _ => panic!("unknown document kind {kind}"),
        };
        let key = format!("{collection}.{id}");
        let revision = revision.to_string();
        assert!(
            entries
                .iter()
                .any(|e| e["key"] == key && e["revision"] == revision),
            "{key}"
        );
    }
    let (status, page) = f
        .command(Some(&scoped), "list", json!({"params":{"prefix":"global"}}))
        .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["entries"], json!([]));
    for key in [PILOT, "global.nonexistent"] {
        let missing = f
            .command(Some(&scoped), "get", json!({"params":{"key":key}}))
            .await;
        let missing = assert_refusal(missing, StatusCode::FORBIDDEN, "setting_forbidden");
        assert_eq!(missing["key"], key);
        assert_eq!(missing["needs"], "global_supervisor");
    }
    assert_refusal(
        f.command(Some(&scoped), "set", drop.clone()).await,
        StatusCode::FORBIDDEN,
        "setting_forbidden",
    );
    let unknown = assert_refusal(
        f.command(
            None,
            "get",
            json!({"params":{"key":"global.intelligence.profiles"}}),
        )
        .await,
        StatusCode::NOT_FOUND,
        "unknown_setting",
    );
    assert_eq!(unknown["nearest"]["prefix"], "global.intelligence.profiles");
    assert!(
        !unknown["nearest"]["children"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    sqlx::query(
        "UPDATE project_execution_bindings
         SET binding=jsonb_set(binding,'{default_intelligence}',to_jsonb('standard-high'::text))
         WHERE project_id=$1",
    )
    .bind(project)
    .execute(&f.pool)
    .await
    .unwrap();
    let (status, deleted) = f.command(None, "set", drop).await;
    assert_eq!(status, StatusCode::OK, "{deleted}");
    assert_refusal(
        f.command(None, "get", json!({"params":{"key":PILOT}}))
            .await,
        StatusCode::NOT_FOUND,
        "unknown_setting",
    );
}

#[tokio::test]
async fn journal_retention_keeps_replays_after_the_role_receipt_rolls_off() {
    let f = Fixture::new().await;
    let settings = aq_role_settings::settings(&f.pool).await.unwrap();
    let mut stored = json!(settings.limits);
    stored
        .as_object_mut()
        .unwrap()
        .remove("settings_journal_kept");
    sqlx::query("UPDATE role_settings SET limits=$1 WHERE singleton")
        .bind(stored)
        .execute(&f.pool)
        .await
        .unwrap();
    let loaded = aq_role_settings::settings(&f.pool).await.unwrap();
    assert_eq!(loaded.limits.settings_journal_kept, 5000);
    let limits = aq_role_settings::StoreLimits {
        operations_kept: 1,
        settings_journal_kept: 2,
        ..loaded.limits
    };
    aq_role_settings::save_limits(
        aq_role_settings::Writer::new(&f.pool, f.owner, NOW)
            .edit(settings.limits_revision, Uuid::new_v4()),
        &limits,
    )
    .await
    .unwrap();
    let level = f.get(None, LEVEL).await;
    let request = set(
        LEVEL,
        json!(change_model(&level, "first-model")),
        &level["revision"],
        "First",
    );
    let (status, first) = f.command(None, "set", request.clone()).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let level = f.get(None, LEVEL).await;
    let (status, second) = f
        .command(
            None,
            "set",
            set(
                LEVEL,
                json!(change_model(&level, "second-model")),
                &level["revision"],
                "Second",
            ),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{second}");
    let (status, replay) = f.command(None, "set", request).await;
    assert_eq!(status, StatusCode::OK, "{replay}");
    assert_eq!(replay["replayed"], true);
    assert_eq!(replay["revision"], first["revision"]);
    let level = f.get(None, LEVEL).await;
    let (status, third) = f
        .command(
            None,
            "set",
            set(
                LEVEL,
                json!(change_model(&level, "third-model")),
                &level["revision"],
                "Third",
            ),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{third}");
    let journal = f.get(None, JOURNAL).await;
    let entries = journal["value"].as_array().unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0]["revision"], third["revision"]);
    assert_eq!(entries[1]["revision"], second["revision"]);
}

#[cfg(feature = "scoped_playbooks")]
#[tokio::test]
async fn scoped_playbook_dashboard_settings_use_one_revision_per_key() {
    let f = Fixture::new().await;
    let project = f.project("standard-high").await;
    let prefix = format!("project.{project}");
    let path = "/api/v1/settings/value";
    let mut stale = Value::Null;
    for (key, default, change) in [
        (
            "global.playbooks.routing".to_owned(),
            json!("routing"),
            None,
        ),
        (
            "global.playbooks.delivery".to_owned(),
            json!("delivery"),
            None,
        ),
        (
            "global.playbooks.supervisor_fix_attempts".to_owned(),
            json!(3),
            Some(json!(4)),
        ),
        (
            "global.playbooks.max_run_depth".to_owned(),
            json!(3),
            Some(json!(5)),
        ),
        (format!("{prefix}.playbooks.routing"), json!(""), None),
        (format!("{prefix}.playbooks.delivery"), json!(""), None),
        (
            format!("{prefix}.delivery.renumber_migrations"),
            json!(false),
            Some(json!(true)),
        ),
        (
            format!("{prefix}.delivery.required_checks"),
            Value::Null,
            Some(json!([])),
        ),
        (
            format!("{prefix}.delivery.max_returns"),
            json!(3),
            Some(json!(0)),
        ),
        (
            format!("{prefix}.delivery.max_check_runs"),
            json!(5),
            Some(json!(2)),
        ),
        (
            "global.playbooks.sandbox_check_max_commands".to_owned(),
            json!(32),
            Some(json!(1)),
        ),
        (
            "global.playbooks.sandbox_check_max_command_bytes".to_owned(),
            json!(4096),
            Some(json!(0)),
        ),
        (
            format!("{prefix}.sandbox_check"),
            json!([]),
            Some(json!(["cargo test"])),
        ),
        (
            format!("{prefix}.node_check"),
            json!([]),
            Some(json!(["pg_isready"])),
        ),
        (
            format!("{prefix}.node_check_limit_secs"),
            json!(600),
            Some(json!(0)),
        ),
    ] {
        let read = format!("{path}?key={key}");
        let (status, current) = f.request(None, "GET", &read, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{current}");
        assert_eq!(current["key"], key);
        assert_eq!(current["value"], default);
        assert_eq!(current["revision"], "0");
        if let Some(value) = change {
            let body = json!({"key":key, "value":value, "expected_revision":current["revision"], "operation_id":Uuid::new_v4()});
            let (status, receipt) = f.request(None, "PUT", path, body.clone()).await;
            assert_eq!(status, StatusCode::OK, "{receipt}");
            assert_eq!(receipt["key"], key);
            assert_eq!(receipt["previous_revision"], current["revision"]);
            assert!(receipt["revision"].is_string());
            let (_, saved) = f.request(None, "GET", &read, Value::Null).await;
            assert_eq!(saved["revision"], receipt["revision"]);
            assert_eq!(saved["value"], value);
            stale = body;
        }
    }
    stale["operation_id"] = json!(Uuid::new_v4());
    stale["value"] = json!(["changed"]);
    let (status, conflict) = f.request(None, "PUT", path, stale).await;
    assert_eq!(status, StatusCode::CONFLICT, "{conflict}");
}
