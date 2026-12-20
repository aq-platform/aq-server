//! Spec 0014: every offer is built from the active role snapshot. The role is
//! the task's or the project's default, the level is the routed class or the
//! project's default, and the startup text is platform text, role, project
//! notes, task and reporting, in that order. No offer needs a context fact, a
//! pin or a measurement. The actual mounted poll, selection and publication
//! run; the produced offer is checked by the worker's own validators.
use crate::common::native_offer::{Case, assembled, poll, poll_offered, post, setup};
use crate::common::roles;
use aq_admission::{
    control::{ControlReply, decode_reply},
    startup::NativeOffer,
};
use aq_profiles::roles::Kind;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use uuid::Uuid;

/// The one offer of a successful poll, checked as the worker checks it. Its
/// token numbers are the rendered byte counts: no model window is compared.
async fn offered(c: &Case) -> NativeOffer {
    let (status, body) = poll_offered(c).await;
    assert_eq!(status, 200, "{body}");
    let ControlReply::Poll(mut page) = decode_reply(&serde_json::to_vec(&body).unwrap()).unwrap()
    else {
        panic!("{body}")
    };
    page.validate_for(&c.request).unwrap();
    assert_eq!(page.offers.len(), 1, "{body}");
    let native = page.offers.remove(0);
    native.validate().unwrap();
    let manifest = &native.offered.offer.manifest;
    aq_session_protocol::Validate::validate(manifest).unwrap();
    let (startup, plan) = (&native.startup, &manifest.context);
    assert_eq!(startup.payload_tokens_upper_bound, startup.payload_bytes);
    assert_eq!(startup.implicit_tokens_upper_bound, 0);
    assert_eq!(plan.startup_byte_budget, startup.payload_bytes);
    assert_eq!(plan.startup_token_budget, startup.payload_bytes);
    assert_eq!(
        plan.reserved_output_tokens,
        manifest.model.max_output_tokens
    );
    assert_eq!(
        plan.context_window_tokens,
        plan.startup_token_budget + plan.reserved_output_tokens
    );
    let tokens: u64 = plan.references.iter().map(|r| r.tokens).sum();
    assert_eq!(tokens, plan.startup_token_budget);
    assert!(
        (startup.renderer_qualification.id.as_str()).starts_with("aq.startup-renderer/"),
        "{:?}",
        startup.renderer_qualification
    );
    native
}
/// The startup text the offer delivers: the retained bytes of its payload.
pub(super) async fn startup_text(c: &Case, native: &NativeOffer) -> String {
    let body: Vec<u8> = sqlx::query_scalar(
        "SELECT body FROM admission_artifacts WHERE descriptor#>>'{artifact,digest}'=$1 AND body IS NOT NULL LIMIT 1",
    )
    .bind(native.startup.payload.digest.as_str())
    .fetch_one(&c.env.env.pool)
    .await
    .unwrap();
    String::from_utf8(body).unwrap()
}
fn route(c: &Case, class: &str) {
    let route =
        json!({"c":class,"h":[],"p":[],"pf":[],"l":null,"i":"any","d":null,"s":"router","n":1});
    *c.metadata.lock().unwrap() = json!({"aq:route": route});
}
fn operations(native: &NativeOffer) -> Vec<&str> {
    let plan = &native.offered.offer.manifest.permissions;
    plan.effective
        .iter()
        .map(|p| p.operation.as_str())
        .collect()
}
async fn send(c: &Case, path: &str, body: &Value) -> (u16, Value) {
    let bytes = serde_json::to_vec(body).unwrap();
    let r = post(&c.env.env.state, &c.env.env.credential, path, bytes).await;
    let status = r.status().as_u16();
    let bytes = r.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}
