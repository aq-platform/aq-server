//! Git submodules M9: drive a parent's pin update from the verified delivery
//! of its writable child task.
//!
//! A parent task blocked by a writable child task carries one structured
//! request (`submodule_pin_updates`): the literal parent path, the expected old
//! pin A, the reviewed `.gitmodules` identity and the child binding. The real
//! Graph `blocks` dependency keeps the parent unavailable until the child is
//! complete. Completion alone never authorizes a commit: AQ reads the child's
//! own protected delivery evidence (a merge or squash `merge_sha`, or an
//! independent delivery decision), checks that commit C exists in the
//! approved child repository and is contained in its protected main, and then
//! records the A -> C authorization exactly once.
//!
//! While the parent tree still records A, only this authorization mounts C:
//! the child source is pinned at C, both A and C are retained with the parent
//! commit, and the workspace grant seals one `submodule_pin_update_v1`
//! envelope whose payload every peer must agree on. The trusted worker applies
//! the index update itself. A result or final candidate may change a gitlink
//! only by exactly that transition; any other pin edit is refused with
//! precise evidence and the pushed work stays on the task branch.
use super::{Blocked, Cause, Child, Refused};
use crate::{AppState, error::AppError};
use aq_delivery::source_checks::{Repository, commit_matches, hex40};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{FromRow, PgConnection, Row, postgres::PgRow};
use std::collections::BTreeMap;
use uuid::Uuid;

/// The operation name of the authorized envelope.
pub(crate) const OPERATION: &str = "submodule.pin_update";

/// Whether this store has the M9 tables (historical test fixtures do not).
pub(crate) fn tables(_state: &AppState) -> bool {
    #[cfg(feature = "test-support")]
    return _state
        .store
        .fixture_profile
        .is_none_or(|version| version >= 318);
    #[cfg(not(feature = "test-support"))]
    true
}

/// The structured request recorded with the parent task, and its one
/// authorization once the child's delivery is verified.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(crate) struct Request {
    pub parent_task_id: Uuid,
    pub parent_project_id: Uuid,
    pub parent_repository_id: Uuid,
    pub parent_binding_generation: i64,
    pub path: String,
    pub old_oid: String,
    pub modules_blob_oid: String,
    pub declaration_sha256: String,
    pub mapping_id: Uuid,
    pub child_task_id: Uuid,
    pub child_project_id: Uuid,
    pub child_repository_id: Uuid,
    pub child_binding_generation: i64,
    pub operation_id: Uuid,
    pub requested_at_ms: i64,
    pub delivered_oid: Option<String>,
    pub delivery_receipt_id: Option<Uuid>,
    pub delivery_source: Option<String>,
    pub authorized_at_ms: Option<i64>,
    pub refusal: Option<Value>,
    pub refused_at_ms: Option<i64>,
}

impl FromRow<'_, PgRow> for Request {
    fn from_row(row: &PgRow) -> sqlx::Result<Self> {
        Ok(Self {
            parent_task_id: row.try_get("parent_task_id")?,
            parent_project_id: row.try_get("parent_project_id")?,
            parent_repository_id: row.try_get("parent_repository_id")?,
            parent_binding_generation: row.try_get("parent_binding_generation")?,
            path: row.try_get("path")?,
            old_oid: row.try_get("old_oid")?,
            modules_blob_oid: row.try_get("modules_blob_oid")?,
            declaration_sha256: row.try_get("declaration_sha256")?,
            mapping_id: row.try_get("mapping_id")?,
            child_task_id: row.try_get("child_task_id")?,
            child_project_id: row.try_get("child_project_id")?,
            child_repository_id: row.try_get("child_repository_id")?,
            child_binding_generation: row.try_get("child_binding_generation")?,
            operation_id: row.try_get("operation_id")?,
            requested_at_ms: row.try_get("requested_at_ms")?,
            delivered_oid: row.try_get("delivered_oid")?,
            delivery_receipt_id: row.try_get("delivery_receipt_id")?,
            delivery_source: row.try_get("delivery_source")?,
            authorized_at_ms: row.try_get("authorized_at_ms")?,
            refusal: row.try_get("refusal")?,
            refused_at_ms: row.try_get("refused_at_ms")?,
        })
    }
}

impl Request {
    fn child(&self) -> Repository {
        Repository {
            id: self.child_repository_id,
            generation: self.child_binding_generation as u64,
        }
    }

