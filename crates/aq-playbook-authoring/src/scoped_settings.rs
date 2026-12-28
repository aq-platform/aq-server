//! Assignment and delivery facts (spec 0023 S3). Activations are reconciled by S8.
use aq_settings::{
    Backend, Class, Error, Member, Pattern, Read, Receipt, Shape, Unit, WriteRequest, journal,
};
use async_trait::async_trait;
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

const fn pattern(
    key: &'static str,
    class: Class,
    value_type: &'static str,
    grammar: &'static str,
) -> Pattern {
    Pattern {
        key,
        class,
        value_type,
        grammar,
        shape: Shape::Unit,
        fields: false,
        summary: "Scoped playbook assignment, delivery facts or run limits",
        replaces: None,
    }
}
pub const PATTERNS: &[Pattern] = &[
    pattern(
        "global.playbooks.delivery",
        Class::Global,
        "string",
        "Server playbook ID; default delivery",
    ),
    pattern(
        "global.playbooks.routing",
        Class::Global,
        "string",
        "Server playbook ID; default routing",
    ),
    pattern(
        "project.<id>.playbooks.delivery",
        Class::Delegable,
        "string",
        "Server or own project playbook ID; empty inherits the default",
    ),
    pattern(
        "project.<id>.playbooks.routing",
        Class::Delegable,
        "string",
        "Server or own project playbook ID; empty inherits the default",
    ),
    pattern(
        "project.<id>.delivery.required_checks",
        Class::Delegable,
        "nullable_array",
        "null means unset; [] explicitly requires no checks; otherwise a list of check names",
    ),
    pattern(
        "project.<id>.delivery.renumber_migrations",
        Class::Delegable,
        "boolean",
        "Default false. Enable only for trusted repositories. The delivery host runs .aq/prepare-versions.py or migration tools from the default branch. Include version validation in required checks.",
    ),
    pattern(
        "global.playbooks.supervisor_fix_attempts",
        Class::Global,
        "integer",
        "Nonnegative whole number; default 3",
    ),
    pattern(
        "global.playbooks.max_run_depth",
        Class::Global,
        "integer",
        "Nonnegative whole number; default 3",
    ),
    pattern(
        "project.<id>.delivery.max_returns",
        Class::Delegable,
        "integer",
        "Nonnegative whole number; default 3; 0 is no limit. Times delivery may send a result back to its task.",
    ),
    pattern(
        "project.<id>.delivery.max_check_runs",
        Class::Delegable,
        "integer",
        "Nonnegative whole number; default 5; 0 is no limit. Check runs a task may start before it hands back.",
    ),
    // Read by aq-server's offer path and startup composition, which do not
    // depend on this feature (`profiled_execution::producer::qualification`).
    pattern(
        "project.<id>.sandbox_check",
        Class::Delegable,
        "command_list",
        "Default []. A list of shell commands, held to global.playbooks.sandbox_check_max_commands and sandbox_check_max_command_bytes. Agents are told to run them before handing back. No node is gated on them: that is node_check.",
    ),
    pattern(
        "project.<id>.node_check",
        Class::Delegable,
        "command_list",
        "Default []: every node qualifies. A list of shell commands, held to the same two limits as sandbox_check. A node takes the project's work only after they pass in its sandbox. Test the node only (toolchain, PostgreSQL, browser); do not build or test the project's main.",
    ),
    pattern(
        "project.<id>.node_check_limit_secs",
        Class::Delegable,
        "integer",
        "Nonnegative whole number of seconds; default 600; 0 is no limit. A node stops the project's node_check after this long and reports a failure.",
    ),
    pattern(
        "global.playbooks.sandbox_check_max_commands",
        Class::Global,
        "integer",
        "Nonnegative whole number; default 32; 0 is no limit. Commands one project's sandbox_check or node_check may list.",
    ),
    pattern(
        "global.playbooks.sandbox_check_max_command_bytes",
        Class::Global,
        "integer",
        "Nonnegative whole number; default 4096; 0 is no limit. Bytes of one sandbox_check or node_check command.",
    ),
];

