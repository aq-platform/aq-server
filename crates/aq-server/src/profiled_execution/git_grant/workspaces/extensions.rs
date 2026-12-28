//! Workspace metadata is bound to one registered repository and an exact
//! checkout. Resolve the metadata through the trusted source service and
//! send only immutable descriptors in the supplemental grant.
use super::*;
use aq_delivery::offer_source::lfs::{self, MAX_MANIFEST, digest, safe_path as path};
use aq_delivery::source_checks::{Repository, hex40};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub(crate) const LFS: &str = "lfs_v1";
pub(crate) const SUBMODULE: &str = "submodule_v1";
/// Advertised by workers that start an attempt on a leased branch that is not their own
/// task's; a repair task's grant requires it (P9).
pub(crate) const LEASED_BRANCH: &str = "leased_branch_v1";
const CHUNK: u64 = 32768;
pub(crate) mod checkpoint;
mod objects;
pub(crate) mod registered;
mod returned;
use crate::source_retention::profiled_base::workspace::children as custody;
use objects::SourceBytes;
pub(super) use objects::transfer as transfer_object;
pub(crate) use returned::{ReturnCheckout, prepare_return};

// Source capabilities are advertised using the existing capability records.
// The legacy required-capability allowlist remains unchanged: source needs are
// sealed in the workspace fence and checked separately at each grant boundary.
fn core_capabilities(
    caps: &[aq_session_protocol::Capability],
) -> Vec<aq_session_protocol::Capability> {
    caps.iter()
        .filter(|c| !matches!(c.id.as_str(), LFS | SUBMODULE | LEASED_BRANCH))
        .cloned()
        .collect()
}
pub(crate) fn validate_advertised(caps: &[aq_session_protocol::Capability]) -> Result<(), String> {
    aq_session_protocol::require_capabilities(&[], caps)
        .map_err(|_| "invalid capability records")?;
    let core = core_capabilities(caps);
    aq_session_protocol::require_capabilities(&core, &core)
        .map_err(|_| "invalid runtime capabilities".into())
}
pub(crate) fn validate_registration(
    request: &aq_admission::transport::Register,
) -> Result<(), String> {
    validate_advertised(&request.capabilities)?;
    let mut legacy = request.clone();
    legacy.capabilities = core_capabilities(&request.capabilities);
    aq_admission::transport::TransportDocument::Register(legacy)
        .validate()
        .map_err(|_| "invalid runtime registration".into())
}
pub(crate) fn require_runtime(
    required: &[aq_session_protocol::Capability],
    advertised: &[aq_session_protocol::Capability],
) -> Result<(), String> {
    validate_advertised(required)?;
    validate_advertised(advertised)?;
    aq_session_protocol::require_capabilities(
        &core_capabilities(required),
        &core_capabilities(advertised),
    )
    .map_err(|_| "qualified runtime capability mismatch".into())
}

pub(crate) use lfs::Descriptor as Lfs;
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Submodule {
    pub parent_repository_id: Uuid,
    pub parent_commit: String,
    pub modules_blob_oid: String,
    pub path: String,
    pub gitlink_oid: String,
}
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Extensions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lfs_v1: Option<Lfs>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submodule_v1: Option<Submodule>,
}
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Plan {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primary_lfs_v1: Option<Lfs>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub siblings: BTreeMap<Uuid, Extensions>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_bytes: Option<SourceBytes>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub asset_scopes: BTreeMap<Uuid, AssetScope>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    child_exports: BTreeMap<Uuid, Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub returned: Option<ReturnCheckout>,
    /// Fence-only: the returned branch merges a main whose source
    /// requirements this plan does not cover. Never on the wire.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_v1: Option<MergeGuard>,
    /// Git submodules M9: the one authorized A -> C transition. The grant
    /// list serves it per attempt as `submodule_pin_update_v1`.
    #[serde(
        default,
        rename = "submodule_pin_update_v1",
        skip_serializing_if = "Option::is_none"
    )]
    pub pin_update: Option<super::submodules::pin_update::Sealed>,
}
impl Plan {
    pub(crate) fn needs_fence(&self) -> bool {
        self.has_resources() || self.returned.is_some()
    }
}
/// A plan bound to `lease` cannot describe `lease` merged with `main`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MergeGuard {
    pub lease: String,
    pub main: String,
}
/// The refusal before launch when `update_from_main` changes requirements.
pub(crate) const MERGE_REPLAN: &str = "workspace source requirements changed by main: preserve the merged candidate on the task branch; AQ replans the next assignment from it";
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Inventory {
    repository_id: Uuid,
    binding_generation: u64,
    checkout_head: String,
    #[serde(default)]
    lfs_v1: Option<Lfs>,
    submodules: Vec<Child>,
    /// The committed `.gitmodules` blob, read from the exact commit.
    #[serde(default)]
    modules_v1: Option<Modules>,
    /// Non-directory entries on any declared path or its ancestors.
    #[serde(default)]
    path_conflicts: Vec<String>,
}
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Modules {
    blob_oid: String,
    text: String,
}
/// One mode-160000 entry. The peer may state the registered child; the
/// server's own mapping decides it and the statement must agree.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Child {
    #[serde(default)]
    repository_id: Option<Uuid>,
    #[serde(default)]
    binding_generation: Option<u64>,
    #[serde(rename = "submodule_v1")]
    link: Submodule,
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AssetScope {
    handle: Uuid,
    inventory_sha256: String,
}
impl AssetScope {
    /// The live retention handle that authorizes reads of this revision.
    pub(crate) fn handle(&self) -> Uuid {
        self.handle
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    repository_id: Uuid,
    binding_generation: u64,
    checkout_head: String,
    entries: Vec<Entry>,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    path: String,
    mode: String,
    blob_oid: String,
    sha256: String,
    size: u64,
}
fn inventory(value: &Value, repo: Repository, head: &str) -> Result<Option<Inventory>, AppError> {
    if let Some(refused) = lfs::profile(value, repo, head).map_err(|_| stale())? {
        return Err(AppError::WorkspaceSource(format!(
            "Repository {} revision {head}, path {:?}: {}. Review the committed checkout configuration and recheck the source.",
            repo.id,
            refused.path,
            refused.cause.message()
        )));
    }
    let Some(value) = value.get("source_inventory_v1") else {
        return Ok(None);
    };
    let i: Inventory = serde_json::from_value(value.clone()).map_err(|_| stale())?;
    if i.repository_id != repo.id
        || i.binding_generation != repo.generation
        || i.checkout_head != head
    {
        return Err(stale());
    }
    if i.lfs_v1
        .as_ref()
        .is_some_and(|lfs| !lfs.matches(repo, head))
    {
        return Err(stale());
    }
    let mut children = BTreeSet::new();
    for child in &i.submodules {
        let l = &child.link;
        if l.parent_repository_id != repo.id
            || l.parent_commit != head
            || !hex40(&l.modules_blob_oid)
            || child.repository_id.is_some_and(|r| !children.insert(r))
            || child.binding_generation == Some(0)
        {
            return Err(stale());
        }
    }
    if i.modules_v1
        .as_ref()
        .is_some_and(|m| !hex40(&m.blob_oid) || m.text.len() > super::submodules::MAX_MODULES_BYTES)
    {
        return Err(stale());
    }
    Ok(Some(i))
}
impl Plan {
    pub(crate) fn required(&self) -> Vec<aq_session_protocol::Capability> {
        let mut ids = Vec::new();
        if self.primary_lfs_v1.is_some() || self.siblings.values().any(|s| s.lfs_v1.is_some()) {
            ids.push(LFS);
        }
        if self.siblings.values().any(|s| s.submodule_v1.is_some()) {
            ids.push(SUBMODULE);
        }
        ids.into_iter()
            .map(|id| aq_session_protocol::Capability {
                id: aq_session_protocol::Text::new(id).expect("fixed capability"),
                version: 1,
            })
            .collect()
    }
    pub(crate) fn has_resources(&self) -> bool {
        !self.required().is_empty() || self.merge_v1.is_some()
    }
    pub(crate) fn require(&self, caps: &[aq_session_protocol::Capability]) -> Result<(), AppError> {
        aq_session_protocol::require_capabilities(&[], caps).map_err(|_| stale())?;
        for required in self.required() {
            if !caps.contains(&required) {
                let capability = format!("{} version {}", required.id.as_str(), required.version);
                return Err(AppError::WorkspaceSource(capability_wait(
                    &format!(
                        "Workspace preparation requires {capability} on the current qualified runtime and environment."
                    ),
                    &capability,
                )));
            }
        }
        Ok(())
    }
    pub(crate) fn manifests(&self) -> impl Iterator<Item = &Lfs> {
        self.primary_lfs_v1
            .iter()
            .chain(self.siblings.values().filter_map(|s| s.lfs_v1.as_ref()))
    }

