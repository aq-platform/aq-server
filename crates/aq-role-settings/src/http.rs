//! Route assembly and request dispatch for the thin server adapter;
//! authentication and the CSRF rule stay in the server.
//!
//! | Path under `/api/settings` | GET | PUT | DELETE |
//! |---|---|---|---|
//! | `/roles`, `/intelligence-profiles`, `/execution-profiles` | the documents of that kind | | |
//! | `/<one of those>/{id}` | one document | create or replace | delete |
//! | `/selection-defaults` | the selection defaults | replace | |
//! | `/profiles/limits` | this store's limits, including the playbook driver's per-quantum bounds (`driver`) | replace | |
//! | `/profiles/snapshot` | the active digest and store revision | | |
//! | `/routing-document` | the routing document: `{markdown, revision}` | replace | |
//! | `/observation-limits` | the node observation limits: `{limits, revision}` | replace | |
//! | `/node-limits` | the node limits (headroom, build-cache keys, deferral attention): `{limits, revision}` | replace | |
//! | `/authoring-limits` | the playbook authoring limits (deadlines, turns, sizes, cases, runs kept): `{limits, revision}` | replace | |
//! | `/source-retention-limits` | the source-retention limits (`max_staging_bytes`, `max_bundle_bytes`, `gc_socket_deadline_ms`): `{limits, revision}` | replace | |
//! | `/supervisor-document` | the project supervisor's role text: `{markdown, revision}`; empty means the compiled text | replace | |
//! | `/delivery-document` | the delivery document: `{markdown, revision}` | replace | |
//! | `/delivery-limits` | the delivery limits: `{limits, revision}` | replace | |
//! | `/supervisor-limits` | the `supervisor` limits group: `{limits, revision}` ; a field a replace leaves out keeps its stored value | replace | |
//! | `/global-supervisor-document` | the global supervisor's role text: `{markdown, revision}` ; empty means the compiled text | replace | |
//!
//! Revisions travel as decimal strings, as in the other Settings routes.
use crate::{Change, Document, Error, Mutation, Result, invalid, store};
use aq_profiles::roles::{self, Kind, Problem};
use axum::{
    Json, Router,
    extract::DefaultBodyLimit,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::MethodRouter,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

pub(crate) const KINDS: [(&str, Kind); 3] = [
    ("roles", Kind::Role),
    ("intelligence-profiles", Kind::Intelligence),
    ("execution-profiles", Kind::Execution),
];
/// The transport bound on one request body. The size a document may have is
/// the store's `max_document_bytes` limit; this only bounds what is read
/// before that limit can be checked.
const BODY_BYTES: usize = 8 * 1024 * 1024;

pub fn routes<S: Clone + Send + Sync + 'static>(
    read: MethodRouter<S>,
    write: MethodRouter<S>,
    remove: MethodRouter<S>,
) -> Router<S> {
    let one = read.clone().merge(write.clone()).merge(remove);
    let value = read.clone().merge(write);
    // Literal paths: the server's route inventory test reads them from here.
    let router = Router::new()
        .route("/api/settings/roles", read.clone())
        .route("/api/settings/roles/{id}", one.clone())
        .route("/api/settings/intelligence-profiles", read.clone())
        .route("/api/settings/intelligence-profiles/{id}", one.clone())
        .route("/api/settings/execution-profiles", read.clone())
        .route("/api/settings/execution-profiles/{id}", one)
        .route("/api/settings/selection-defaults", value.clone())
        .route("/api/settings/profiles/limits", value.clone())
        .route("/api/settings/routing-document", value.clone())
        .route("/api/settings/observation-limits", value.clone())
        .route("/api/settings/node-limits", value.clone())
        .route("/api/settings/authoring-limits", value.clone())
        .route("/api/settings/source-retention-limits", value.clone())
        .route("/api/settings/supervisor-document", value.clone())
        .route("/api/settings/profiles/snapshot", read);
    let router = router
        .route("/api/settings/delivery-document", value.clone())
        .route("/api/settings/delivery-limits", value.clone());

    let router = router
        .route("/api/settings/supervisor-limits", value.clone())
        .route("/api/settings/global-supervisor-document", value.clone());
    router.layer(DefaultBodyLimit::max(BODY_BYTES))
}