fn default_value(pattern: &Pattern) -> Value {
    match pattern.key {
        "global.playbooks.delivery" => json!("delivery"),
        "global.playbooks.routing" => json!("routing"),
        "project.<id>.playbooks.delivery" | "project.<id>.playbooks.routing" => json!(""),
        "project.<id>.delivery.required_checks" => Value::Null,
        "project.<id>.delivery.renumber_migrations" => json!(false),
        "project.<id>.delivery.max_check_runs" => json!(5),
        "project.<id>.sandbox_check" | "project.<id>.node_check" => json!([]),
        "project.<id>.node_check_limit_secs" => json!(600),
        "global.playbooks.sandbox_check_max_commands" => json!(32),
        "global.playbooks.sandbox_check_max_command_bytes" => json!(4096),
        _ => json!(3),
    }
}

async fn stored(
    conn: &mut PgConnection,
    key: &str,
    pattern: &Pattern,
) -> Result<(Value, i64), Error> {
    Ok(
        sqlx::query_as("SELECT value,revision FROM scoped_playbook_settings WHERE key=$1")
            .bind(key)
            .fetch_optional(conn)
            .await?
            .unwrap_or_else(|| (default_value(pattern), 0)),
    )
}

/// `(most commands, most bytes of one)` a `sandbox_check` or `node_check` may
/// hold, from the two `sandbox_check_max_*` Settings; 0 is no limit.
async fn sandbox_check_limits(conn: &mut PgConnection) -> Result<(u64, u64), Error> {
    let mut limits = [0; 2];
    let settings = PATTERNS
        .iter()
        .filter(|p| p.key.starts_with("global.playbooks.sandbox_check_max_"));
    for (limit, pattern) in limits.iter_mut().zip(settings) {
        *limit = stored(conn, pattern.key, pattern)
            .await?
            .0
            .as_u64()
            .unwrap_or(0);
    }
    Ok((limits[0], limits[1]))
}

fn within(limit: u64, value: usize) -> bool {
    limit == 0 || value as u64 <= limit
}

fn validate_value(pattern: &Pattern, value: &Value, sandbox_check: (u64, u64)) -> bool {
    match pattern.value_type {
        "string" => value
            .as_str()
            .is_some_and(|s| s.is_empty() || !s.contains('\0')),
        "boolean" => value.is_boolean(),
        "integer" => value.as_i64().is_some_and(|n| n >= 0),
        "command_list" => value.as_array().is_some_and(|commands| {
            within(sandbox_check.0, commands.len())
                && commands.iter().all(|c| {
                    c.as_str().is_some_and(|c| {
                        !c.trim().is_empty()
                            && within(sandbox_check.1, c.len())
                            && !c.contains('\0')
                    })
                })
        }),
        "nullable_array" => {
            if aq_playbook_host::project_facts::required_checks_schema()
                .validate(value)
                .is_err()
            {
                return false;
            }
            value.is_null()
                || value.as_array().is_some_and(|names| {
                    names.iter().all(|name| {
                        name.as_str()
                            .is_some_and(|s| !s.is_empty() && !s.contains('\0'))
                    })
                })
        }
        _ => false,
    }
}

fn assignment_allowed(owner: Option<Option<Uuid>>, project: Option<Uuid>) -> bool {
    matches!(owner, Some(None)) || matches!(owner, Some(Some(id)) if project == Some(id))
}

