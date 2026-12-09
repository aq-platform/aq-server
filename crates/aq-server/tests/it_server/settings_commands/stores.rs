<<<<<<< HEAD
//! S4: internal work, routing, supervisor controls, playbook sources and the
//! owner's availability switch through the settings commands.
=======
//! S5: swarm, providers, workers and notification routes.
>>>>>>> refs/remotes/central/main
use super::{Fixture, JOURNAL, assert_refusal, set};
use crate::common::supervisor::supervisor_token;
use axum::http::StatusCode;
use serde_json::{Value, json};
use uuid::Uuid;

<<<<<<< HEAD
const INTERNAL: &str = "global.internal_work";
const RESULT_PROCESSING: &str = "global.internal_work.overrides.result_processing";
const PLAYBOOK_CALL: &str = "global.internal_work.overrides.playbook_call";
const ROUTING: &str = "global.routing";
const ROUTING_ENABLED: &str = "global.routing.enabled";
const AVAILABILITY: &str = "global.availability";

impl Fixture {
    async fn legacy_command(
        &self,
        token: Option<&str>,
        name: &str,
        params: Value,
    ) -> (StatusCode, Value) {
        self.request(
            token,
            "POST",
            &format!("/api/v1/commands/{name}"),
            json!({"params": params, "operation_id": Uuid::new_v4()}),
        )
        .await
    }

    async fn global_actor(&self) -> Uuid {
        sqlx::query_scalar("SELECT c.actor_id FROM supervisor_controls c JOIN global_supervisor_conversation g USING(conversation_id)")
            .fetch_one(&self.pool).await.unwrap()
    }

    async fn newest_journal_entry(&self) -> Value {
        self.get(None, JOURNAL).await["value"][0].clone()
    }
}

fn ok(response: (StatusCode, Value)) -> Value {
    assert_eq!(response.0, StatusCode::OK, "{}", response.1);
    response.1
}

#[tokio::test]
async fn an_internal_work_purpose_set_changes_that_purpose_only() {
    let f = Fixture::new().await;
    let token = supervisor_token(&f.state, &f.pool, None).await;
    let unit = f.get(Some(&token), INTERNAL).await;
    let purposes = unit["value"]["overrides"].as_object().unwrap().clone();
    assert_eq!(purposes.len(), 5, "{unit}");
    let first = ok(f
        .command(
            None,
            "set",
            set(
                PLAYBOOK_CALL,
                json!("deep-high"),
                &unit["revision"],
                "Calls",
            ),
        )
        .await);
    let second = ok(f
        .command(
            Some(&token),
            "set",
            set(
                RESULT_PROCESSING,
                json!("standard-high"),
                &first["revision"],
                "Results",
            ),
        )
        .await);
    assert_eq!(second["previous_revision"], first["revision"]);
    assert_ne!(second["revision"], first["revision"]);
    assert_eq!(second["unit"], INTERNAL);

    let after = f.get(None, INTERNAL).await;
    assert_eq!(after["revision"], second["revision"]);
    assert_eq!(
        after["value"]["default_profile_id"],
        unit["value"]["default_profile_id"]
    );
    for (purpose, value) in after["value"]["overrides"].as_object().unwrap() {
        let expected = match purpose.as_str() {
            "playbook_call" => json!("deep-high"),
            "result_processing" => json!("standard-high"),
            _ => purposes[purpose].clone(),
        };
        assert_eq!(*value, expected, "{purpose}");
    }
    assert_eq!(
        f.get(None, RESULT_PROCESSING).await["value"],
        "standard-high"
    );

    // The legacy read shows the same value and revision.
    let legacy = ok(f
        .legacy_command(None, "internal.settings.show", json!({}))
        .await);
    assert_eq!(legacy["revision"], second["revision"]);
    assert_eq!(legacy["overrides"]["result_processing"], "standard-high");
    assert_eq!(legacy["overrides"]["playbook_call"], "deep-high");

    let entry = f.newest_journal_entry().await;
    assert_eq!(entry["key"], RESULT_PROCESSING);
    assert_eq!(entry["caller_kind"], "supervisor");
    assert_eq!(entry["changed_fields"], json!([RESULT_PROCESSING]));

    // A level that does not exist is refused, naming the field.
    let refused = assert_refusal(
        f.command(
            None,
            "set",
            set(
                RESULT_PROCESSING,
                json!("no-such-level"),
                &second["revision"],
                "Bad",
            ),
        )
        .await,
        StatusCode::BAD_REQUEST,
        "invalid_setting",
    );
    assert_eq!(refused["problems"][0]["key"], RESULT_PROCESSING);
    // null restores the default for the purpose.
    let cleared = ok(f
        .command(
            None,
            "set",
            set(
                RESULT_PROCESSING,
                Value::Null,
                &second["revision"],
                "Default",
            ),
        )
        .await);
    let legacy = ok(f
        .legacy_command(None, "internal.settings.show", json!({}))
        .await);
    assert_eq!(legacy["revision"], cleared["revision"]);
    assert!(
        legacy["overrides"].get("result_processing").is_none(),
        "{legacy}"
    );
}

