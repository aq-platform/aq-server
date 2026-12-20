//! The role store's Settings values as settings-command units (design §3.1):
//! their keys, each read as one JSON value, checked with every bad field
//! named, and turned into the [`Change`] the legacy routes apply.
use super::*;
use aq_settings::{Class, OWNER_WRITE_KEYS, Problem, changed_fields, field_class, under};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Group {
    SelectionDefaults,
    StoreLimits,
    Snapshot,
    Routing,
    Delivery,
    ProjectSupervisor,
    GlobalSupervisor,
    Observation,
    Node,
    Authoring,
    SourceRetention,
    DeliveryLimits,
    SupervisorLimits,
    #[cfg(feature = "project_environments")]
    Environment,
}

/// One value unit: its key, the legacy show command and its owner route.
pub(crate) struct Spec {
    pub group: Group,
    pub key: &'static str,
    pub summary: &'static str,
    pub replaces: Option<&'static str>,
    pub path: Option<&'static str>,
}

const fn spec(
    group: Group,
    key: &'static str,
    summary: &'static str,
    replaces: Option<&'static str>,
    path: Option<&'static str>,
) -> Spec {
    Spec {
        group,
        key,
        summary,
        replaces,
        path,
    }
}

pub(crate) const GROUPS: &[Spec] = &[
    spec(
        Group::SelectionDefaults,
        "global.selection_defaults",
        "Selection defaults: attempts, fallback, cost, wake, launch backoff and deadline",
        Some("settings.selection_defaults.show"),
        Some("/api/settings/selection-defaults"),
    ),
    spec(
        Group::StoreLimits,
        "global.store_limits",
        "Role store limits: documents, snapshots, receipts, journal, playbook driver, startup text, graph",
        Some("settings.profiles.limits.show"),
        Some("/api/settings/profiles/limits"),
    ),
    spec(
        Group::Snapshot,
        "global.profiles_snapshot",
        "Active role snapshot digest; its revision is the store revision",
        None,
        Some("/api/settings/profiles/snapshot"),
    ),
    spec(
        Group::Routing,
        "global.documents.routing",
        "Routing document: the text the routing playbook is authored from",
        Some("settings.routing_document.show"),
        Some("/api/settings/routing-document"),
    ),
    spec(
        Group::Delivery,
        "global.documents.delivery",
        "Delivery document: the text the delivery playbook is authored from",
        Some("settings.delivery_document.show"),
        Some("/api/settings/delivery-document"),
    ),
    spec(
        Group::ProjectSupervisor,
        "global.documents.project_supervisor",
        "Project supervisor role text; empty means the compiled text",
        Some("settings.supervisor_document.show"),
        Some("/api/settings/supervisor-document"),
    ),
    spec(
        Group::GlobalSupervisor,
        "global.documents.global_supervisor",
        "Global supervisor role text; empty means the compiled text",
        Some("settings.global_supervisor_document.show"),
        Some("/api/settings/global-supervisor-document"),
    ),
    spec(
        Group::Observation,
        "global.observation_limits",
        "Node observation limits",
        Some("settings.observation_limits.show"),
        Some("/api/settings/observation-limits"),
    ),
    spec(
        Group::Node,
        "global.node_limits",
        "Node limits: sandbox headroom, build-cache keys, deferral attention",
        Some("settings.node_limits.show"),
        Some("/api/settings/node-limits"),
    ),
    spec(
        Group::Authoring,
        "global.authoring_limits",
        "Playbook authoring limits",
        Some("settings.authoring_limits.show"),
        Some("/api/settings/authoring-limits"),
    ),
    spec(
        Group::SourceRetention,
        "global.source_retention_limits",
        "Source-retention byte limits and GC socket deadline",
        Some("settings.source_retention_limits.show"),
        Some("/api/settings/source-retention-limits"),
    ),
    spec(
        Group::DeliveryLimits,
        "global.delivery_limits",
        "Delivery limits; a field a unit set leaves out keeps its stored value",
        Some("settings.delivery_limits.show"),
        Some("/api/settings/delivery-limits"),
    ),
    spec(
        Group::SupervisorLimits,
        "global.supervisor_limits",
        "Supervisor limits; a field a unit set leaves out keeps its stored value",
        Some("settings.supervisor_limits.show"),
        Some("/api/settings/supervisor-limits"),
    ),
    #[cfg(feature = "project_environments")]
    spec(
        Group::Environment,
        "global.environment_limits",
        "Environment limits: recipe bounds and build budget",
        None,
        None,
    ),
];