    pub(crate) fn extra_disk_bytes(&self) -> u64 {
        self.source_bytes
            .map_or(0, |bytes| bytes.cache.saturating_add(bytes.checkout))
    }
}
/// The durable wait when no compatible worker provides a source feature:
/// what is missing, who is responsible, the next action and the recheck.
/// Only the affected feature is ineligible; ordinary work is unaffected.
pub(crate) fn capability_wait(missing: &str, capabilities: &str) -> String {
    format!(
        "{missing} Responsible: worker runtime and environment qualification. Next: register a worker whose admitted and qualified runtime and selected environment advertise {capabilities}. AQ rechecks this task when worker capabilities change; ordinary work stays eligible."
    )
}
pub(super) async fn inspect(
    state: &AppState,
    repo: Repository,
    head: &str,
) -> Result<Value, AppError> {
    let rt = state.source_retention.as_ref().ok_or_else(unavailable)?;
    let inspected = aq_delivery::offer_source::read(
        &rt.config.git_socket,
        repo,
        "inspect",
        json!({"oid":{"algorithm":"sha1","hex":head}}),
    )
    .await
    .map_err(|_| unavailable())?;
    registered::supplement(state, repo, head, inspected).await
}
/// Children come only from owner mappings of the exact parent commit's
/// declared paths, authorized by the child's standing share. Gitlink OIDs,
/// never child branch names, select their checkout; undeclared, unmapped or
/// recursive children refuse with an actionable reason before any checkout.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn discover(
    state: &AppState,
    source: &Observation,
    git: Option<&aq_delivery::git_grant::GitGrant>,
    sources: &[Source],
    generation: i64,
    task: Uuid,
    context: &Value,
) -> Result<Plan, AppError> {
    let a = &source.admission;
    let repo = Repository {
        id: a.repository_id,
        generation: a.repository_binding_generation,
    };
    let body: Value = serde_json::from_slice(&source.bytes).map_err(|_| stale())?;
    let lease = git.and_then(|g| g.lease.as_deref());
    let head = lease.unwrap_or(&a.resolved_object.hex);
    let main_inspection = registered::supplement(
        state,
        repo,
        &a.resolved_object.hex,
        body["evidence"]["commit_inspection"].clone(),
    )
    .await?;
    let inspected = if lease.is_none() {
        main_inspection.clone()
    } else {
        inspect(state, repo, head).await?
    };
    let primary = inventory(&inspected, repo, head)?;
    let mut children = match &primary {
        Some(i) => {
            let facts = facts(a.project_id, repo.id, head, i);
            let claims = super::submodules::claims(&inspected["source_inventory_v1"]);
            match super::submodules::resolve(state, &facts, &claims).await {
                Ok(children) => children,
                Err(Ok(blocked)) => return Err(refuse(state, a.project_id, task, &blocked).await),
                Err(Err(error)) => return Err(error),
            }
        }
        None => Vec::new(),
    };
    // A requested pin update mounts the child's verified delivered commit
    // while the parent still records the old pin; nothing else can.
    let pin_update = match super::submodules::pin_update::transition(
        state,
        context,
        (a.project_id, repo),
        task,
        head,
        &mut children,
    )
    .await
    {
        Ok(sealed) => sealed,
        Err(Ok(blocked)) => return Err(refuse(state, a.project_id, task, &blocked).await),
        Err(Err(error)) => return Err(error),
    };
    if !children.is_empty() || !sources.is_empty() {
        use super::submodules::Prepared;
        match super::submodules::prepare(state, a.project_id, task, &children, sources).await {
            Ok(Prepared::Current) => {}
            Ok(Prepared::Changed) => {
                return Err(AppError::Conflict(
                    crate::task_workspace_resume::CHANGED.into(),
                ));
            }
            Err(Ok(blocked)) => return Err(refuse(state, a.project_id, task, &blocked).await),
            Err(Err(error)) => return Err(error),
        }
    }
    // A return that merges main must not launch from a plan that only
    // describes the lease when main adds a gitlink or an LFS rule.
    let guard = match git {
        Some(g) if g.update_from_main && head != a.resolved_object.hex => {
            let main = inventory(&main_inspection, repo, &a.resolved_object.hex)?;
            introduces(state, main.as_ref(), primary.as_ref())
                .await?
                .then(|| MergeGuard {
                    lease: head.to_owned(),
                    main: a.resolved_object.hex.clone(),
                })
        }
        _ => None,
    };
    let mut heads = BTreeMap::new();
    for s in sources {
        heads.insert(
            s.target_project_id,
            source_head(&state.store.pool, s, generation).await?,
        );
    }
    let mut plan = primary_plan(primary, &children, sources, &heads)?;
    plan.merge_v1 = guard;
    plan.pin_update = pin_update;
    if lease.is_some() && head != a.resolved_object.hex {
        let base = custody::Parent {
            project: a.project_id,
            task,
            repository: repo,
            commit: &a.resolved_object.hex,
        };
        checkpoint_children(state, base, true).await?;
    }
    let parent = custody::Parent {
        project: a.project_id,
        task,
        repository: repo,
        commit: head,
    };
    for child in &children {
        let pin = custody::retain(
            state,
            parent,
            child.target_project_id,
            child.repository(),
            &child.link,
            &child.declaration_sha256,
        )
        .await;
        let mut pin = pin.map_err(|error| child.custody_refused(error))?;
        // The parent commit keeps the old pin it records and, during an
        // authorized transition, also owns the delivered commit it mounts.
        if let Some(delivered) = child.delivered.as_deref() {
            pin = custody::retain_as(
                state,
                parent,
                child.target_project_id,
                child.repository(),
                &child.link,
                &child.declaration_sha256,
                custody::Role::Delivered(delivered),
            )
            .await
            .map_err(|error| child.custody_refused(error))?;
        }
        plan.child_exports
            .insert(child.target_project_id, pin.export_id);
    }
    if inspected["registered_source_v1"] == true
        && let Some(lfs) = plan.primary_lfs_v1.clone()
    {
        // A lease is unpublished task work: only local custody serves it.
        let (handle, upstream) = if lease.is_none() {
            let handle =
                serde_json::from_value(body["retention_handle"].clone()).map_err(|_| stale())?;
            let upstream = match &a.selection {
                aq_admission::SourceSelection::NamedRef { reference } => {
                    registered::Upstream::Ref(reference.as_str())
                }
                aq_admission::SourceSelection::Immutable { .. } => registered::Upstream::Local,
            };
            (handle, upstream)
        } else {
            let handle = custody::parent_handle(state, parent).await?;
            (handle, registered::Upstream::Local)
        };
        plan.add_asset_scope(state, lfs, handle, upstream).await?;
    }
    for s in sources {
        let repo = Repository {
            id: s.repository_id,
            generation: s.binding_generation as u64,
        };
        let head = heads.get(&s.target_project_id).ok_or_else(stale)?;
        let inspected = inspect(state, repo, head).await?;
        add_sibling(&mut plan, s, head, &inspected)?;
        if inspected["registered_source_v1"] == true
            && let Some(lfs) = plan
                .siblings
                .get(&s.target_project_id)
                .and_then(|ext| ext.lfs_v1.clone())
        {
            let handle = match plan.child_exports.get(&s.target_project_id) {
                Some(handle) => *handle,
                None => {
                    crate::source_retention::profiled_base::workspace::recover_handle(
                        state,
                        s.target_project_id,
                        repo.id,
                        repo.generation,
                        head,
                    )
                    .await?
                }
            };
            let upstream = registered::Upstream::Followed(s.target_project_id);
            plan.add_asset_scope(state, lfs, handle, upstream).await?;
        }
    }
    if serde_json::to_vec(&plan)
        .map_err(|_| AppError::Internal)?
        .len()
        > 16_384
    {
        return Err(stale());
    }
    Ok(plan)
}
async fn source_head<'e>(
    db: impl sqlx::PgExecutor<'e>,
    source: &Source,
    generation: i64,
) -> Result<String, AppError> {
    if source.access == "read" {
        return Ok(source.commit_oid.clone());
    }
    match previous_head(db, source, generation)
        .await
        .map_err(crate::error::db)?
    {
        Some(Some(head)) if hex40(&head) => Ok(head),
        None => Ok(source.commit_oid.clone()),
        _ => Err(stale()),
    }
}
fn facts<'a>(
    project: Uuid,
    repository: Uuid,
    head: &'a str,
    i: &'a Inventory,
) -> super::submodules::Facts<'a> {
    super::submodules::Facts {
        parent_project: project,
        parent_repository: repository,
        parent_commit: head,
        gitlinks: i
            .submodules
            .iter()
            .map(|c| {
                (
                    c.link.path.as_str(),
                    c.link.gitlink_oid.as_str(),
                    c.link.modules_blob_oid.as_str(),
                )
            })
            .collect(),
        modules: i
            .modules_v1
            .as_ref()
            .map(|m| (m.blob_oid.as_str(), m.text.as_str())),
        path_conflicts: &i.path_conflicts,
    }
}
/// The validation path for owners: every declared child of one exact parent
/// commit with its declaration identity, mapping and outcome. Read-only.
pub(crate) async fn check(
    state: &AppState,
    project: Uuid,
    repo: Repository,
    head: &str,
) -> Result<Value, AppError> {
    let inspected = inspect(state, repo, head).await?;
    let Some(i) = inventory(&inspected, repo, head)? else {
        return Ok(json!({"project_id":project,"commit":head,"inventory":false,"children":[]}));
    };
    let facts = facts(project, repo.id, head, &i);
    let claims = super::submodules::claims(&inspected["source_inventory_v1"]);
    let each = match super::submodules::resolve_each(state, &facts, &claims).await {
        Ok(each) => each,
        Err(Ok(blocked)) => {
            return Ok(
                json!({"project_id":project,"commit":head,"inventory":true,"children":[],"refusal":blocked}),
            );
        }
        Err(Err(error)) => return Err(error),
    };
    let children: Vec<Value> = each
        .into_iter()
        .map(|(declaration, gitlink, child)| {
            let mut item = json!({
                "path": declaration.path,
                "gitlink_oid": gitlink,
                "declaration_sha256": declaration.identity(),
                "declaration": declaration,
            });
            match child {
                Ok(child) => {
                    item["status"] = json!("ready");
                    item["mapping_id"] = json!(child.mapping_id);
                    item["child_project_id"] = json!(child.target_project_id);
                    item["repository_id"] = json!(child.repository_id);
                    item["binding_generation"] = json!(child.binding_generation);
                }
                Err(blocked) => {
                    item["status"] = json!("blocked");
                    item["refusal"] = json!(blocked);
                }
            }
            item
        })
        .collect();
    Ok(json!({"project_id":project,"commit":head,"inventory":true,"children":children}))
}
/// Record the actionable refusal on the task (unchanged refusals are not
/// recorded again) and skip it until the configuration changes.
async fn refuse(
    state: &AppState,
    project: Uuid,
    task: Uuid,
    blocked: &super::submodules::Blocked,
) -> AppError {
    tracing::info!(%task, code = blocked.code, path = %blocked.path, "workspace child source refused");
    crate::role_settings::offer_refused(state, task, project, &blocked.refusal()).await
}
/// What merging `main` into the lease can add to the source requirements.
#[derive(Debug, PartialEq, Eq)]
enum Introduced {
    Nothing,
    Requirements,
    /// Both carry LFS: compare the verified manifest entries.
    CompareLfs,
}
/// Whether merging `main` into the lease can add source requirements the
/// lease's own inventory does not have: a gitlink, a changed declaration, or
/// an LFS rule or asset.
fn introduced(main: Option<&Inventory>, lease: Option<&Inventory>) -> Introduced {
    let Some(main) = main else {
        return Introduced::Nothing;
    };
    let links = |i: Option<&Inventory>| -> BTreeSet<(String, String)> {
        i.into_iter()
            .flat_map(|i| &i.submodules)
            .map(|c| (c.link.path.clone(), c.link.gitlink_oid.clone()))
            .collect()
    };
    let modules =
        |i: Option<&Inventory>| i.and_then(|i| i.modules_v1.as_ref().map(|m| m.blob_oid.clone()));
    if !links(Some(main)).is_subset(&links(lease))
        || (!main.submodules.is_empty() && modules(Some(main)) != modules(lease))
    {
        return Introduced::Requirements;
    }
    match (&main.lfs_v1, lease.and_then(|l| l.lfs_v1.as_ref())) {
        (None, _) => Introduced::Nothing,
        (Some(_), None) => Introduced::Requirements,
        (Some(_), Some(_)) => Introduced::CompareLfs,
    }
}
async fn introduces(
    state: &AppState,
    main: Option<&Inventory>,
    lease: Option<&Inventory>,
) -> Result<bool, AppError> {
    match introduced(main, lease) {
        Introduced::Nothing => Ok(false),
        Introduced::Requirements => Ok(true),
        Introduced::CompareLfs => {
            let (Some(m), Some(l)) = (
                main.and_then(|m| m.lfs_v1.as_ref()),
                lease.and_then(|l| l.lfs_v1.as_ref()),
            ) else {
                return Err(stale());
            };
            let m = manifest(state, m).await?.1;
            let l = manifest(state, l).await?.1;
            // A clean return already has a centrally prepared checkout. For
            // an unresolved return, never offer a lease-only manifest when
            // main carries different bytes at the same LFS path. Launch
            // would reject that plan after consuming an attempt.
            if divergent_assets(&m.entries, &l.entries) {
                return Err(AppError::WorkspaceSource(format!(
                    "Returned LFS assets diverged between retained task revision {} and main {}. Both revisions remain available. Responsible: repository owner. Resolve the conflicting asset on the task branch before retrying.",
                    l.checkout_head, m.checkout_head
                )));
            }
            Ok(!entries(m).is_subset(&entries(l)))
        }
    }
}
fn divergent_assets(main: &[Entry], lease: &[Entry]) -> bool {
    let retained: BTreeMap<_, _> = lease
        .iter()
        .map(|e| (e.path.as_str(), e.sha256.as_str()))
        .collect();
    main.iter().any(|e| {
        retained
            .get(e.path.as_str())
            .is_some_and(|sha| *sha != e.sha256.as_str())
    })
}

