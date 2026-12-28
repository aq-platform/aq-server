//! Spec 0022 §2 (feature `provider_records`): provider records replace the
//! startup config's credentials and qualified harnesses as the source. The
//! live registry is the startup configuration plus what is generated from
//! the records (`aq_provider_records::generate`). It is rebuilt when the
//! stored records change, so a change applies at the next admission fence
//! (`intelligence::registry::current`) without a restart.
use crate::{
    AppState,
    authz::RequireOwner,
    error::{AppError, db},
    intelligence::config::LoadedRegistry,
    profiled_execution::definitions::Definition,
};
use aq_admission::ArtifactKind;
use aq_provider_records::{
    self as records, Base, Generated, LocalEndpoint, Machines, Record, Spec, store,
};
use axum::{
    Json, Router,
    extract::{Path, State},
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::PgConnection;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use uuid::Uuid;

mod cutover;
mod sign_in;
pub(crate) use cutover::LegacySections;
pub use cutover::initialize;
pub(crate) use cutover::initialize_read_only;

/// The live view, shared by every clone of the configuration.
#[derive(Clone, Default)]
pub struct Live {
    snapshot: Arc<RwLock<Option<Arc<Snapshot>>>>,
    // Ephemeral authenticated control reports: installed digests are never persisted.
    bundles: Arc<RwLock<std::collections::HashMap<Uuid, BundleReport>>>,
}
#[derive(Clone)]
pub struct BundleReport {
    pub machine: String,
    pub harnesses: Vec<aq_protocol::HarnessBundleStatus>,
}
impl std::fmt::Debug for Live {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let records = self.get().map_or(0, |s| s.records.len());
        f.debug_struct("Live").field("records", &records).finish()
    }
}
impl Live {
    pub fn report_bundles(
        &self,
        node: Uuid,
        machine: String,
        harnesses: Vec<aq_protocol::HarnessBundleStatus>,
    ) {
        if let Ok(mut reports) = self.bundles.write() {
            reports.insert(node, BundleReport { machine, harnesses });
        }
    }
    pub fn forget_bundles(&self, node: Uuid) {
        if let Ok(mut reports) = self.bundles.write() {
            reports.remove(&node);
        }
    }
    pub fn bundle_report(&self, node: Uuid) -> Option<BundleReport> {
        self.bundles.read().ok()?.get(&node).cloned()
    }
    pub fn node_harnesses(&self, node: Uuid) -> Option<Vec<aq_selection::AdvertisedHarness>> {
        // Missing reports must not restore eligibility from a template or a desired set.
        let report = self
            .bundle_report(node)
            .map_or_else(Vec::new, |r| r.harnesses);
        Some(
            report
                .iter()
                .filter(|status| {
                    aq_harness_catalog::catalog().harnesses.iter().any(|h| {
                        let desired = aq_protocol::DesiredHarness {
                            name: h.name.clone(),
                            version: h.cli_version.clone(),
                            bundle_digest: h.bundle.archive_sha256.clone(),
                        };
                        aq_machine_control::harness_bundles::installed_as_desired(&desired, status)
                    })
                })
                .map(|status| aq_selection::AdvertisedHarness {
                    harness: status.name.clone(),
                    version: status.version.clone(),
                })
                .collect(),
        )
    }
    pub fn bundle_refusal(
        &self,
        node: Uuid,
        harnesses: &[String],
    ) -> Option<aq_role_settings::refusals::OfferRefusal> {
        let report = self.bundle_report(node)?;
        let installed = self.node_harnesses(node)?;
        if harnesses.is_empty() || installed.iter().any(|h| harnesses.contains(&h.harness)) {
            return None;
        }
        let cli = harnesses.first()?.clone();
        let reason = report
            .harnesses
            .iter()
            .find(|s| s.name == cli)
            .and_then(|s| s.waiting.as_ref())
            .map_or("verified bundle not installed".into(), |w| w.to_string());
        Some(
            aq_role_settings::refusals::OfferRefusal::NodeHarnessBundleUnavailable {
                machine: report.machine,
                cli,
                reason,
            },
        )
    }
    pub fn get(&self) -> Option<Arc<Snapshot>> {
        self.snapshot.read().ok().and_then(|s| s.clone())
    }
    fn set(&self, snapshot: Arc<Snapshot>) {
        if let Ok(mut current) = self.snapshot.write() {
            *current = Some(snapshot);
        }
    }
}

