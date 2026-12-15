//! Owner/global-supervisor parser operations. Stored overlays are queried at
//! offer assembly and source enrollment, independently of registry revisions.
use super::*;
mod uploads;
use aq_intelligence_config::{AccountingCatalog, parser_authorization as rules};
use base64::Engine;
use std::collections::BTreeSet;

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/intelligence/parsers/check", post(check))
        .route("/api/intelligence/parsers/upload", post(uploads::upload))
        .route("/api/intelligence/parsers/release", post(register_release))
        .route("/api/intelligence/parsers/authorize", post(authorize))
        .route("/api/intelligence/parsers/rollback", post(rollback))
        .route("/api/intelligence/parsers/verify-fresh", post(verify_fresh))
        .layer(DefaultBodyLimit::max(96 * 1024 * 1024))
}
fn invalid(reason: String) -> AppError {
    bad(&reason)
}
fn actor(owner: Uuid) -> Value {
    match aq_supervisor_control::read::acting_supervisor() {
        Some(p) => json!({"kind":"supervisor","id":p.actor_id,"owner_id":owner}),
        None => json!({"kind":"owner","id":owner}),
    }
}
fn reason(text: &str) -> Result<()> {
    if text.trim().is_empty() || text.len() > 2048 {
        return Err(bad("reason must be 1-2048 bytes"));
    }
    Ok(())
}
async fn lock(state: &AppState) -> Result<sqlx::Transaction<'_, sqlx::Postgres>> {
    let mut tx = state.store.pool.begin().await.map_err(db)?;
    // Separate from registry installs (712009) and selector publication (712010).
    sqlx::query("SELECT pg_advisory_xact_lock(712011)")
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    aq_supervisor_control::owner::fence(&mut tx, now(state)?)
        .await
        .map_err(|_| AppError::Forbidden("supervisor owner lease changed".into()))?;
    Ok(tx)
}
async fn catalog_in(
    conn: &mut sqlx::PgConnection,
    mut catalog: AccountingCatalog,
) -> Result<AccountingCatalog> {
    let rows = sqlx::query("SELECT harness,parser FROM observation_parser_changes a WHERE kind='authorize' AND NOT EXISTS(SELECT 1 FROM observation_parser_changes r WHERE r.rolls_back=a.change_id) ORDER BY sequence")
        .fetch_all(conn).await.map_err(db)?;
    for row in rows {
        let parser = serde_json::from_value(row.get("parser")).map_err(|_| AppError::Internal)?;
        if rules::status(&catalog, row.get("harness"), &parser).map_err(invalid)?
            != "category_claim"
        {
            rules::merge(&mut catalog, row.get("harness"), parser).map_err(invalid)?;
        }
    }
    Ok(catalog)
}
/// Merge fresh DB authorizations with the host catalog; never modify the host
/// registry or the stored authority of an existing generation.
pub async fn effective_catalog(state: &AppState) -> Result<AccountingCatalog> {
    let base = loaded(state)?.config.accounting.clone();
    // Frozen migration fixtures predate the overlay. Current stores must still
    // fail on missing authorization tables rather than silently ignoring them.
    #[cfg(feature = "test-support")]
    if state.store.fixture_profile.is_some_and(|v| v < 277) {
        return Ok(base);
    }
    let mut conn = state.store.observation_pool.acquire().await.map_err(db)?;
    catalog_in(&mut conn, base).await
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RegisterRelease {
    worker_version: String,
    manifest: rules::Manifest,
    #[serde(default)]
    archive_base64: Option<String>,
    #[serde(default)]
    upload_id: Option<Uuid>,
    reason: String,
}
async fn register_release(
    State(state): State<AppState>,
    RequireOwner(user): RequireOwner,
    Json(request): Json<RegisterRelease>,
) -> Result<Json<Value>> {
    reason(&request.reason)?;
    if request.worker_version.is_empty() || request.worker_version.len() > 64 {
        return Err(bad("invalid worker_version"));
    }
    // Retained evidence is its own retry receipt after staging is consumed.
    if let Some(previous) = sqlx::query_scalar::<_, Value>(
        "SELECT release FROM observation_parser_releases WHERE worker_version=$1",
    )
    .bind(&request.worker_version)
    .fetch_optional(&state.store.pool)
    .await
    .map_err(db)?
    {
        if previous["source_revision"] != request.manifest.source_revision
            || previous["archive_sha256"] != request.manifest.archive_sha256
        {
            return Err(conflict(
                "worker version already registered with different release evidence",
            ));
        }
        return Ok(Json(
            json!({"worker_version":request.worker_version,"release":previous}),
        ));
    }
    let bytes = match (&request.archive_base64, request.upload_id) {
        (Some(text), None) => base64::engine::general_purpose::STANDARD
            .decode(text)
            .map_err(|_| bad("invalid archive base64"))?,
        (None, Some(id)) => {
            uploads::staged(
                &mut *state.store.pool.acquire().await.map_err(db)?,
                id,
                &actor(user.id),
                "archive",
            )
            .await?
        }
        _ => return Err(bad("provide archive_base64 or upload_id")),
    };
    let release =
        tokio::task::spawn_blocking(move || rules::Release::from_archive(request.manifest, &bytes))
            .await
            .map_err(|_| AppError::Internal)?
            .map_err(invalid)?;
    // Worker versions carry the deployed source suffix. Do not silently map a
    // plain semver shared by several deployed revisions to one parser set.
    if !request
        .worker_version
        .contains(&release.source_revision[..8])
    {
        return Err(bad(
            "worker_version must include the release revision (at least 8 characters)",
        ));
    }
    let value = serde_json::to_value(&release).map_err(|_| AppError::Internal)?;
    let mut tx = lock(&state).await?;
    let conflicting: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM observation_parser_releases WHERE source_revision=$1 AND release<>$2)")
        .bind(&release.source_revision).bind(&value).fetch_one(&mut *tx).await.map_err(db)?;
    if conflicting {
        return Err(conflict(
            "source revision already registered with different release evidence",
        ));
    }
    let previous: Option<Value> = sqlx::query_scalar(
        "SELECT release FROM observation_parser_releases WHERE worker_version=$1",
    )
    .bind(&request.worker_version)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?;
    if let Some(previous) = previous {
        if previous != value {
            return Err(conflict(
                "worker version already registered with different release evidence",
            ));
        }
    } else {
        sqlx::query("INSERT INTO observation_parser_releases(worker_version,source_revision,release,actor,reason,recorded_at_ms) VALUES($1,$2,$3,$4,$5,$6)")
            .bind(&request.worker_version).bind(&release.source_revision).bind(&value).bind(actor(user.id)).bind(&request.reason).bind(now(&state)? as i64).execute(&mut *tx).await.map_err(db)?;
    }
    uploads::consume(&mut tx, request.upload_id, &actor(user.id)).await?;
    tx.commit().await.map_err(db)?;
    Ok(Json(
        json!({"worker_version":request.worker_version,"release":release}),
    ))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}
