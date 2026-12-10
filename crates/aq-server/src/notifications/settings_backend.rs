//! The settings command backend for notification routes:
//! `global.notifications.routes.<route_id>`, over the owner route save with
//! the approving owner (settings design §3.2).
use super::{
    Error as StoreError,
    persistence::{RouteRequest, Service},
};
use aq_notifications::Route;
use aq_settings::{
    Backend, Class, Error, Member, Pattern, Read, Receipt, Shape, Unit, WriteRequest,
    changed_fields, journal,
};
use async_trait::async_trait;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

pub const ROUTES: &str = "global.notifications.routes";
/// The existing bound on stored routes (`notification_budget.route_count`).
pub const MAX_ROUTES: i64 = 128;

pub static PATTERNS: &[Pattern] = &[Pattern {
    key: ROUTES,
    shape: Shape::Collection,
    fields: true,
    class: Class::Global,
    value_type: "object",
    summary: "Notification route: recipient, endpoint key, enabled and retry policy for a project workspace",
    grammar: "Object: scope {project_id, workspace_id}, recipient_user_id (an owner), endpoint_key, endpoint_revision, enabled and retry {max_attempts, max_elapsed_ms, initial_delay_ms, max_delay_ms, allow_duplicate_risk}. Create at expected_revision \"0\" with the whole value; scope and recipient do not change. At most 128 routes",
    replaces: None,
}];

/// The notification routes, on the notification store's pool.
pub struct Routes {
    pool: PgPool,
}