async fn ran_with(c: &Case, attempt: Uuid) -> Option<aq_role_settings::attempts::RanWith> {
    let mut conn = c.env.env.pool.acquire().await.unwrap();
    aq_role_settings::attempts::ran_with(&mut conn, attempt)
        .await
        .unwrap()
}
async fn pins(c: &Case, attempt: Uuid) -> Vec<String> {
    sqlx::query_scalar("SELECT digest FROM role_snapshot_pins WHERE attempt_id=$1")
        .bind(attempt)
        .fetch_all(&c.env.env.pool)
        .await
        .unwrap()
}

/// With an accounting source for the selected provider and harness, the offer
/// delivers the catalog entry as one retained manifest module, and the worker
/// reads back exactly the configured reference.
#[tokio::test]
async fn an_offer_delivers_the_observation_catalog_entry_as_a_module() {
    use aq_server::intelligence::config::SourcePolicy;
    let mut c = setup().await;
    let art = |id: &str| crate::common::profiled::artifact(id, id.as_bytes());
    let state = &mut c.env.env.state;
    let mut registry = (**state.config.intelligence.as_ref().unwrap()).clone();
    let parser = aq_accounting::reconcile::ParserAuthority {
        parser: art("parser"),
        category_claim: art("parser"),
        priority: 1,
        complete_accounting_evidence: None,
    };
    for credential in registry.config.credentials.clone() {
        registry.config.accounting.sources.push(SourcePolicy {
            provider: credential.credential.provider.clone(),
            harness: roles::HARNESS.into(),
            reference: art(&format!(
                "aq.accounting.source/{}",
                credential.credential.provider
            )),
            layout: aq_accounting::Layout {
                policy: art("layout"),
                input_includes_cache_read: false,
                input_includes_cache_write: false,
                output_includes_reasoning: false,
            },
            parsers: vec![parser.clone()],
        });
    }
    registry.config.accounting.validate().unwrap();
    let mut config = (*state.config).clone();
    crate::common::selection::replace_startup_registry(&mut config, registry);
    state.config = std::sync::Arc::new(config);
    // `offered` validates the offer as the worker does: every module retained.
    let native = offered(&c).await;
    let manifest = &native.offered.offer.manifest;
    let entry = aq_admission::observation_source::entry(&manifest.modules)
        .unwrap()
        .expect("the offer delivers the entry");
    assert_eq!(
        entry,
        art(&format!(
            "aq.accounting.source/{}",
            manifest.model.provider.as_str()
        ))
    );
    let (module, body) = aq_admission::observation_source::module(&entry).unwrap();
    let retained = (native.offered.artifacts.iter())
        .find(|a| a.artifact == module)
        .expect("retained module body");
    assert_eq!(retained.bytes, body.len() as u64);
}

async fn assert_default_offer(c: &Case, native: &NativeOffer) {
    let manifest = &native.offered.offer.manifest;
    let digest = c.env.snapshot.digest();
    // The unchanged wire: role, level and execution profile by document id,
    // each versioned by the snapshot digest; the catalog is the snapshot.
    for (reference, id) in [
        (&manifest.agent_profile, "role:developer"),
        (
            &manifest.intelligence_profile,
            "intelligence:standard-medium",
        ),
        (&manifest.execution_profile, "execution:sandbox"),
        (&manifest.catalog, "aq.role-snapshot"),
    ] {
        assert_eq!(reference.id.as_str(), id);
        assert_eq!(reference.version.as_str(), digest);
    }
    assert_eq!(manifest.model.model.as_str(), "model-a");
    assert_eq!(manifest.model.reasoning.as_str(), "default");
    assert_eq!(manifest.harness.harness.as_str(), roles::HARNESS);
    // The role's operations within the project's ceilings.
    assert_eq!(
        operations(native),
        ["task.read", "knowledge.read", "source.write"]
    );
    // Platform text first, then the role and its rules, then the task; each
    // joined to the next by one blank line and nothing else.
    let text = startup_text(c, native).await;
    let role = c.env.snapshot.role("developer").unwrap();
    let platform = aq_profiles::roles::platform_text(roles::ENVIRONMENT);
    let head = format!(
        "\n\n## Role\n{}\n\n## Rules\n{}\n\n{{",
        role.role_md.trim(),
        role.rules_md.trim()
    );
    assert!(text.starts_with(platform), "{text}");
    let (guidance, _) = text
        .split_once(&head)
        .expect("role and task follow platform");
    assert!(guidance.contains("integrate the latest target branch if authorized"));
    assert!(guidance.contains("conflicts before calculating versions or migration numbers"));
    assert!(platform.contains("`AGENTS.md`") && platform.contains("`.aq/PRIME.md`"));
    assert!(
        text.ends_with('}'),
        "the task is last without a reporting contract"
    );
    assert!(text.contains("Synthetic native admission task"));
    let provenance: Vec<&str> = (manifest.context.references.iter())
        .map(|r| r.provenance.as_str())
        .collect();
    assert_eq!(
        provenance[..3],
        ["aq.platform-text", "role:developer", "role:developer:rules"]
    );
    assert!(provenance[3].starts_with("aq.authorized-task-context/"));
    assert_eq!(provenance.len(), 4);
    // No accounting catalog source: the manifest delivers no observation entry.
    assert_eq!(
        aq_admission::observation_source::entry(&manifest.modules).unwrap(),
        None
    );
    // Only what the worker requires is a module: no agent or module body.
    for module in &manifest.modules {
        let id = module.id.as_str();
        assert!(
            !id.starts_with("module:") && !id.starts_with("agent:"),
            "{id}"
        );
    }
}