/// The registry and definitions generated from one set of stored records.
pub struct Snapshot {
    pub records: Vec<Record>,
    /// The composed registry, with accounting rate cards from Settings.
    pub registry: Option<Arc<LoadedRegistry>>,
    /// The generated composite adapter definitions and harness qualifications.
    pub definitions: Arc<[Definition]>,
    pub generated: Generated,
    pub rate_revision: i64,
    pub rate_cards: Vec<aq_accounting::pricing::RateCardRevision>,
}

/// Desired bundles are independent of installed reports. Catalog order makes
/// the union stable and duplicate provider accounts never duplicate a bundle.
pub fn desired_harnesses(records: &[Record], node: Uuid) -> Vec<aq_protocol::DesiredHarness> {
    aq_harness_catalog::catalog()
        .harnesses
        .iter()
        .filter(|h| {
            records.iter().any(|r| {
                r.enabled
                    && r.spec.machines.admits(node)
                    && (!r.spec.is_local_endpoint()
                        || r.spec.local_endpoints.iter().any(|e| e.machine == node))
                    && r.spec.harnesses().any(|enabled| enabled.name == h.name)
            })
        })
        .map(|h| aq_protocol::DesiredHarness {
            name: h.name.clone(),
            version: h.cli_version.clone(),
            bundle_digest: h.bundle.archive_sha256.clone(),
        })
        .collect()
}

fn refused(error: records::Error) -> AppError {
    match error {
        records::Error::Invalid(text) => AppError::BadRequest(text),
        records::Error::Limit(text) => AppError::Conflict(text),
    }
}

/// Generates and loads the registry of `records` over the startup config.
/// Loading reads each record's source file, as startup reads `secret_file`.
pub fn build(config: &crate::config::Config, records: Vec<Record>) -> Result<Snapshot, AppError> {
    let configured = config.intelligence.as_deref().map(|r| &r.config);
    let bodies = config.profiled_execution.as_deref();
    let base = Base {
        definitions: bodies.map_or_else(Vec::new, |c| {
            (c.definition_bodies.iter())
                .map(|d| (d.artifact(), d.body()))
                .collect()
        }),
        harnesses: configured.map_or(&[], |c| &c.qualified_harnesses[..]),
        sources: configured.map_or(&[], |c| &c.accounting.sources[..]),
    };
    let generated = records::generate_with_native_terminal(
        &records,
        &base,
        config.antigravity_native_terminal_for.as_ref(),
    )
    .map_err(refused)?;
    let registry = if records.is_empty() {
        None
    } else {
        let composed = records::compose(configured, &records, &generated).map_err(refused)?;
        let composed = composed.map(|mut config_registry| {
            if config_registry.material_store.is_none() {
                config_registry.material_store =
                    Some(config.server.state_root.join("provider-logins"));
            }
            config_registry
        });
        let loaded = composed.map(|c| c.load()).transpose().map_err(|e| {
            AppError::Conflict(format!(
                "the registry with these provider records is refused: {e}"
            ))
        })?;
        loaded.map(Arc::new)
    };
    let definitions = (generated.definitions.iter())
        .map(|d| Definition::new(d.artifact.clone(), ArtifactKind::Definition, d.body.clone()))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| AppError::Internal)?;
    Ok(Snapshot {
        records,
        registry,
        definitions: definitions.into(),
        generated,
        rate_revision: 0,
        rate_cards: Vec::new(),
    })
}

fn apply_rates(snapshot: &mut Snapshot, configured: Option<&Arc<LoadedRegistry>>) {
    if snapshot.registry.is_none() {
        snapshot.registry = configured.cloned();
    }
    if let Some(registry) = &mut snapshot.registry {
        Arc::make_mut(registry).config.accounting.rate_cards = snapshot.rate_cards.clone();
    }
}