    fn blocked(&self, cause: Cause, source: String, action: String) -> Box<Blocked> {
        Blocked::new(cause, &self.path, Some(&self.old_oid), source, action)
    }

    /// The sealed authorization for one parent commit recording the old pin.
    fn seal(&self, parent_commit: &str) -> Option<Sealed> {
        Some(Sealed {
            operation_id: self.operation_id,
            parent_binding_generation: self.parent_binding_generation as u64,
            child_project_id: self.child_project_id,
            payload: Payload {
                parent_repository_id: self.parent_repository_id,
                parent_commit: parent_commit.to_owned(),
                modules_blob_oid: self.modules_blob_oid.clone(),
                path: self.path.clone(),
                old_oid: self.old_oid.clone(),
                child_repository_id: self.child_repository_id,
                child_binding_generation: self.child_binding_generation as u64,
                delivered_oid: self.delivered_oid.clone()?,
                delivery_receipt_id: self.delivery_receipt_id?,
            },
        })
    }
}

/// The scoped payload every peer must agree on, field for field.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Payload {
    pub parent_repository_id: Uuid,
    pub parent_commit: String,
    pub modules_blob_oid: String,
    pub path: String,
    pub old_oid: String,
    pub child_repository_id: Uuid,
    pub child_binding_generation: u64,
    pub delivered_oid: String,
    pub delivery_receipt_id: Uuid,
}

impl Payload {
    pub(crate) fn validate(&self) -> bool {
        !self.parent_repository_id.is_nil()
            && hex40(&self.parent_commit)
            && hex40(&self.modules_blob_oid)
            && super::safe_path(&self.path)
            && hex40(&self.old_oid)
            && !self.child_repository_id.is_nil()
            && self.child_repository_id != self.parent_repository_id
            && self.child_binding_generation > 0
            && hex40(&self.delivered_oid)
            && self.old_oid != self.delivered_oid
            && !self.delivery_receipt_id.is_nil()
    }
}

/// The authorization sealed in the workspace fence for one attempt's plan.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Sealed {
    pub operation_id: Uuid,
    pub parent_binding_generation: u64,
    pub child_project_id: Uuid,
    pub payload: Payload,
}

/// The authorized operation envelope served to the trusted worker
/// (`Workspaces.submodule_pin_update_v1`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Envelope {
    pub schema_version: u32,
    pub operation: String,
    pub operation_id: Uuid,
    pub attempt_id: Uuid,
    pub parent_binding_generation: u64,
    pub payload: Payload,
}

impl Sealed {
    pub(crate) fn envelope(&self, attempt: Uuid) -> Envelope {
        Envelope {
            schema_version: 1,
            operation: OPERATION.into(),
            operation_id: self.operation_id,
            attempt_id: attempt,
            parent_binding_generation: self.parent_binding_generation,
            payload: self.payload.clone(),
        }
    }

    /// Whether `link` is the child this transition targets.
    pub(crate) fn targets(&self, link: &super::Submodule) -> bool {
        link.parent_repository_id == self.payload.parent_repository_id
            && link.path == self.payload.path
    }
}

impl Envelope {
    /// A peer's envelope carries authority only when it agrees field for
    /// field with AQ's own sealed authorization for that attempt. An
    /// identical-looking request with any other receipt is refused.
    #[cfg(test)]
    pub(crate) fn agrees(&self, sealed: &Sealed, attempt: Uuid) -> bool {
        self.payload.validate() && *self == sealed.envelope(attempt)
    }
}

pub(crate) async fn load(db: &mut PgConnection, task: Uuid) -> sqlx::Result<Option<Request>> {
    let exists: bool =
        sqlx::query_scalar("SELECT to_regclass('submodule_pin_updates') IS NOT NULL")
            .fetch_one(&mut *db)
            .await?;
    if !exists {
        return Ok(None);
    }
    sqlx::query_as("SELECT * FROM submodule_pin_updates WHERE parent_task_id=$1")
        .bind(task)
        .fetch_optional(db)
        .await
}

/// Record a recoverable failure on the request: cause, source, service,
/// action and the last change. An unchanged failure is not recorded again.
pub(crate) async fn record_refusal(state: &AppState, task: Uuid, blocked: &Blocked) {
    let refusal = json!({
        "code": blocked.code, "path": blocked.path, "required_oid": blocked.required_oid,
        "source": blocked.source, "service": blocked.service, "action": blocked.action,
    });
    let now = (state.clock)().timestamp_millis();
    let recorded = sqlx::query(
        "UPDATE submodule_pin_updates SET refusal=$2, refused_at_ms=$3
         WHERE parent_task_id=$1 AND refusal IS DISTINCT FROM $2",
    )
    .bind(task)
    .bind(&refusal)
    .bind(now)
    .execute(&state.store.pool)
    .await;
    if let Err(error) = recorded {
        tracing::warn!(%task, %error, "submodule pin update refusal was not recorded");
    }
}