/// An unrouted task with no role: the project's default role on the
/// project's default level, the startup text in the spec's order, and what
/// the attempt ran with on its record.
#[tokio::test]
async fn an_unrouted_task_with_no_role_runs_as_the_project_default_on_the_default_level() {
    let c = setup().await;
    let native = offered(&c).await;
    assert_default_offer(&c, &native).await;
    let digest = c.env.snapshot.digest();
    // Spec 0014 §7.1: the summary is on the attempt's record and its snapshot is pinned.
    let attempt = native.offered.offer.binding.attempt_id;
    let summary = ran_with(&c, attempt).await.expect("a summary");
    assert_eq!(
        serde_json::to_value(&summary).unwrap(),
        json!({"role":"developer","level":"standard-medium","provider":"fixture-a","model":"model-a",
            "reasoning":"default","harness":roles::HARNESS,"execution_profile":"sandbox","snapshot_digest":digest})
    );
    assert_eq!(pins(&c, attempt).await, [digest.to_string()]);
    // The task's work read shows it on the attached execution (schema-checked).
    let work = super::holds::full_work(&c, c.env.lineage.task_id).await;
    assert_eq!(
        work["execution"]["ran_with"],
        serde_json::to_value(&summary).unwrap()
    );
    // The selection decision records role, level, candidate, harness and snapshot.
    let decision: Value = sqlx::query_scalar(
        "SELECT d.decision FROM intelligence_decisions d JOIN profiled_launches l USING(decision_id) WHERE l.attempt_id=$1",
    )
    .bind(attempt)
    .fetch_one(&c.env.env.pool)
    .await
    .unwrap();
    assert_eq!(decision["project"]["role"], "developer");
    assert_eq!(
        decision["project"]["intelligence_profile"],
        "standard-medium"
    );
    assert_eq!(decision["project"]["snapshot_digest"], digest);
    let choice = &decision["outcome"]["resolved"]["choice"];
    assert_eq!(choice["profile_candidate_id"], "fixture-a:model-a:default");
    assert_eq!(choice["harness"], roles::HARNESS);
    assert_eq!(
        decision["inputs"]["project"]["role_snapshot_digest"],
        digest
    );
    assert!(decision["inputs"].get("compositions").is_none());

    // A document saved after the offer does not change what the attempt
    // resolved from: its snapshot stays stored, and names the old model.
    let pool = &c.env.env.pool;
    let level = roles::level("standard-medium", &[("fixture-a", "model-later", "low")]);
    roles::save(
        pool,
        c.env.actor,
        Kind::Intelligence,
        "standard-medium",
        &level,
    )
    .await;
    assert_ne!(roles::active(pool).await.digest(), digest);
    assert_eq!(ran_with(&c, attempt).await, Some(summary));
    let kept = aq_role_settings::snapshot(pool, digest)
        .await
        .unwrap()
        .expect("pinned");
    let launch = kept.resolve("developer", "standard-medium").unwrap();
    assert_eq!(launch.candidates[0].model, "model-a");
    // When the attempt's record goes, the summary and the pin go with it.
    let mut conn = pool.acquire().await.unwrap();
    aq_role_settings::attempts::forget(&mut conn, attempt)
        .await
        .unwrap();
    drop(conn);
    assert_eq!(ran_with(&c, attempt).await, None);
    assert!(pins(&c, attempt).await.is_empty());
}

