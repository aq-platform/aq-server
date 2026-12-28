//! The settings command backends for `global.swarm` and `global.providers`
//! (settings design §3.2, §5.5). Lists of limits are keyed by their natural
//! keys: `limits.provider_limits.<provider>`,
//! `limits.cell_limits.<provider>.<level>` and
//! `limits.supervisor_provider_limits.<provider>`.
use crate::{
    CellLimit, CreditPreference, IndividualCellLimit, LevelCell, Mode, ProviderLimit, Settings,
    providers::{self, Provider},
    store::{self, OperationKey},
};
use aq_settings::{
    Backend, Class, Error, Member, Pattern, Problem, Read, Receipt, Shape, Unit, WriteRequest,
    changed_fields, journal,
};
use async_trait::async_trait;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use sqlx::{PgConnection, PgPool, Row};
use std::collections::BTreeMap;

pub const SWARM: &str = "global.swarm";
pub const PROVIDERS: &str = "global.providers";

pub static SWARM_PATTERNS: &[Pattern] = &[Pattern {
    key: SWARM,
    shape: Shape::Unit,
    fields: true,
    class: Class::Global,
    value_type: "object",
    summary: "Swarm: usage mode, Normal and Reduced level matrices, provider, cell and supervisor limits, balancing",
    grammar: "Object; a unit set replaces every field. normal and reduced map provider to level to limit (null: no matrix). limits.provider_limits.<provider>, limits.supervisor_provider_limits.<provider> and limits.cell_limits.<provider>.<level> are a limit or null (no limit); a field set adds a missing entry. limits.result_review_window_ms is the routing score lookback (null: 30 days, zero: disabled). List with depth=fields for the field keys",
    replaces: None,
}];

pub static PROVIDER_PATTERNS: &[Pattern] = &[Pattern {
    key: PROVIDERS,
    shape: Shape::Unit,
    fields: true,
    class: Class::Global,
    value_type: "object",
    summary: "Providers: member providers and the Codex login age limit",
    grammar: "Object: providers (provider IDs, each at most once) and codex_login_max_age_days (1 to 3650, or null). The revision is \"<store revision>:<available revision>\"; get answers the available providers in parsed",
    replaces: None,
}];

/// The swarm settings unit.
pub struct Swarm<'a> {
    pool: &'a PgPool,
}

impl<'a> Swarm<'a> {
    pub fn new(pool: &'a PgPool) -> Self {
        Self { pool }
    }
}

fn internal(error: crate::Error) -> Error {
    match error {
        crate::Error::Database(error) => error.into(),
        error => {
            tracing::error!(%error, "swarm settings backend");
            Error::Internal
        }
    }
}

fn limit_map<'l>(limits: impl Iterator<Item = (&'l String, Option<u32>)>) -> Value {
    Value::Object(limits.map(|(p, l)| (p.clone(), json!(l))).collect())
}

fn matrix_map(matrix: Option<&[CellLimit]>) -> Value {
    let Some(matrix) = matrix else {
        return Value::Null;
    };
    let mut map = Map::new();
    for cell in matrix {
        let provider = map
            .entry(cell.provider.clone())
            .or_insert_with(|| json!({}));
        provider[&cell.intelligence_class] = json!(cell.limit);
    }
    Value::Object(map)
}

/// The stored swarm settings as the unit value.
pub fn swarm_value(settings: &Settings) -> Value {
    let limits = &settings.limits;
    let mut cells = Map::new();
    for cell in &limits.cell_limits {
        let provider = cells
            .entry(cell.provider.clone())
            .or_insert_with(|| json!({}));
        provider[&cell.intelligence_class] = json!(cell.limit);
    }
    json!({
        "active_mode": settings.active_mode,
        "normal": matrix_map(settings.normal.as_deref()),
        "reduced": matrix_map(settings.reduced.as_deref()),
        "limits": {
            "supervisor_capacity": limits.supervisor_capacity,
            "supervisor_provider_limits": limit_map(
                limits.supervisor_provider_limits.iter().map(|p| (&p.provider, p.limit))),
            "balancing": limits.balancing,
            "result_review_window_ms": limits.result_review_window_ms,
            "provider_limits": limit_map(limits.provider_limits.iter().map(|p| (&p.provider, p.limit))),
            "cell_limits": cells,
            "credit_preferences": limits.credit_preferences,
        },
    })
}

