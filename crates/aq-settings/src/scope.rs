use crate::Key;
use serde::Serialize;
use uuid::Uuid;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Class {
    Delegable,
    Project,
    Global,
    OwnerWrite,
    Secret,
    ReadOnly,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Caller {
    Owner,
    GlobalSupervisor,
    ProjectSupervisor(Uuid),
}

#[derive(Clone, Copy, Serialize)]
pub struct Access {
    pub read: bool,
    pub write: bool,
}

impl Class {
    /// Secret reads expose presence. Read-only fields inherit their unit's read scope.
    pub fn access(self, key: &Key<'_>, caller: Caller) -> Access {
        let (read, write) = match caller {
            Caller::Owner => (true, !matches!(self, Self::ReadOnly | Self::Secret)),
            Caller::GlobalSupervisor => (
                true,
                !matches!(self, Self::OwnerWrite | Self::ReadOnly | Self::Secret),
            ),
            Caller::ProjectSupervisor(project) if key.project() == Some(project) => (
                matches!(self, Self::Delegable | Self::Project | Self::ReadOnly),
                self == Self::Delegable,
            ),
            Caller::ProjectSupervisor(_) => (false, false),
        };
        Access { read, write }
    }
}

pub const OWNER_WRITE_KEYS: &[&str] = &[
    "global.supervisor_limits.server_restart_enabled",
    "global.supervisor_limits.server_deploy_enabled",
    "global.supervisor_limits.host_exec_enabled",
<<<<<<< HEAD
    "global.supervisor_limits.playbook_server_deploy_enabled",
    "global.supervisor_limits.playbook_worker_rollout_enabled",
    "global.supervisor_limits.playbook_slot_release_enabled",
    "global.supervisor_limits.playbook_slot_recover_enabled",
    "global.supervisor_limits.playbook_owner_escalate_enabled",
=======
    "global.supervisor_limits.read_grants_enabled",
>>>>>>> refs/remotes/central/main
    "global.supervisor_limits.server_control_cooldown_ms",
    "global.supervisor_limits.server_control_health_timeout_ms",
    "global.supervisor_limits.server_control_timeout_ms",
    "global.supervisor_limits.github_profile",
    "global.supervisor_limits.github_projects_enabled",
    "global.supervisor_limits.credential_ttl_ms",
    "global.supervisor_limits.repair_project",
    "global.supervisor_limits.repair_workspace_projects",
    "global.documents.global_supervisor",
    "global.availability",
];

pub fn field_class(key: &str, unit_class: Class, global_conversation: Option<Uuid>) -> Class {
    if let Some(field) = key
        .strip_prefix("project.")
        .and_then(|key| key.split_once('.'))
        .and_then(|(_, path)| path.strip_prefix("binding."))
    {
        return match field {
            "default_role" | "default_intelligence" | "default_environment" => Class::Delegable,
            "schema_version" | "project_id" | "repository_binding_generation" | "enabled" => {
                Class::ReadOnly
            }
            field if field.starts_with("role_notes.") => Class::Delegable,
            _ => unit_class,
        };
    }
    if OWNER_WRITE_KEYS
        .iter()
        .any(|prefix| crate::key::under(key, prefix))
        || global_conversation
            .is_some_and(|id| crate::key::under(key, &format!("global.supervisors.{id}")))
    {
        Class::OwnerWrite
    } else {
        unit_class
    }
}

#[derive(Clone, Copy)]
pub struct Actor {
    pub caller: Caller,
    pub id: Uuid,
    pub on_behalf_of: Option<Uuid>,
}

impl Actor {
    pub fn kind(self) -> &'static str {
        match self.caller {
            Caller::Owner => "owner",
            _ => "supervisor",
        }
    }

    pub fn store_actor(self) -> Uuid {
        self.on_behalf_of.unwrap_or(self.id)
    }

    pub fn project(self) -> Option<Uuid> {
        match self.caller {
            Caller::ProjectSupervisor(id) => Some(id),
            _ => None,
        }
    }
}

/// A binding replacement is authorized by its changed fields.
pub(crate) fn setting_access(class: Class, key: &Key<'_>, caller: Caller) -> Access {
    let mut access = class.access(key, caller);
    if access.read
        && class == Class::Project
        && key
            .as_str()
            .strip_prefix("project.")
            .and_then(|key| key.split_once('.'))
            .is_some_and(|(_, path)| path == "binding")
    {
        access.write = true;
    }
    access
}