enum Target {
    Documents(Kind),
    Document(Kind, String),
    SelectionDefaults,
    Limits,
    Snapshot,
    RoutingDocument,
    ObservationLimits,
    NodeLimits,
    AuthoringLimits,
    SourceRetentionLimits,
    SupervisorDocument,
    DeliveryDocument,
    DeliveryLimits,

    SupervisorLimits,

    GlobalSupervisorDocument,
}
fn target(path: &str) -> Result<Target> {
    let missing = || Error::NotFound("No such settings route".into());
    // The supervisor admin nest mounts these routes below its own prefix.
    const ROOT: &str = "/api/settings/";
    let at = path.find(ROOT).ok_or_else(missing)?;
    let rest = &path[at + ROOT.len()..];
    let (first, id) = match rest.split_once('/') {
        Some((first, id)) => (first, Some(id)),
        None => (rest, None),
    };
    match (first, id) {
        ("selection-defaults", None) => Ok(Target::SelectionDefaults),
        ("routing-document", None) => Ok(Target::RoutingDocument),
        ("observation-limits", None) => Ok(Target::ObservationLimits),
        ("node-limits", None) => Ok(Target::NodeLimits),
        ("authoring-limits", None) => Ok(Target::AuthoringLimits),
        ("source-retention-limits", None) => Ok(Target::SourceRetentionLimits),
        ("supervisor-document", None) => Ok(Target::SupervisorDocument),
        ("delivery-document", None) => Ok(Target::DeliveryDocument),
        ("delivery-limits", None) => Ok(Target::DeliveryLimits),

        ("supervisor-limits", None) => Ok(Target::SupervisorLimits),

        ("global-supervisor-document", None) => Ok(Target::GlobalSupervisorDocument),
        ("profiles", Some("limits")) => Ok(Target::Limits),
        ("profiles", Some("snapshot")) => Ok(Target::Snapshot),
        _ => {
            let kind = KINDS
                .iter()
                .find(|(segment, _)| *segment == first)
                .map(|(_, kind)| *kind)
                .ok_or_else(missing)?;
            Ok(match id {
                Some(id) => Target::Document(kind, id.into()),
                None => Target::Documents(kind),
            })
        }
    }
}
fn value<T: serde::Serialize>(data: T) -> Result<Value> {
    serde_json::to_value(data).map_err(|_| Error::Internal)
}
/// A document as Settings shows it: the text, and the fields it parses to or
/// why it does not parse.
fn shown(document: &Document) -> Result<Value> {
    let (fields, problem) = parsed(document)?;
    Ok(json!({
        "kind": document.kind,
        "id": document.id,
        "revision": document.revision.to_string(),
        "updated_at_ms": document.updated_at_ms,
        "markdown": document.markdown,
        "fields": fields,
        "problem": problem,
    }))
}
pub(crate) fn parsed(document: &Document) -> Result<(Value, Value)> {
    let parsed = match document.kind {
        Kind::Role => roles::parse_role(&document.markdown).map(value),
        Kind::Intelligence => roles::parse_intelligence(&document.markdown).map(value),
        Kind::Execution => roles::parse_execution(&document.markdown).map(value),
    };
    match parsed {
        Ok(fields) => Ok((fields?, Value::Null)),
        Err(error) => Ok((Value::Null, Value::String(error.to_string()))),
    }
}
pub async fn read(pool: &PgPool, path: &str) -> Result<Value> {
    match target(path)? {
        Target::Documents(kind) => {
            let settings = store::settings(pool).await?;
            let documents = store::list(pool, kind).await?;
            Ok(json!({
                "revision": settings.revision.to_string(),
                "active_digest": settings.active_digest,
                "documents": documents.iter().map(shown).collect::<Result<Vec<_>>>()?,
            }))
        }
        Target::Document(kind, id) => match store::get(pool, kind, &id).await? {
            Some(document) => shown(&document),
            None => Err(Error::NotFound(format!(
                "No {} `{id}` exists",
                kind.label()
            ))),
        },
        Target::SelectionDefaults => {
            let settings = store::settings(pool).await?;
            let mut defaults =
                serde_json::to_value(&settings.selection_defaults).map_err(|_| Error::Internal)?;
            // A default-valued key can be absent in the stored document.
            defaults["launch_retry_backoff"] =
                json!(settings.selection_defaults.launch_retry_backoff);
            defaults["launch_deadline_ms"] = json!(settings.selection_defaults.launch_deadline_ms);
            defaults["source_export_orphan_age_ms"] =
                json!(settings.selection_defaults.source_export_orphan_age_ms);
            let d = &settings.selection_defaults;
            defaults["launch_failure_streak_limit"] = json!(d.launch_failure_streak_limit);
            defaults["offer_window_ms"] = json!(d.offer_window_ms);
            defaults["preparation_window_ms"] = json!(d.preparation_window_ms);
            Ok(json!({
                "revision": settings.selection_defaults_revision.to_string(),
                "selection_defaults": defaults,
            }))
        }
        Target::Limits => {
            let settings = store::settings(pool).await?;
            Ok(json!({
                "revision": settings.limits_revision.to_string(),
                "limits": settings.limits,
            }))
        }
        Target::Snapshot => {
            let settings = store::settings(pool).await?;
            Ok(json!({
                "revision": settings.revision.to_string(),
                "active_digest": settings.active_digest,
            }))
        }
        Target::RoutingDocument => {
            let (markdown, revision) = store::routing_document(pool).await?;
            Ok(json!({"markdown": markdown, "revision": revision.to_string()}))
        }
        Target::ObservationLimits => {
            let (limits, revision) = store::observation_limits(&mut *pool.acquire().await?).await?;
            Ok(json!({"limits": limits, "revision": revision.to_string()}))
        }
        Target::NodeLimits => {
            let (limits, revision) = store::node_limits(&mut *pool.acquire().await?).await?;
            Ok(json!({"limits": limits, "revision": revision.to_string()}))
        }
        Target::AuthoringLimits => {
            let (limits, revision) = store::authoring_limits(&mut *pool.acquire().await?).await?;
            Ok(json!({"limits": limits, "revision": revision.to_string()}))
        }
        Target::SourceRetentionLimits => {
            let conn = &mut *pool.acquire().await?;
            let (limits, revision) = store::source_retention_limits(conn).await?;
            Ok(json!({"limits": limits, "revision": revision.to_string()}))
        }
        Target::SupervisorDocument => {
            let (markdown, revision) =
                store::supervisor_document(&mut *pool.acquire().await?).await?;
            Ok(json!({"markdown": markdown, "revision": revision.to_string()}))
        }
        Target::DeliveryDocument => {
            let (markdown, revision) = store::delivery_document(pool).await?;
            Ok(json!({"markdown": markdown, "revision": revision.to_string()}))
        }
        Target::DeliveryLimits => {
            let (limits, revision) = store::delivery_limits(pool).await?;
            Ok(json!({"limits": limits, "revision": revision.to_string()}))
        }

        Target::SupervisorLimits => {
            let (limits, revision) = store::supervisor_limits(pool).await?;
            Ok(json!({"limits": limits, "revision": revision.to_string()}))
        }

        Target::GlobalSupervisorDocument => {
            let (markdown, revision) = store::global_supervisor_document(pool).await?;
            Ok(json!({"markdown": markdown, "revision": revision.to_string()}))
        }
    }
}

