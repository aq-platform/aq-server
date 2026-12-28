use crate::*;
use aq_profiles::roles::Snapshot as RoleSnapshot;
use sqlx::{PgConnection, PgPool, Row};

/// The same singleton lock must cover the scheduler's occupancy check and reservation.
pub async fn lock(conn: &mut PgConnection) -> Result<Settings> {
    settings(conn, true).await
}
pub(crate) async fn settings(conn: &mut PgConnection, locked: bool) -> Result<Settings> {
    let sql = if locked {
        "SELECT revision,active_mode,normal,reduced,limits FROM swarm_settings WHERE singleton FOR UPDATE"
    } else {
        "SELECT revision,active_mode,normal,reduced,limits FROM swarm_settings WHERE singleton"
    };
    let row = sqlx::query(sql).fetch_one(conn).await?;
    let decode = |name| -> Result<Option<Vec<CellLimit>>> {
        row.get::<Option<serde_json::Value>, _>(name)
            .map(serde_json::from_value)
            .transpose()
            .map_err(|_| Error::Internal)
    };
    Ok(Settings {
        limits: serde_json::from_value(row.get("limits")).map_err(|_| Error::Internal)?,
        revision: row.get::<i64, _>("revision").to_string(),
        active_mode: match row.get::<String, _>("active_mode").as_str() {
            "normal" => Mode::Normal,
            "reduced" => Mode::Reduced,
            _ => return Err(Error::Internal),
        },
        normal: decode("normal")?,
        reduced: decode("reduced")?,
    })
}
/// The classes are the level documents of the active role snapshot (spec 0014
/// §5.2): one cell per limit provider a level's candidates name. Model names
/// never define a class.
pub async fn levels(conn: &mut PgConnection) -> Result<Vec<LevelCell>> {
    let bytes: Option<Vec<u8>> = sqlx::query_scalar(
        "SELECT s.snapshot FROM role_settings r JOIN role_snapshots s ON s.digest=r.active_digest WHERE r.singleton",
    )
    .fetch_optional(&mut *conn)
    .await?;
    let Some(bytes) = bytes else {
        return Ok(Vec::new());
    };
    let snapshot = RoleSnapshot::from_stored_bytes(&bytes).map_err(|_| Error::Internal)?;
    let mut cells = std::collections::BTreeMap::new();
    for level in snapshot.intelligence_profiles() {
        for (candidate, harness) in level
            .candidates
            .iter()
            .flat_map(|c| c.harnesses.iter().map(move |h| (c, h)))
        {
            let provider = aq_selection::antigravity_quota::limit_provider(
                &candidate.provider,
                harness,
                &candidate.model,
            );
            cells
                .entry((provider.to_owned(), level.id.clone()))
                .or_insert_with(|| LevelCell {
                    provider: provider.to_owned(),
                    intelligence_class: level.id.clone(),
                    display_name: if level.name.trim().is_empty() {
                        level.id.clone()
                    } else {
                        level.name.clone()
                    },
                });
        }
    }
    Ok(cells.into_values().collect())
}
pub(crate) async fn snapshot(
    conn: &mut PgConnection,
    settings: Settings,
    levels: Vec<LevelCell>,
) -> Result<Snapshot> {
    let counts = crate::admission::counts(conn).await?;
    let mut unclassified = std::collections::BTreeMap::<String, (u64, u64)>::new();
    for count in &counts {
        if !levels.iter().any(|c| {
            c.provider == count.provider && c.intelligence_class == count.intelligence_class
        }) {
            let totals = unclassified.entry(count.provider.clone()).or_default();
            totals.0 += u64::from(count.running);
            totals.1 += u64::from(count.waiting);
        }
    }
    let cells = levels
        .into_iter()
        .map(|c| Cell {
            normal_limit: cell_limit(
                settings.normal.as_deref(),
                &c.provider,
                &c.intelligence_class,
            ),
            reduced_limit: cell_limit(
                settings.reduced.as_deref(),
                &c.provider,
                &c.intelligence_class,
            ),
            effective_limit: effective_limit(&settings, &c.provider, &c.intelligence_class),
            running: Some(
                counts
                    .iter()
                    .find(|n| {
                        n.provider == c.provider && n.intelligence_class == c.intelligence_class
                    })
                    .map_or(0, |n| u64::from(n.running)),
            ),
            waiting: Some(
                counts
                    .iter()
                    .find(|n| {
                        n.provider == c.provider && n.intelligence_class == c.intelligence_class
                    })
                    .map_or(0, |n| u64::from(n.waiting)),
            ),
            level: c,
        })
        .collect();
    Ok(Snapshot {
        settings,
        cells,
        unclassified: unclassified
            .into_iter()
            .map(|(provider, (running, waiting))| Unclassified {
                provider,
                running,
                waiting,
            })
            .collect(),
    })
}
/// The owner-managed limits alone (credit preferences and balancing policy),
/// without occupancy counts.
pub async fn limits(pool: &PgPool) -> Result<Limits> {
    let mut conn = pool.acquire().await?;
    Ok(settings(&mut conn, false).await?.limits)
}
pub async fn read(pool: &PgPool) -> Result<Snapshot> {
    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *tx)
        .await?;
    let settings = settings(&mut tx, false).await?;
    let levels = levels(&mut tx).await?;
    let snapshot = snapshot(&mut tx, settings, levels).await?;
    tx.commit().await?;
    Ok(snapshot)
}
pub async fn save(pool: &PgPool, actor: uuid::Uuid, request: SaveRequest) -> Result<Snapshot> {
    let mut tx = pool.begin().await?;
    // Block a level save until validation and the complete matrix commit together.
    sqlx::query("SELECT singleton FROM role_settings WHERE singleton FOR SHARE")
        .execute(&mut *tx)
        .await?;
    let mut settings = lock(&mut tx).await?;
    let payload = serde_json::json!({"kind":"matrix","request":request});
    let operation = OperationKey {
        actor,
        id: request.operation_id,
    };
    if let Some(receipt) = replay(&mut tx, operation, &payload).await? {
        return Ok(receipt);
    }
    let levels = levels(&mut tx).await?;
    if settings.revision != request.expected_revision {
        return Err(conflict("Swarm settings changed; reload before saving"));
    }
    validate(&request.normal, &levels)?;
    if let Some(reduced) = &request.reduced {
        validate(reduced, &levels)?;
        if reduced.iter().any(|c| {
            Some(c.limit) > cell_limit(Some(&request.normal), &c.provider, &c.intelligence_class)
        }) {
            return Err(invalid("Reduced usage limits cannot exceed Normal limits"));
        }
    }
    if settings.active_mode == Mode::Reduced && request.reduced.is_none() {
        return Err(invalid(
            "Switch to Normal before removing the Reduced usage profile",
        ));
    }
    settings.normal = Some(request.normal);
    settings.reduced = request.reduced;
    persist(&mut tx, &mut settings).await?;
    let snapshot = snapshot(&mut tx, settings, levels).await?;
    record(&mut tx, operation, payload, &snapshot).await?;
    tx.commit().await?;
    Ok(snapshot)
}
/// Patch only the selected provider or class, preserving every unrelated limit.
pub async fn set_limits(
    pool: &PgPool,
    actor: uuid::Uuid,
    request: LimitsRequest,
) -> Result<Snapshot> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT singleton FROM role_settings WHERE singleton FOR SHARE")
        .execute(&mut *tx)
        .await?;
    let mut settings = lock(&mut tx).await?;
    let payload = serde_json::json!({"kind":"limits","request":request});
    let operation = OperationKey {
        actor,
        id: request.operation_id,
    };
    if let Some(receipt) = replay(&mut tx, operation, &payload).await? {
        return Ok(receipt);
    }
    let levels = levels(&mut tx).await?;
    if settings.revision != request.expected_revision {
        return Err(conflict("Swarm settings changed; reload before saving"));
    }

    let supervisor_edit =
        request.supervisor_capacity.is_some() || request.supervisor_provider.is_some();

    if request.provider.is_none()
        && request.cell.is_none()
        && request.balancing.is_none()
        && request.credit_preference.is_none()
        && !supervisor_edit
    {
        return Err(invalid("Select a provider or intelligence class limit"));
    }

    if let Some(capacity) = request.supervisor_capacity {
        settings.limits.supervisor_capacity = Some(capacity);
    }

    if let Some(provider) = request.supervisor_provider {
        if !levels.iter().any(|c| c.provider == provider.provider) {
            return Err(invalid("Select a supported supervisor provider"));
        }
        settings
            .limits
            .supervisor_provider_limits
            .retain(|p| p.provider != provider.provider);
        settings.limits.supervisor_provider_limits.push(provider);
        settings
            .limits
            .supervisor_provider_limits
            .sort_by(|a, b| a.provider.cmp(&b.provider));
    }
    if let Some(policy) = request.balancing {
        if policy.qualification.is_some() || !policy.valid() {
            return Err(invalid("Invalid routing balancing policy"));
        }
        settings.limits.balancing = policy;
    }
    if let Some(change) = request.credit_preference {
        settings.limits.set_credit_preference(change, &levels)?;
    }
    if let Some(provider) = request.provider {
        settings.limits.set_provider(provider, &levels)?;
    }
    if let Some(cell) = request.cell {
        settings.limits.set_cell(cell, &levels)?;
    }
    persist(&mut tx, &mut settings).await?;
    let snapshot = snapshot(&mut tx, settings, levels).await?;
    record(&mut tx, operation, payload, &snapshot).await?;
    tx.commit().await?;
    Ok(snapshot)
}
impl Limits {
    pub(crate) fn set_credit_preference(
        &mut self,
        change: CreditPreferenceChange,
        levels: &[LevelCell],
    ) -> Result<()> {
        let account = &change.account_reference;
        if !levels.iter().any(|c| c.provider == change.provider)
            || account.is_empty()
            || account.len() > 512
            || account.chars().any(char::is_control)
        {
            return Err(invalid("Select a supported provider account"));
        }
        self.credit_preferences
            .retain(|p| p.provider != change.provider || &p.account_reference != account);
        if let Some(ends_at_ms) = change.ends_at_ms {
            if ends_at_ms == 0 || self.credit_preferences.len() >= 32 {
                return Err(invalid("Invalid credit preference"));
            }
            self.credit_preferences.push(CreditPreference {
                provider: change.provider,
                account_reference: change.account_reference,
                ends_at_ms,
            });
            self.credit_preferences.sort_by(|a, b| {
                (&a.provider, &a.account_reference).cmp(&(&b.provider, &b.account_reference))
            });
        }
        Ok(())
    }
    fn set_provider(&mut self, provider: ProviderLimit, levels: &[LevelCell]) -> Result<()> {
        if !levels.iter().any(|c| c.provider == provider.provider) {
            return Err(invalid("Select a supported provider"));
        }
        self.provider_limits
            .retain(|p| p.provider != provider.provider);
        self.provider_limits.push(provider);
        self.provider_limits
            .sort_by(|a, b| a.provider.cmp(&b.provider));
        Ok(())
    }
    fn set_cell(&mut self, cell: IndividualCellLimit, levels: &[LevelCell]) -> Result<()> {
        if !levels
            .iter()
            .any(|c| c.provider == cell.provider && c.intelligence_class == cell.intelligence_class)
        {
            return Err(invalid(
                "Select a supported provider and intelligence class",
            ));
        }
        self.cell_limits.retain(|c| {
            c.provider != cell.provider || c.intelligence_class != cell.intelligence_class
        });
        self.cell_limits.push(cell);
        self.cell_limits.sort_by(|a, b| {
            (&a.provider, &a.intelligence_class).cmp(&(&b.provider, &b.intelligence_class))
        });
        Ok(())
    }
}
pub async fn set_mode(pool: &PgPool, actor: uuid::Uuid, request: ModeRequest) -> Result<Snapshot> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT singleton FROM role_settings WHERE singleton FOR SHARE")
        .execute(&mut *tx)
        .await?;
    let mut settings = lock(&mut tx).await?;
    let payload = serde_json::json!({"kind":"mode","request":request});
    let operation = OperationKey {
        actor,
        id: request.operation_id,
    };
    if let Some(receipt) = replay(&mut tx, operation, &payload).await? {
        return Ok(receipt);
    }
    if settings.revision != request.expected_revision {
        return Err(conflict(
            "Swarm settings changed; reload before switching modes",
        ));
    }
    let levels = levels(&mut tx).await?;
    if request.active_mode == Mode::Reduced {
        let reduced = settings
            .reduced
            .as_deref()
            .ok_or_else(|| invalid("Configure Reduced usage before enabling it"))?;
        validate(reduced, &levels)?;
    }
    settings.active_mode = request.active_mode;
    persist(&mut tx, &mut settings).await?;
    let snapshot = snapshot(&mut tx, settings, levels).await?;
    record(&mut tx, operation, payload, &snapshot).await?;
    tx.commit().await?;
    Ok(snapshot)
}
pub(crate) async fn persist(conn: &mut PgConnection, settings: &mut Settings) -> Result<()> {
    let mode = match settings.active_mode {
        Mode::Normal => "normal",
        Mode::Reduced => "reduced",
    };
    let normal = settings
        .normal
        .as_ref()
        .map(serde_json::to_value)
        .transpose()
        .map_err(|_| Error::Internal)?;
    let reduced = settings
        .reduced
        .as_ref()
        .map(serde_json::to_value)
        .transpose()
        .map_err(|_| Error::Internal)?;
    let revision: i64 = sqlx::query_scalar("UPDATE swarm_settings SET revision=revision+1,active_mode=$1,normal=$2,reduced=$3,limits=$4 WHERE singleton RETURNING revision")
        .bind(mode).bind(normal).bind(reduced).bind(serde_json::to_value(&settings.limits).map_err(|_| Error::Internal)?).fetch_one(conn).await?;
    settings.revision = revision.to_string();
    Ok(())
}