/// Parses the fields of one object, naming every missing, unknown or
/// malformed field.
struct Fields<'v> {
    key: String,
    object: Option<&'v Map<String, Value>>,
    problems: &'v mut Vec<Problem>,
    seen: Vec<&'static str>,
}

impl<'v> Fields<'v> {
    fn new(key: &str, value: &'v Value, problems: &'v mut Vec<Problem>) -> Self {
        let object = value.as_object();
        if object.is_none() {
            problems.push(problem(key, "Supply an object."));
        }
        Self {
            key: key.into(),
            object,
            problems,
            seen: Vec::new(),
        }
    }

    fn field<T: DeserializeOwned>(&mut self, name: &'static str, expected: &str) -> Option<T> {
        self.seen.push(name);
        let object = self.object?;
        let key = format!("{}.{name}", self.key);
        let Some(value) = object.get(name) else {
            self.problems.push(problem(&key, "This field is required."));
            return None;
        };
        match serde_json::from_value(value.clone()) {
            Ok(value) => Some(value),
            Err(_) => {
                self.problems
                    .push(problem(&key, format!("Supply {expected}.")));
                None
            }
        }
    }

    fn finish(self) {
        for name in self.object.into_iter().flat_map(Map::keys) {
            if !self.seen.contains(&name.as_str()) {
                self.problems
                    .push(problem(&format!("{}.{name}", self.key), "Unknown field."));
            }
        }
    }
}

fn problem(key: &str, message: impl Into<String>) -> Problem {
    Problem {
        key: key.into(),
        message: message.into(),
    }
}

type Matrix = BTreeMap<String, BTreeMap<String, u32>>;
type Limits = BTreeMap<String, Option<u32>>;

fn matrix(map: Option<Matrix>) -> Option<Vec<CellLimit>> {
    map.map(|map| {
        map.into_iter()
            .flat_map(|(provider, levels)| {
                levels.into_iter().map(move |(level, limit)| CellLimit {
                    provider: provider.clone(),
                    intelligence_class: level,
                    limit,
                })
            })
            .collect()
    })
}

fn provider_limits(map: Limits) -> Vec<ProviderLimit> {
    map.into_iter()
        .map(|(provider, limit)| ProviderLimit { provider, limit })
        .collect()
}

/// The settings an `after` value states, or every problem with it. Entries
/// are checked against the levels when they change, as the legacy saves do.
fn parse_swarm(
    before: &Settings,
    after: &Value,
    levels: &[LevelCell],
) -> Result<Settings, Vec<Problem>> {
    let mut problems = Vec::new();
    let mut top = Fields::new(SWARM, after, &mut problems);
    let mode: Option<Mode> = top.field("active_mode", "\"normal\" or \"reduced\"");
    let normal: Option<Option<Matrix>> =
        top.field("normal", "null or an object of provider to level to limit");
    let reduced: Option<Option<Matrix>> =
        top.field("reduced", "null or an object of provider to level to limit");
    let limits_value = top.field::<Value>("limits", "an object");
    top.finish();
    let mut parsed = None;
    if let Some(value) = &limits_value {
        let key = format!("{SWARM}.limits");
        let mut fields = Fields::new(&key, value, &mut problems);
        let capacity: Option<Option<u32>> =
            fields.field("supervisor_capacity", "null or a non-negative integer");
        let supervisor: Option<Limits> = fields.field(
            "supervisor_provider_limits",
            "an object of provider to limit or null",
        );
        let balancing: Option<aq_selection::BalancingPolicy> =
            fields.field("balancing", "a balancing policy object");
        let review_window: Option<Option<u64>> = if value.get("result_review_window_ms").is_some() {
            fields.field("result_review_window_ms", "null or a non-negative integer")
        } else {
            Some(None)
        };
        let providers: Option<Limits> =
            fields.field("provider_limits", "an object of provider to limit or null");
        let cells: Option<BTreeMap<String, Limits>> = fields.field(
            "cell_limits",
            "an object of provider to level to limit or null",
        );
        let credit: Option<Vec<CreditPreference>> =
            fields.field("credit_preferences", "a list of credit preferences");
        fields.finish();
        if let (
            Some(capacity),
            Some(supervisor),
            Some(balancing),
            Some(review_window),
            Some(providers),
            Some(cells),
            Some(credit),
        ) = (
            capacity,
            supervisor,
            balancing,
            review_window,
            providers,
            cells,
            credit,
        ) {
            parsed = Some(crate::Limits {
                supervisor_capacity: capacity,
                supervisor_provider_limits: provider_limits(supervisor),
                balancing,
                result_review_window_ms: review_window,
                provider_limits: provider_limits(providers),
                cell_limits: cells
                    .into_iter()
                    .flat_map(|(provider, levels)| {
                        levels
                            .into_iter()
                            .map(move |(level, limit)| IndividualCellLimit {
                                provider: provider.clone(),
                                intelligence_class: level,
                                limit,
                            })
                    })
                    .collect(),
                credit_preferences: credit,
            });
        }
    }
    let (Some(mode), Some(normal), Some(reduced), Some(limits)) = (mode, normal, reduced, parsed)
    else {
        return Err(problems);
    };
    let settings = Settings {
        limits,
        revision: before.revision.clone(),
        active_mode: mode,
        normal: matrix(normal),
        reduced: matrix(reduced),
    };
    check_swarm(before, &settings, levels, &mut problems);
    if problems.is_empty() {
        Ok(settings)
    } else {
        Err(problems)
    }
}