impl Group {
    pub(crate) fn spec(self) -> &'static Spec {
        GROUPS
            .iter()
            .find(|spec| spec.group == self)
            .expect("every group has a spec")
    }

    pub(crate) fn document(self) -> bool {
        matches!(
            self,
            Self::Routing | Self::Delivery | Self::ProjectSupervisor | Self::GlobalSupervisor
        )
    }

    /// A unit set merges into the stored value instead of replacing it.
    pub(crate) fn partial(self) -> bool {
        matches!(
            self,
            Self::SelectionDefaults | Self::DeliveryLimits | Self::SupervisorLimits
        )
    }
}

fn json<T: serde::Serialize>(value: &T) -> Result<Value> {
    serde_json::to_value(value).map_err(|_| Error::Internal)
}

/// The selection defaults with every field, including those the stored
/// document leaves out at their default.
fn selection_value(defaults: &SelectionDefaults) -> Result<Value> {
    let mut value = json(defaults)?;
    value["launch_retry_backoff"] = json(&defaults.launch_retry_backoff)?;
    value["launch_deadline_ms"] = json!(defaults.launch_deadline_ms);
    value["source_export_orphan_age_ms"] = json!(defaults.source_export_orphan_age_ms);
    value["launch_failure_streak_limit"] = json!(defaults.launch_failure_streak_limit);
    value["offer_window_ms"] = json!(defaults.offer_window_ms);
    value["preparation_window_ms"] = json!(defaults.preparation_window_ms);
    Ok(value)
}

/// The unit's value and revision, read on `conn` beside `state`.
pub(super) async fn read_group(
    conn: &mut PgConnection,
    state: &Settings,
    group: Group,
) -> Result<(Value, i64)> {
    let text = |markdown: &str| Value::String(markdown.to_owned());
    Ok(match group {
        Group::SelectionDefaults => (
            selection_value(&state.selection_defaults)?,
            state.selection_defaults_revision,
        ),
        Group::StoreLimits => (json(&state.limits)?, state.limits_revision),
        Group::Snapshot => (
            json!({"active_digest": state.active_digest}),
            state.revision,
        ),
        Group::Routing => (text(&state.routing_markdown), state.routing_revision),
        Group::Delivery => (text(&state.delivery_markdown), state.delivery_revision),
        Group::ProjectSupervisor => {
            let (markdown, revision) = supervisor_document(conn).await?;
            (Value::String(markdown), revision)
        }
        Group::GlobalSupervisor => (
            text(&state.global_supervisor_markdown),
            state.global_supervisor_revision,
        ),
        Group::Observation => {
            let (limits, revision) = observation_limits(conn).await?;
            (json(&limits)?, revision)
        }
        Group::Node => {
            let (limits, revision) = node_limits(conn).await?;
            (json(&limits)?, revision)
        }
        Group::Authoring => {
            let (limits, revision) = authoring_limits(conn).await?;
            (json(&limits)?, revision)
        }
        Group::SourceRetention => {
            let (limits, revision) = source_retention_limits(conn).await?;
            (json(&limits)?, revision)
        }
        Group::DeliveryLimits => (
            json(&state.delivery_limits)?,
            state.delivery_limits_revision,
        ),
        Group::SupervisorLimits => (
            json(&state.supervisor_limits)?,
            state.supervisor_limits_revision,
        ),
        #[cfg(feature = "project_environments")]
        Group::Environment => {
            let (limits, revision) = environment_limits_on(conn).await?;
            (json(&limits)?, revision)
        }
    })
}

/// The value in force when nothing was saved.
pub(super) fn default_value(group: Group) -> Result<Option<Value>> {
    Ok(Some(match group {
        Group::SelectionDefaults => selection_value(&SelectionDefaults::default())?,
        Group::StoreLimits => json(&StoreLimits::default())?,
        Group::Snapshot => return Ok(None),
        Group::Routing | Group::Delivery | Group::ProjectSupervisor | Group::GlobalSupervisor => {
            Value::String(String::new())
        }
        Group::Observation => json(&observation::ObservationLimits::default())?,
        Group::Node => json(&node::NodeLimits::default())?,
        Group::Authoring => json(&authoring::AuthoringLimits::default())?,
        Group::SourceRetention => json(&source_retention::SourceRetentionLimits::default())?,
        Group::DeliveryLimits => json(&delivery::DeliveryLimits::default())?,
        Group::SupervisorLimits => json(&supervisor::SupervisorLimits::default())?,
        #[cfg(feature = "project_environments")]
        Group::Environment => json(&environments::EnvironmentLimits::default())?,
    }))
}