pub(crate) async fn replay(
    conn: &mut PgConnection,
    operation: OperationKey,
    request: &serde_json::Value,
) -> Result<Option<Snapshot>> {
    if operation.id.is_nil() {
        return Err(invalid("Enter a valid operation ID"));
    }
    let row = sqlx::query(
        "SELECT actor_id,request,receipt FROM swarm_setting_operations WHERE operation_id=$1",
    )
    .bind(operation.id)
    .fetch_optional(conn)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    if row.get::<uuid::Uuid, _>("actor_id") != operation.actor
        || row.get::<serde_json::Value, _>("request") != *request
    {
        return Err(conflict("Operation ID already used for another request"));
    }
    serde_json::from_value(row.get("receipt"))
        .map(Some)
        .map_err(|_| Error::Internal)
}
#[derive(Clone, Copy)]
pub(crate) struct OperationKey {
    pub(crate) actor: uuid::Uuid,
    pub(crate) id: uuid::Uuid,
}
pub(crate) async fn record(
    conn: &mut PgConnection,
    operation: OperationKey,
    request: serde_json::Value,
    receipt: &Snapshot,
) -> Result<()> {
    let receipt = serde_json::to_value(receipt).map_err(|_| Error::Internal)?;
    sqlx::query("INSERT INTO swarm_setting_operations (operation_id,actor_id,request,receipt) VALUES ($1,$2,$3,$4)")
        .bind(operation.id).bind(operation.actor).bind(request).bind(receipt).execute(conn).await?;
    Ok(())
}
pub async fn operation(pool: &PgPool, actor: uuid::Uuid, id: uuid::Uuid) -> Result<Snapshot> {
    let value: serde_json::Value = sqlx::query_scalar(
        "SELECT receipt FROM swarm_setting_operations WHERE operation_id=$1 AND actor_id=$2",
    )
    .bind(id)
    .bind(actor)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| Error::NotFound("Save has not been recorded".into()))?;
    serde_json::from_value(value).map_err(|_| Error::Internal)
}