fn supported_provider(levels: &[LevelCell], provider: &str) -> bool {
    levels.iter().any(|c| c.provider == provider)
}

fn check_providers(
    key: &str,
    before: &[ProviderLimit],
    after: &[ProviderLimit],
    levels: &[LevelCell],
    problems: &mut Vec<Problem>,
) {
    for limit in after {
        let old = before.iter().find(|p| p.provider == limit.provider);
        if old.map(|p| p.limit) != Some(limit.limit) && !supported_provider(levels, &limit.provider)
        {
            problems.push(problem(
                &format!("{key}.{}", limit.provider),
                "Select a provider that a level's candidates name.",
            ));
        }
    }
}

fn check_swarm(before: &Settings, after: &Settings, levels: &[LevelCell], out: &mut Vec<Problem>) {
    let (old, new) = (&before.limits, &after.limits);
    let limits = format!("{SWARM}.limits");
    check_providers(
        &format!("{limits}.supervisor_provider_limits"),
        &old.supervisor_provider_limits,
        &new.supervisor_provider_limits,
        levels,
        out,
    );
    check_providers(
        &format!("{limits}.provider_limits"),
        &old.provider_limits,
        &new.provider_limits,
        levels,
        out,
    );
    for cell in &new.cell_limits {
        let unchanged = old.cell_limits.iter().any(|c| c == cell);
        let supported = levels.iter().any(|c| {
            c.provider == cell.provider && c.intelligence_class == cell.intelligence_class
        });
        if !unchanged && !supported {
            out.push(problem(
                &format!(
                    "{limits}.cell_limits.{}.{}",
                    cell.provider, cell.intelligence_class
                ),
                "Select a provider and level of the active intelligence levels.",
            ));
        }
    }
    if new.balancing.qualification.is_some() {
        out.push(problem(
            &format!("{limits}.balancing.qualification"),
            "Set the qualification on a task route only.",
        ));
    }
    if new.balancing != old.balancing && !new.balancing.valid() {
        out.push(problem(
            &format!("{limits}.balancing"),
            "Weights are 0 to 100 and not both 0, the ceiling at most 100 percent, stale_after_ms positive, and at most 16 required harnesses and providers.",
        ));
    }
    if new.credit_preferences != old.credit_preferences {
        let key = format!("{limits}.credit_preferences");
        let mut check = crate::Limits::default();
        let refused = new.credit_preferences.iter().find_map(|preference| {
            let change = crate::CreditPreferenceChange {
                provider: preference.provider.clone(),
                account_reference: preference.account_reference.clone(),
                ends_at_ms: Some(preference.ends_at_ms),
            };
            check.set_credit_preference(change, levels).err()
        });
        if let Some(error) = refused {
            out.push(problem(&key, error.to_string()));
        } else if check.credit_preferences.len() != new.credit_preferences.len() {
            out.push(problem(&key, "Name each provider account at most once."));
        }
    }
    check_matrices(before, after, levels, out);
}