async fn validate_assignment(
    conn: &mut PgConnection,
    member: Member<'_>,
    value: &Value,
) -> Result<(), Error> {
    if member.pattern.value_type != "string" {
        return Ok(());
    }
    let id = value
        .as_str()
        .ok_or_else(|| Error::invalid(member.key, member.pattern.grammar))?;
    if id.is_empty() && member.project.is_some() {
        return Ok(());
    }
    // Legacy scope describes execution authority, not library ownership. The
    // additive project_id column describes ownership; children inherit their root.
    let owner: Option<Option<Uuid>> = sqlx::query_scalar(
        "WITH RECURSIVE ancestry AS (
         SELECT id,parent_source_id,project_id,deleted_at_ms,0 AS depth FROM playbook_sources WHERE id=$1 AND deleted_at_ms IS NULL
         UNION ALL SELECT p.id,p.parent_source_id,p.project_id,p.deleted_at_ms,a.depth+1 FROM playbook_sources p JOIN ancestry a ON p.id=a.parent_source_id)
         SELECT project_id FROM (SELECT project_id,deleted_at_ms FROM ancestry ORDER BY depth DESC LIMIT 1) root WHERE deleted_at_ms IS NULL")
        .bind(id).fetch_optional(conn).await?;
    if !assignment_allowed(owner, member.project) {
        return Err(Error::invalid(
            member.key,
            "Choose a server playbook or one belonging to this project",
        ));
    }
    Ok(())
}

pub struct Settings<'a>(pub &'a PgPool);
#[async_trait]
impl Backend for Settings<'_> {
    fn patterns(&self) -> &'static [Pattern] {
        PATTERNS
    }
    async fn list(&self, pattern: &Pattern, project: Option<Uuid>) -> Result<Vec<Unit>, Error> {
        if !pattern.project_scoped() {
            let (_, revision) = stored(&mut *self.0.acquire().await?, pattern.key, pattern).await?;
            return Ok(vec![Unit::new(pattern.key.into(), revision)]);
        }
        let projects = match project {
            Some(id) => vec![id],
            None => {
                sqlx::query_scalar(
                    "SELECT project_id FROM project_execution_bindings ORDER BY project_id",
                )
                .fetch_all(self.0)
                .await?
            }
        };
        let mut units = Vec::new();
        for id in projects {
            let key = pattern.base(Some(id));
            let (_, revision) = stored(&mut *self.0.acquire().await?, &key, pattern).await?;
            units.push(Unit::new(key, revision));
        }
        Ok(units)
    }
    async fn read(&self, member: Member<'_>) -> Result<Option<Read>, Error> {
        let mut conn = self.0.acquire().await?;
        let (value, revision) = stored(&mut conn, member.key, member.pattern).await?;
        let mut read = Read {
            value: value.clone(),
            revision: revision.to_string(),
            default: Some(default_value(member.pattern)),
            ..Read::default()
        };
        if member.project.is_some() && member.pattern.value_type == "string" {
            let role = member.key.rsplit('.').next().ok_or(Error::Internal)?;
            let global = format!("global.playbooks.{role}");
            let pattern = PATTERNS
                .iter()
                .find(|p| p.key == global)
                .ok_or(Error::Internal)?;
            let effective = if value == json!("") {
                read.inherited_from = Some(global.clone());
                stored(&mut conn, &global, pattern).await?.0
            } else {
                value
            };
            read.effective = Some(effective);
        }
        Ok(Some(read))
    }
    async fn write(&self, request: WriteRequest<'_>) -> Result<Receipt, Error> {
        let key = request.member.key;
        let pattern = request.member.pattern;
        let parsed = aq_settings::Key::parse(key).ok_or_else(|| Error::Unknown(key.into()))?;
        if !pattern.class.access(&parsed, request.actor.caller).write {
            return Err(Error::forbidden(key, pattern.class));
        }
        let mut tx = self.0.begin().await?;
        journal::lock_operation(&mut tx, request.set.operation_id).await?;
        let digest = journal::request_digest(&request);
        if let Some(receipt) = journal::replay(&mut tx, request.set.operation_id, &digest).await? {
            return Ok(receipt);
        }
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 23003))")
            .bind(key)
            .execute(&mut *tx)
            .await?;
        let (before, revision) = stored(&mut tx, key, pattern).await?;
        if request.expected_revision()? != revision {
            return Err(Error::Stale {
                key: key.into(),
                unit: key.into(),
                current_revision: revision.to_string(),
            });
        }
        let value = &request.set.value;
        let sandbox_check = match pattern.value_type {
            "command_list" => sandbox_check_limits(&mut tx).await?,
            _ => (0, 0),
        };
        if !validate_value(pattern, value, sandbox_check) {
            return Err(Error::invalid(key, pattern.grammar));
        }
        validate_assignment(&mut tx, request.member, value).await?;
        let changed = if before == *value {
            vec![]
        } else {
            vec![key.into()]
        };
        let next = revision + i64::from(!changed.is_empty());
        sqlx::query("INSERT INTO scoped_playbook_settings(key,value,revision) VALUES($1,$2,$3) ON CONFLICT(key) DO UPDATE SET value=excluded.value,revision=excluded.revision")
            .bind(key).bind(value).bind(next).execute(&mut *tx).await?;
        let receipt = Receipt {
            key: key.into(),
            unit: key.into(),
            previous_revision: revision.to_string(),
            revision: next.to_string(),
            replayed: false,
            digest: None,
        };
        let kept = journal::kept(&mut tx).await?;
        journal::record(&mut tx, &request, &digest, &receipt, &changed, kept).await?;
        tx.commit().await?;
        Ok(receipt)
    }
}