/// The group a change writes; `None` for a document of the snapshot. The
/// match is exhaustive, so a new value group cannot lack a key.
pub(super) fn group_of(change: &Change) -> Option<Group> {
    Some(match change {
        Change::Save { .. } | Change::Delete { .. } => return None,
        Change::SelectionDefaults(_) => Group::SelectionDefaults,
        Change::Limits(_) => Group::StoreLimits,
        Change::RoutingDocument(_) => Group::Routing,
        Change::ObservationLimits(_) => Group::Observation,
        Change::NodeLimits(_) => Group::Node,
        Change::AuthoringLimits(_) => Group::Authoring,
        Change::SourceRetentionLimits(_) => Group::SourceRetention,
        Change::SupervisorDocument(_) => Group::ProjectSupervisor,
        Change::DeliveryDocument(_) => Group::Delivery,
        Change::DeliveryLimits(_) => Group::DeliveryLimits,
        Change::SupervisorLimits(_) => Group::SupervisorLimits,
        Change::GlobalSupervisorDocument(_) => Group::GlobalSupervisor,
        #[cfg(feature = "project_environments")]
        Change::EnvironmentLimits(_) => Group::Environment,
    })
}

/// The group of `change` when an owner-write key is in it.
pub(super) fn guarded(change: &Change) -> Option<Group> {
    group_of(change).filter(|group| {
        let unit = group.spec().key;
        OWNER_WRITE_KEYS
            .iter()
            .any(|key| under(key, unit) || under(unit, key))
    })
}

/// The unit's value after `change`, staged into `state`, in the same form as
/// [`read_group`].
pub(super) fn value_after(change: &Change, state: &Settings) -> Result<Value> {
    match change {
        Change::Save { .. } | Change::Delete { .. } => Ok(Value::Null),
        Change::SelectionDefaults(defaults) => selection_value(defaults),
        Change::Limits(limits) => json(limits),
        Change::RoutingDocument(markdown)
        | Change::SupervisorDocument(markdown)
        | Change::DeliveryDocument(markdown)
        | Change::GlobalSupervisorDocument(markdown) => Ok(Value::String(markdown.clone())),
        Change::ObservationLimits(limits) => json(limits),
        Change::NodeLimits(limits) => json(limits),
        Change::AuthoringLimits(limits) => json(limits),
        Change::SourceRetentionLimits(limits) => json(limits),
        Change::DeliveryLimits(_) => json(&state.delivery_limits),
        Change::SupervisorLimits(_) => json(&state.supervisor_limits),
        #[cfg(feature = "project_environments")]
        Change::EnvironmentLimits(limits) => json(limits),
    }
}

/// The first owner-write key a change from `before` to `after` touches.
pub(super) fn owner_write_change(group: Group, before: &Value, after: &Value) -> Option<String> {
    changed_fields(group.spec().key, before, after)
        .into_iter()
        .find(|field| field_class(field, Class::Global, None) == Class::OwnerWrite)
}

fn parse<T: DeserializeOwned>(value: &Value) -> std::result::Result<T, String> {
    T::deserialize(value).map_err(|error| error.to_string())
}