async fn clear_refusal(state: &AppState, task: Uuid) {
    let cleared = sqlx::query(
        "UPDATE submodule_pin_updates SET refusal=NULL, refused_at_ms=NULL
         WHERE parent_task_id=$1 AND refusal IS NOT NULL",
    )
    .bind(task)
    .execute(&state.store.pool)
    .await;
    if let Err(error) = cleared {
        tracing::warn!(%task, %error, "submodule pin update refusal was not cleared");
    }
}

/// What the parent's Graph context says about the child task.
#[derive(Debug, Eq, PartialEq)]
pub(crate) enum Blocker {
    /// A live `blocks` edge from the child, which is complete.
    Completed,
    /// The edge exists; the child is not complete.
    Incomplete,
    /// No `blocks` edge from the child targets the parent.
    Absent,
    /// A bounded context left relationships out.
    Unknown,
}

/// Read the real dependency from the parent's Graph context.
pub(crate) fn blocker(context: &Value, parent: Uuid, child: Uuid) -> Blocker {
    let (parent, child) = (parent.to_string(), child.to_string());
    let edge = context["edges"].as_array().is_some_and(|edges| {
        edges.iter().any(|e| {
            e["edge_type"] == "blocks"
                && e["deleted"] != true
                && e["source"] == child.as_str()
                && e["target"] == parent.as_str()
        })
    });
    if !edge {
        return if context["truncated"] == false {
            Blocker::Absent
        } else {
            Blocker::Unknown
        };
    }
    let completed = context["nodes"].as_array().is_some_and(|nodes| {
        nodes.iter().any(|n| {
            n["id"] == child.as_str()
                && n["kind"] == "task"
                && n["task_state"] == "completed"
                && n["deleted"] == false
        })
    });
    if completed {
        Blocker::Completed
    } else {
        Blocker::Incomplete
    }
}

/// One verified delivery of the child task: the protected commit and the
/// receipt that proves it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Delivery {
    pub receipt: Uuid,
    pub delivered: String,
    pub source: &'static str,
}

/// AQ's own delivery evidence for the child task in exactly the approved
/// repository and generation. Receipts of other tasks, repositories or
/// generations are never considered.
async fn deliveries(state: &AppState, r: &Request) -> sqlx::Result<(Vec<Delivery>, i64)> {
    let rows: Vec<(String, Uuid, String)> = sqlx::query_as(
        "SELECT source, receipt, delivered FROM (
           SELECT 'merge_evidence' AS source, operation_id AS receipt, merge_sha AS delivered, observed_at_ms AS at
           FROM delivery_merge_evidence
           WHERE task_id=$1 AND project_id=$2
             AND target #>> '{git,repository_id}'=$3::text
             AND target #>> '{git,binding_generation}'=$4::text
           UNION ALL
           SELECT 'independent_delivery', operation_id, delivered_head, recorded_at_ms
           FROM independent_delivery_decisions
           WHERE task_id=$1 AND repository_id=$3 AND binding_generation=$4
         ) d ORDER BY at, receipt LIMIT 16",
    )
    .bind(r.child_task_id)
    .bind(r.child_project_id)
    .bind(r.child_repository_id)
    .bind(r.child_binding_generation)
    .fetch_all(&state.store.pool)
    .await?;
    // Receipts for the same task naming any other repository or generation:
    // counted only to explain the refusal.
    let unrelated: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM delivery_merge_evidence WHERE task_id=$1
                  AND (project_id<>$2 OR target #>> '{git,repository_id}' IS DISTINCT FROM $3::text
                       OR target #>> '{git,binding_generation}' IS DISTINCT FROM $4::text))
              + (SELECT count(*) FROM independent_delivery_decisions WHERE task_id=$1
                  AND (repository_id<>$3 OR binding_generation<>$4))",
    )
    .bind(r.child_task_id)
    .bind(r.child_project_id)
    .bind(r.child_repository_id)
    .bind(r.child_binding_generation)
    .fetch_one(&state.store.pool)
    .await?;
    let found = rows
        .into_iter()
        .filter(|(_, _, delivered)| hex40(delivered))
        .map(|(source, receipt, delivered)| Delivery {
            receipt,
            delivered,
            source: if source == "merge_evidence" {
                "merge_evidence"
            } else {
                "independent_delivery"
            },
        })
        .collect();
    Ok((found, unrelated))
}