fn revision(text: &str) -> Result<i64> {
    text.parse::<i64>()
        .ok()
        .filter(|revision| *revision >= 0)
        .ok_or_else(|| {
            invalid("`expected_revision` must be a non-negative whole number, as show reports it")
        })
}
/// The body of a `PUT`, with every field checked by name.
struct Write {
    markdown: Option<String>,
    selection_defaults: Option<Value>,
    limits: Option<Value>,
    expected_revision: String,
    operation_id: Uuid,
}
impl Target {
    /// The one field of a `PUT` body that carries the new value; `None` for a
    /// route that takes no write.
    fn value_field(&self) -> Option<&'static str> {
        match self {
            Target::Document(..)
            | Target::RoutingDocument
            | Target::SupervisorDocument
            | Target::DeliveryDocument
            | Target::GlobalSupervisorDocument => Some("markdown"),
            Target::SelectionDefaults => Some("selection_defaults"),
            Target::Limits
            | Target::ObservationLimits
            | Target::NodeLimits
            | Target::AuthoringLimits
            | Target::SourceRetentionLimits
            | Target::DeliveryLimits
            | Target::SupervisorLimits => Some("limits"),
            Target::Documents(_) | Target::Snapshot => None,
        }
    }
}
/// What a refused field is told about itself: a field of the command request
/// that does not belong in `params`, or one of another setting.
fn misplaced(field: &str, takes: &str) -> String {
    match field {
        "reason" => "`reason` is a top-level field of the command request (next to `params`); this setting takes no reason in its params".into(),
        "markdown" | "limits" | "selection_defaults" => {
            format!("`{field}` is the value of another setting; this one takes `{takes}`")
        }
        "revision" | "digest" => {
            format!("`{field}` is only reported by show and set; send `expected_revision` instead")
        }
        _ => format!("`{field}` is not a field of this setting; it takes `{takes}`, `expected_revision` and `operation_id`"),
    }
}
/// Reads the body of a `PUT` for `target`. Every refusal names the field it
/// is about; a request with several faults names each of them.
fn write_body(target: &Target, body: Value) -> Result<Write> {
    let takes = target
        .value_field()
        .ok_or_else(|| Error::NotFound("No such settings route".into()))?;
    let Value::Object(mut fields) = body else {
        return Err(invalid(&format!(
            "The request params must be an object with `{takes}`, `expected_revision` and `operation_id`"
        )));
    };
    let unknown: Vec<String> = fields
        .keys()
        .filter(|key| {
            !matches!(key.as_str(), "expected_revision" | "operation_id") && key.as_str() != takes
        })
        .map(|key| misplaced(key, takes))
        .collect();
    if !unknown.is_empty() {
        return Err(invalid(&format!("Unknown field: {}", unknown.join("; "))));
    }
    let mut missing = Vec::new();
    if !fields.contains_key(takes) {
        missing.push(format!("`{takes}`"));
    }
    if !fields.contains_key("expected_revision") {
        missing.push("`expected_revision` (the revision that show reports)".to_owned());
    }
    if !fields.contains_key("operation_id") {
        missing.push(
            "`operation_id` (a command request carries it at its top level, next to `params`)"
                .to_owned(),
        );
    }
    if !missing.is_empty() {
        return Err(invalid(&format!(
            "Missing required field: {}",
            missing.join(", ")
        )));
    }
    let expected_revision = match fields.remove("expected_revision") {
        Some(Value::String(text)) => text,
        _ => {
            return Err(invalid(
                "`expected_revision` must be a decimal string such as \"0\", as show reports it",
            ));
        }
    };
    let operation_id = fields
        .remove("operation_id")
        .and_then(|id| serde_json::from_value(id).ok())
        .ok_or_else(|| invalid("`operation_id` must be a UUID"))?;
    let value = fields.remove(takes);
    let markdown = match (takes, &value) {
        ("markdown", Some(Value::String(text))) => Some(text.clone()),
        ("markdown", _) => return Err(invalid("`markdown` must be a string")),
        _ => None,
    };
    if takes != "markdown" && !matches!(value, Some(Value::Object(_))) {
        return Err(invalid(&format!("`{takes}` must be an object")));
    }
    let (selection_defaults, limits) = match takes {
        "selection_defaults" => (value, None),
        "limits" => (None, value),
        _ => (None, None),
    };
    Ok(Write {
        markdown,
        selection_defaults,
        limits,
        expected_revision,
        operation_id,
    })
}
/// A value of `field` that does not parse, with what serde says is wrong.
fn field_error(field: &str, error: impl std::fmt::Display) -> Error {
    invalid(&format!("Invalid `{field}`: {error}"))
}
async fn apply(writer: crate::Writer<'_>, mutation: Mutation) -> Result<Value> {
    let receipt = store::apply_referenced(writer, &mutation, None).await?;
    Ok(json!({"revision": receipt.revision.to_string(), "digest": receipt.digest}))
}
/// `PUT`: `{markdown | selection_defaults | limits, expected_revision,
/// operation_id}`, answered with `{revision, digest}`.
pub async fn write(writer: crate::Writer<'_>, path: &str, body: Value) -> Result<Value> {
    let bad = || invalid("Invalid settings request");
    let target = target(path)?;
    let body = write_body(&target, body)?;
    let limits = |limits| field_error("limits", limits);
    let change = match (target, body.markdown, body.selection_defaults, body.limits) {
        (Target::Document(kind, id), Some(markdown), None, None) => {
            Change::Save { kind, id, markdown }
        }
        (Target::RoutingDocument, Some(markdown), None, None) => Change::RoutingDocument(markdown),
        (Target::SupervisorDocument, Some(markdown), None, None) => {
            Change::SupervisorDocument(markdown)
        }
        (Target::ObservationLimits, None, None, Some(value)) => {
            Change::ObservationLimits(serde_json::from_value(value).map_err(limits)?)
        }
        (Target::NodeLimits, None, None, Some(value)) => {
            Change::NodeLimits(serde_json::from_value(value).map_err(limits)?)
        }
        (Target::AuthoringLimits, None, None, Some(value)) => {
            Change::AuthoringLimits(serde_json::from_value(value).map_err(limits)?)
        }
        (Target::SourceRetentionLimits, None, None, Some(value)) => {
            Change::SourceRetentionLimits(serde_json::from_value(value).map_err(limits)?)
        }
        (Target::DeliveryDocument, Some(markdown), None, None) => {
            Change::DeliveryDocument(markdown)
        }
        (Target::DeliveryLimits, None, None, Some(value)) => Change::DeliveryLimits(
            crate::delivery::DeliveryLimitsChange::from_request(value).map_err(limits)?,
        ),

        (Target::SupervisorLimits, None, None, Some(value)) => Change::SupervisorLimits(
            crate::supervisor::SupervisorLimitsChange::from_request(value).map_err(limits)?,
        ),

        (Target::GlobalSupervisorDocument, Some(markdown), None, None) => {
            Change::GlobalSupervisorDocument(markdown)
        }
        // A key the request does not state keeps its stored value (a client that does not
        // know a key cannot reset it); the merged whole is validated by the save.
        (Target::SelectionDefaults, None, Some(Value::Object(stated)), None) => {
            let stored = store::settings(writer.pool).await?.selection_defaults;
            let mut merged = serde_json::to_value(stored).map_err(|_| Error::Internal)?;
            let keys = merged.as_object_mut().ok_or(Error::Internal)?;
            keys.extend(stated);
            Change::SelectionDefaults(
                serde_json::from_value(merged)
                    .map_err(|error| field_error("selection_defaults", error))?,
            )
        }
        (Target::Limits, None, None, Some(value)) => {
            Change::Limits(serde_json::from_value(value).map_err(limits)?)
        }
        _ => return Err(bad()),
    };
    let mutation = Mutation {
        change,
        expected_revision: revision(&body.expected_revision)?,
        operation_id: body.operation_id,
    };
    apply(writer, mutation).await
}
/// `DELETE …/{id}?expected_revision=<n>&operation_id=<uuid>`. Refused with
/// the problems while another document or one of `references` names it.
pub async fn remove(
    writer: crate::Writer<'_>,
    path: &str,
    query: Option<&str>,
    references: crate::References,
) -> Result<Value> {
    let bad = || invalid("Give expected_revision and operation_id in the query");
    let Target::Document(kind, id) = target(path)? else {
        return Err(Error::NotFound("No such settings route".into()));
    };
    let parameter = |name: &str| {
        query
            .unwrap_or_default()
            .split('&')
            .filter_map(|pair| pair.split_once('='))
            .find(|(key, _)| *key == name)
            .map(|(_, value)| value)
            .ok_or_else(bad)
    };
    let mutation = Mutation {
        change: Change::Delete { kind, id },
        expected_revision: revision(parameter("expected_revision")?)?,
        operation_id: parameter("operation_id")?.parse().map_err(|_| bad())?,
    };
    let receipt = store::apply_referenced(writer, &mutation, Some(references)).await?;
    Ok(json!({"revision": receipt.revision.to_string(), "digest": receipt.digest}))
}