type EntryKey = (String, String, String, String, u64);
/// Entries of a manifest already verified against its descriptor.
fn entries(m: Manifest) -> BTreeSet<EntryKey> {
    m.entries
        .into_iter()
        .map(|e| (e.path, e.mode, e.blob_oid, e.sha256, e.size))
        .collect()
}
fn primary_plan(
    primary: Option<Inventory>,
    children: &[super::submodules::Child],
    sources: &[Source],
    heads: &BTreeMap<Uuid, String>,
) -> Result<Plan, AppError> {
    let mut plan = Plan::default();
    if let Some(i) = primary {
        plan.primary_lfs_v1 = i.lfs_v1;
        for child in children {
            let s = sources
                .iter()
                .find(|s| {
                    s.target_project_id == child.target_project_id
                        && s.repository_id == child.repository_id
                        && s.binding_generation == child.binding_generation
                        && heads.get(&s.target_project_id).map(String::as_str) == Some(child.mount())
                        && s.access == "read"
                })
                .ok_or_else(|| AppError::WorkspaceSource(format!(
                    "Repository {} revision {}, path {:?}, gitlink {} requires current approval for child repository {} at that commit.",
                    i.repository_id, i.checkout_head, child.link.path, child.link.gitlink_oid,
                    child.repository_id
                )))?;
            plan.siblings
                .entry(s.target_project_id)
                .or_default()
                .submodule_v1 = Some(child.link.clone());
        }
    }
    Ok(plan)
}
fn add_sibling(plan: &mut Plan, s: &Source, head: &str, reply: &Value) -> Result<(), AppError> {
    let repo = Repository {
        id: s.repository_id,
        generation: s.binding_generation as u64,
    };
    if let Some(i) = inventory(reply, repo, head)? {
        if !i.submodules.is_empty() {
            return Err(stale());
        }
        if let Some(lfs) = i.lfs_v1 {
            plan.siblings.entry(s.target_project_id).or_default().lfs_v1 = Some(lfs);
        }
    }
    Ok(())
}
/// Assumed private source-transfer operation. Chunks echo every immutable
/// descriptor field plus offset and bytes; no upstream locator is forwarded.
fn command_socket(state: &AppState) -> Result<&std::path::Path, AppError> {
    let rt = state.source_retention.as_ref().ok_or_else(unavailable)?;
    Ok(&rt.config.git_socket)
}
async fn manifest(state: &AppState, lfs: &Lfs) -> Result<(Vec<u8>, Manifest), AppError> {
    if registered::available(state).await {
        let repo = Repository {
            id: lfs.repository_id,
            generation: lfs.binding_generation,
        };
        let assets = registered::assets(state, repo, &lfs.checkout_head).await?;
        if assets.descriptor() != *lfs {
            return Err(stale());
        }
        return Ok((assets.bytes, assets.manifest));
    }
    manifest_from(command_socket(state)?, lfs).await
}
async fn manifest_from(
    socket: &std::path::Path,
    lfs: &Lfs,
) -> Result<(Vec<u8>, Manifest), AppError> {
    let invalid = || {
        AppError::WorkspaceSource(format!(
            "Repository {} revision {}: LFS manifest {} is missing, incomplete or did not verify. Restore the inventory for this exact revision and recheck.",
            lfs.repository_id, lfs.checkout_head, lfs.manifest_sha256
        ))
    };
    if lfs.manifest_size == 0 || lfs.manifest_size > MAX_MANIFEST {
        return Err(stale());
    }
    let repo = Repository {
        id: lfs.repository_id,
        generation: lfs.binding_generation,
    };
    let mut bytes = Vec::new();
    while (bytes.len() as u64) < lfs.manifest_size {
        let offset = bytes.len() as u64;
        let count = CHUNK.min(lfs.manifest_size - offset);
        let response = aq_delivery::offer_source::read(
            socket,
            repo,
            "source.lfs_manifest",
            json!({"descriptor":lfs,"offset":offset,"limit":count}),
        )
        .await
        .map_err(|_| invalid())?;
        if response["descriptor"] != serde_json::to_value(lfs).map_err(|_| stale())?
            || response["offset"] != offset
        {
            return Err(invalid());
        }
        let chunk: Vec<u8> =
            serde_json::from_value(response["bytes"].clone()).map_err(|_| invalid())?;
        if chunk.len() as u64 != count {
            return Err(invalid());
        }
        bytes.extend(chunk);
    }
    let manifest = verify_manifest(lfs, &bytes).map_err(|_| invalid())?;
    Ok((bytes, manifest))
}
fn verify_manifest(lfs: &Lfs, bytes: &[u8]) -> Result<Manifest, AppError> {
    if bytes.len() as u64 != lfs.manifest_size
        || aq_admission::Digest::of(bytes).as_str() != lfs.manifest_sha256
    {
        return Err(stale());
    }
    let m: Manifest = serde_json::from_slice(bytes).map_err(|_| stale())?;
    if m.repository_id != lfs.repository_id
        || m.binding_generation != lfs.binding_generation
        || m.checkout_head != lfs.checkout_head
        || m.entries.is_empty()
    {
        return Err(stale());
    }
    let mut paths = BTreeSet::new();
    let mut objects = BTreeMap::new();
    for e in &m.entries {
        if !path(&e.path)
            || !paths.insert(&e.path)
            || !matches!(e.mode.as_str(), "100644" | "100755")
            || !hex40(&e.blob_oid)
            || !digest(&e.sha256)
            || e.size > i64::MAX as u64
            || objects
                .insert(&e.sha256, e.size)
                .is_some_and(|size| size != e.size)
        {
            return Err(stale());
        }
    }
    Ok(m)
}