fn check_matrices(
    before: &Settings,
    after: &Settings,
    levels: &[LevelCell],
    out: &mut Vec<Problem>,
) {
    let normal_changed = after.normal != before.normal;
    let reduced_changed = after.reduced != before.reduced;
    match &after.normal {
        None if before.normal.is_some() => out.push(problem(
            &format!("{SWARM}.normal"),
            "Normal limits cannot be removed.",
        )),
        Some(normal) if normal_changed => {
            if let Err(error) = crate::validate(normal, levels) {
                out.push(problem(&format!("{SWARM}.normal"), error.to_string()));
            }
        }
        _ => {}
    }
    if let Some(reduced) = &after.reduced
        && (reduced_changed || normal_changed)
    {
        if reduced_changed && let Err(error) = crate::validate(reduced, levels) {
            out.push(problem(&format!("{SWARM}.reduced"), error.to_string()));
        }
        if reduced.iter().any(|c| {
            Some(c.limit)
                > crate::cell_limit(after.normal.as_deref(), &c.provider, &c.intelligence_class)
        }) {
            out.push(problem(
                &format!("{SWARM}.reduced"),
                "Reduced usage limits cannot exceed Normal limits.",
            ));
        }
    }
    if after.active_mode == Mode::Reduced
        && (after.active_mode != before.active_mode || reduced_changed)
    {
        match &after.reduced {
            None => out.push(problem(
                &format!("{SWARM}.active_mode"),
                "Configure Reduced usage before enabling it.",
            )),
            Some(reduced) if !reduced_changed => {
                if let Err(error) = crate::validate(reduced, levels) {
                    out.push(problem(&format!("{SWARM}.reduced"), error.to_string()));
                }
            }
            Some(_) => {}
        }
    }
}

/// A field set may add an entry to one of the keyed limit lists.
fn with_new_entry(before: &Value, field: Option<&str>) -> (Value, bool) {
    let mut value = before.clone();
    let parts: Vec<&str> = field.map(|f| f.split('.').collect()).unwrap_or_default();
    let create = match parts.as_slice() {
        [
            "limits",
            "provider_limits" | "supervisor_provider_limits",
            _,
        ] => true,
        ["limits", "cell_limits", provider, _] => {
            if let Some(cells) = value["limits"]["cell_limits"].as_object_mut() {
                cells
                    .entry(provider.to_string())
                    .or_insert_with(|| json!({}));
            }
            true
        }
        _ => false,
    };
    (value, create)
}

fn decimal(request: &WriteRequest<'_>) -> Result<i64, Error> {
    let raw = &request.set.expected_revision;
    raw.parse::<i64>()
        .ok()
        .filter(|r| *r >= 0 && r.to_string() == *raw)
        .ok_or(Error::Request(
            "expected_revision must be a decimal revision string.",
        ))
}

fn actor(request: &WriteRequest<'_>) -> uuid::Uuid {
    request.actor.on_behalf_of.unwrap_or(request.actor.id)
}