/// The live view for the stored records, rebuilt when they changed since it
/// was built (by this process or another).
pub async fn refresh(
    state: &AppState,
    conn: &mut PgConnection,
) -> Result<Option<Arc<Snapshot>>, AppError> {
    let stored = store::load(conn).await.map_err(db)?;
    if !store::present(conn).await.map_err(db)? {
        return Ok(None);
    }
    let configured_rates = state
        .config
        .intelligence
        .as_deref()
        .map_or(&[][..], |r| r.config.accounting.rate_cards.as_slice());
    records::settings::import_rates(conn, configured_rates)
        .await
        .map_err(db)?;
    let (rate_revision, rate_cards) = records::settings::rates(conn).await.map_err(db)?;
    let live = &state.config.provider_records;
    let current = live.get();
    if let Some(current) = &current
        && current.records == stored
        && current.rate_revision == rate_revision
    {
        return Ok(Some(current.clone()));
    }
    let mut snapshot = build(&state.config, stored)?;
    snapshot.rate_revision = rate_revision;
    snapshot.rate_cards = rate_cards;
    apply_rates(&mut snapshot, state.config.intelligence.as_ref());
    let snapshot = Arc::new(snapshot);
    live.set(snapshot.clone());
    Ok(Some(snapshot))
}

/// The generated definitions of the live view (empty without records).
pub fn generated_definitions(state: &AppState) -> Arc<[Definition]> {
    (state.config.provider_records.get()).map_or_else(|| Arc::from([]), |s| s.definitions.clone())
}

