//! Owner commands for cross-project task dependencies (`tasks dependencies`).
//!
//! They call the existing owner routes
//! `GET /api/human/projects/{P}/cross-project-dependencies` and
//! `GET|POST /api/human/projects/{P}/tasks/{T}/cross-project-dependencies`.
//! The server checks direct owner access, both projects' Graph bindings, the
//! task's version and whether an attempt holds the task. Graph refuses cycles,
//! duplicate links and closed blockers. This module only builds requests and
//! never decides any of that. A dependency in one project stays with the
//! registry commands `task dependency add|remove`.
use crate::{Result, error, program};
use aq_human_http::Client;
use clap::{Args, Subcommand};
use serde_json::{Value, json};
use uuid::Uuid;

pub const EXAMPLES: &str = "\
Examples (connection flags omitted):
  aqv2 tasks dependencies show TASK --project PROJECT
  aqv2 tasks dependencies list --project PROJECT
  aqv2 tasks dependencies add TASK --project PROJECT --blocker-project-id BLOCKER_PROJECT --blocker-id BLOCKER
  aqv2 tasks dependencies remove TASK --project PROJECT --edge-id EDGE

`add` makes BLOCKER (a task in BLOCKER_PROJECT) block TASK. `show` lists TASK's
links in both directions: `incoming` links block TASK, and `outgoing` links point
to tasks that TASK blocks. Each item has its `edge_id` and `satisfied`. Under
`other` it has the linked task and its project (`project_id`, `project_name`,
`enabled`). `other` is null when the linked project is not visible to AQ.

Remove a link from its dependent: TASK is the task whose `show` lists the link as
`incoming`. For an `outgoing` row, use `other.task_id` and `other.project_id`. An
incoming link stays removable by its edge ID while `other` is null.

`add` and `remove` send `--revision`, or the task `version` that `show` reads
first. They print `operation_id`, `edge_id` and the task's new `version`. If the
outcome is unknown (exit 10 or 13), run the printed recovery command. It repeats
the same operation ID and version, and the server answers with the original
receipt. A dependency between tasks in one project uses
`task dependency add|remove`.";

#[derive(Subcommand)]
pub enum Dependencies {
    /// The cross-project links of every task in a project, in both directions.
    List {
        #[arg(long, alias = "project-id")]
        project: Uuid,
        /// The `next_cursor` of the previous page.
        #[arg(long)]
        cursor: Option<Uuid>,
    },
    /// A task's cross-project links in both directions, its version and `can_add`.
    Show {
        task: Uuid,
        #[arg(long, alias = "project-id")]
        project: Uuid,
        /// The `next_cursor` of the previous page.
        #[arg(long)]
        cursor: Option<Uuid>,
    },
    /// Make a task in another project block TASK.
    Add(Add),
    /// Remove one of TASK's incoming cross-project links, chosen by its edge ID.
    Remove(Remove),
}
#[derive(Args)]
pub struct Edit {
    /// The dependent: the task that waits for the blocker.
    pub task: Uuid,
    /// TASK's project.
    #[arg(long, alias = "project-id")]
    pub project: Uuid,
    /// The task version the change expects. When omitted, the CLI reads it with `show`.
    #[arg(long, alias = "expected-version", value_parser = crate::cli::revision)]
    pub revision: Option<String>,
    /// Repeat an earlier operation whose outcome is unknown. A new one is minted otherwise.
    #[arg(long)]
    pub operation_id: Option<Uuid>,
}
#[derive(Args)]
pub struct Add {
    #[command(flatten)]
    pub edit: Edit,
    /// The blocker's project. It must differ from TASK's project.
    #[arg(long)]
    pub blocker_project_id: Uuid,
    /// The task that must finish first.
    #[arg(long)]
    pub blocker_id: Uuid,
}
#[derive(Args)]
pub struct Remove {
    #[command(flatten)]
    pub edit: Edit,
    /// The link to remove: an `edge_id` from `show` or `list`.
    #[arg(long)]
    pub edge_id: Uuid,
}

fn path(project: Uuid, task: Option<Uuid>) -> String {
    match task {
        Some(task) => {
            format!("/api/human/projects/{project}/tasks/{task}/cross-project-dependencies")
        }
        None => format!("/api/human/projects/{project}/cross-project-dependencies"),
    }
}
fn invalid(message: &str) -> Value {
    error("invalid_arguments", message)
}

pub async fn execute(http: &Client, command: &Dependencies) -> Result<Value> {
    match command {
        Dependencies::List { project, cursor } => read(http, *project, None, *cursor).await,
        Dependencies::Show {
            task,
            project,
            cursor,
        } => read(http, *project, Some(*task), *cursor).await,
        Dependencies::Add(add) => {
            let e = &add.edit;
            if add.blocker_project_id == e.project {
                return Err(invalid(&format!(
                    "The blocker is in the task's own project: use `{} task dependency add` for a dependency within one project",
                    program()
                )));
            }
            if add.blocker_id == e.task {
                return Err(invalid("A task cannot block itself"));
            }
            let change = json!({"action":"add","blocker_project_id":add.blocker_project_id,"blocker_id":add.blocker_id});
            let flags = format!(
                "add {} --project {} --blocker-project-id {} --blocker-id {}",
                e.task, e.project, add.blocker_project_id, add.blocker_id
            );
            edit(http, e, change, flags).await
        }
        Dependencies::Remove(remove) => {
            let e = &remove.edit;
            let change = json!({"action":"remove","edge_id":remove.edge_id});
            let flags = format!(
                "remove {} --project {} --edge-id {}",
                e.task, e.project, remove.edge_id
            );
            edit(http, e, change, flags).await
        }
    }
}