#[async_trait]
impl Backend for Swarm<'_> {
    fn patterns(&self) -> &'static [Pattern] {
        SWARM_PATTERNS
    }

    async fn list(&self, pattern: &Pattern, _: Option<uuid::Uuid>) -> Result<Vec<Unit>, Error> {
        let conn = &mut *self.pool.acquire().await?;
        let settings = store::settings(conn, false).await.map_err(internal)?;
        Ok(vec![Unit::new(pattern.key.into(), settings.revision)])
    }

    async fn read(&self, _: Member<'_>) -> Result<Option<Read>, Error> {
        let conn = &mut *self.pool.acquire().await?;
        let settings = store::settings(conn, false).await.map_err(internal)?;
        Ok(Some(Read {
            value: swarm_value(&settings),
            revision: settings.revision,
            ..Read::default()
        }))
    }

    async fn write(&self, request: WriteRequest<'_>) -> Result<Receipt, Error> {
        let unit = request.member.key;
        let key = request.set.key.as_str();
        let expected = decimal(&request)?;
        let request_digest = journal::request_digest(&request);
        let mut tx = self.pool.begin().await?;
        sqlx::query("SELECT singleton FROM role_settings WHERE singleton FOR SHARE")
            .execute(&mut *tx)
            .await?;
        let mut settings = store::lock(&mut tx).await.map_err(internal)?;
        if let Some(receipt) =
            journal::replay(&mut tx, request.set.operation_id, &request_digest).await?
        {
            return Ok(receipt);
        }
        if settings.revision != expected.to_string() {
            return Err(Error::Stale {
                key: key.into(),
                unit: unit.into(),
                current_revision: settings.revision,
            });
        }
        let before = swarm_value(&settings);
        let (base, create) = with_new_entry(&before, request.member.field);
        let after = aq_settings::merged(&request, &base, create)?;
        let changed = changed_fields(unit, &before, &after);
        aq_settings::authorize_changes(request.actor.caller, Class::Global, None, &changed)?;
        let levels = store::levels(&mut tx).await.map_err(internal)?;
        let next = parse_swarm(&settings, &after, &levels).map_err(Error::Invalid)?;
        let operation = OperationKey {
            actor: actor(&request),
            id: request.set.operation_id,
        };
        let payload = json!({"kind": "settings", "request": {
            "key": key, "value": request.set.value, "expected_revision": request.set.expected_revision,
        }});
        if !matches!(store::replay(&mut tx, operation, &payload).await, Ok(None)) {
            return Err(Error::Conflict(request.set.operation_id));
        }
        settings.active_mode = next.active_mode;
        settings.normal = next.normal;
        settings.reduced = next.reduced;
        settings.limits = next.limits;
        store::persist(&mut tx, &mut settings)
            .await
            .map_err(internal)?;
        let snapshot = store::snapshot(&mut tx, settings, levels)
            .await
            .map_err(internal)?;
        let revision = snapshot.settings.revision.clone();
        store::record(&mut tx, operation, payload, &snapshot)
            .await
            .map_err(internal)?;
        let receipt = Receipt {
            key: key.into(),
            unit: unit.into(),
            previous_revision: expected.to_string(),
            revision,
            replayed: false,
            digest: None,
        };
        let kept = journal::kept(&mut tx).await?;
        journal::record(&mut tx, &request, &request_digest, &receipt, &changed, kept).await?;
        tx.commit().await?;
        Ok(receipt)
    }
}

/// The provider membership unit. `available` is what the server's
/// configuration offers, as the owner route reads it.
pub struct Providers<'a> {
    pool: &'a PgPool,
    available: Vec<Provider>,
}

impl<'a> Providers<'a> {
    pub fn new(pool: &'a PgPool, available: Vec<Provider>) -> Self {
        Self { pool, available }
    }
}

/// The unit value and the composite revision of a provider snapshot.
fn provider_unit(snapshot: &Value) -> (Value, String) {
    let value = json!({
        "providers": snapshot["providers"],
        "codex_login_max_age_days": snapshot["codex_login_max_age_days"],
    });
    let revision = format!(
        "{}:{}",
        snapshot["revision"].as_str().unwrap_or_default(),
        snapshot["available_revision"].as_str().unwrap_or_default()
    );
    (value, revision)
}