/// A slot too small for the assembled offer: the task's work read names the
/// node and the short memory with both values; the same refusal again writes
/// nothing, and a slot that fits gets the offer and removes the reason.
#[tokio::test]
async fn an_offer_needing_more_memory_than_a_slot_names_memory_and_both_values() {
    let mut c = setup().await;
    let (pool, task) = (c.env.env.pool.clone(), c.env.lineage.task_id);
    let fits = c.request.available.memory_bytes;
    c.request.available.memory_bytes = 1;
    let (status, page) = poll(&c).await;
    assembled(&c).await;
    let work = super::holds::full_work(&c, task).await;
    let reasons = work["readiness"]["reasons"].as_array().unwrap();
    let reason = (reasons.iter())
        .find(|r| r["code"] == "slot_resources_short")
        .unwrap_or_else(|| panic!("{status} {page} {work}"));
    assert_eq!(reason["node_id"], c.request.identity.node_id.to_string());
    assert_eq!(reason["available"]["memory_bytes"], 1);
    let required = reason["required"]["memory_bytes"].as_u64().unwrap();
    assert!(required > 1, "{reason}");
    let message = reason["message"].as_str().unwrap();
    assert!(
        message.contains(&format!(
            "memory {:.1} GiB ({required} bytes) needed",
            required as f64 / 1073741824.0
        )) && message.contains("0.0 GiB (1 bytes) available"),
        "{message}"
    );
    let row = "SELECT refusal::text,recorded_at_ms FROM task_offer_refusals WHERE task_id=$1";
    let recorded = || {
        sqlx::query_as::<_, (String, i64)>(row)
            .bind(task)
            .fetch_one(&pool)
    };
    let first = recorded().await.unwrap();
    c.request.operation_id = Uuid::new_v4();
    poll(&c).await;
    assembled(&c).await;
    assert_eq!(recorded().await.unwrap(), first);
    c.request.available.memory_bytes = fits;
    c.request.operation_id = Uuid::new_v4();
    offered(&c).await;
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM task_offer_refusals")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(left, 0);
}