async fn read(
    http: &Client,
    project: Uuid,
    task: Option<Uuid>,
    cursor: Option<Uuid>,
) -> Result<Value> {
    let cursor = cursor.map(|c| c.to_string());
    let query: Vec<(&str, &str)> = cursor.iter().map(|c| ("cursor", c.as_str())).collect();
    let raw = http
        .get_json_response(&path(project, task), &query)
        .await
        .map_err(crate::client::http_error)?;
    if (200..300).contains(&raw.status) {
        return Ok(raw.body);
    }
    Err(refusal(raw.status, false))
}

fn version(value: &Value) -> Option<String> {
    value
        .as_str()
        .filter(|v| crate::cli::revision(v).is_ok())
        .map(str::to_owned)
}

/// One POST. The operation ID and expected version are fixed before it is sent,
/// so repeating the printed recovery command replays the same request.
async fn edit(http: &Client, e: &Edit, mut body: Value, flags: String) -> Result<Value> {
    if e.operation_id.is_some_and(|id| id.is_nil()) {
        return Err(invalid("--operation-id must not be the nil UUID"));
    }
    let revision = match &e.revision {
        Some(r) => r.clone(),
        None => {
            let current = read(http, e.project, Some(e.task), None).await?;
            version(&current["version"]).ok_or_else(|| {
                error(
                    "invalid_response",
                    "The dependency read carries no task version",
                )
            })?
        }
    };
    let operation_id = e.operation_id.unwrap_or_else(Uuid::new_v4);
    body["operation_id"] = json!(operation_id);
    body["expected_version"] = json!(revision);
    let recovery = format!(
        "{} --origin ORIGIN --cf-access-token-file TOKEN_FILE tasks dependencies {flags} --revision {revision} --operation-id {operation_id}",
        program()
    );
    let annotate = |mut err: Value, unknown: bool| {
        err["operation_id"] = json!(operation_id);
        err["expected_version"] = json!(revision);
        if unknown {
            err["recovery"] = json!(recovery);
        }
        err
    };
    let raw = match http
        .post_json_response(&path(e.project, Some(e.task)), &body)
        .await
    {
        Ok(raw) => raw,
        Err(err) => {
            // Nothing was sent for a local refusal; anything else may have been admitted.
            let sent = !matches!(
                err,
                aq_human_http::Error::Configuration
                    | aq_human_http::Error::Credential
                    | aq_human_http::Error::RequestBound
            );
            return Err(annotate(crate::client::http_error(err), sent));
        }
    };
    if !(200..300).contains(&raw.status) {
        let err = refusal(raw.status, true);
        let unknown = err["code"] == "dependency_outcome_unknown";
        return Err(annotate(err, unknown));
    }
    let edge = raw.body["edge_id"]
        .as_str()
        .and_then(|s| s.parse::<Uuid>().ok())
        .filter(|id| !id.is_nil());
    match (edge, version(&raw.body["version"])) {
        (Some(edge), Some(new_version)) => Ok(json!({
            "operation_id":operation_id,"project_id":e.project,"task_id":e.task,
            "edge_id":edge,"expected_version":revision,"version":new_version,
        })),
        _ => Err(annotate(
            error(
                "invalid_response",
                "The dependency receipt carries no edge ID or task version",
            ),
            true,
        )),
    }
}

/// Map a refused status to a fixed message. The server's own text is never shown.
fn refusal(status: u16, edit: bool) -> Value {
    let (code, message) = match status {
        400 if edit => (
            "dependency_rejected",
            "The server refused the change as invalid: the blocker is in the task's own project or is the task itself, or the version is malformed",
        ),
        400 => ("invalid_request", "The server refused the read's arguments"),
        403 => (
            "owner_only",
            "Cross-project dependencies need a direct owner request on the admin listener",
        ),
        404 => (
            "not_found",
            "The project, task, blocker or link is unavailable. It may not exist, its project may be removed, or the project may have no Graph binding",
        ),
        409 if edit => (
            "dependency_conflict",
            "The dependency was refused. Possible causes: a cycle, a duplicate link, a closed blocker, a stale task version, a disabled project or an attempt holding the task. Read the task again with `tasks dependencies show` and retry with its current version",
        ),
        500.. if edit => (
            "dependency_outcome_unknown",
            "The change's outcome is unknown. Repeat the same operation with the recovery command",
        ),
        _ => ("http_error", "The dependency read failed"),
    };
    let mut value = error(code, message);
    value["http_status"] = status.into();
    value
}