#[tokio::test]
async fn the_routing_switch_is_fenced_and_journaled() {
    let f = Fixture::new().await;
    let token = supervisor_token(&f.state, &f.pool, None).await;
    let routing = f.get(Some(&token), ROUTING).await;
    assert_eq!(routing["value"], json!({"enabled": false}));
    let revision: u64 = routing["revision"].as_str().unwrap().parse().unwrap();

    let stale = assert_refusal(
        f.command(
            Some(&token),
            "set",
            set(
                ROUTING_ENABLED,
                json!(false),
                &json!((revision + 5).to_string()),
                "Stale",
            ),
        )
        .await,
        StatusCode::CONFLICT,
        "stale_revision",
    );
    assert_eq!(stale["current_revision"], routing["revision"]);
    assert_eq!(stale["unit"], ROUTING);

    // No routing playbook is active: on is refused with the existing reason.
    let refused = assert_refusal(
        f.command(
            Some(&token),
            "set",
            set(ROUTING_ENABLED, json!(true), &routing["revision"], "On"),
        )
        .await,
        StatusCode::BAD_REQUEST,
        "invalid_setting",
    );
    let reason = aq_playbook_authoring::settings_backend::ROUTING_NEEDS_PLAYBOOK;
    assert_eq!(
        refused["problems"],
        json!([{"key": ROUTING_ENABLED, "message": reason}])
    );
    let (status, legacy) = f
        .legacy_command(None, "routing.set", json!({"enabled": true}))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{legacy}");
    assert!(legacy.to_string().contains(reason), "{legacy}");

    // As if a routing playbook had turned it on: the supervisor turns it off.
    sqlx::query("UPDATE routing_state SET enabled=TRUE")
        .execute(&f.pool)
        .await
        .unwrap();
    let request = set(
        ROUTING_ENABLED,
        json!(false),
        &routing["revision"],
        "Routing off",
    );
    let off = ok(f.command(Some(&token), "set", request.clone()).await);
    assert_eq!(off["revision"], (revision + 1).to_string());
    assert_eq!(
        f.get(None, ROUTING).await["value"],
        json!({"enabled": false})
    );
    let mut replayed = off.clone();
    replayed["replayed"] = json!(true);
    assert_eq!(ok(f.command(Some(&token), "set", request).await), replayed);

    let entry = f.newest_journal_entry().await;
    assert_eq!(entry["key"], ROUTING_ENABLED);
    assert_eq!(entry["caller_kind"], "supervisor");
    assert_eq!(entry["caller_id"], json!(f.global_actor().await));
    assert_eq!(entry["on_behalf_of"], json!(f.owner));
    assert_eq!(entry["reason"], "Routing off");
    assert_eq!(entry["changed_fields"], json!([ROUTING_ENABLED]));
    let updated_by: Option<Uuid> = sqlx::query_scalar("SELECT updated_by FROM routing_state")
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(updated_by, Some(f.owner));

    // The legacy set applies at the current revision.
    sqlx::query("UPDATE routing_state SET enabled=TRUE")
        .execute(&f.pool)
        .await
        .unwrap();
    ok(
        f.legacy_command(None, "routing.set", json!({"enabled": false}))
            .await,
    );
    assert_eq!(
        f.get(None, ROUTING).await["revision"],
        (revision + 2).to_string()
=======
const SWARM: &str = "global.swarm";
const CELL: &str = "global.swarm.limits.cell_limits.anthropic.standard-high";
const PROVIDERS: &str = "global.providers";
const ROUTES: &str = "global.notifications.routes";

/// Every unit or collection key this increment adds.
const KEYS: &[&str] = &[
    SWARM,
    PROVIDERS,
    "global.workers.default_slots",
    "global.workers.machines",
    "global.workers.nodes",
    ROUTES,
];

impl Fixture {
    async fn node(&self, machine: &str) -> Uuid {
        let node = Uuid::new_v4();
        sqlx::query("INSERT INTO nodes(id,name,credential_hash,worker_version,protocol_version,enrolled_at,machine_key,slot) VALUES($1,'settings-node',$2,'0.1.0',1,now(),$3,1)")
            .bind(node).bind(format!("settings-{node}")).bind(machine).execute(&self.pool).await.unwrap();
        node
    }

    fn route(&self, workspace: &str, project: Uuid) -> Value {
        json!({
            "scope": {"project_id": project, "workspace_id": workspace},
            "recipient_user_id": self.owner, "endpoint_key": "discord-owner",
            "endpoint_revision": 1, "enabled": true,
            "retry": {"max_attempts": 3, "max_elapsed_ms": 30000, "initial_delay_ms": 250,
                "max_delay_ms": 2000, "allow_duplicate_risk": false},
        })
    }

    async fn journal_key(&self) -> Value {
        self.get(None, JOURNAL).await["value"][0]["key"].clone()
    }
}

#[tokio::test]
async fn a_cell_limit_set_changes_that_cell_only_and_shows_on_the_swarm_page() {
    let f = Fixture::new().await;
    let token = supervisor_token(&f.state, &f.pool, None).await;
    let before = f.get(None, SWARM).await;
    assert_eq!(before["value"]["limits"]["cell_limits"], json!({}));
    let mut fields = Vec::new();
    aq_settings::collect_fields(SWARM, &before["value"], &mut fields);
    assert!(
        fields
            .iter()
            .any(|(key, _)| key == "global.swarm.active_mode")
    );

    let request = set(CELL, json!(2), &before["revision"], "Cap standard-high");
    let (status, receipt) = f.command(Some(&token), "set", request).await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    assert_eq!(receipt["unit"], SWARM);
    assert_ne!(receipt["revision"], before["revision"]);
    assert_eq!(f.journal_key().await, CELL);

    let after = f.get(None, SWARM).await;
    let mut expected = before["value"].clone();
    expected["limits"]["cell_limits"] = json!({"anthropic": {"standard-high": 2}});
    assert_eq!(after["value"], expected);
    assert_eq!(after["revision"], receipt["revision"]);
    assert_eq!(f.get(None, CELL).await["value"], 2);

    let (status, page) = f
        .request(None, "GET", "/api/settings/swarm", Value::Null)
        .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    let cell = page["cells"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["provider"] == "anthropic" && c["intelligence_class"] == "standard-high")
        .unwrap();
    assert_eq!(cell["effective_limit"], 2);
    assert_eq!(page["revision"], receipt["revision"]);

    let unsupported = set(
        "global.swarm.limits.cell_limits.anthropic.no-such-level",
        json!(1),
        &receipt["revision"],
        "Unknown level",
    );
    let refused = assert_refusal(
        f.command(None, "set", unsupported).await,
        StatusCode::BAD_REQUEST,
        "invalid_setting",
    );
    assert_eq!(
        refused["problems"][0]["key"],
        "global.swarm.limits.cell_limits.anthropic.no-such-level"
    );
    let stale = set(CELL, json!(3), &before["revision"], "Stale");
    let refused = assert_refusal(
        f.command(None, "set", stale).await,
        StatusCode::CONFLICT,
        "stale_revision",
    );
    assert_eq!(refused["current_revision"], receipt["revision"]);
}

#[tokio::test]
async fn a_providers_set_with_a_stale_available_part_is_refused_with_the_composite_revision() {
    let f = Fixture::new().await;
    let read = f.get(None, PROVIDERS).await;
    let revision = read["revision"].as_str().unwrap().to_owned();
    let (store, available) = revision.split_once(':').unwrap();
    assert!(!available.is_empty());
    assert!(read["parsed"]["available"].is_array());

    let stale = json!(format!("{store}:sha256:stale"));
    let request = set(PROVIDERS, json!(["anthropic"]), &stale, "Stale available");
    let mut request = request;
    request["params"]["key"] = json!(format!("{PROVIDERS}.providers"));
    let refused = assert_refusal(
        f.command(None, "set", request.clone()).await,
        StatusCode::CONFLICT,
        "stale_revision",
    );
    assert_eq!(refused["current_revision"], revision);
    assert_eq!(refused["unit"], PROVIDERS);

    request["params"]["expected_revision"] = json!(revision);
    request["operation_id"] = json!(Uuid::new_v4());
    let (status, receipt) = f.command(None, "set", request).await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    let after = f.get(None, PROVIDERS).await;
    assert_eq!(after["value"]["providers"], json!(["anthropic"]));
    assert_eq!(after["revision"], receipt["revision"]);
    assert!(
        receipt["revision"]
            .as_str()
            .unwrap()
            .ends_with(&format!(":{available}"))
    );

    let days = set(
        &format!("{PROVIDERS}.codex_login_max_age_days"),
        json!(0),
        &receipt["revision"],
        "Out of range",
    );
    let refused = assert_refusal(
        f.command(None, "set", days).await,
        StatusCode::BAD_REQUEST,
        "invalid_setting",
    );
    assert_eq!(
        refused["problems"][0]["key"],
        "global.providers.codex_login_max_age_days"
>>>>>>> refs/remotes/central/main
    );
}

#[tokio::test]
<<<<<<< HEAD
async fn the_global_supervisor_sets_a_project_supervisor_level_but_not_its_own() {
    let f = Fixture::new().await;
    let project = f.project("standard-high").await;
    let token = supervisor_token(&f.state, &f.pool, None).await;
    let conversation: Uuid = sqlx::query_scalar(
        "SELECT conversation_id FROM supervisor_conversation_ids WHERE project_id=$1",
=======
async fn a_node_agent_maximum_uses_the_row_revision_and_an_unknown_node_is_unknown() {
    let f = Fixture::new().await;
    let token = supervisor_token(&f.state, &f.pool, None).await;
    let node = f.node("settings-pc").await;
    let unit = format!("global.workers.nodes.{node}");
    let key = format!("{unit}.max_agents");
    let read = f.get(None, &unit).await;
    let row: Option<i64> =
        sqlx::query_scalar("SELECT revision FROM worker_settings WHERE kind='node' AND id=$1")
            .bind(node.to_string())
            .fetch_optional(&f.pool)
            .await
            .unwrap();
    assert_eq!(read["revision"], row.unwrap_or(0).to_string());

    let (status, receipt) = f
        .command(
            Some(&token),
            "set",
            set(&key, json!(3), &read["revision"], "More agents"),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    let stored: (i32, i64) = sqlx::query_as(
        "SELECT max_agents,revision FROM worker_settings WHERE kind='node' AND id=$1",
    )
    .bind(node.to_string())
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(stored.0, 3);
    assert_eq!(receipt["revision"], stored.1.to_string());
    assert_eq!(f.get(None, &key).await["value"], 3);
    let after = f.get(None, &unit).await;
    assert_eq!(after["value"]["label"], read["value"]["label"]);
    assert_eq!(after["value"]["removed"], false);

    let refused = assert_refusal(
        f.command(None, "set", set(&key, json!(4), &read["revision"], "Stale"))
            .await,
        StatusCode::CONFLICT,
        "stale_revision",
    );
    assert_eq!(refused["current_revision"], receipt["revision"]);

    let missing = format!("global.workers.nodes.{}.max_agents", Uuid::new_v4());
    assert_refusal(
        f.command(None, "set", set(&missing, json!(1), &json!("0"), "Unknown"))
            .await,
        StatusCode::NOT_FOUND,
        "unknown_setting",
    );
    let (status, _) = f
        .command(None, "get", json!({"params":{"key": missing}}))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let machine = f.get(None, "global.workers.machines.settings-pc").await;
    assert_eq!(machine["value"]["removed"], false);
    let default = f.get(None, "global.workers.default_slots").await;
    assert!(default["value"].is_u64());
}

#[tokio::test]
async fn a_notification_route_is_created_disabled_and_changed_by_key_within_the_bound() {
    let f = Fixture::new().await;
    let token = supervisor_token(&f.state, &f.pool, None).await;
    let project = f.project("standard-high").await;
    let workspace: String = sqlx::query_scalar(
        "SELECT binding->>'graph_workspace_id' FROM project_execution_bindings WHERE project_id=$1",
>>>>>>> refs/remotes/central/main
    )
    .bind(project)
    .fetch_one(&f.pool)
    .await
    .unwrap();
<<<<<<< HEAD
    let choice = aq_manual_sessions::intelligence::choices(&f.pool)
        .await
        .unwrap_or_else(|e| panic!("{}", e.1))
        .into_iter()
        .find(aq_supervisor_control::supports_profile)
        .expect("a level candidate a supervisor runs");
    let selection =
        json!({"profile_id": choice["profile_id"], "candidate_id": choice["candidate_id"]});
    let key = format!("global.supervisors.{conversation}");
    let field = format!("{key}.intelligence_profile");
    let read = f.get(Some(&token), &key).await;
    assert_eq!(read["access"]["write"], true);
    let receipt = ok(f
        .command(
            Some(&token),
            "set",
            set(&field, selection.clone(), &read["revision"], "Level"),
        )
        .await);
    assert_eq!(receipt["previous_revision"], read["revision"]);
    let after = f.get(None, &key).await;
    assert_eq!(after["value"]["intelligence_profile"], selection);
    assert_eq!(after["value"]["enabled"], read["value"]["enabled"]);
    let (model, approved): (Option<String>, Option<Uuid>) = sqlx::query_as(
        "SELECT profile->>'model',approved_by FROM supervisor_controls WHERE conversation_id=$1",
    )
    .bind(conversation)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(
        (model.as_deref(), approved),
        (choice["model"].as_str(), Some(f.owner))
    );

    // A candidate the active snapshot does not have is refused, naming the field.
    let unknown = json!({"profile_id": choice["profile_id"], "candidate_id": "nobody:none:none"});
    let refused = assert_refusal(
        f.command(
            Some(&token),
            "set",
            set(&field, unknown, &after["revision"], "Unknown"),
        )
        .await,
        StatusCode::BAD_REQUEST,
        "invalid_setting",
    );
    assert_eq!(refused["problems"][0]["key"], field);

    // Its own entry is the owner's.
    let own: Uuid =
        sqlx::query_scalar("SELECT conversation_id FROM global_supervisor_conversation")
            .fetch_one(&f.pool)
            .await
            .unwrap();
    let own_key = format!("global.supervisors.{own}");
    let own_read = f.get(Some(&token), &own_key).await;
    assert_eq!(own_read["class"], "owner_write");
    assert_eq!(own_read["access"]["write"], false);
    for (key, value) in [
        (format!("{own_key}.intelligence_profile"), selection.clone()),
        (format!("{own_key}.enabled"), json!(false)),
    ] {
        let forbidden = assert_refusal(
            f.command(
                Some(&token),
                "set",
                set(&key, value, &own_read["revision"], "Self"),
            )
            .await,
            StatusCode::FORBIDDEN,
            "setting_forbidden",
        );
        assert_eq!(forbidden["needs"], "owner");
    }
    ok(f.command(
        None,
        "set",
        set(
            &format!("{own_key}.intelligence_profile"),
            selection,
            &own_read["revision"],
            "Owner",
        ),
    )
    .await);
}

#[tokio::test]
async fn a_playbook_source_record_is_read_only_and_names_the_register_command() {
    let f = Fixture::new().await;
    aq_server::routing::ensure_source(&f.pool).await.unwrap();
    let token = supervisor_token(&f.state, &f.pool, None).await;
    let key = "global.playbooks.sources.routing";
    let read = f.get(Some(&token), key).await;
    assert_eq!(read["value"]["kind"], "builtin");
    assert!(read["value"]["commands"].is_array(), "{read}");
    for field in ["commands", "events"] {
        let refused = assert_refusal(
            f.command(
                None,
                "set",
                set(
                    &format!("{key}.{field}"),
                    json!([]),
                    &read["revision"],
                    "Record",
                ),
            )
            .await,
            StatusCode::FORBIDDEN,
            "read_only_setting",
        );
        assert_eq!(refused["use"], "playbook.source.register");
    }
    // The built-in source's document is the server's (global.documents.routing).
    assert_refusal(
        f.command(
            None,
            "set",
            set(
                &format!("{key}.markdown"),
                json!("x"),
                &read["revision"],
                "Doc",
            ),
        )
        .await,
        StatusCode::FORBIDDEN,
        "read_only_setting",
    );
    let listed = ok(f
        .command(
            Some(&token),
            "list",
            json!({"params": {"prefix": "global.playbooks.sources", "depth": "fields"}}),
        )
        .await);
    let commands = listed["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["key"] == format!("{key}.commands"))
        .unwrap_or_else(|| panic!("{listed}"))
        .clone();
    assert_eq!(commands["class"], "read_only");
    assert_eq!(commands["access"]["write"], false);
}

#[tokio::test]
async fn only_the_owner_sets_the_availability_switch() {
    let f = Fixture::new().await;
    let token = supervisor_token(&f.state, &f.pool, None).await;
    let read = f.get(Some(&token), AVAILABILITY).await;
    assert_eq!(read["class"], "owner_write");
    assert_eq!(read["value"], json!({"available": null}));
    let field = format!("{AVAILABILITY}.available");
    for key in [AVAILABILITY, field.as_str()] {
        let value = if key == AVAILABILITY {
            json!({"available": true})
        } else {
            json!(true)
        };
        let forbidden = assert_refusal(
            f.command(
                Some(&token),
                "set",
                set(key, value, &read["revision"], "Supervisor"),
            )
            .await,
            StatusCode::FORBIDDEN,
            "setting_forbidden",
        );
        assert_eq!(forbidden["needs"], "owner");
    }
    let on = ok(f
        .command(
            None,
            "set",
            set(&field, json!(true), &read["revision"], "Available"),
        )
        .await);
    assert_ne!(on["revision"], read["revision"]);
    let after = f.get(None, AVAILABILITY).await;
    assert_eq!(after["value"], json!({"available": true}));
    assert_eq!(after["revision"], on["revision"]);
    let stale = assert_refusal(
        f.command(
            None,
            "set",
            set(&field, json!(false), &read["revision"], "Stale"),
        )
        .await,
        StatusCode::CONFLICT,
        "stale_revision",
    );
    assert_eq!(stale["current_revision"], on["revision"]);
    let entry = f.newest_journal_entry().await;
    assert_eq!(
        (&entry["key"], &entry["caller_kind"]),
        (&json!(field), &json!("owner"))
    );
=======
    let key = format!("{ROUTES}.{}", Uuid::new_v4());
    let route = f.route(&workspace, project);

    let (status, created) = f
        .command(
            Some(&token),
            "set",
            set(&key, route.clone(), &json!("0"), "Owner route"),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    assert_eq!(created["revision"], "1");
    assert_eq!(f.get(None, &key).await["value"], route);

    let disable = set(
        &format!("{key}.enabled"),
        json!(false),
        &created["revision"],
        "Off",
    );
    let (status, disabled) = f.command(None, "set", disable).await;
    assert_eq!(status, StatusCode::OK, "{disabled}");
    assert_eq!(disabled["revision"], "2");
    let enabled: bool =
        sqlx::query_scalar("SELECT enabled FROM notification_routes WHERE route_id::text=$1")
            .bind(key.rsplit('.').next().unwrap())
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert!(!enabled);

    let change = set(
        &format!("{key}.endpoint_key"),
        json!("discord-other"),
        &disabled["revision"],
        "Other endpoint",
    );
    let (status, changed) = f.command(Some(&token), "set", change).await;
    assert_eq!(status, StatusCode::OK, "{changed}");
    let read = f.get(None, &key).await;
    assert_eq!(read["value"]["endpoint_key"], "discord-other");
    assert_eq!(read["value"]["enabled"], false);
    assert_eq!(read["revision"], "3");

    sqlx::query("UPDATE notification_budget SET route_count=128 WHERE singleton")
        .execute(&f.pool)
        .await
        .unwrap();
    let another = format!("{ROUTES}.{}", Uuid::new_v4());
    let refused = assert_refusal(
        f.command(None, "set", set(&another, route, &json!("0"), "Too many"))
            .await,
        StatusCode::BAD_REQUEST,
        "invalid_setting",
    );
    assert_eq!(refused["problems"][0]["key"], another);
    assert!(
        refused["problems"][0]["message"]
            .as_str()
            .unwrap()
            .contains("128")
    );
    // Changing an existing route is still allowed at the bound.
    let enable = set(
        &format!("{key}.enabled"),
        json!(true),
        &read["revision"],
        "On",
    );
    let (status, body) = f.command(None, "set", enable).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn a_project_supervisor_neither_lists_nor_sets_these_keys() {
    let f = Fixture::new().await;
    let project = f.project("standard-high").await;
    let scoped = supervisor_token(&f.state, &f.pool, Some(project)).await;
    let node = f.node("scoped-pc").await;
    let (status, page) = f
        .command(
            Some(&scoped),
            "list",
            json!({"params":{"prefix":"global", "depth":"fields", "limit":200}}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["entries"], json!([]));

    let (status, owner_page) = f
        .command(
            None,
            "list",
            json!({"params":{"prefix":"global", "limit":200}}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{owner_page}");
    let listed: Vec<_> = owner_page["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["key"].as_str())
        .collect();
    for key in KEYS {
        assert!(listed.contains(key), "{key}");
    }

    let swarm = f.get(None, SWARM).await;
    let node_key = format!("global.workers.nodes.{node}.max_agents");
    let route_key = format!("{ROUTES}.{}", Uuid::new_v4());
    for (key, revision, value) in [
        (CELL, swarm["revision"].clone(), json!(1)),
        (
            PROVIDERS,
            f.get(None, PROVIDERS).await["revision"].clone(),
            json!({"providers": [], "codex_login_max_age_days": null}),
        ),
        ("global.workers.default_slots", json!("1"), json!(2)),
        (node_key.as_str(), json!("0"), json!(2)),
        (route_key.as_str(), json!("0"), json!({})),
    ] {
        for command in ["get", "set"] {
            let request = if command == "get" {
                json!({"params":{"key": key}})
            } else {
                set(key, value.clone(), &revision, "Project supervisor")
            };
            assert_refusal(
                f.command(Some(&scoped), command, request).await,
                StatusCode::FORBIDDEN,
                "setting_forbidden",
            );
        }
    }
    assert_eq!(f.get(None, SWARM).await["revision"], swarm["revision"]);
>>>>>>> refs/remotes/central/main
}