fn parse_providers(after: &Value) -> Result<(Vec<String>, Option<i32>), Vec<Problem>> {
    let mut problems = Vec::new();
    let mut fields = Fields::new(PROVIDERS, after, &mut problems);
    let providers: Option<Vec<String>> = fields.field("providers", "a list of provider IDs");
    let days: Option<Option<i32>> =
        fields.field("codex_login_max_age_days", "null or a number of days");
    fields.finish();
    if let Some(providers) = &providers {
        let unique = providers.iter().collect::<std::collections::BTreeSet<_>>();
        if providers.len() > 32
            || unique.len() != providers.len()
            || providers.iter().any(|id| id.is_empty() || id.len() > 512)
        {
            problems.push(problem(
                &format!("{PROVIDERS}.providers"),
                "Choose each provider at most once, at most 32.",
            ));
        }
    }
    if let Some(Some(days)) = days
        && !(1..=3650).contains(&days)
    {
        problems.push(problem(
            &format!("{PROVIDERS}.codex_login_max_age_days"),
            "The Codex login age limit is between 1 and 3650 days, or null for none.",
        ));
    }
    match (providers, days) {
        (Some(providers), Some(days)) if problems.is_empty() => Ok((providers, days)),
        _ => Err(problems),
    }
}

async fn provider_row(conn: &mut PgConnection, available: &[Provider]) -> Result<Value, Error> {
    let row = sqlx::query(
        "SELECT revision,providers,codex_login_max_age_days FROM provider_settings WHERE singleton FOR UPDATE",
    )
    .fetch_one(conn)
    .await?;
    let stored = row
        .get::<Option<Value>, _>("providers")
        .map(serde_json::from_value)
        .transpose()
        .map_err(|_| Error::Internal)?;
    Ok(providers::snapshot(
        row.get("revision"),
        stored,
        row.get("codex_login_max_age_days"),
        available,
    ))
}