pub(crate) async fn stored(db: &mut PgConnection, attempt: Uuid) -> Result<Plan, AppError> {
    let exists: bool =
        sqlx::query_scalar("SELECT to_regclass('task_workspace_offer_fences') IS NOT NULL")
            .fetch_one(&mut *db)
            .await
            .map_err(crate::error::db)?;
    if !exists {
        return Ok(Plan::default());
    }
    let value: Option<Value> = sqlx::query_scalar(
        "SELECT scope->'source_extensions' FROM task_workspace_offer_fences WHERE attempt_id=$1",
    )
    .bind(attempt)
    .fetch_optional(db)
    .await
    .map_err(crate::error::db)?
    .flatten();
    value
        .map(serde_json::from_value)
        .transpose()
        .map_err(|_| stale())
        .map(Option::unwrap_or_default)
}
fn selected_environment<'a>(
    harnesses: &'a [aq_selection::InstalledHarness],
    selected: &aq_session_protocol::HarnessSettings,
) -> Option<&'a aq_selection::InstalledHarness> {
    harnesses.iter().find(|h| {
        h.harness == selected.harness.as_str()
            && h.cli_version == selected.cli_version.as_str()
            && h.adapter == selected.adapter
            && h.environment == selected.environment
    })
}
/// Recheck the current boot, qualified runtime and live environment inventory.
/// Missing/stale capability evidence refuses the entire supplemental grant.
pub(crate) async fn fence_locked(
    state: &AppState,
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    attempt: Uuid,
    node: Uuid,
) -> Result<Plan, AppError> {
    let plan = stored(tx, attempt).await?;
    if !plan.needs_fence() {
        return Ok(plan);
    }
    let row = sqlx::query("SELECT n.state->'identity'->>'boot_id' AS boot, n.state->'native' AS native, l.launch_manifest->'harness' AS harness, l.execution_spec->'source' AS source FROM execution_nodes n JOIN execution_attempts a ON a.node_id=n.node_id JOIN profiled_launches l USING(attempt_id) WHERE a.attempt_id=$1 AND a.node_id=$2 FOR SHARE OF n,a,l")
        .bind(attempt).bind(node).fetch_optional(&mut **tx).await.map_err(crate::error::db)?.ok_or_else(unauthorized)?;
    let boot: String = row.try_get("boot").map_err(crate::error::db)?;
    let boot = Uuid::parse_str(&boot).map_err(|_| stale())?;
    let runtime =
        super::super::super::registration::current_runtime_locked(state, tx, node, boot).await?;
    let admitted =
        super::super::super::registration::admitted_runtime_locked(tx, node, boot).await?;
    plan.require(&admitted.request.capabilities)?;
    let config = state
        .config
        .profiled_execution
        .as_ref()
        .ok_or_else(unavailable)?;
    let qualified = config
        .qualified_runtimes
        .iter()
        .find(|q| q.runtime == runtime.runtime && q.qualification == runtime.qualification)
        .ok_or_else(stale)?;
    plan.require(&qualified.capabilities)?;
    let source: Value = row.try_get("source").map_err(crate::error::db)?;
    let grant = aq_delivery::git_grant::live(&mut **tx, attempt, node)
        .await
        .map_err(|_| unavailable())?;
    // A merge guard is refused before launch by `verify_launch`.
    if plan.merge_v1.is_none() && grant.as_ref().is_some_and(|g| g.update_from_main) {
        return Err(AppError::WorkspaceSource(
            "The workspace source must be replanned for the merged return before this assignment can launch.".into(),
        ));
    }
    let primary_repository: Uuid =
        serde_json::from_value(source["repository_id"].clone()).map_err(|_| stale())?;
    let primary_head = match &grant {
        Some(grant) if grant.repository_id == primary_repository => {
            grant.lease.as_deref().unwrap_or(&grant.base)
        }
        None => source["resolved_object"]["hex"]
            .as_str()
            .ok_or_else(stale)?,
        _ => return Err(stale()),
    };
    if let Some(lfs) = &plan.primary_lfs_v1
        && (primary_repository != lfs.repository_id
            || primary_head != lfs.checkout_head
            || source["repository_binding_generation"] != lfs.binding_generation)
    {
        return Err(stale());
    }
    if let Some(returned) = &plan.returned
        && (primary_repository != returned.repository_id
            || source["repository_binding_generation"] != returned.binding_generation
            || grant.as_ref().is_none_or(|g| {
                g.task_ref != returned.task_ref
                    || g.update_from_main
                    || g.lease.as_deref() != Some(&returned.checkout_head)
            }))
    {
        return Err(stale());
    }
    let selected: aq_session_protocol::HarnessSettings =
        serde_json::from_value(row.try_get("harness").map_err(crate::error::db)?)
            .map_err(|_| stale())?;
    let inventory: Value = sqlx::query_scalar(
        "SELECT snapshot FROM intelligence_node_snapshots WHERE node_id=$1 FOR SHARE",
    )
    .bind(node)
    .fetch_one(&mut **tx)
    .await
    .map_err(crate::error::db)?;
    let snapshot: aq_selection::CapabilitySnapshot =
        serde_json::from_value(inventory).map_err(|_| stale())?;
    let now = (state.clock)().timestamp_millis().max(0) as u64;
    if snapshot.target
        != (aq_selection::ExecutionTarget::Worker {
            node_id: node,
            boot_id: boot,
        })
        || snapshot.observed_at_ms > now
        || snapshot.expires_at_ms <= now
    {
        return Err(stale());
    }
    let harness = selected_environment(&snapshot.harnesses, &selected).ok_or_else(stale)?;
    plan.require(&harness.capabilities)?;
    let loaded = state.intelligence().ok_or_else(unavailable)?;
    let qualified =
        super::super::super::definitions::qualified(state, tx, &loaded.config.qualified_harnesses)
            .await?;
    let admitted_harness = qualified
        .iter()
        .find(|h| {
            h.harness == harness.harness
                && h.cli_version == harness.cli_version
                && h.adapter == harness.adapter
                && h.environment == harness.environment
                && h.qualification == harness.qualification
        })
        .ok_or_else(stale)?;
    plan.require(&admitted_harness.capabilities)?;
    // Every child must still be an approved member with its original permission
    // and exact pin. The surrounding scope fence checks revision and binding.
    let a = attempt_locked(tx, attempt, node)
        .await
        .map_err(crate::error::db)?
        .ok_or_else(unauthorized)?;
    let binding_current: bool = sqlx::query_scalar("SELECT revision=$2 AND binding->>'enabled'='true' AND binding->>'repository_id'=$3 AND binding->>'repository_binding_generation'=$4 FROM project_execution_bindings WHERE project_id=$1 FOR SHARE")
        .bind(a.home_project_id).bind(source["project_revision"].as_i64().ok_or_else(stale)?)
        .bind(primary_repository.to_string()).bind(source["repository_binding_generation"].as_u64().ok_or_else(stale)?.to_string())
        .fetch_one(&mut **tx).await.map_err(crate::error::db)?;
    if !binding_current {
        return Err(stale());
    }
    let sources = checked_scope(tx, attempt, &a).await?.0;
    let enrolled = frozen_locked(tx, attempt).await.map_err(crate::error::db)?;
    for (project, ext) in &plan.siblings {
        let s = sources
            .iter()
            .find(|s| s.target_project_id == *project)
            .ok_or_else(stale)?;
        let head = if let Some(frozen) = enrolled
            .iter()
            .find(|g| g.source.target_project_id == *project)
        {
            if frozen.source != *s {
                return Err(stale());
            }
            frozen.checkout_head.clone()
        } else {
            source_head(&mut **tx, s, a.generation).await?
        };
        if let Some(link) = &ext.submodule_v1 {
            let generation = source["repository_binding_generation"]
                .as_u64()
                .ok_or_else(stale)?;
            let transition = plan.pin_update.as_ref().filter(|p| p.targets(link));
            let mount = transition.map_or(link.gitlink_oid.as_str(), |p| {
                p.payload.delivered_oid.as_str()
            });
            if head != mount || s.access != "read" {
                return Err(stale());
            }
            if let Some(p) = transition {
                let exact = p.child_project_id == *project
                    && p.payload.old_oid == link.gitlink_oid
                    && p.payload.modules_blob_oid == link.modules_blob_oid
                    && p.payload.parent_commit == primary_head
                    && p.payload.parent_commit == link.parent_commit
                    && p.payload.child_repository_id == s.repository_id
                    && p.payload.child_binding_generation == s.binding_generation as u64
                    && p.parent_binding_generation == generation
                    && p.payload.validate();
                // The request, authorization and receipt are still exactly
                // the ones sealed; a withdrawn or changed one never mounts C.
                if !exact
                    || !super::submodules::pin_update::current_locked(
                        tx,
                        a.task_id,
                        p,
                        primary_head,
                    )
                    .await
                    .map_err(crate::error::db)?
                {
                    return Err(stale());
                }
            }
            let parent = custody::Parent {
                project: a.home_project_id,
                task: a.task_id,
                repository: Repository {
                    id: a.home_repository,
                    generation,
                },
                commit: primary_head,
            };
            let role = transition.map_or(custody::Role::Gitlink, |p| {
                custody::Role::Delivered(&p.payload.delivered_oid)
            });
            let pin = child_pin(tx, parent, s, link, role).await?;
            if plan.child_exports.get(project) != Some(&pin.export_id) {
                return Err(stale());
            }
        }
        if let Some(lfs) = &ext.lfs_v1
            && (lfs.repository_id != s.repository_id
                || lfs.binding_generation != s.binding_generation as u64
                || lfs.checkout_head != head)
        {
            return Err(stale());
        }
    }
    // A sealed transition targets exactly one child of this plan.
    if let Some(p) = &plan.pin_update {
        let targeted = plan
            .siblings
            .iter()
            .filter(|(_, ext)| ext.submodule_v1.as_ref().is_some_and(|l| p.targets(l)))
            .count();
        if targeted != 1 || p.payload.parent_repository_id != primary_repository {
            return Err(stale());
        }
    }
    Ok(plan)
}
/// Manifest verification is required before issuing or renewing authority as
/// well as before returning transfer bytes. Receipts keep descriptors only.
pub(crate) async fn verify_attempt(
    state: &AppState,
    attempt: Uuid,
    node: &crate::worker_api::AuthenticatedNode,
) -> Result<Plan, AppError> {
    let mut tx = state.store.pool.begin().await.map_err(crate::error::db)?;
    crate::worker_api::lock_current_node(&mut tx, node).await?;
    let plan = fence_locked(state, &mut tx, attempt, node.id()).await?;
    if !plan.needs_fence() {
        let legacy = returned::verify_legacy(state, &mut tx, attempt, node.id()).await?;
        tx.commit().await.map_err(crate::error::db)?;
        if let Some((grant, generation, target)) = legacy {
            returned::check_legacy(state, &grant, generation, &target).await?;
        }
        return Ok(plan);
    }
    let subject = attempt_locked(&mut tx, attempt, node.id())
        .await
        .map_err(crate::error::db)?
        .ok_or_else(unauthorized)?;
    tx.commit().await.map_err(crate::error::db)?;
    let verified = async {
        for (project, handle) in &plan.child_exports {
            let link = plan
                .siblings
                .get(project)
                .and_then(|ext| ext.submodule_v1.as_ref())
                .ok_or_else(stale)?;
            let proof = async {
                let pin = custody::load(&state.store.pool, *handle).await?;
                custody::verify(state, &pin).await
            }
            .await;
            proof.map_err(|_| AppError::WorkspaceSource(format!(
                "Child project {project} revision {}, path {:?}: aq-git could not verify the retained source receipt. Restore the exact child handle and bundle from source custody and recheck.",
                link.gitlink_oid, link.path
            )))?;
        }
        let bytes = plan.verify_objects(state).await?;
        if plan.source_bytes.is_some_and(|expected| bytes != expected) {
            return Err(stale());
        }
        if let Some(returned) = &plan.returned {
            returned.verify(state).await?;
        }
        Ok(())
    }
    .await;
    let mut tx = state.store.pool.begin().await.map_err(crate::error::db)?;
    crate::worker_api::lock_current_node(&mut tx, node).await?;
    if fence_locked(state, &mut tx, attempt, node.id()).await? != plan {
        return Err(stale());
    }
    if verified.is_ok() && crate::role_settings::tables(state) {
        sqlx::query("DELETE FROM task_offer_refusals WHERE task_id=$1 AND project_id=$2 AND refusal->>'code'='workspace_source_unavailable'")
            .bind(subject.task_id).bind(subject.home_project_id).execute(&mut *tx).await.map_err(crate::error::db)?;
    }
    tx.commit().await.map_err(crate::error::db)?;
    if let Err(AppError::WorkspaceSource(detail)) = &verified {
        crate::role_settings::offer_refused(
            state,
            subject.task_id,
            subject.home_project_id,
            &aq_role_settings::refusals::OfferRefusal::WorkspaceSourceUnavailable {
                detail: detail.clone(),
            },
        )
        .await;
    }
    verified.map(|()| plan)
}
/// Before a sandbox launches (initial grant, renewal, workspace grants): the
/// plan must describe the tree the node will actually run. A merge guard
/// means it cannot, so the stale grant never launches; the node keeps the
/// merged candidate on the task branch and the next assignment replans
/// from that exact commit through ordinary source preparation.
pub(crate) async fn verify_launch(
    state: &AppState,
    attempt: Uuid,
    node: &crate::worker_api::AuthenticatedNode,
) -> Result<(), AppError> {
    if verify_attempt(state, attempt, node)
        .await?
        .merge_v1
        .is_some()
    {
        return Err(AppError::Conflict(MERGE_REPLAN.into()));
    }
    Ok(())
}
pub(super) async fn transfer(
    State(state): State<AppState>,
    Path((attempt, repository, digest)): Path<(Uuid, Uuid, String)>,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    let node = crate::worker_api::authenticate_context(&state, &headers).await?;
    let plan = objects::current(&state, &node, attempt).await?;
    let descriptor = plan
        .manifests()
        .find(|l| l.repository_id == repository && l.manifest_sha256 == digest)
        .cloned()
        .ok_or_else(unauthorized)?;
    let (bytes, _) = plan.manifest(&state, &descriptor).await?;
    if objects::current(&state, &node, attempt).await? != plan {
        return Err(stale());
    }
    Ok((
        [
            ("content-type", "application/json"),
            ("cache-control", "no-store"),
        ],
        bytes,
    )
        .into_response())
}