impl Routes {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

fn route_id(id: &str) -> Option<Uuid> {
    Uuid::parse_str(id)
        .ok()
        .filter(|uuid| uuid.to_string() == id)
}

/// A stored route definition as the unit value: without the ID and revision
/// its key and unit revision carry.
fn unit_value(mut definition: Value) -> Value {
    if let Some(fields) = definition.as_object_mut() {
        fields.remove("route_id");
        fields.remove("revision");
    }
    definition
}

fn refused(request: &WriteRequest<'_>, error: StoreError) -> Error {
    let unit = request.member.key;
    match error {
        StoreError::Invalid => Error::invalid(unit, "The route is not a valid notification route."),
        StoreError::NotFound => Error::invalid(
            unit,
            "The scope's project and workspace, and the recipient, must exist.",
        ),
        StoreError::Forbidden => Error::forbidden(&request.set.key, Class::OwnerWrite),
        StoreError::Conflict => Error::Conflict(request.set.operation_id),
        StoreError::Overloaded => Error::invalid(unit, "The notification store is at capacity."),
        StoreError::DispatcherFenced | StoreError::Unavailable => Error::Internal,
    }
}

#[async_trait]
impl Backend for Routes {
    fn patterns(&self) -> &'static [Pattern] {
        PATTERNS
    }

<<<<<<< HEAD
    async fn list(&self, _: &Pattern) -> Result<Vec<Unit>, Error> {
=======
    async fn list(&self, pattern: &Pattern, _: Option<Uuid>) -> Result<Vec<Unit>, Error> {
>>>>>>> refs/remotes/central/main
        let rows: Vec<(Uuid, i64)> =
            sqlx::query_as("SELECT route_id,revision FROM notification_routes ORDER BY route_id")
                .fetch_all(&self.pool)
                .await?;
<<<<<<< HEAD
        Ok(rows
            .into_iter()
            .map(|(id, revision)| Unit {
                id: id.to_string(),
                revision: revision.to_string(),
            })
            .collect())
=======
        let mut units = vec![Unit::collection(pattern.key.into())];
        units.extend(
            rows.into_iter()
                .map(|(id, revision)| Unit::new(format!("{}.{id}", pattern.key), revision)),
        );
        Ok(units)
>>>>>>> refs/remotes/central/main
    }

    async fn read(&self, member: Member<'_>) -> Result<Option<Read>, Error> {
        let Some(id) = route_id(member.id) else {
            return Ok(None);
        };
        let row: Option<(Value, i64)> =
            sqlx::query_as("SELECT definition,revision FROM notification_routes WHERE route_id=$1")
                .bind(id)
                .fetch_optional(&self.pool)
                .await?;
        Ok(row.map(|(definition, revision)| Read {
            revision: revision.to_string(),
            value: unit_value(definition),
<<<<<<< HEAD
            default: None,
            parsed: None,
            problem: None,
=======
            ..Read::default()
>>>>>>> refs/remotes/central/main
        }))
    }

    async fn write(&self, request: WriteRequest<'_>) -> Result<Receipt, Error> {
        let unit = request.member.key;
        let key = request.set.key.as_str();
        let id = route_id(request.member.id).ok_or_else(|| Error::Unknown(key.into()))?;
        let raw = &request.set.expected_revision;
        let expected = raw
            .parse::<u64>()
            .ok()
            .filter(|r| r.to_string() == *raw)
            .ok_or(Error::Request(
                "expected_revision must be a decimal revision string.",
            ))?;
        let request_digest = journal::request_digest(&request);
        let mut tx = self.pool.begin().await?;
        // The route save's lock order starts at the budget, which serializes
        // every route save; the route row is read under it.
        let routes: i64 = sqlx::query_scalar(
            "SELECT route_count FROM notification_budget WHERE singleton FOR UPDATE",
        )
        .fetch_one(&mut *tx)
        .await?;
        if let Some(receipt) =
            journal::replay(&mut tx, request.set.operation_id, &request_digest).await?
        {
            return Ok(receipt);
        }
        let stored: Option<(Value, i64)> =
            sqlx::query_as("SELECT definition,revision FROM notification_routes WHERE route_id=$1")
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?;
        let current = stored.as_ref().map_or(0, |(_, revision)| *revision);
        if current.to_string() != *raw {
            return Err(Error::Stale {
                key: key.into(),
                unit: unit.into(),
                current_revision: current.to_string(),
            });
        }
        let (before, previous) = match stored {
            Some((definition, _)) => {
                let previous: Route =
                    serde_json::from_value(definition.clone()).map_err(|_| Error::Internal)?;
                (unit_value(definition), Some(previous))
            }
            None if request.member.field.is_some() => return Err(Error::Unknown(key.into())),
            None => (Value::Null, None),
        };
        if request.set.value.is_null() && request.member.field.is_none() {
            return Err(Error::invalid(
                unit,
                "A route is not deleted: set its enabled field to false.",
            ));
        }
        if previous.is_none() && routes >= MAX_ROUTES {
            return Err(Error::invalid(
                unit,
                format!(
                    "At most {MAX_ROUTES} notification routes exist. Disable or change an existing route."
                ),
            ));
        }
        let after = aq_settings::merged(&request, &before, false)?;
        let mut definition = after.clone();
        definition["route_id"] = json!(id);
        definition["revision"] = json!(expected + 1);
        let route: Route = serde_json::from_value(definition)
            .map_err(|error| Error::invalid(unit, error.to_string()))?;
        if route.validate().is_err() {
            return Err(Error::invalid(
                unit,
                "Check the endpoint key (1 to 128 of letters, digits, '.', '_', '-'), positive endpoint_revision, the scope and the retry policy bounds.",
            ));
        }
        if let Some(previous) = &previous {
            for (field, same) in [
                ("scope", previous.scope == route.scope),
                (
                    "recipient_user_id",
                    previous.recipient_user_id == route.recipient_user_id,
                ),
            ] {
                if !same {
                    return Err(Error::invalid(
                        &format!("{unit}.{field}"),
                        "A route keeps its scope and recipient. Create a new route instead.",
                    ));
                }
            }
        }
        let changed = changed_fields(unit, &before, &after);
        aq_settings::authorize_changes(request.actor.caller, Class::Global, None, &changed)?;
        let owner = request.actor.on_behalf_of.unwrap_or(request.actor.id);
        let save = RouteRequest {
            operation_id: request.set.operation_id,
            expected_revision: expected,
            route,
        };
        let response = Service::set_route_in(&mut tx, owner, save)
            .await
            .map_err(|error| refused(&request, error))?;
        let receipt = Receipt {
            key: key.into(),
            unit: unit.into(),
            previous_revision: current.to_string(),
            revision: response["revision"].to_string(),
            replayed: false,
            digest: None,
        };
        let kept = journal::kept(&mut tx).await?;
        journal::record(&mut tx, &request, &request_digest, &receipt, &changed, kept).await?;
        tx.commit().await?;
        Ok(receipt)
    }
}