/// Whether the exact receipt still proves `delivered` for the request.
async fn receipt_current(db: &mut PgConnection, r: &Request) -> sqlx::Result<bool> {
    let (Some(delivered), Some(receipt), Some(source)) = (
        r.delivered_oid.as_deref(),
        r.delivery_receipt_id,
        r.delivery_source.as_deref(),
    ) else {
        return Ok(false);
    };
    let statement = match source {
        "merge_evidence" => {
            "SELECT EXISTS(SELECT 1 FROM delivery_merge_evidence WHERE operation_id=$1 AND task_id=$2
               AND project_id=$3 AND target #>> '{git,repository_id}'=$4::text
               AND target #>> '{git,binding_generation}'=$5::text AND merge_sha=$6)"
        }
        _ => {
            "SELECT EXISTS(SELECT 1 FROM independent_delivery_decisions WHERE operation_id=$1 AND task_id=$2
               AND $3::uuid IS NOT NULL AND repository_id=$4 AND binding_generation=$5 AND delivered_head=$6)"
        }
    };
    sqlx::query_scalar(statement)
        .bind(receipt)
        .bind(r.child_task_id)
        .bind(r.child_project_id)
        .bind(r.child_repository_id)
        .bind(r.child_binding_generation)
        .bind(delivered)
        .fetch_one(db)
        .await
}

fn oid(hex: &str) -> Value {
    json!({"algorithm":"sha1","hex":hex})
}

/// The protected main of the child repository contains `delivered`, which
/// exists there as a commit. Transport failures are retried, never decided.
async fn verify_protected(
    state: &AppState,
    r: &Request,
    delivered: &str,
) -> Result<Option<String>, AppError> {
    let unavailable = || AppError::Maintenance("aq-git child repository unavailable".into());
    let rt = state.source_retention.as_ref().ok_or_else(unavailable)?;
    let socket = &rt.config.git_socket;
    let repo = r.child();
    let inspected =
        aq_delivery::offer_source::read(socket, repo, "inspect", json!({"oid": oid(delivered)}))
            .await
            .map_err(|_| unavailable())?;
    if !commit_matches(&inspected, delivered) {
        return Ok(Some(format!(
            "commit {delivered} is not present in child repository {} generation {}",
            r.child_repository_id, r.child_binding_generation
        )));
    }
    let main_ref = crate::project_bindings::current(state, r.child_project_id)
        .await
        .ok()
        .and_then(|p| p.binding.publication.map(|p| p.target))
        .unwrap_or_else(|| "refs/heads/main".into());
    let shown = aq_delivery::offer_source::read(socket, repo, "ref.show", json!({"ref": main_ref}))
        .await
        .map_err(|_| unavailable())?;
    let Some(main) = shown["oid"]["hex"].as_str().filter(|h| hex40(h)) else {
        return Ok(Some(format!(
            "protected {main_ref} of child repository {} is not available",
            r.child_repository_id
        )));
    };
    let contained = aq_delivery::offer_source::read(
        socket,
        repo,
        "contains",
        json!({"ancestor": oid(delivered), "descendant": oid(main)}),
    )
    .await
    .map_err(|_| unavailable())?;
    if contained["semantics"] != "strict_commit_ancestry_v1" {
        return Err(unavailable());
    }
    if contained["contains"] != true {
        return Ok(Some(format!(
            "commit {delivered} is not contained in protected {main_ref} ({main}) of child repository {}",
            r.child_repository_id
        )));
    }
    Ok(None)
}