/// Spec 0014 §6.1: a task whose startup text is over the execution profile's
/// byte limit gets no offer, and its work read says so with both numbers and
/// the limit that was exceeded. Raising the limit lets the next poll offer
/// it, and the recorded reason is removed.
#[tokio::test]
async fn a_startup_over_its_limit_is_a_readiness_reason_until_an_offer_composes() {
    let mut c = setup().await;
    let (pool, task) = (c.env.env.pool.clone(), c.env.lineage.task_id);
    roles::save(
        &pool,
        c.env.actor,
        Kind::Execution,
        "sandbox",
        &roles::execution(64),
    )
    .await;
    let (status, page) = poll(&c).await;
    assert_eq!(status, 200, "{page}");
    assembled(&c).await;
    let attempts: i64 = sqlx::query_scalar("SELECT count(*) FROM execution_attempts")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(attempts, 0, "{page}");
    // Schema-checked by the work helper.
    let work = super::holds::full_work(&c, task).await;
    assert_eq!(work["readiness"]["state"], "held", "{work}");
    let reason = &work["readiness"]["reasons"][0];
    assert_eq!(reason["code"], "startup_over_limit", "{work}");
    assert_eq!(reason["limit"], 64);
    assert_eq!(reason["profile_limit"], 64);
    assert_eq!(reason["limiting"], "startup_context_bytes");
    assert_eq!(reason["execution_profile"], "sandbox");
    let bytes = reason["bytes"].as_u64().unwrap();
    assert!(bytes > 64, "{reason}");
    let message = reason["message"].as_str().unwrap();
    assert!(
        message.contains(&format!("{bytes} bytes"))
            && message.contains("limit of 64 bytes")
            && message.contains("startup_context_bytes of execution profile `sandbox`"),
        "{message}"
    );

    roles::save(
        &pool,
        c.env.actor,
        Kind::Execution,
        "sandbox",
        &roles::execution(8192),
    )
    .await;
    c.request.operation_id = Uuid::new_v4();
    offered(&c).await;
    let recorded: i64 = sqlx::query_scalar("SELECT count(*) FROM task_offer_refusals")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(recorded, 0);
    let work = super::holds::full_work(&c, task).await;
    let codes: Vec<&str> = (work["readiness"]["reasons"].as_array().unwrap().iter())
        .filter_map(|reason| reason["code"].as_str())
        .collect();
    assert!(!codes.contains(&"startup_over_limit"), "{work}");
}

/// An owner's retry of a task held `startup_over_limit` overrides it: the next
/// poll offers the task although the execution profile's limit is still too
/// small, the reason is gone, and the override names who and why.
#[tokio::test]
async fn an_owner_retry_overrides_a_startup_over_its_limit() {
    assert_startup_retry(false).await;
}

#[tokio::test]
async fn an_owner_retry_overrides_startup_after_a_failed_attempt() {
    assert_startup_retry(true).await;
}

async fn assert_startup_retry(prior_attempt: bool) {
    let mut c = setup().await;
    super::holds::owner_actions(&mut c).await;
    let (pool, task) = (c.env.env.pool.clone(), c.env.lineage.task_id);
    if prior_attempt {
        let native = offered(&c).await;
        let predecessor = native.offered.offer.binding.attempt_id;
        crate::common::native_offer::fail_and_release(&c, predecessor).await;
        let state = &c.env.env.state;
        let now = (state.clock)().timestamp_millis() as u64;
        use aq_server::profiled_execution::replacement::{self, Assessment};
        assert!(matches!(
            replacement::assess_task(state, task, now).await.unwrap(),
            Assessment::Replace(_)
        ));
    }
    roles::save(
        &pool,
        c.env.actor,
        Kind::Execution,
        "sandbox",
        &roles::execution(64),
    )
    .await;
    c.request.operation_id = Uuid::new_v4();
    poll(&c).await;
    assembled(&c).await;
    let work = super::holds::full_work(&c, task).await;
    assert_eq!(
        work["readiness"]["reasons"][0]["code"], "startup_over_limit",
        "{work}"
    );
    let operation = Uuid::new_v4();
    let reason = "the task is big on purpose";
    let (status, receipt) = super::holds::retry_with(&c, operation, Some(reason), false).await;
    assert_eq!(status, 200, "{receipt}");
    assert_eq!(receipt["data"]["disposition"], "confirmed", "{receipt}");
    // Replaying returns the original operation receipt in a new request envelope.
    let (status, replay) = super::holds::retry_with(&c, operation, Some(reason), false).await;
    assert_eq!(status, 200, "{replay}");
    assert_eq!(replay["data"], receipt["data"]);
    c.request.operation_id = Uuid::new_v4();
    offered(&c).await;
    let recorded: i64 = sqlx::query_scalar("SELECT count(*) FROM task_offer_refusals")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(recorded, 0);
    let (actor, reason): (String, String) =
        sqlx::query_as("SELECT actor,reason FROM task_startup_overrides WHERE task_id=$1")
            .bind(task)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        (actor.as_str(), reason.as_str()),
        ("owner@localhost", "the task is big on purpose")
    );
}