impl Plan {
    pub(super) fn child_export(&self, child: Uuid) -> Result<Option<Uuid>, AppError> {
        match self
            .siblings
            .get(&child)
            .and_then(|ext| ext.submodule_v1.as_ref())
        {
            Some(_) => self
                .child_exports
                .get(&child)
                .copied()
                .map(Some)
                .ok_or_else(stale),
            None => Ok(None),
        }
    }

    /// Bind reads of `lfs` to `handle`. A grant can skip an export, so the
    /// revision's objects are made available in central custody first.
    async fn add_asset_scope(
        &mut self,
        state: &AppState,
        lfs: Lfs,
        handle: Uuid,
        upstream: registered::Upstream<'_>,
    ) -> Result<(), AppError> {
        let repo = Repository {
            id: lfs.repository_id,
            generation: lfs.binding_generation,
        };
        registered::prepare(
            state,
            registered::Custody {
                repo,
                head: &lfs.checkout_head,
                handle,
                operation: handle,
                upstream,
            },
        )
        .await?;
        let assets = registered::assets(state, repo, &lfs.checkout_head).await?;
        if assets.descriptor() != lfs {
            return Err(stale());
        }
        self.asset_scopes.insert(
            repo.id,
            AssetScope {
                handle,
                inventory_sha256: assets.inventory_digest,
            },
        );
        Ok(())
    }