/// Selection's mask for record credentials (applied after membership): a
/// record's credential is in the pool exactly when its record is enabled.
/// A reserved attempt (`frozen`) keeps the view it was admitted with.
pub async fn mask(
    conn: &mut PgConnection,
    credentials: &mut [aq_selection::AuthorizedCredential],
    frozen: bool,
) -> Result<(), AppError> {
    if frozen {
        return Ok(());
    }
    let switches = store::switches(conn).await.map_err(db)?;
    for credential in credentials {
        if let Some((_, _, enabled)) = switches.iter().find(|(_, profile, _)| {
            profile
                .as_ref()
                .is_some_and(|profile| profile.0 == credential.profile)
        }) {
            credential.enabled &= enabled;
            continue;
        }
        let Some(id) = Record::id_of_profile(credential.profile.id.as_str()) else {
            continue;
        };
        credential.enabled = switches.iter().any(|(record, _, on)| *record == id && *on);
    }
    Ok(())
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/provider-records", get(list).post(add))
        .route("/api/provider-records/remove", post(remove))
        .route("/api/provider-records/login/import", post(import_login))
        .route("/api/provider-records/{record_id}", get(show))
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct AddRequest {
    operation_id: Uuid,
    provider: String,
    credential_kind: String,
    account_reference: String,
    endpoint_reference: String,
    machines: Machines,
    #[serde(default)]
    source_file: Option<PathBuf>,
    #[serde(default)]
    local_endpoints: Vec<LocalEndpoint>,
}
impl AddRequest {
    fn spec(&self) -> Spec {
        Spec {
            provider: self.provider.clone(),
            credential_kind: self.credential_kind.clone(),
            account_reference: self.account_reference.clone(),
            endpoint_reference: self.endpoint_reference.clone(),
            machines: self.machines.clone(),
            source_file: self.source_file.clone(),
            local_endpoints: self.local_endpoints.clone(),
        }
    }
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RemoveRequest {
    operation_id: Uuid,
    record_id: Uuid,
}

fn now(state: &AppState) -> Result<i64, AppError> {
    Some((state.clock)().timestamp_millis())
        .filter(|t| *t > 0)
        .ok_or(AppError::Internal)
}
fn payload_digest(value: &impl Serialize) -> Result<String, AppError> {
    let digest = aq_selection::digest(value).map_err(|_| AppError::Internal)?;
    Ok(digest.as_str().to_owned())
}
type Tx<'a> = sqlx::Transaction<'a, sqlx::Postgres>;
/// Serializes record writes with registry installs (same advisory lock), and
/// answers a replayed operation.
async fn begin<'a>(
    state: &'a AppState,
    (actor, operation): (Uuid, Uuid),
    digest: &str,
) -> Result<(Tx<'a>, Option<Value>), AppError> {
    let mut tx = state.store.pool.begin().await.map_err(db)?;
    if !store::present(&mut tx).await.map_err(db)? {
        return Err(AppError::Conflict(
            "provider records need a newer schema".into(),
        ));
    }
    sqlx::query("SELECT pg_advisory_xact_lock(712009)")
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    if let Some((stored, response)) = store::replay(&mut tx, actor, operation).await.map_err(db)? {
        if stored != digest {
            return Err(AppError::Conflict(
                "operation_id was used with a different request".into(),
            ));
        }
        return Ok((tx, Some(response)));
    }
    Ok((tx, None))
}

/// `provider.add`: stores the record, installs the registry with it, keeps
/// the generated definitions, and switches the live view after commit. An
/// identical disabled record is enabled again instead.
async fn add(
    State(state): State<AppState>,
    RequireOwner(owner): RequireOwner,
    Json(request): Json<AddRequest>,
) -> Result<Json<Value>, AppError> {
    let digest = payload_digest(&request)?;
    let key = (owner.id, request.operation_id);
    let (mut tx, replayed) = begin(&state, key, &digest).await?;
    if let Some(response) = replayed {
        return Ok(Json(response));
    }
    let configured_rates = state
        .config
        .intelligence
        .as_deref()
        .map_or(&[][..], |r| r.config.accounting.rate_cards.as_slice());
    records::settings::import_rates(&mut tx, configured_rates)
        .await
        .map_err(db)?;
    let spec = request.spec();
    let (_, limits) = store::limits(&mut tx).await.map_err(db)?;
    spec.validate(&limits).map_err(refused)?;
    let time = now(&state)?;
    let record = match store::find_account(&mut tx, &spec).await.map_err(db)? {
        Some(existing) if existing.spec != spec => {
            return Err(AppError::Conflict(format!(
                "provider record {} already holds this account and endpoint with other settings; remove it and add another account or endpoint reference",
                existing.id
            )));
        }
        Some(existing) => {
            store::set_enabled(&mut tx, existing.id, true, time)
                .await
                .map_err(db)?;
            Record {
                enabled: true,
                ..existing
            }
        }
        None => {
            let count = store::load(&mut tx).await.map_err(db)?.len();
            if count >= limits.max_records as usize {
                return Err(AppError::Conflict(format!(
                    "at most {} provider records (setting global.provider_limits max_records)",
                    limits.max_records
                )));
            }
            store::insert(&mut tx, Uuid::new_v4(), &spec, None, time)
                .await
                .map_err(db)?
        }
    };
    let stored = store::load(&mut tx).await.map_err(db)?;
    let mut snapshot = build(&state.config, stored)?;
    let (rate_revision, rate_cards) = records::settings::rates(&mut tx).await.map_err(db)?;
    snapshot.rate_revision = rate_revision;
    snapshot.rate_cards = rate_cards;
    apply_rates(&mut snapshot, state.config.intelligence.as_ref());
    let snapshot = Arc::new(snapshot);
    if let Some(registry) = &snapshot.registry {
        crate::intelligence::install_registry(&mut tx, registry).await?;
    }
    membership(&state, &mut tx, &record.spec.provider).await?;
    store::retain(&mut tx, &snapshot.generated.definitions, time)
        .await
        .map_err(db)?;
    let response = view(&record, &snapshot);
    store::record_operation(&mut tx, key, &digest, &response, time)
        .await
        .map_err(db)?;
    tx.commit().await.map_err(db)?;
    state.config.provider_records.set(snapshot);
    Ok(Json(response))
}

/// `provider.remove`: disables the record. The registry keeps its credential
/// so reserved attempts keep renewing; selection masks it for new starts.
async fn remove(
    State(state): State<AppState>,
    RequireOwner(owner): RequireOwner,
    Json(request): Json<RemoveRequest>,
) -> Result<Json<Value>, AppError> {
    let digest = payload_digest(&request)?;
    let key = (owner.id, request.operation_id);
    let (mut tx, replayed) = begin(&state, key, &digest).await?;
    if let Some(response) = replayed {
        return Ok(Json(response));
    }
    let record = (store::get(&mut tx, request.record_id).await.map_err(db)?)
        .ok_or_else(|| AppError::NotFound("no such provider record".into()))?;
    let time = now(&state)?;
    store::set_enabled(&mut tx, record.id, false, time)
        .await
        .map_err(db)?;
    membership(&state, &mut tx, &record.spec.provider).await?;
    let response =
        json!({"record_id": record.id, "provider": record.spec.provider, "enabled": false});
    store::record_operation(&mut tx, key, &digest, &response, time)
        .await
        .map_err(db)?;
    tx.commit().await.map_err(db)?;
    Ok(Json(response))
}

// Keep Settings > Providers in step with record writes. A null membership
// means all configured providers, so materialize that default before changing it.
async fn membership(
    state: &AppState,
    tx: &mut PgConnection,
    provider: &str,
) -> Result<(), AppError> {
    let defaults: Vec<_> = state
        .intelligence()
        .into_iter()
        .flat_map(|r| r.credentials.clone())
        .filter(|c| c.enabled)
        .map(|c| c.provider)
        .collect();
    sqlx::query(
        "UPDATE provider_settings SET revision=revision+1, providers=(
            SELECT COALESCE(jsonb_agg(DISTINCT id),'[]'::jsonb)
            FROM (
                SELECT jsonb_array_elements_text(COALESCE(providers,$2)) id
                UNION SELECT $1 WHERE EXISTS(
                    SELECT 1 FROM provider_records WHERE provider=$1 AND enabled
                )
            ) p WHERE id<>$1 OR EXISTS(
                SELECT 1 FROM provider_records WHERE provider=$1 AND enabled
            )
        ) WHERE singleton",
    )
    .bind(provider)
    .bind(json!(defaults))
    .execute(tx)
    .await
    .map_err(db)?;
    Ok(())
}