pub async fn read_facts(
    conn: &mut PgConnection,
    project: Uuid,
    contract: &aq_playbook_host::model::CommandContract,
) -> Result<Value, Error> {
    let facts = project_facts(conn, project).await?;
    Ok(aq_playbook_host::project_facts::for_read(contract, facts))
}

/// The Setting `project.<id>.delivery.max_returns`; 0 is no limit.
pub async fn max_returns(conn: &mut PgConnection, project: Uuid) -> Result<Option<u64>, Error> {
    let pattern = &PATTERNS[8];
    let (value, _) = stored(conn, &pattern.base(Some(project)), pattern).await?;
    Ok(value.as_u64())
}

/// Project facts use the project resolved from the observed task/event, never
/// the playbook namespace's home project. Repository is the onboarded owner/name.
pub async fn project_facts(conn: &mut PgConnection, project: Uuid) -> Result<Value, Error> {
    let mut facts = serde_json::Map::new();
    for (fact, pattern) in [
        ("required_checks", &PATTERNS[4]),
        ("renumber_migrations", &PATTERNS[5]),
        ("max_returns", &PATTERNS[8]),
        ("max_check_runs", &PATTERNS[9]),
    ] {
        let key = pattern.base(Some(project));
        facts.insert(fact.into(), stored(conn, &key, pattern).await?.0);
    }
    // Global, and the bound the host puts on every check wait.
    let wait: Option<i64> = sqlx::query_scalar(
        "SELECT (delivery_limits->>'longest_check_wait_ms')::bigint FROM role_settings WHERE singleton",
    )
    .fetch_optional(&mut *conn)
    .await?
    .flatten();
    let default = aq_role_settings::delivery::DeliveryLimits::default().longest_check_wait_ms;
    facts.insert(
        "longest_check_wait_ms".into(),
        json!(wait.map_or(default, |ms| ms as u64)),
    );
    let binding: Option<(Uuid,i64)> = sqlx::query_as(
        "SELECT (binding->>'repository_id')::uuid,(binding->>'repository_binding_generation')::bigint FROM project_execution_bindings WHERE project_id=$1",
    ).bind(project).fetch_optional(&mut *conn).await?;
    let repository = match binding {
        Some((repository_id, generation)) if generation > 0 => {
            aq_delivery::commands::onboarded_target(
                &mut *conn,
                project,
                aq_delivery::commands::GitTarget {
                    repository_id,
                    binding_generation: generation as u64,
                },
            )
            .await?
            .map(|target| format!("{}/{}", target.github.owner, target.github.name))
        }
        _ => None,
    };
    facts.insert("project_id".into(), json!(project));
    facts.insert("repository".into(), json!(repository));
    Ok(Value::Object(facts))
}

#[cfg(test)]
mod tests;