    async fn manifest(&self, state: &AppState, lfs: &Lfs) -> Result<(Vec<u8>, Manifest), AppError> {
        if let Some(scope) = self.asset_scopes.get(&lfs.repository_id) {
            let repo = Repository {
                id: lfs.repository_id,
                generation: lfs.binding_generation,
            };
            let assets = registered::assets(state, repo, &lfs.checkout_head).await?;
            if assets.inventory_digest != scope.inventory_sha256 || assets.descriptor() != *lfs {
                return Err(stale());
            }
            return Ok((assets.bytes, assets.manifest));
        }
        manifest(state, lfs).await
    }
}

pub(super) async fn child_pin(
    tx: &mut PgConnection,
    parent: custody::Parent<'_>,
    s: &Source,
    link: &Submodule,
    role: custody::Role<'_>,
) -> Result<custody::Pin, AppError> {
    let declaration = super::submodules::authorized_declaration(tx, parent.project, s, link)
        .await
        .map_err(crate::error::db)?
        .ok_or_else(unauthorized)?;
    custody::retained_as(
        tx,
        parent,
        s.target_project_id,
        Repository {
            id: s.repository_id,
            generation: s.binding_generation as u64,
        },
        link,
        Some(&declaration),
        role,
    )
    .await
}

/// The gitlinks and `.gitmodules` blob of one commit, from the trusted
/// peer's inventory of its exact tree. `None` for legacy Git without an
/// inventory.
pub(crate) async fn links(
    state: &AppState,
    repo: Repository,
    commit: &str,
) -> Result<Option<super::submodules::pin_update::Links>, AppError> {
    let inspected = inspect(state, repo, commit).await?;
    Ok(
        inventory(&inspected, repo, commit)?.map(|i| super::submodules::pin_update::Links {
            gitlinks: i
                .submodules
                .into_iter()
                .map(|c| (c.link.path, c.link.gitlink_oid))
                .collect(),
            modules: i.modules_v1.map(|m| m.blob_oid),
        }),
    )
}