async fn current(state: &AppState) -> Result<Arc<Snapshot>, AppError> {
    let mut conn = state.store.pool.acquire().await.map_err(db)?;
    let snapshot = refresh(state, &mut conn).await?;
    Ok(snapshot.unwrap_or_else(|| {
        Arc::new(Snapshot {
            records: Vec::new(),
            registry: None,
            definitions: Arc::from([]),
            generated: Generated::default(),
            rate_revision: 0,
            rate_cards: Vec::new(),
        })
    }))
}

fn summary(record: &Record) -> Value {
    let s = &record.spec;
    json!({
        "record_id": record.id, "sequence": record.sequence, "enabled": record.enabled,
        "provider": s.provider, "credential_kind": s.credential_kind,
        "account_reference": s.account_reference, "endpoint_reference": s.endpoint_reference,
        "machines": s.machines, "has_source_file": s.source_file.is_some(),
        "local_endpoints": s.local_endpoints,
        "harnesses": s.harnesses().map(|h| h.name.as_str()).collect::<Vec<_>>(),
    })
}
/// A record with what is generated for it. Never the source file's path.
fn view(record: &Record, snapshot: &Snapshot) -> Value {
    let mut value = summary(record);
    let names: Vec<_> = record.spec.harnesses().map(|h| h.name.as_str()).collect();
    let harnesses: Vec<_> = (snapshot.generated.harnesses.iter())
        .filter(|h| names.contains(&h.harness.as_str()))
        .map(|h| json!({"harness": h.harness, "adapter": h.adapter, "qualification": h.qualification, "environment": h.environment}))
        .collect();
    let sources: Vec<_> = (snapshot.generated.sources.iter())
        .filter(|s| s.provider == record.spec.provider && names.contains(&s.harness.as_str()))
        .map(|s| json!({"provider": s.provider, "harness": s.harness, "reference": s.reference}))
        .collect();
    value["credential_profile"] = json!(record.profile().ok());
    value["generated"] = json!({"harnesses": harnesses, "accounting_sources": sources});
    value
}

async fn list(
    State(state): State<AppState>,
    RequireOwner(_): RequireOwner,
) -> Result<Json<Value>, AppError> {
    let snapshot = current(&state).await?;
    let records: Vec<_> = snapshot.records.iter().map(summary).collect();
    let mut value = json!({"records": records});
    sign_in::list(&state, &snapshot, &mut value).await?;
    Ok(Json(value))
}

async fn show(
    State(state): State<AppState>,
    RequireOwner(_): RequireOwner,
    Path(record_id): Path<Uuid>,
) -> Result<Json<Value>, AppError> {
    let snapshot = current(&state).await?;
    let record = (snapshot.records.iter())
        .find(|r| r.id == record_id)
        .ok_or_else(|| AppError::NotFound("no such provider record".into()))?;
    let mut value = view(record, &snapshot);
    sign_in::show(&state, &snapshot, record_id, &mut value).await?;
    Ok(Json(value))
}