async fn check(
    State(state): State<AppState>,
    RequireOwner(_): RequireOwner,
    Json(_): Json<Empty>,
) -> Result<Json<Value>> {
    let registry = loaded(&state)?;
    let catalog = effective_catalog(&state).await?;
    let rows = sqlx::query("SELECT n.id,n.worker_version,r.release FROM nodes n LEFT JOIN observation_parser_releases r USING(worker_version) WHERE n.revoked_at IS NULL ORDER BY n.worker_version,n.id").fetch_all(&state.store.pool).await.map_err(db)?;
    let mut workers = Vec::new();
    let mut complete = true;
    for row in rows {
        let release: Option<Value> = row.get("release");
        let mut harnesses = serde_json::Map::new();
        if let Some(release) = release {
            let release: rules::Release =
                serde_json::from_value(release).map_err(|_| AppError::Internal)?;
            for h in ["codex", "claude"] {
                let cap = release.parsers.get(h).ok_or(AppError::Internal)?;
                let status = rules::status(&catalog, h, &cap.parser).map_err(invalid)?;
                complete &= status == "authorized";
                let versions = selected(&registry, h);
                harnesses.insert(h.into(), json!({"status":status,"worker_parser":cap.parser,"provider":rules::provider(h).map_err(invalid)?,"selected_cli_versions":versions,"catalog_parsers":catalog.source(rules::provider(h).map_err(invalid)?,h).map(|s| s.parsers.iter().map(|p| &p.parser).collect::<Vec<_>>()).unwrap_or_default()}));
            }
            workers.push(json!({"node_id":row.get::<Uuid,_>("id"),"worker_version":row.get::<String,_>("worker_version"),"source_revision":release.source_revision,"harnesses":harnesses}));
        } else {
            complete = false;
            workers.push(json!({"node_id":row.get::<Uuid,_>("id"),"worker_version":row.get::<String,_>("worker_version"),"harnesses":null,"problem":"release evidence missing; register the digest-verified archive with observation.parser.release"}));
        }
    }
    let audit: Vec<Value> = sqlx::query_scalar("SELECT jsonb_build_object('change_id',change_id,'kind',kind,'actor',actor,'reason',reason,'harness',harness,'parser',parser,'rolls_back',rolls_back,'recorded_at_ms',recorded_at_ms) FROM observation_parser_changes ORDER BY sequence DESC LIMIT 100").fetch_all(&state.store.pool).await.map_err(db)?;
    Ok(Json(
        json!({"authorized":complete,"workers":workers,"recent_changes":audit}),
    ))
}
fn selected(registry: &config::LoadedRegistry, harness: &str) -> BTreeSet<String> {
    registry
        .config
        .qualified_harnesses
        .iter()
        .filter(|h| h.harness == harness)
        .map(|h| h.cli_version.clone())
        .collect()
}
async fn release(conn: &mut sqlx::PgConnection, revision: &str) -> Result<rules::Release> {
    let value: Value = sqlx::query_scalar("SELECT release FROM observation_parser_releases WHERE source_revision=$1 ORDER BY worker_version LIMIT 1").bind(revision).fetch_optional(conn).await.map_err(db)?.ok_or_else(|| bad("register verified worker release evidence first"))?;
    serde_json::from_value(value).map_err(|_| AppError::Internal)
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Authorize {
    operation_id: Uuid,
    qualification: Value,
    #[serde(default)]
    transcript: Option<String>,
    #[serde(default)]
    transcript_upload_id: Option<Uuid>,
    reason: String,
}
async fn replay(
    conn: &mut sqlx::PgConnection,
    operation: Uuid,
    actor: &Value,
    digest: &str,
) -> Result<bool> {
    let row = sqlx::query(
        "SELECT actor,request_digest FROM observation_parser_changes WHERE change_id=$1",
    )
    .bind(operation)
    .fetch_optional(conn)
    .await
    .map_err(db)?;
    match row {
        Some(row)
            if row.get::<Value, _>("actor") == *actor
                && row.get::<String, _>("request_digest") == digest =>
        {
            Ok(true)
        }
        Some(_) => Err(conflict(
            "operation ID reused with different request or actor",
        )),
        None => Ok(false),
    }
}
async fn authorize(
    State(state): State<AppState>,
    RequireOwner(user): RequireOwner,
    Json(request): Json<Authorize>,
) -> Result<Json<Value>> {
    reason(&request.reason)?;
    if request.operation_id.is_nil() {
        return Err(bad("operation_id required"));
    }
    let digest = rules::sha256(&serde_json::to_vec(&request).map_err(|_| AppError::Internal)?);
    let actor = actor(user.id);
    let mut tx = lock(&state).await?;
    if !replay(&mut tx, request.operation_id, &actor, &digest).await? {
        let revision = request.qualification["worker_source_revision"]
            .as_str()
            .ok_or_else(|| bad("worker_source_revision required"))?;
        let release = release(&mut tx, revision).await?;
        let registry = loaded(&state)?;
        let harness = request.qualification["harness"]
            .as_str()
            .ok_or_else(|| bad("harness required"))?;
        let transcript = match (&request.transcript, request.transcript_upload_id) {
            (Some(text), None) => text.as_bytes().to_vec(),
            (None, Some(id)) => uploads::staged(&mut tx, id, &actor, "transcript").await?,
            _ => return Err(bad("provide transcript or transcript_upload_id")),
        };
        let harness = rules::qualify(
            &request.qualification,
            &transcript,
            &release,
            &selected(&registry, harness),
        )
        .map_err(invalid)?;
        let parser = release
            .parsers
            .get(&harness)
            .ok_or(AppError::Internal)?
            .parser
            .clone();
        let mut catalog = catalog_in(&mut tx, registry.config.accounting.clone()).await?;
        if rules::status(&catalog, &harness, &parser).map_err(invalid)? == "authorized" {
            return Ok(Json(
                json!({"status":"authorized","change_id":null,"change":null}),
            ));
        }
        rules::merge(&mut catalog, &harness, parser.clone()).map_err(invalid)?;
        sqlx::query("INSERT INTO observation_parser_changes(change_id,actor,request_digest,reason,kind,harness,parser,qualification,transcript_sha256,recorded_at_ms) VALUES($1,$2,$3,$4,'authorize',$5,$6,$7,$8,$9)")
            .bind(request.operation_id).bind(&actor).bind(&digest).bind(&request.reason).bind(&harness).bind(json!(parser)).bind(&request.qualification).bind(rules::sha256(&transcript)).bind(now(&state)? as i64).execute(&mut *tx).await.map_err(db)?;
    }
    uploads::consume(&mut tx, request.transcript_upload_id, &actor).await?;
    tx.commit().await.map_err(db)?;
    Ok(Json(
        json!({"change_id":request.operation_id,"status":"authorized","applies_to":"new attempts"}),
    ))
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Rollback {
    operation_id: Uuid,
    change_id: Uuid,
    reason: String,
}
async fn rollback(
    State(state): State<AppState>,
    RequireOwner(user): RequireOwner,
    Json(request): Json<Rollback>,
) -> Result<Json<Value>> {
    reason(&request.reason)?;
    if request.operation_id.is_nil() {
        return Err(bad("operation_id required"));
    }
    let actor = actor(user.id);
    let digest = rules::sha256(&serde_json::to_vec(&request).map_err(|_| AppError::Internal)?);
    let mut tx = lock(&state).await?;
    if !replay(&mut tx, request.operation_id, &actor, &digest).await? {
        let row = sqlx::query("SELECT harness,parser FROM observation_parser_changes a WHERE change_id=$1 AND kind='authorize' AND NOT EXISTS(SELECT 1 FROM observation_parser_changes r WHERE r.rolls_back=a.change_id)").bind(request.change_id).fetch_optional(&mut *tx).await.map_err(db)?.ok_or_else(|| conflict("authorization missing or already rolled back"))?;
        sqlx::query("INSERT INTO observation_parser_changes(change_id,actor,request_digest,reason,kind,harness,parser,rolls_back,recorded_at_ms) VALUES($1,$2,$3,$4,'rollback',$5,$6,$7,$8)")
            .bind(request.operation_id).bind(&actor).bind(&digest).bind(&request.reason).bind(row.get::<String,_>("harness")).bind(row.get::<Value,_>("parser")).bind(request.change_id).bind(now(&state)? as i64).execute(&mut *tx).await.map_err(db)?;
    }
    tx.commit().await.map_err(db)?;
    Ok(Json(
        json!({"change_id":request.operation_id,"rolled_back":request.change_id}),
    ))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct VerifyFresh {
    attempt_id: Uuid,
    worker_source_revision: String,
    harness: String,
    after_ms: u64,
}
async fn verify_fresh(
    State(state): State<AppState>,
    RequireOwner(user): RequireOwner,
    Json(request): Json<VerifyFresh>,
) -> Result<Json<Value>> {
    let release = release(
        &mut *state.store.pool.acquire().await.map_err(db)?,
        &request.worker_source_revision,
    )
    .await?;
    let cap = release
        .parsers
        .get(&request.harness)
        .ok_or_else(|| bad("unknown harness"))?;
    if rules::status(
        &effective_catalog(&state).await?,
        &request.harness,
        &cap.parser,
    )
    .map_err(invalid)?
        != "authorized"
    {
        return Err(conflict("effective catalog does not authorize parser"));
    }
    let (mut after, mut through, mut events) = (0, None, Vec::new());
    loop {
        let page = crate::observations::inspection::events(
            &state,
            user.id,
            request.attempt_id,
            crate::observations::inspection::EventPageQuery {
                after_sequence: after,
                through_sequence: through,
                limit: 16,
            },
        )
        .await?;
        through = Some(page.through_sequence);
        events.extend(page.events.iter().map(|e| json!(e)));
        if events.len() > 8192 {
            return Err(bad(
                "verify-fresh event bound exceeded; use a fresh attempt",
            ));
        }
        match page.next_after {
            Some(next) => after = next,
            None => break,
        }
    }
    Ok(Json(rules::verify_events(&events, cap, request.after_ms)))
}