/// Authorize A -> C from the child's verified delivery, exactly once.
async fn authorize(state: &AppState, context: &Value, r: Request) -> Result<Request, Refused> {
    if r.delivered_oid.is_some() {
        return Ok(r);
    }
    let child_task = format!("task:{}", r.child_task_id);
    match blocker(context, r.parent_task_id, r.child_task_id) {
        Blocker::Completed => {}
        Blocker::Incomplete => {
            return Err(Ok(r.blocked(
                Cause::PinPending,
                child_task,
                format!(
                    "Complete child task {} and deliver it to the child repository's protected main; the parent waits on its blocks dependency.",
                    r.child_task_id
                ),
            )));
        }
        Blocker::Absent | Blocker::Unknown => {
            return Err(Ok(r.blocked(
                Cause::PinPending,
                child_task,
                format!(
                    "Keep child task {} as a blocker of parent task {} (task.dependency.cross_project.add); only a delivered blocker authorizes the pin update.",
                    r.child_task_id, r.parent_task_id
                ),
            )));
        }
    }
    let (found, unrelated) = deliveries(state, &r)
        .await
        .map_err(|e| Err(crate::error::db(e)))?;
    let source = format!(
        "repository:{}@generation:{}",
        r.child_repository_id, r.child_binding_generation
    );
    let mut commits: Vec<&str> = found.iter().map(|d| d.delivered.as_str()).collect();
    commits.sort_unstable();
    commits.dedup();
    let Some(delivery) = found.first().cloned() else {
        let unrelated = if unrelated > 0 {
            format!(
                " {unrelated} delivery receipt(s) of this task name another repository or generation and are not used."
            )
        } else {
            String::new()
        };
        return Err(Ok(r.blocked(
            Cause::DeliveryUnverified,
            source,
            format!(
                "Child task {} is complete but AQ holds no verified protected delivery receipt for it in repository {} generation {}.{unrelated} Deliver it through AQ or record its merge; completion alone never authorizes a commit, and AQ rechecks automatically.",
                r.child_task_id, r.child_repository_id, r.child_binding_generation
            ),
        )));
    };
    if commits.len() > 1 {
        return Err(Ok(r.blocked(
            Cause::DeliveryUnverified,
            source,
            format!(
                "Child task {} has delivery receipts for different commits ({}); withdraw this pin update and request one for the intended delivered commit.",
                r.child_task_id,
                commits.join(", ")
            ),
        )));
    }
    if delivery.delivered == r.old_oid {
        return Err(Ok(r.blocked(
            Cause::PinConflict,
            source,
            format!(
                "Child task {} delivered {}, which the parent already pins; withdraw the pin update.",
                r.child_task_id, delivery.delivered
            ),
        )));
    }
    if let Some(why) = verify_protected(state, &r, &delivery.delivered)
        .await
        .map_err(Err)?
    {
        return Err(Ok(Blocked::new(
            Cause::DeliveryUnverified,
            &r.path,
            Some(&delivery.delivered),
            source,
            format!(
                "Receipt {} for child task {}: {why}. Restore the delivered commit in the registered child repository; AQ rechecks automatically.",
                delivery.receipt, r.child_task_id
            ),
        )));
    }
    let now = (state.clock)().timestamp_millis();
    // Compare-and-set: concurrent preparations write one authorization.
    sqlx::query(
        "UPDATE submodule_pin_updates SET delivered_oid=$2, delivery_receipt_id=$3,
           delivery_source=$4, authorized_at_ms=$5, refusal=NULL, refused_at_ms=NULL
         WHERE parent_task_id=$1 AND delivered_oid IS NULL",
    )
    .bind(r.parent_task_id)
    .bind(&delivery.delivered)
    .bind(delivery.receipt)
    .bind(delivery.source)
    .bind(now)
    .execute(&state.store.pool)
    .await
    .map_err(|e| Err(crate::error::db(e)))?;
    let mut db = state
        .store
        .pool
        .acquire()
        .await
        .map_err(|e| Err(crate::error::db(e)))?;
    load(&mut db, r.parent_task_id)
        .await
        .map_err(|e| Err(crate::error::db(e)))?
        .filter(|stored| stored.delivered_oid.is_some())
        .ok_or(Err(AppError::Internal))
}

/// Decide the parent's transition for the commit `head` it will start from.
/// On success with `Some`, the targeted child is mounted at the delivered
/// commit and the returned authorization is sealed in the plan. `None`
/// means ordinary work: no request, or the parent already records C.
pub(crate) async fn transition(
    state: &AppState,
    context: &Value,
    parent: (Uuid, Repository),
    task: Uuid,
    head: &str,
    children: &mut [Child],
) -> Result<Option<Sealed>, Refused> {
    if !tables(state) {
        return Ok(None);
    }
    let mut db = state
        .store
        .pool
        .acquire()
        .await
        .map_err(|e| Err(crate::error::db(e)))?;
    let Some(r) = load(&mut db, task)
        .await
        .map_err(|e| Err(crate::error::db(e)))?
    else {
        return Ok(None);
    };
    drop(db);
    let decided = decide(state, context, parent, head, children, r).await;
    match &decided {
        Err(Ok(blocked)) => record_refusal(state, task, blocked).await,
        Ok(_) => clear_refusal(state, task).await,
        Err(Err(_)) => {}
    }
    decided
}