/// The actual offer path admits a 30 KiB task after twenty failed checks,
/// including 50 KiB of project notes, under the default startup Settings.
/// The fixture keeps its synthetic resource profile and uses the shipped
/// sandbox's startup allowance; its harness still qualifies only 8 KiB.
#[tokio::test]
async fn a_large_task_with_twenty_failed_checks_is_offered_under_default_startup_settings() {
    let body = "b".repeat(30 * 1024);
    let mut c = crate::common::native_offer::setup_with_task_body(&body).await;
    let pool = c.env.env.pool.clone();
    let defaults = aq_role_settings::startup::StartupLimits::default();
    assert_eq!(
        aq_role_settings::settings(&pool)
            .await
            .unwrap()
            .limits
            .startup,
        defaults
    );
    let shipped = aq_profiles::roles::default_documents()
        .into_iter()
        .find(|d| d.label == "execution/sandbox.md")
        .unwrap();
    let limit = aq_profiles::roles::parse_execution(&shipped.text)
        .unwrap()
        .limits
        .startup_context_bytes;
    roles::save(
        &pool,
        c.env.actor,
        Kind::Execution,
        "sandbox",
        &roles::execution(limit),
    )
    .await;
    c.env.env.body["role_notes"] = json!({"developer": "n".repeat(50 * 1024)});
    let bind =
        json!({"operation_id":Uuid::new_v4(),"expected_revision":2,"binding":c.env.env.body});
    let (status, saved) = crate::common::selection::call(
        &c.env.env.app,
        &crate::common::selection::path(),
        Some(bind),
        "owner@localhost",
    )
    .await;
    assert_eq!(status, 200, "{saved}");
    let thread = aq_task_comments::Thread {
        project_id: c.env.lineage.project_id,
        task_id: c.env.lineage.task_id,
    };
    let author = aq_task_comments::Author::System {
        component: "failed-check".into(),
    };
    let now = (c.env.env.state.clock)();
    for i in 0..20 {
        aq_task_comments::add(
            &pool,
            Uuid::new_v4(),
            thread,
            &author,
            &format!(
                "Failed check {i}: {}",
                "error: expected a value\n".repeat(200)
            ),
            now - chrono::Duration::milliseconds(20 - i),
        )
        .await
        .unwrap();
    }
    let native = offered(&c).await;
    let text = startup_text(&c, &native).await;
    assert!(text.len() > 65_536);
    assert!(text.len() as u64 <= defaults.limit(limit));
    assert!(text.contains(&body));
    assert!(text.contains("Failed check 19:"));
    assert!(!text.contains("Failed check 0:"));
    assert!(text.contains("left out to fit the startup budget"));
    assert!(text.contains("`aq comment list`"));
    let reference = native
        .offered
        .offer
        .manifest
        .context
        .references
        .iter()
        .find(|r| r.provenance.as_str().starts_with("aq.task-thread/"))
        .unwrap();
    assert!(reference.bytes <= u64::from(defaults.thread_bytes));
}

