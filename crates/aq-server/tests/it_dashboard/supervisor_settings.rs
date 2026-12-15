use crate::common::{roles, selection, supervisor::supervisor_token};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

const PROJECT: Uuid = Uuid::from_u128(1);
const OTHER: Uuid = Uuid::from_u128(4);
const CONFIRMED: &str = "confirmed_completion";
const NOT_TRACKED: &str = "not_tracked";

struct Fixture {
    env: selection::Env,
    machine: Router,
    scoped: String,
    global: String,
}

impl Fixture {
    async fn new() -> Self {
        let env = selection::setup(false).await;
        selection::bind(&env).await;
        let scoped = supervisor_token(&env.state, &env.pool, Some(PROJECT)).await;
        let global = supervisor_token(&env.state, &env.pool, None).await;
        #[cfg(all(feature = "scoped_playbooks", feature = "supervisor_full_access"))]
        let machine =
            aq_server::build_worker_router_with_owner_app(env.state.clone(), env.app.clone());
        #[cfg(not(all(feature = "scoped_playbooks", feature = "supervisor_full_access")))]
        let machine = aq_server::build_worker_router(env.state.clone());
        Self {
            env,
            machine,
            scoped,
            global,
        }
    }

    async fn create_other(&self) {
        let mut binding = self.env.body.clone();
        binding["project_id"] = json!(OTHER);
        let (status, body) = self
            .command(None, "set", set(&key(OTHER, "binding"), binding, "0"))
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    async fn command(
        &self,
        token: Option<&str>,
        command: &str,
        body: Value,
    ) -> (StatusCode, Value) {
        self.request(
            token,
            "POST",
            &format!("/api/v1/commands/settings.{command}"),
            body,
        )
        .await
    }

    async fn request(
        &self,
        token: Option<&str>,
        method: &str,
        path: &str,
        body: Value,
    ) -> (StatusCode, Value) {
        let (app, request) = match token {
            Some(token) => (
                &self.machine,
                Request::builder().header("authorization", format!("Bearer {token}")),
            ),
            None => (
                &self.env.app,
                Request::builder().header("x-aq-request", "1"),
            ),
        };
        let body = if body.is_null() {
            Body::empty()
        } else {
            Body::from(body.to_string())
        };
        let response = app
            .clone()
            .oneshot(
                request
                    .method(method)
                    .uri(path)
                    .header("content-type", "application/json")
                    .body(body)
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 262144).await.unwrap();
        (
            status,
            serde_json::from_slice(&bytes)
                .unwrap_or_else(|_| json!(String::from_utf8_lossy(&bytes))),
        )
    }

    async fn get(&self, token: Option<&str>, key: &str) -> Value {
        let (status, body) = self
            .command(token, "get", json!({"params":{"key":key}}))
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }

    async fn apply(&self, token: Option<&str>, key: &str, value: Value, revision: &str) -> Value {
        let (status, body) = self.command(token, "set", set(key, value, revision)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }
}

fn key(project: Uuid, path: &str) -> String {
    format!("project.{project}.{path}")
}

fn set(key: &str, value: Value, revision: &str) -> Value {
    json!({"params":{"key":key,"value":value,"expected_revision":revision},
        "operation_id":Uuid::new_v4(),"reason":"Update project settings"})
}

fn refuse(response: (StatusCode, Value), status: StatusCode, code: &str) -> Value {
    assert_eq!(response.0, status, "{}", response.1);
    assert_eq!(response.1["code"], code, "{}", response.1);
    response.1
}

#[tokio::test]
async fn project_binding_field_writes_keep_history_and_supervisor_identity() {
    let f = Fixture::new().await;
    let scoped = Some(f.scoped.as_str());
    let binding = key(PROJECT, "binding");
    let level = key(PROJECT, "binding.default_intelligence");
    let before = f.get(scoped, &binding).await;
    assert_eq!(before["revision"], "1");
    assert_eq!(before["value"]["default_intelligence"], "standard-high");
    let request = set(&level, json!(roles::DEFAULT_LEVEL), "1");
    let operation = request["operation_id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let (status, saved) = f.command(scoped, "set", request.clone()).await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(saved["previous_revision"], "1");
    assert_eq!(saved["revision"], "2");
    let mut expected = before["value"].clone();
    expected["default_intelligence"] = json!(roles::DEFAULT_LEVEL);
    assert_eq!(f.get(scoped, &binding).await["value"], expected);
    let history: (Value, Uuid) = sqlx::query_as(
        "SELECT record,actor_id FROM project_execution_binding_history WHERE project_id=$1 AND revision=2",
    ).bind(PROJECT).fetch_one(&f.env.pool).await.unwrap();
    assert_eq!(
        history.0["binding"]["default_intelligence"],
        roles::DEFAULT_LEVEL
    );
    assert_eq!(history.0["validation"]["repository"], "verified");
    assert_eq!(history.0["validation"]["graph"], "verified");
    let actor: Uuid = sqlx::query_scalar(
        "SELECT c.actor_id FROM supervisor_controls c JOIN supervisor_conversation_ids i USING(conversation_id) WHERE i.project_id=$1",
    ).bind(PROJECT).fetch_one(&f.env.pool).await.unwrap();
    let journal: (String, Uuid, Uuid, Uuid, Vec<String>) = sqlx::query_as(
        "SELECT caller_kind,caller_id,project_id,on_behalf_of,changed_fields FROM settings_journal WHERE operation_id=$1",
    ).bind(operation).fetch_one(&f.env.pool).await.unwrap();
    assert_eq!(
        journal,
        (
            "supervisor".into(),
            actor,
            PROJECT,
            history.1,
            vec![level.clone()]
        )
    );
    assert_eq!(f.command(scoped, "set", request).await.1["replayed"], true);
    let stale = refuse(
        f.command(scoped, "set", set(&level, json!("standard-high"), "1"))
            .await,
        StatusCode::CONFLICT,
        "stale_revision",
    );
    assert_eq!(stale["current_revision"], "2");

    // A whole binding replacement can change a delegable field and add a role note.
    expected["default_intelligence"] = json!("standard-high");
    expected["role_notes"]["developer"] = json!("Keep the project test focused.");
    f.apply(scoped, &binding, expected.clone(), "2").await;
    assert_eq!(f.get(scoped, &binding).await["value"], expected);
    let note = key(PROJECT, "binding.role_notes.developer");
    f.apply(scoped, &note, Value::Null, "3").await;
    assert_eq!(f.get(scoped, &note).await["value"], Value::Null);

    #[cfg(feature = "project_environments")]
    {
        let environment = key(PROJECT, "binding.default_environment");
        assert!(
            f.get(scoped, &environment).await["schema"]["enum"]
                .as_array()
                .unwrap()
                .contains(&json!(roles::ENVIRONMENT))
        );
        f.apply(scoped, &environment, json!(roles::ENVIRONMENT), "4")
            .await;
        assert_eq!(
            f.get(scoped, &environment).await["value"],
            roles::ENVIRONMENT
        );
    }
}

#[tokio::test]
async fn project_scope_and_reference_choices_follow_the_catalog() {
    let f = Fixture::new().await;
    f.create_other().await;
    let scoped = Some(f.scoped.as_str());
    for path in [
        "binding.allowed_environments",
        "binding.ceilings.wall_time_ms",
    ] {
        let field = key(PROJECT, path);
        let refused = refuse(
            f.command(scoped, "set", set(&field, json!([]), "1")).await,
            StatusCode::FORBIDDEN,
            "setting_forbidden",
        );
        assert_eq!(refused["key"], field);
        assert_eq!(refused["class"], "project");
        assert_eq!(refused["needs"], "global_supervisor");
    }
    for inaccessible in [
        key(OTHER, "binding.default_intelligence"),
        "global.intelligence.profiles.standard-high".into(),
    ] {
        refuse(
            f.command(scoped, "get", json!({"params":{"key":inaccessible}}))
                .await,
            StatusCode::FORBIDDEN,
            "setting_forbidden",
        );
        refuse(
            f.command(
                scoped,
                "set",
                set(&inaccessible, json!("standard-medium"), "1"),
            )
            .await,
            StatusCode::FORBIDDEN,
            "setting_forbidden",
        );
    }
    let (status, page) = f
        .command(scoped, "list", json!({"params":{"depth":"fields"}}))
        .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    let entries = page["entries"].as_array().unwrap();
    assert!(!entries.is_empty());
    assert!(
        entries
            .iter()
            .all(|e| e["key"].as_str().unwrap().starts_with(&key(PROJECT, "")))
    );
    let entry = |path| {
        entries
            .iter()
            .find(|e| e["key"] == key(PROJECT, path))
            .unwrap()
    };
    let levels = entry("binding.default_intelligence");
    assert_eq!(levels["access"]["write"], true);
    assert_eq!(
        entry("binding.allowed_environments")["access"]["write"],
        false
    );
    assert!(
        entry("binding.default_role")["schema"]["enum"]
            .as_array()
            .unwrap()
            .contains(&json!("developer"))
    );
    assert!(
        entry("binding.role_notes")["schema"]["propertyNames"]["enum"]
            .as_array()
            .unwrap()
            .contains(&json!("developer"))
    );
    let level = key(PROJECT, "binding.default_intelligence");
    let invalid = refuse(
        f.command(scoped, "set", set(&level, json!("unknown-level"), "1"))
            .await,
        StatusCode::BAD_REQUEST,
        "invalid_setting",
    );
    assert_eq!(invalid["problems"][0]["key"], level);
    let problem = invalid["problems"][0]["message"].as_str().unwrap();
    for valid in levels["schema"]["enum"].as_array().unwrap() {
        assert!(problem.contains(valid.as_str().unwrap()), "{problem}");
    }
    let (status, page) = f
        .command(scoped, "list", json!({"params":{"project_id":OTHER}}))
        .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["entries"], json!([]));
    let mut replacement = f.get(scoped, &key(PROJECT, "binding")).await["value"].clone();
    replacement["ceilings"]["wall_time_ms"] = json!(50000);
    refuse(
        f.command(
            scoped,
            "set",
            set(&key(PROJECT, "binding"), replacement, "1"),
        )
        .await,
        StatusCode::FORBIDDEN,
        "setting_forbidden",
    );
}

#[tokio::test]
async fn project_delivery_reporting_restores_inheritance_and_replays() {
    let f = Fixture::new().await;
    let scoped = Some(f.scoped.as_str());
    let parent = key(PROJECT, "delivery_reporting");
    let child = key(PROJECT, "delivery_reporting.work_classes.feature%2einitial");
    f.apply(scoped, &parent, json!({"kind":CONFIRMED}), "0")
        .await;
    assert_eq!(f.get(scoped, &child).await["inherited_from"], parent);
    f.apply(scoped, &child, json!({"kind":NOT_TRACKED}), "0")
        .await;
    let overridden = f.get(scoped, &child).await;
    assert_eq!(overridden["effective"], json!({"kind":NOT_TRACKED}));
    assert!(overridden.get("inherited_from").is_none());
    let restore = set(&child, Value::Null, "1");
    let (status, saved) = f.command(scoped, "set", restore.clone()).await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    let read = f.get(scoped, &child).await;
    assert_eq!(read["revision"], "2");
    assert_eq!(read["value"], Value::Null);
    assert_eq!(read["effective"], json!({"kind":CONFIRMED}));
    assert_eq!(read["inherited_from"], parent);
    let (_, page) = f
        .command(scoped, "list", json!({"params":{"prefix":parent}}))
        .await;
    assert!(
        page["entries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["key"] == child)
    );

    let operation: Uuid = restore["operation_id"].as_str().unwrap().parse().unwrap();
    sqlx::query("DELETE FROM settings_journal WHERE operation_id=$1")
        .bind(operation)
        .execute(&f.env.pool)
        .await
        .unwrap();
    let (status, replay) = f.command(scoped, "set", restore.clone()).await;
    assert_eq!(status, StatusCode::OK, "{replay}");
    assert_eq!(replay["replayed"], true);
    refuse(
        f.command(Some(&f.global), "set", restore).await,
        StatusCode::CONFLICT,
        "operation_conflict",
    );
}

#[tokio::test]
async fn project_settings_allow_global_supervisor_and_owner_writes() {
    let f = Fixture::new().await;
    f.create_other().await;
    let scoped = Some(f.scoped.as_str());
    let slot = key(OTHER, &format!("manual_slots.{}", f.env.node));
    sqlx::query(
        "INSERT INTO manual_worker_reports(node_id,max_slots,observed_at_ms) VALUES ($1,2,$2)",
    )
    .bind(f.env.node)
    .bind(chrono::Utc::now().timestamp_millis())
    .execute(&f.env.pool)
    .await
    .unwrap();
    for (token, rev, name) in [
        (Some(f.global.as_str()), "1", "Global edit"),
        (None, "2", "Owner edit"),
    ] {
        let binding = key(OTHER, "binding");
        let mut value = f.get(token, &binding).await["value"].clone();
        value["name"] = json!(name);
        value["ceilings"]["wall_time_ms"] = json!(if rev == "1" { 50000 } else { 55000 });
        f.apply(token, &binding, value.clone(), rev).await;
        assert_eq!(f.get(token, &binding).await["value"], value);
        let revision = if rev == "1" { "0" } else { "1" };
        for path in [
            "delivery_reporting",
            "delivery_reporting.work_classes.review",
        ] {
            f.apply(
                token,
                &key(OTHER, path),
                json!({"kind":CONFIRMED}),
                revision,
            )
            .await;
        }
        let slots = if rev == "1" { 1 } else { 2 };
        f.apply(token, &slot, json!(slots), revision).await;
        assert_eq!(f.get(token, &slot).await["value"], slots);
    }
    let state = key(PROJECT, "state");
    assert_eq!(
        f.get(scoped, &state).await["value"],
        json!({"enabled":true,"paused":null})
    );
    let supervisor = key(PROJECT, "supervisor");
    assert_eq!(f.get(scoped, &supervisor).await["value"]["enabled"], true);
    for (path, control) in [(state, "project.pause"), (supervisor, "supervisor.set")] {
        let read_only = refuse(
            f.command(None, "set", set(&path, json!(false), "0")).await,
            StatusCode::FORBIDDEN,
            "read_only_setting",
        );
        assert_eq!(read_only["use"], control);
    }
}

#[tokio::test]
async fn project_legacy_replacements_resolve_in_the_settings_catalog() {
    let f = Fixture::new().await;
    let mut entries = Vec::new();
    let mut after = Value::Null;
    loop {
        let mut params = json!({"depth":"fields", "limit":200});
        if !after.is_null() {
            params["after"] = after;
        }
        let (status, page) = f.command(None, "list", json!({"params":params})).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        entries.extend(page["entries"].as_array().unwrap().iter().cloned());
        after = page["next_after"].clone();
        if after.is_null() {
            break;
        }
    }
    let mut checked = 0;
    for spec in aq_server::commands::registry().commands() {
        let Some(replacement) = spec.replaced_by else {
            continue;
        };
        // Collection replacements name a discoverable parent; project placeholders
        // use the real bound project, so binding and reporting units must exist.
        let key = replacement
            .key
            .replace("project.<id>", &format!("project.{PROJECT}"));
        let key = key
            .strip_suffix(".<id>")
            .or_else(|| key.strip_suffix(".<node_id>"))
            .unwrap_or(&key);
        assert!(
            entries.iter().any(|entry| entry["key"] == key),
            "{}: {key}",
            spec.name
        );
        checked += 1;
    }
    assert_eq!(checked, 36);
}

// The limited supervisor build retains the nest only for sources and runs.
#[cfg(not(feature = "supervisor_full_access"))]
#[tokio::test]
async fn project_and_global_supervisors_use_only_non_settings_admin_paths() {
    let f = Fixture::new().await;
    for token in [&f.scoped, &f.global] {
        for settings in [
            "routing",
            "routing-document",
            "intelligence-profiles",
            "intelligence-profiles/standard-high",
            "internal-work",
            "internal-work/operations/00000000-0000-0000-0000-000000000001",
            "source-retention-limits",
            "node-limits",
            "unknown",
        ] {
            let path = format!("/v1/supervisor/admin/api/settings/{settings}");
            for method in ["GET", "POST", "PUT", "DELETE", "PATCH", "HEAD", "OPTIONS"] {
                assert_eq!(
                    f.request(Some(token), method, &path, Value::Null).await.0,
                    StatusCode::NOT_FOUND,
                    "{method} {path}"
                );
            }
        }
        for path in [
            "/v1/supervisor/admin/api/playbooks/sources",
            "/v1/supervisor/admin/api/internal-work/runs",
        ] {
            let (status, body) = f.request(Some(token), "GET", path, Value::Null).await;
            assert_eq!(status, StatusCode::OK, "{path}: {body}");
        }
    }
    assert_eq!(
        f.request(
            Some(&f.scoped),
            "POST",
            "/v1/supervisor/admin/api/playbooks/sources",
            json!({})
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
}

#[test]
fn manual_slots_maximum_matches_the_published_catalog() {
    let generated = aq_server::commands::document();
    let published: Value = serde_json::from_str(include_str!(
        "../../../../protocol/commands/v1/commands.json"
    ))
    .unwrap();
    let owner = |catalog: &Value| {
        catalog["commands"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["name"] == "session.manual.slots.set")
            .unwrap()["principals"]["owner"]
            .clone()
    };
    let slots = owner(&generated);
    assert_eq!(
        slots["params_schema"]["properties"]["slots"]["maximum"],
        1024
    );
    assert_eq!(owner(&published), slots);
}

#[cfg(feature = "scoped_playbooks")]
#[tokio::test]
async fn authenticated_library_actions_are_scoped_and_cannot_use_legacy_authoring_writes() {
    let f = Fixture::new().await;
    let prefix = if cfg!(feature = "supervisor_full_access") {
        "/v1/supervisor/owner/api/playbooks"
    } else {
        "/v1/supervisor/admin/api/playbooks"
    };
    let path = format!("{prefix}/library");
    let scoped = json!({"name":"Team checks","purpose":"Check a change","scope":{"kind":"project","project_id":PROJECT}});
    let server =
        json!({"name":"Default checks","purpose":"Check a change","scope":{"kind":"server"}});
    for (token, own, other, foreign) in [
        (&f.scoped, &scoped, &f.global, &server),
        (&f.global, &server, &f.scoped, &scoped),
    ] {
        let (status, item) = f.request(Some(token), "POST", &path, own.clone()).await;
        assert_eq!(status, StatusCode::OK, "{item}");
        let id = item["id"].as_str().unwrap();
        assert_eq!(
            f.request(Some(token), "POST", &path, foreign.clone())
                .await
                .0,
            StatusCode::FORBIDDEN
        );
        let description = format!("{path}/{id}/description");
        let edit = json!({"markdown":"Updated checks","expected_revision":1});
        assert_eq!(
            f.request(Some(other), "PUT", &description, edit.clone())
                .await
                .0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            f.request(Some(token), "PUT", &description, edit).await.0,
            StatusCode::OK
        );
        let actor: Value = sqlx::query_scalar(
            "SELECT edited_by FROM playbook_library_edits WHERE source_id=$1 AND revision=2",
        )
        .bind(id)
        .fetch_one(&f.env.pool)
        .await
        .unwrap();
        let key = format!("global.playbooks.sources.{id}.markdown");
        assert_eq!(
            f.command(
                Some(&f.global),
                "set",
                set(&key, json!("Scope bypass"), "2")
            )
            .await
            .0,
            StatusCode::FORBIDDEN
        );
        let receipt = f.apply(None, &key, json!("Owner edit"), "2").await;
        assert_eq!(receipt["revision"], "3");
        let (status, description) = f
            .request(Some(token), "GET", &description, Value::Null)
            .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(description["markdown"], "Owner edit");
        let owner:String=sqlx::query_scalar("SELECT edited_by->>'kind' FROM playbook_library_edits WHERE source_id=$1 AND revision=3")
            .bind(id).fetch_one(&f.env.pool).await.unwrap();
        assert_eq!(owner, "owner");
        let starts: i64 =
            sqlx::query_scalar("SELECT count(*) FROM playbook_authoring_runs WHERE source_id=$1")
                .bind(id)
                .fetch_one(&f.env.pool)
                .await
                .unwrap();
        assert_eq!(starts, 0);
        // A terminal compile with pending feedback survives interruption.
        // Repeated recovery ticks must append to exactly one owning inbox.
        sqlx::query("INSERT INTO playbook_authoring_runs(source_id,source_revision,source_digest,facts_digest,record_digest,status,created_at_ms,finished_at_ms,compile_notice_pending,refusal,differences,started_by)
            VALUES($1,2,'source','facts','record','refused',1,2,true,'New mismatch',$2,$3)")
            .bind(id).bind(json!([{"case":"Before publish"}])).bind(&actor)
            .execute(&f.env.pool).await.unwrap();
        for _ in 0..2 {
            aq_playbook_authoring::tick(&f.env.state).await.unwrap();
        }
        let recipients:Vec<Option<Uuid>>=sqlx::query_scalar("SELECT i.project_id FROM mailbox_messages m JOIN supervisor_conversation_ids i ON m.thread_id=i.inbox_id
            WHERE position($1 in m.body)>0 AND m.body LIKE '%New mismatch%' AND m.body LIKE '%Before publish%'")
            .bind(id).fetch_all(&f.env.pool).await.unwrap();
        assert_eq!(recipients, vec![(token == &f.scoped).then_some(PROJECT)]);
        assert_eq!(actor["kind"], "supervisor");
        assert_eq!(
            f.request(
                Some(token),
                "POST",
                &format!("{prefix}/sources/{id}/runs"),
                Value::Null
            )
            .await
            .0,
            StatusCode::FORBIDDEN
        );
    }
}

#[cfg(feature = "scoped_playbooks")]
#[tokio::test]
async fn authenticated_library_actions_reach_the_supervisor_command_surface() {
    let f = Fixture::new().await;
    let scoped = Some(f.scoped.as_str());
    let (status, discovery) = f
        .request(scoped, "GET", "/api/v1/commands", Value::Null)
        .await;
    assert_eq!(status, StatusCode::OK);
    let commands = discovery["commands"].as_array().unwrap();
    for action in [
        "list",
        "show",
        "create",
        "delete",
        "description",
        "edit",
        "compiles",
        "compile",
        "answer",
        "restore",
        "compile_description",
        "graph",
    ] {
        let name = format!("playbook.library.{action}");
        assert!(
            commands.iter().any(|command| command["name"] == name),
            "{name}"
        );
    }
    let command = |name: &str| format!("/api/v1/commands/playbook.library.{name}");
    let (status,item)=f.request(scoped,"POST",&command("create"),
        json!({"params":{"name":"Scoped command","scope":{"kind":"project","project_id":PROJECT},"purpose":"Check a change"}})).await;
    assert_eq!(status, StatusCode::OK, "{item}");
    let id = item["id"].as_str().unwrap();
    let edit = json!({"params":{"id":id,"expected_revision":1,"markdown":"Supervisor edit"}});
    let (status, rejected) = f
        .request(Some(&f.global), "POST", &command("edit"), edit.clone())
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{rejected}");
    assert_eq!(rejected["code"], "scope_denied");
    let (status, saved) = f.request(scoped, "POST", &command("edit"), edit).await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(saved["revision"], 2);
    let (status, description) = f
        .request(
            scoped,
            "POST",
            &command("description"),
            json!({"params":{"id":id}}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{description}");
    assert_eq!(description["markdown"], "Supervisor edit");
    let (status, deletion) = f
        .request(
            scoped,
            "POST",
            &command("delete"),
            json!({"params":{"id":id,"expected_revision":2}}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{deletion}");
    assert_eq!(deletion, json!({"ok":true}));
    let deleted: bool =
        sqlx::query_scalar("SELECT deleted_at_ms IS NOT NULL FROM playbook_sources WHERE id=$1")
            .bind(id)
            .fetch_one(&f.env.pool)
            .await
            .unwrap();
    assert!(deleted);
}