/// The response of a route: the value, or 400 with every problem of an
/// invalid set, or the server's own rendering of any other error.
pub fn respond<E: IntoResponse>(result: Result<Value>, other: impl FnOnce(Error) -> E) -> Response {
    match result {
        Ok(value) => Json(value).into_response(),
        Err(Error::Problems(problems)) => {
            let listed: Vec<String> = problems.iter().map(Problem::to_string).collect();
            let body = json!({
                "error": "bad_request",
                "message": format!("The documents are not valid: {}", listed.join("; ")),
                "problems": problems,
            });
            (StatusCode::BAD_REQUEST, Json(body)).into_response()
        }
        Err(error) => other(error).into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refusal(path: &str, body: Value) -> String {
        match write_body(&target(path).unwrap(), body) {
            Err(Error::Invalid(message)) => message,
            other => panic!("expected a refusal, got {:?}", other.map(|_| ())),
        }
    }
    const LIMITS: &str = "/api/settings/source-retention-limits";

    #[test]
    fn a_field_in_the_wrong_place_is_named_with_where_it_belongs() {
        let id = Uuid::new_v4();
        let message = refusal(
            LIMITS,
            json!({"limits": {}, "expected_revision": "0", "operation_id": id, "reason": "why"}),
        );
        assert!(
            message.contains("`reason`") && message.contains("top-level"),
            "{message}"
        );
        let message = refusal(
            LIMITS,
            json!({"value": {}, "expected_revision": "0", "operation_id": id}),
        );
        assert!(
            message.contains("`value`") && message.contains("`limits`"),
            "{message}"
        );
        let message = refusal(
            "/api/settings/routing-document",
            json!({"limits": {}, "expected_revision": "0", "operation_id": id}),
        );
        assert!(
            message.contains("`limits`") && message.contains("`markdown`"),
            "{message}"
        );
    }

    #[test]
    fn every_missing_field_is_named() {
        let message = refusal(LIMITS, json!({}));
        for field in ["`limits`", "`expected_revision`", "`operation_id`"] {
            assert!(message.contains(field), "{message}");
        }
        let message = refusal(LIMITS, json!({"limits": {}, "expected_revision": "0"}));
        assert!(
            message.contains("`operation_id`") && !message.contains("`limits`"),
            "{message}"
        );
    }

    #[test]
    fn a_field_of_the_wrong_type_is_named() {
        let id = Uuid::new_v4();
        let message = refusal(
            LIMITS,
            json!({"limits": {}, "expected_revision": 0, "operation_id": id}),
        );
        assert!(message.contains("`expected_revision`"), "{message}");
        let message = refusal(
            LIMITS,
            json!({"limits": "x", "expected_revision": "0", "operation_id": id}),
        );
        assert!(message.contains("`limits`"), "{message}");
        let message = refusal(
            LIMITS,
            json!({"limits": {}, "expected_revision": "0", "operation_id": "no"}),
        );
        assert!(message.contains("`operation_id`"), "{message}");
        let message = refusal(
            "/api/settings/routing-document",
            json!({"markdown": 1, "expected_revision": "0", "operation_id": id}),
        );
        assert!(message.contains("`markdown`"), "{message}");
    }

    #[test]
    fn a_complete_body_is_read() {
        let id = Uuid::new_v4();
        let body = json!({"limits": {"a": 1}, "expected_revision": "7", "operation_id": id});
        let read = write_body(&target(LIMITS).unwrap(), body).unwrap();
        assert_eq!(
            (read.expected_revision.as_str(), read.operation_id),
            ("7", id)
        );
        assert_eq!(read.limits, Some(json!({"a": 1})));
    }
}