/// An attempt recorded before roles and profiles (spec 0014 §10): its stored
/// selection has the old catalog's shape and its summary names no snapshot.
/// The task's work read still answers and shows what it ran with.
#[tokio::test]
async fn an_attempt_recorded_before_roles_is_still_read() {
    let c = setup().await;
    let native = offered(&c).await;
    let attempt = native.offered.offer.binding.attempt_id;
    let pool = &c.env.env.pool;
    // As migration 0134 leaves such an attempt: the old key in the stored
    // selection and decision, a null snapshot digest and no pin.
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL session_replication_role='replica'")
        .execute(&mut *tx)
        .await
        .unwrap();
    let old = "jsonb_build_object('catalog_digest',{0}->'role_snapshot_digest','catalog_revision',1)||({0}-'role_snapshot_digest')";
    sqlx::query(&format!(
        "UPDATE intelligence_attempt_selections SET selection={} WHERE attempt_id=$1",
        old.replace("{0}", "selection")
    ))
    .bind(attempt)
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query(&format!(
        "UPDATE intelligence_decisions d SET decision=jsonb_set(decision,'{{outcome,resolved}}',{}) FROM profiled_launches l WHERE l.decision_id=d.decision_id AND l.attempt_id=$1",
        old.replace("{0}", "(decision#>'{outcome,resolved}')")
    ))
    .bind(attempt)
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query("UPDATE attempt_ran_with SET ran_with=ran_with||'{\"snapshot_digest\":null}' WHERE attempt_id=$1")
        .bind(attempt)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("DELETE FROM role_snapshot_pins WHERE attempt_id=$1")
        .bind(attempt)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let stored: Value = sqlx::query_scalar(
        "SELECT selection FROM intelligence_attempt_selections WHERE attempt_id=$1",
    )
    .bind(attempt)
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(serde_json::from_value::<aq_selection::ResolvedSelection>(stored).is_err());

    // The upgraded server starts with nothing verified in memory.
    c.env.env.state.store.forget_verified_profiled_facts();

    let summary = ran_with(&c, attempt).await.expect("a summary");
    assert_eq!(summary.snapshot_digest, None);
    let work = super::holds::full_work(&c, c.env.lineage.task_id).await;
    assert_eq!(work["execution"]["ran_with"]["role"], "developer");
    assert_eq!(
        work["execution"]["ran_with"]["snapshot_digest"],
        Value::Null
    );
    // The attempt's authority record is still readable: its stored selection
    // digest stands without the old shape being parsed.
    let mut tx = pool.begin().await.unwrap();
    let node = c.env.env.node;
    let view = aq_server::execution::authority::read_attempt(
        &c.env.env.state,
        &mut tx,
        node,
        attempt,
        aq_server::execution::authority::Policy::TerminalHistorical,
    )
    .await
    .expect("the authority view of an attempt recorded before roles");
    assert!(view.selection_digest.is_some());
    // The swarm's occupancy and pill reads count it without an error.
    aq_swarm_settings::admission::counts(&mut tx).await.unwrap();
}

/// A routed task runs on the level document of its class id: another model,
/// and the harness's own reasoning setting (`default`).
#[tokio::test]
async fn a_routed_task_runs_on_the_level_document_of_its_class() {
    let c = setup().await;
    route(&c, "simple-low");
    let native = offered(&c).await;
    let manifest = &native.offered.offer.manifest;
    assert_eq!(
        manifest.intelligence_profile.id.as_str(),
        "intelligence:simple-low"
    );
    assert_eq!(manifest.model.model.as_str(), "model-small");
    assert_eq!(manifest.model.reasoning.as_str(), "default");
    let summary = ran_with(&c, native.offered.offer.binding.attempt_id)
        .await
        .unwrap();
    assert_eq!(
        (summary.level.as_str(), summary.reasoning.as_str()),
        ("simple-low", "default")
    );
}

/// A task filed with the reviewer role gets the reviewer's prompt and only
/// its operations; the project's notes for that role follow the role text.
#[tokio::test]
async fn a_reviewer_task_gets_the_reviewer_prompt_its_operations_and_the_project_notes() {
    let mut c = setup().await;
    let notes = "Run the slow suite before you approve.";
    c.env.env.body["role_notes"] = json!({"reviewer": notes, "developer": "Not for a reviewer."});
    let bind =
        json!({"operation_id":Uuid::new_v4(),"expected_revision":2,"binding":c.env.env.body});
    let path = crate::common::selection::path();
    let (status, body) =
        crate::common::selection::call(&c.env.env.app, &path, Some(bind), "owner@localhost").await;
    assert_eq!(status, 200, "{body}");
    *c.metadata.lock().unwrap() = json!({"aq:role":"reviewer"});
    let native = offered(&c).await;
    let manifest = &native.offered.offer.manifest;
    assert_eq!(manifest.agent_profile.id.as_str(), "role:reviewer");
    assert_eq!(operations(&native), ["task.read", "knowledge.read"]);
    assert_eq!(
        manifest.permissions.requested.len(),
        2,
        "it asks for no source.write"
    );
    let text = startup_text(&c, &native).await;
    let role = c.env.snapshot.role("reviewer").unwrap();
    let after_platform = format!(
        "\n\n## Role\n{}\n\n## Rules\n{}\n\n{notes}\n\n{{",
        role.role_md.trim(),
        role.rules_md.trim()
    );
    assert!(text.contains(&after_platform), "{text}");
    assert!(text.contains("You are a code reviewer."));
    assert!(!text.contains("You are a software developer."));
    assert!(!text.contains("integrate the latest target branch"));
    assert!(!text.contains("Not for a reviewer."));
}