async fn decide(
    state: &AppState,
    context: &Value,
    (project, repo): (Uuid, Repository),
    head: &str,
    children: &mut [Child],
    r: Request,
) -> Result<Option<Sealed>, Refused> {
    let parent_source = format!("repository:{}@{head}", repo.id);
    if r.parent_project_id != project
        || r.parent_repository_id != repo.id
        || r.parent_binding_generation as u64 != repo.generation
    {
        return Err(Ok(r.blocked(
            Cause::Unauthorized,
            format!("project:{project}"),
            format!(
                "The parent project was rebound since pin update {} was requested; withdraw it and request one for repository {} generation {}.",
                r.operation_id, repo.id, repo.generation
            ),
        )));
    }
    let Some(child) = children.iter_mut().find(|c| c.link.path == r.path) else {
        return Err(Ok(r.blocked(
            Cause::MetadataChanged,
            parent_source,
            format!(
                "Parent revision {head} no longer declares `{}`; withdraw pin update {} or restore the declaration.",
                r.path, r.operation_id
            ),
        )));
    };
    if child.target_project_id != r.child_project_id
        || child.repository_id != r.child_repository_id
        || child.binding_generation != r.child_binding_generation
    {
        return Err(Ok(r.blocked(
            Cause::Unauthorized,
            format!("project:{}", child.target_project_id),
            format!(
                "`{}` now maps to project {} repository {} generation {}, not the child binding the pin update names; withdraw and request it again.",
                r.path, child.target_project_id, child.repository_id, child.binding_generation
            ),
        )));
    }
    if child.mapping_id != r.mapping_id || child.declaration_sha256 != r.declaration_sha256 {
        return Err(Ok(r.blocked(
            Cause::MetadataChanged,
            parent_source,
            format!(
                "The reviewed declaration of `{}` changed (mapping {}, declaration_sha256 {}); review it and request the pin update again.",
                r.path, child.mapping_id, child.declaration_sha256
            ),
        )));
    }
    let gitlink = child.link.gitlink_oid.clone();
    if r.delivered_oid.as_deref() == Some(gitlink.as_str()) {
        // Already applied on the task branch: ordinary work at C.
        return Ok(None);
    }
    if gitlink != r.old_oid {
        return Err(Ok(r.blocked(
            Cause::PinConflict,
            parent_source,
            format!(
                "Parent revision {head} records {gitlink} at `{}`, not the expected old pin {}. Review the conflicting pin change on the parent's main or task branch, then withdraw and request the update for the current pin; the parent's work is kept.",
                r.path, r.old_oid
            ),
        )));
    }
    if child.link.modules_blob_oid != r.modules_blob_oid {
        return Err(Ok(r.blocked(
            Cause::MetadataChanged,
            parent_source,
            format!(
                "Parent revision {head} has .gitmodules blob {}, not {} the pin update was requested for; review the change and request it again.",
                child.link.modules_blob_oid, r.modules_blob_oid
            ),
        )));
    }
    let r = authorize(state, context, r).await?;
    let sealed = r.seal(head).ok_or(Err(AppError::Internal))?;
    child.delivered = Some(sealed.payload.delivered_oid.clone());
    Ok(Some(sealed))
}

/// The fence check: the sealed authorization is still exactly the stored
/// one for this parent commit, and its receipt still proves the commit.
pub(crate) async fn current_locked(
    db: &mut PgConnection,
    task: Uuid,
    sealed: &Sealed,
    parent_commit: &str,
) -> sqlx::Result<bool> {
    let Some(r) = load(&mut *db, task).await? else {
        return Ok(false);
    };
    if r.seal(parent_commit).as_ref() != Some(sealed) {
        return Ok(false);
    }
    receipt_current(db, &r).await
}