/// Credential bytes are never serialized into a receipt or operation journal.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ImportRequest {
    operation_id: Uuid,
    provider: String,
    record_id: Option<Uuid>,
    login: String,
}

/// `provider.login.import`: the stored version's receipt, then the record's
/// sign-in state after a live probe of the imported login (`sign_in`).
async fn import_login(
    State(state): State<AppState>,
    owner: RequireOwner,
    request: Result<Json<ImportRequest>, axum::extract::rejection::JsonRejection>,
) -> Result<Json<Value>, AppError> {
    let Json(mut response) = import_version(State(state.clone()), owner, request).await?;
    sign_in::after_import(&state, &mut response).await?;
    Ok(Json(response))
}

async fn import_version(
    State(state): State<AppState>,
    RequireOwner(owner): RequireOwner,
    request: Result<Json<ImportRequest>, axum::extract::rejection::JsonRejection>,
) -> Result<Json<Value>, AppError> {
    use aq_login_store::{
        import::validate,
        operator::{OperatorUpload, operator_replace_in},
    };
    if aq_supervisor_control::read::acting_supervisor().is_some() {
        return Err(AppError::Forbidden(
            "login imports require the owner".into(),
        ));
    }
    let Json(request) =
        request.map_err(|_| AppError::BadRequest("invalid login import request".into()))?;
    let digest = payload_digest(&json!({"provider": request.provider,
        "record_id": request.record_id, "login_digest": aq_admission::Digest::of(request.login.as_bytes())}))?;
    let key = (owner.id, request.operation_id);
    let (mut tx, replayed) = begin(&state, key, &digest).await?;
    if let Some(response) = replayed {
        return Ok(Json(response));
    }
    let (_, limits) = store::limits(&mut tx).await.map_err(db)?;
    if request.login.is_empty() || request.login.len() > limits.login_max_bytes as usize {
        return Err(AppError::BadRequest(format!(
            "the login must be 1..={} bytes",
            limits.login_max_bytes
        )));
    }
    let snapshot = refresh(&state, &mut tx).await?.ok_or(AppError::Internal)?;
    let candidates: Vec<_> = snapshot
        .records
        .iter()
        .filter(|r| {
            r.enabled
                && r.spec.provider == request.provider
                && request.record_id.is_none_or(|id| id == r.id)
                && !matches!(r.spec.credential_kind.as_str(), "api_key" | "none")
        })
        .collect();
    if candidates.len() != 1 {
        return Err(AppError::BadRequest("select one enabled subscription-login provider record; use record_id when there are several".into()));
    }
    let record = candidates[0];
    let registry = snapshot.registry.as_ref().ok_or(AppError::Internal)?;
    let profile = record.profile().map_err(refused)?;
    let index = registry
        .credentials
        .iter()
        .position(|c| c.profile == profile)
        .ok_or(AppError::Internal)?;
    let bytes = validate(
        registry,
        index,
        zeroize::Zeroizing::new(request.login.into_bytes()),
    )
    .map_err(|e| AppError::BadRequest(e.to_string()))?;
    let time = now(&state)?;
    let version = operator_replace_in(
        &mut tx,
        registry,
        OperatorUpload {
            profile: &profile,
            revision: registry.credentials[index].revision,
            bytes: Arc::new(bytes),
            now_ms: time,
        },
    )
    .await
    .map_err(|e| match e {
        aq_login_store::operator::ReplaceError::Internal => AppError::Internal,
        _ => AppError::BadRequest(e.to_string()),
    })?;
    let response =
        json!({"record_id": record.id, "provider": record.spec.provider, "version": version});
    store::record_operation(&mut tx, key, &digest, &response, time)
        .await
        .map_err(db)?;
    tx.commit().await.map_err(db)?;
    Ok(Json(response))
}

/// JSON string escaping can expand every login byte to six bytes on the wire.
pub async fn import_request_limit(state: &AppState) -> Result<usize, AppError> {
    let mut conn = state.store.pool.acquire().await.map_err(db)?;
    let (_, limits) = store::limits(&mut conn).await.map_err(db)?;
    Ok(limits.login_max_bytes as usize * 6 + 4096)
}