/// A startup text over the execution profile's byte limit is refused: no
/// offer and no attempt; the next ready task is not blocked by it.
#[tokio::test]
async fn a_startup_text_over_its_byte_limit_is_refused() {
    let c = setup().await;
    let pool = &c.env.env.pool;
    roles::save(
        pool,
        c.env.actor,
        Kind::Execution,
        "sandbox",
        &roles::execution(600),
    )
    .await;
    for _ in 0..2 {
        let (status, body) = poll(&c).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["body"]["offers"], json!([]), "{body}");
    }
    let attempts: i64 = sqlx::query_scalar("SELECT count(*) FROM execution_attempts")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(attempts, 0);
    // Within the limit again, the same task is offered.
    roles::save(
        pool,
        c.env.actor,
        Kind::Execution,
        "sandbox",
        &roles::execution(8192),
    )
    .await;
    offered(&c).await;
}

/// No offer needs a fact, a pin or a measurement: the control response has
/// no qualification and the measurement route is gone.
#[tokio::test]
async fn control_pins_no_qualification_and_no_measurement_route_exists() {
    let c = setup().await;
    let mut conn = c.env.env.pool.acquire().await.unwrap();
    aq_machine_control::claim_key(&mut conn, c.env.env.node, "desk")
        .await
        .unwrap();
    drop(conn);
    let (status, body) = send(&c, "/v1/worker/control", &json!({"schema_version":1})).await;
    assert_eq!(status, 200, "{body}");
    assert!(body.get("qualification").is_none(), "{body}");
    let (status, _) = send(
        &c,
        "/v1/worker/qualifications",
        &json!({"schema_version":1,"calls":[]}),
    )
    .await;
    assert_eq!(status, 404);
    offered(&c).await;
}

/// WS2: the execution profile's `worker_absence_ms` reaches the worker in the
/// offer manifest's resources, beside `memory_bytes`; 0 or absent, the manifest
/// omits it (until the grant deadline).
#[tokio::test]
async fn the_offer_manifest_carries_the_profiles_worker_absence() {
    let c = setup().await;
    roles::save(
        &c.env.env.pool,
        c.env.actor,
        Kind::Execution,
        "sandbox",
        &format!("{}- worker_absence_ms: 900000\n", roles::execution(8192)),
    )
    .await;
    let native = offered(&c).await;
    let resources = &native.offered.offer.manifest.resources;
    assert_eq!(resources.worker_absence_ms, Some(900_000));
    let wire = serde_json::to_value(&native.offered.offer.manifest).unwrap();
    assert_eq!(wire["resources"]["worker_absence_ms"], 900_000);
}

#[tokio::test]
async fn an_offer_without_a_worker_absence_omits_it() {
    let c = setup().await;
    let native = offered(&c).await;
    assert_eq!(
        native.offered.offer.manifest.resources.worker_absence_ms,
        None
    );
    let wire = serde_json::to_value(&native.offered.offer.manifest).unwrap();
    assert!(
        wire["resources"].get("worker_absence_ms").is_none(),
        "{wire}"
    );
}