/// The reviewed mapping, declaration and the child's standing share are
/// still exactly those the request names.
async fn rights_current(db: &mut PgConnection, r: &Request) -> sqlx::Result<bool> {
    let statement = format!(
        "SELECT EXISTS(SELECT 1 FROM project_submodule_mappings m
           JOIN project_execution_bindings b ON b.project_id=m.child_project_id
           WHERE m.mapping_id=$1 AND m.parent_project_id=$2 AND m.path=$3 AND m.declaration_sha256=$4
             AND m.child_project_id=$5 AND m.child_repository_id=$6 AND m.child_binding_generation=$7
             AND b.binding->>'enabled'='true' AND b.binding->>'repository_id'=$6::text
             AND b.binding->>'repository_binding_generation'=$7::text AND {})",
        super::SHARED.replace("PARENT", "$2")
    );
    sqlx::query_scalar(&statement)
        .bind(r.mapping_id)
        .bind(r.parent_project_id)
        .bind(&r.path)
        .bind(&r.declaration_sha256)
        .bind(r.child_project_id)
        .bind(r.child_repository_id)
        .bind(r.child_binding_generation)
        .fetch_one(db)
        .await
}

/// Final check before the parent's candidate is published: rights and the
/// child's receipt are still current, the protected main the candidate
/// applies to still records the expected old pin (or C), and the candidate
/// records exactly the authorized commit with unchanged metadata. Tasks
/// without a request keep the ordinary path (their results were already
/// judged when acknowledged). On refusal the result is held, never
/// published, and the evidence is recorded on the request.
pub(crate) async fn final_candidate(
    state: &AppState,
    task: Uuid,
    repo: Repository,
    main: &str,
    candidate: &str,
) -> Result<(), String> {
    if !tables(state) {
        return Ok(());
    }
    let unavailable =
        |why: &str| format!("the final pin check could not run ({why}); held for a later replay");
    let mut db = state
        .store
        .pool
        .acquire()
        .await
        .map_err(|_| unavailable("database"))?;
    let Some(r) = load(&mut db, task)
        .await
        .map_err(|_| unavailable("database"))?
    else {
        return Ok(());
    };
    let parent_source = format!("repository:{}@{candidate}", repo.id);
    let refuse = |cause, source: String, action: String| {
        let blocked = Blocked::new(cause, &r.path, Some(&r.old_oid), source, action.clone());
        (blocked, action)
    };
    let checked: Result<(), (Box<Blocked>, String)> = async {
        if r.parent_repository_id != repo.id || r.parent_binding_generation as u64 != repo.generation {
            return Err(refuse(
                Cause::Unauthorized,
                format!("project:{}", r.parent_project_id),
                format!(
                    "The parent repository was rebound since pin update {} was requested; withdraw it before publishing.",
                    r.operation_id
                ),
            ));
        }
        if r.delivered_oid.is_some() {
            let rights = rights_current(&mut db, &r).await.map_err(|_| {
                refuse(Cause::Unauthorized, parent_source.clone(), unavailable("database"))
            })?;
            if !rights {
                return Err(refuse(
                    Cause::Unauthorized,
                    format!("project:{}", r.child_project_id),
                    format!(
                        "The mapping of `{}` or the child's standing read share changed; restore workspace.share.read on project {} for the parent (or review the mapping) and AQ publishes the held result.",
                        r.path, r.child_project_id
                    ),
                ));
            }
            let receipt = receipt_current(&mut db, &r).await.map_err(|_| {
                refuse(Cause::DeliveryUnverified, parent_source.clone(), unavailable("database"))
            })?;
            if !receipt {
                return Err(refuse(
                    Cause::DeliveryUnverified,
                    format!("repository:{}", r.child_repository_id),
                    format!(
                        "Delivery receipt {:?} no longer proves child commit {:?}; AQ holds the parent result.",
                        r.delivery_receipt_id, r.delivered_oid
                    ),
                ));
            }
        }
        let read = |commit: &str| {
            let commit = commit.to_owned();
            async move {
                super::super::extensions::links(state, repo, &commit)
                    .await
                    .ok()
                    .flatten()
            }
        };
        let (Some(on_main), Some(on_candidate)) = (read(main).await, read(candidate).await) else {
            return Err(refuse(
                Cause::RevisionUnavailable,
                parent_source.clone(),
                unavailable("aq-git inventory"),
            ));
        };
        judge_final(&on_main, &on_candidate, &r).map_err(|v| {
            refuse(Cause::PinConflict, parent_source.clone(), v.describe(candidate))
        })
    }
    .await;
    drop(db);
    match checked {
        Ok(()) => Ok(()),
        Err((blocked, detail)) => {
            record_refusal(state, task, &blocked).await;
            Err(detail)
        }
    }
}

/// The gitlinks and `.gitmodules` blob of one commit.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct Links {
    pub gitlinks: BTreeMap<String, String>,
    pub modules: Option<String>,
}