/// A checkpoint or result owns the children of its own committed tree. A
/// restore validates the saved associations and full receipts against that tree.
pub(crate) async fn checkpoint_children(
    state: &AppState,
    parent: custody::Parent<'_>,
    retain: bool,
) -> Result<Vec<Value>, AppError> {
    let recorded = custody::has_dependencies(state, parent).await?;
    if !recorded && !registered::available(state).await {
        return Ok(Vec::new());
    }
    let inspected = inspect(state, parent.repository, parent.commit).await?;
    let Some(inv) = inventory(&inspected, parent.repository, parent.commit)? else {
        return if recorded {
            Err(stale())
        } else {
            Ok(Vec::new())
        };
    };
    let facts = facts(parent.project, parent.repository.id, parent.commit, &inv);
    let claims = super::submodules::claims(&inspected["source_inventory_v1"]);
    let children = match super::submodules::resolve(state, &facts, &claims).await {
        Ok(children) => children,
        Err(Ok(blocked)) => return Err(refuse(state, parent.project, parent.task, &blocked).await),
        Err(Err(error)) => return Err(error),
    };
    let mut receipts = Vec::with_capacity(children.len());
    for child in children {
        let pin = if retain {
            custody::retain(
                state,
                parent,
                child.target_project_id,
                child.repository(),
                &child.link,
                &child.declaration_sha256,
            )
            .await
        } else {
            let mut db = state.store.pool.acquire().await.map_err(crate::error::db)?;
            custody::retained(
                &mut db,
                parent,
                child.target_project_id,
                child.repository(),
                &child.link,
                Some(&child.declaration_sha256),
            )
            .await
        }
        .map_err(|error| child.custody_refused(error))?;
        custody::verify(state, &pin)
            .await
            .map_err(|error| child.custody_refused(error))?;
        let child_inspection = inspect(state, child.repository(), pin.commit()).await?;
        if let Some(lfs) =
            inventory(&child_inspection, child.repository(), pin.commit())?.and_then(|i| i.lfs_v1)
        {
            let mut plan = Plan {
                primary_lfs_v1: Some(lfs.clone()),
                ..Default::default()
            };
            let upstream = registered::Upstream::Followed(child.target_project_id);
            plan.add_asset_scope(state, lfs, pin.export_id, upstream)
                .await?;
            plan.verify_objects(state).await?;
        }
        receipts.push(
            json!({"child_project_id":child.target_project_id,"submodule_v1":child.link,
            "repository_id":pin.repository().id,"binding_generation":pin.repository().generation,
            "receipt":pin.evidence()?}),
        );
    }
    Ok(receipts)
}

#[cfg(test)]
mod tests;