/// Whether `value` is a valid whole value of `group`, as the save checks it.
/// Document sizes and the snapshot compile are checked by the save itself.
pub(super) fn check(group: Group, value: &Value) -> std::result::Result<(), String> {
    match group {
        Group::SelectionDefaults => parse::<SelectionDefaults>(value).map(drop),
        Group::StoreLimits => {
            let limits: StoreLimits = parse(value)?;
            limits.graph.validate()?;
            limits.driver.validate()?;
            limits.startup.validate()
        }
        Group::Snapshot => Err("The active snapshot is read-only".into()),
        Group::Routing | Group::Delivery | Group::ProjectSupervisor | Group::GlobalSupervisor => {
            match value {
                Value::String(_) => Ok(()),
                _ => Err("Supply the document's Markdown as a string".into()),
            }
        }
        Group::Observation => parse::<observation::ObservationLimits>(value)?.validate(),
        Group::Node => parse::<node::NodeLimits>(value)?.validate(),
        Group::Authoring => parse::<authoring::AuthoringLimits>(value)?.validate(),
        Group::SourceRetention => {
            parse::<source_retention::SourceRetentionLimits>(value)?.validate()
        }
        Group::DeliveryLimits => parse::<delivery::DeliveryLimits>(value)?.validate(),
        Group::SupervisorLimits => {
            supervisor::SupervisorLimitsChange::from_request(value.clone())
                .map_err(|error| error.to_string())?;
            parse::<supervisor::SupervisorLimits>(value)?.validate()
        }
        #[cfg(feature = "project_environments")]
        Group::Environment => parse::<environments::EnvironmentLimits>(value)?.validate(),
    }
}

/// Every problem of `after`, each named by the full key of its field. A
/// changed field is checked on its own against the stored value, so several
/// bad fields are all named; a problem no single field explains is named by
/// the field its message starts with, or else by the unit.
pub(super) fn problems(group: Group, before: &Value, after: &Value) -> Vec<Problem> {
    let unit = group.spec().key;
    let Err(whole) = check(group, after) else {
        return Vec::new();
    };
    let mut problems = Vec::new();
    for field in changed_fields(unit, before, after) {
        let Some(path) = field.strip_prefix(unit).and_then(|p| p.strip_prefix('.')) else {
            continue;
        };
        let mut probe = before.clone();
        let parts: Vec<&str> = path.split('.').collect();
        let staged = match aq_settings::field_value(after, path) {
            Some(value) => aq_settings::merge_field(&mut probe, &parts, value.clone()),
            None => remove(&mut probe, &parts),
        };
        if let (true, Err(message)) = (staged, check(group, &probe)) {
            problems.push(Problem {
                key: field,
                message,
            });
        }
    }
    if problems.is_empty() {
        let named = after
            .as_object()
            .into_iter()
            .flat_map(|fields| fields.keys())
            .find(|field| whole.starts_with(&format!("{field} ")))
            .map_or_else(|| unit.to_owned(), |field| format!("{unit}.{field}"));
        problems.push(Problem {
            key: named,
            message: whole,
        });
    }
    problems
}

fn remove(value: &mut Value, path: &[&str]) -> bool {
    let Some((field, parents)) = path.split_last() else {
        return false;
    };
    parents
        .iter()
        .try_fold(value, |value, part| value.get_mut(*part))
        .and_then(Value::as_object_mut)
        .is_some_and(|object| object.remove(*field).is_some())
}

/// The change that saves `value`, a whole value [`check`] accepted.
pub(super) fn change_of(group: Group, value: Value) -> std::result::Result<Change, String> {
    let markdown = |value: Value| match value {
        Value::String(markdown) => Ok(markdown),
        _ => Err("Supply the document's Markdown as a string".to_owned()),
    };
    let error = |error: serde_json::Error| error.to_string();
    Ok(match group {
        Group::SelectionDefaults => Change::SelectionDefaults(parse(&value)?),
        Group::StoreLimits => Change::Limits(parse(&value)?),
        Group::Snapshot => return Err("The active snapshot is read-only".into()),
        Group::Routing => Change::RoutingDocument(markdown(value)?),
        Group::Delivery => Change::DeliveryDocument(markdown(value)?),
        Group::ProjectSupervisor => Change::SupervisorDocument(markdown(value)?),
        Group::GlobalSupervisor => Change::GlobalSupervisorDocument(markdown(value)?),
        Group::Observation => Change::ObservationLimits(parse(&value)?),
        Group::Node => Change::NodeLimits(parse(&value)?),
        Group::Authoring => Change::AuthoringLimits(parse(&value)?),
        Group::SourceRetention => Change::SourceRetentionLimits(parse(&value)?),
        Group::DeliveryLimits => Change::DeliveryLimits(
            delivery::DeliveryLimitsChange::from_request(value).map_err(error)?,
        ),
        Group::SupervisorLimits => Change::SupervisorLimits(
            supervisor::SupervisorLimitsChange::from_request(value).map_err(error)?,
        ),
        #[cfg(feature = "project_environments")]
        Group::Environment => Change::EnvironmentLimits(parse(&value)?),
    })
}