#[async_trait]
impl Backend for Providers<'_> {
    fn patterns(&self) -> &'static [Pattern] {
        PROVIDER_PATTERNS
    }

    async fn list(&self, pattern: &Pattern, _: Option<uuid::Uuid>) -> Result<Vec<Unit>, Error> {
        let snapshot = providers::read(self.pool, &self.available)
            .await
            .map_err(internal)?;
        Ok(vec![Unit::new(
            pattern.key.into(),
            provider_unit(&snapshot).1,
        )])
    }

    async fn read(&self, _: Member<'_>) -> Result<Option<Read>, Error> {
        let snapshot = providers::read(self.pool, &self.available)
            .await
            .map_err(internal)?;
        let (value, revision) = provider_unit(&snapshot);
        Ok(Some(Read {
            revision,
            value,
            parsed: Some(json!({"available": snapshot["available"]})),
            ..Read::default()
        }))
    }

    async fn write(&self, request: WriteRequest<'_>) -> Result<Receipt, Error> {
        let unit = request.member.key;
        let key = request.set.key.as_str();
        let (store_revision, available_revision) = request
            .set
            .expected_revision
            .split_once(':')
            .filter(|(store, _)| store.parse::<i64>().is_ok_and(|r| r >= 0))
            .ok_or(Error::Request(
                "expected_revision must be the composite \"<store>:<available>\" revision.",
            ))?;
        let request_digest = journal::request_digest(&request);
        let mut tx = self.pool.begin().await?;
        #[cfg(feature = "provider_records")]
        sqlx::query("SELECT pg_advisory_xact_lock(712009)")
            .execute(&mut *tx)
            .await?;
        store::lock(&mut tx).await.map_err(internal)?;
        let current = provider_row(&mut tx, &self.available).await?;
        if let Some(receipt) =
            journal::replay(&mut tx, request.set.operation_id, &request_digest).await?
        {
            return Ok(receipt);
        }
        let (before, revision) = provider_unit(&current);
        if revision != request.set.expected_revision {
            return Err(Error::Stale {
                key: key.into(),
                unit: unit.into(),
                current_revision: revision,
            });
        }
        let after = aq_settings::merged(&request, &before, false)?;
        let changed = changed_fields(unit, &before, &after);
        aq_settings::authorize_changes(request.actor.caller, Class::Global, None, &changed)?;
        let (members, days) = parse_providers(&after).map_err(Error::Invalid)?;
        let save = providers::SaveRequest {
            operation_id: request.set.operation_id,
            expected_revision: store_revision.into(),
            expected_available_revision: available_revision.into(),
            providers: members,
            codex_login_max_age_days: Some(days),
        };
        let response = providers::save_in(&mut tx, actor(&request), &save, &self.available)
            .await
            .map_err(|error| match error {
                crate::Error::Invalid(message) => Error::invalid(unit, message),
                crate::Error::Conflict(_) => Error::Conflict(request.set.operation_id),
                error => internal(error),
            })?;
        let receipt = Receipt {
            key: key.into(),
            unit: unit.into(),
            previous_revision: revision,
            revision: provider_unit(&response).1,
            replayed: false,
            digest: None,
        };
        let kept = journal::kept(&mut tx).await?;
        journal::record(&mut tx, &request, &request_digest, &receipt, &changed, kept).await?;
        tx.commit().await?;
        Ok(receipt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn levels() -> Vec<LevelCell> {
        ["standard", "standard-high"]
            .iter()
            .map(|level| LevelCell {
                provider: "anthropic".into(),
                intelligence_class: (*level).into(),
                display_name: (*level).into(),
            })
            .collect()
    }

    fn settings() -> Settings {
        Settings {
            limits: crate::Limits::default(),
            revision: "3".into(),
            active_mode: Mode::Normal,
            normal: None,
            reduced: None,
        }
    }

    #[test]
    fn a_cell_field_round_trips_and_changes_that_cell_only() {
        let before = settings();
        let value = swarm_value(&before);
        let path = "limits.cell_limits.anthropic.standard-high";
        let (mut after, create) = with_new_entry(&value, Some(path));
        assert!(create);
        let parts: Vec<_> = path.split('.').collect();
        assert!(aq_settings::merge_field(&mut after, &parts, json!(2)));
        assert_eq!(
            changed_fields(SWARM, &value, &after),
            [format!("{SWARM}.{path}")]
        );
        let parsed = parse_swarm(&before, &after, &levels()).unwrap();
        assert_eq!(parsed.limits.cell_limits.len(), 1);
        assert_eq!(
            crate::effective_limit(&parsed, "anthropic", "standard-high"),
            Some(2)
        );
        assert_eq!(
            crate::effective_limit(&parsed, "anthropic", "standard"),
            None
        );
        assert_eq!(swarm_value(&parsed), after);
    }

    #[test]
    fn a_task_qualification_cannot_be_installed_as_global_policy() {
        let before = settings();
        let mut after = swarm_value(&before);
        after["limits"]["balancing"]["qualification"] = json!({
            "risk":"low", "capabilities":[], "locality":"local_only"
        });
        let problems = parse_swarm(&before, &after, &levels()).unwrap_err();
        assert_eq!(
            problems[0].key,
            "global.swarm.limits.balancing.qualification"
        );
    }

    #[test]
    fn every_bad_swarm_field_is_named() {
        let before = settings();
        let mut after = swarm_value(&before);
        after["active_mode"] = json!("reduced");
        after["limits"]["provider_limits"] = json!({"nobody": 1});
        after["limits"]["cell_limits"] = json!({"anthropic": {"deep": 1}});
        after["limits"]["surprise"] = json!(1);
        let problems = parse_swarm(&before, &after, &levels()).unwrap_err();
        let keys: Vec<_> = problems.iter().map(|p| p.key.as_str()).collect();
        assert_eq!(
            keys,
            [
                "global.swarm.limits.surprise",
                "global.swarm.limits.provider_limits.nobody",
                "global.swarm.limits.cell_limits.anthropic.deep",
                "global.swarm.active_mode",
            ]
        );
    }

    #[test]
    fn provider_values_are_checked_by_field() {
        let ok = json!({"providers": ["anthropic"], "codex_login_max_age_days": null});
        assert_eq!(
            parse_providers(&ok).unwrap(),
            (vec!["anthropic".into()], None)
        );
        let bad = json!({"providers": ["a", "a"], "codex_login_max_age_days": 0, "x": 1});
        let keys: Vec<_> = parse_providers(&bad)
            .unwrap_err()
            .into_iter()
            .map(|p| p.key)
            .collect();
        assert_eq!(
            keys,
            [
                "global.providers.x",
                "global.providers.providers",
                "global.providers.codex_login_max_age_days",
            ]
        );
        let snapshot = json!({"revision": "4", "available_revision": "sha256:ab",
            "providers": [], "codex_login_max_age_days": null});
        assert_eq!(provider_unit(&snapshot).1, "4:sha256:ab");
    }
}