/// A pin edit that is not the authorized transition.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Violation {
    pub path: String,
    pub from: Option<String>,
    pub to: Option<String>,
    pub why: &'static str,
}

impl Violation {
    pub(crate) fn describe(&self, commit: &str) -> String {
        let show = |v: &Option<String>| v.clone().unwrap_or_else(|| "absent".into());
        format!(
            "Revision {commit} changes `{}` from {} to {}: {}. Restore the recorded pin (or the reviewed .gitmodules) on the task branch, or request a pin update driven by the child's verified delivery; the pushed work is kept.",
            self.path,
            show(&self.from),
            show(&self.to),
            self.why
        )
    }
}

/// Judge a parent's gitlinks at `head` against where it started. A change is
/// accepted when it adopts the protected main's own value (`main`), or when
/// it is exactly the sealed A -> C transition with unchanged metadata. Any
/// other gitlink or `.gitmodules` edit is a direct pin edit.
pub(crate) fn judge(
    start: &Links,
    main: Option<&Links>,
    head: &Links,
    sealed: Option<&Payload>,
) -> Result<(), Violation> {
    let paths: std::collections::BTreeSet<&String> =
        start.gitlinks.keys().chain(head.gitlinks.keys()).collect();
    for path in paths {
        let (from, to) = (start.gitlinks.get(path), head.gitlinks.get(path));
        if from == to || main.is_some_and(|m| m.gitlinks.get(path) == to) {
            continue;
        }
        let authorized = sealed.is_some_and(|p| {
            p.path == *path
                && from == Some(&p.old_oid)
                && to == Some(&p.delivered_oid)
                && start.modules.as_deref() == Some(p.modules_blob_oid.as_str())
                && head.modules.as_deref() == Some(p.modules_blob_oid.as_str())
        });
        if !authorized {
            return Err(Violation {
                path: path.clone(),
                from: from.cloned(),
                to: to.cloned(),
                why: if sealed.is_some_and(|p| p.path == *path) {
                    "it is not the authorized transition from the expected old pin to the verified delivered commit"
                } else {
                    "a gitlink changes only through an authorized pin update"
                },
            });
        }
    }
    if start.modules != head.modules
        && main.is_none_or(|m| m.modules != head.modules)
        && (!head.gitlinks.is_empty() || sealed.is_some())
    {
        return Err(Violation {
            path: ".gitmodules".into(),
            from: start.modules.clone(),
            to: head.modules.clone(),
            why: "the reviewed submodule metadata must stay unchanged",
        });
    }
    Ok(())
}

/// Judge the final candidate before publication: against the protected
/// main it applies to, the only gitlink change allowed is the authorized
/// transition, and main must still record the expected old pin (or C).
pub(crate) fn judge_final(main: &Links, candidate: &Links, r: &Request) -> Result<(), Violation> {
    let Some(delivered) = r.delivered_oid.as_deref() else {
        return judge(main, None, candidate, None);
    };
    let on_main = main.gitlinks.get(&r.path).map(String::as_str);
    if on_main != Some(r.old_oid.as_str()) && on_main != Some(delivered) {
        return Err(Violation {
            path: r.path.clone(),
            from: on_main.map(str::to_owned),
            to: candidate.gitlinks.get(&r.path).cloned(),
            why: "protected main moved this pin away from the expected old pin; review the conflicting main change",
        });
    }
    let payload = Payload {
        parent_repository_id: r.parent_repository_id,
        parent_commit: String::new(),
        modules_blob_oid: r.modules_blob_oid.clone(),
        path: r.path.clone(),
        old_oid: on_main.unwrap_or(&r.old_oid).to_owned(),
        child_repository_id: r.child_repository_id,
        child_binding_generation: r.child_binding_generation as u64,
        delivered_oid: delivered.to_owned(),
        delivery_receipt_id: r.delivery_receipt_id.unwrap_or_default(),
    };
    judge(main, None, candidate, Some(&payload))?;
    if candidate.gitlinks.get(&r.path).map(String::as_str) != Some(delivered) {
        return Err(Violation {
            path: r.path.clone(),
            from: on_main.map(str::to_owned),
            to: candidate.gitlinks.get(&r.path).cloned(),
            why: "the final candidate does not record the authorized delivered commit",
        });
    }
    Ok(())
}

pub(crate) mod candidate;

#[cfg(test)]
mod tests;
