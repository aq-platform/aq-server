//! Git submodules M7: map declared child paths to authorized registered
//! projects.
//!
//! The parent's exact commit supplies facts only: its gitlinks (mode 160000)
//! and its committed `.gitmodules` bytes, which the server parses itself after
//! checking their Git blob OID. An owner-configured mapping binds one literal
//! path and the reviewed declaration identity to a registered child project,
//! repository and binding generation. The child's binding must still grant
//! `workspace.share.read` (or `write`) to the parent project: that standing
//! authorization replaces per-attempt approval, so no question is created. A
//! declared URL or update command, task text or a worker request never
//! establishes access and never causes network activity.
use super::extensions::Submodule;
use super::*;
use aq_delivery::source_checks::{Repository, commit_matches, hex40};
use aq_role_settings::refusals::OfferRefusal;
use serde_json::{Value, json};
use sha1::Digest as _;

/// Bound on committed `.gitmodules` text carried in an inspection.
pub(crate) const MAX_MODULES_BYTES: usize = 16 * 1024;
/// The task workspace keeps at most this many sibling sources.
const MAX_CHILDREN: usize = MAX_WORKSPACES;

/// Why a direct child cannot be mounted. Each cause has its own owner and
/// corrective action.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Cause {
    /// No mapping binds the literal path to a registered project.
    Unregistered,
    /// The child binding no longer grants the parent read access, is
    /// disabled, or was rebound to another repository or generation.
    Unauthorized,
    /// The child repository does not hold the exact gitlink commit.
    RevisionUnavailable,
    /// Nesting, traversal, overlap, symlink escape, repetition or ambiguity.
    LayoutUnsupported,
    /// The declaration differs from the reviewed identity, or asks for an
    /// update command or mode AQ does not run.
    MetadataChanged,
    /// A pin update waits for its child task: the blocks dependency is
    /// missing or the child is not complete (M9).
    PinPending,
    /// The child is complete but no verified protected delivery receipt
    /// proves a commit in the approved child repository (M9).
    DeliveryUnverified,
    /// The parent no longer records the expected old pin (a stale request or
    /// conflicting main movement) (M9).
    PinConflict,
}
impl Cause {
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::Unregistered => "submodule_unregistered",
            Self::Unauthorized => "submodule_unauthorized",
            Self::RevisionUnavailable => "submodule_revision_unavailable",
            Self::LayoutUnsupported => "submodule_layout_unsupported",
            Self::MetadataChanged => "submodule_metadata_changed",
            Self::PinPending => "submodule_pin_pending",
            Self::DeliveryUnverified => "submodule_delivery_unverified",
            Self::PinConflict => "submodule_pin_conflict",
        }
    }
}

/// A recoverable refusal, returned before any partial checkout starts.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(crate) struct Blocked {
    pub cause: Cause,
    pub code: &'static str,
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub required_oid: Option<String>,
    /// The affected source: `project:<id>` or `repository:<id>@<commit>`.
    pub source: String,
    /// Who must act.
    pub service: &'static str,
    pub action: String,
}
impl Blocked {
    pub(crate) fn new(
        cause: Cause,
        path: &str,
        oid: Option<&str>,
        source: String,
        action: String,
    ) -> Box<Self> {
        let service = match cause {
            Cause::Unregistered | Cause::MetadataChanged | Cause::PinConflict => {
                "parent project owner"
            }
            Cause::Unauthorized => "child project owner",
            Cause::RevisionUnavailable => "aq-git child repository",
            Cause::LayoutUnsupported => "parent repository",
            Cause::PinPending => "child task",
            Cause::DeliveryUnverified => "child delivery",
        };
        Box::new(Self {
            cause,
            code: cause.code(),
            path: path.into(),
            required_oid: oid.map(str::to_owned),
            source,
            service,
            action,
        })
    }
    pub(crate) fn refusal(&self) -> OfferRefusal {
        OfferRefusal::SubmoduleSource {
            cause: self.code.into(),
            path: self.path.clone(),
            required_oid: self.required_oid.clone(),
            source: self.source.clone(),
            service: self.service.into(),
            action: self.action.clone(),
        }
    }
}

/// One `[submodule "name"]` section of the committed `.gitmodules`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(crate) struct Declaration {
    pub name: String,
    pub path: String,
    /// Every other key, lower-cased (`url`, `branch`, ...). Part of the
    /// reviewed identity; none of them is ever used as authority.
    pub keys: BTreeMap<String, String>,
}
impl Declaration {
    /// SHA-256 of the canonical declaration: the identity an owner reviews.
    pub(crate) fn identity(&self) -> String {
        let canonical = serde_json::to_vec(&json!({
            "name": self.name, "path": self.path, "keys": self.keys,
        }))
        .expect("declaration encodes");
        aq_admission::Digest::of(&canonical).as_str().to_owned()
    }
}

/// Git's blob object ID of `bytes`.
pub(crate) fn blob_oid(bytes: &[u8]) -> String {
    let mut hash = sha1::Sha1::new();
    hash.update(format!("blob {}\0", bytes.len()).as_bytes());
    hash.update(bytes);
    hash.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// A literal relative path without traversal, `.git` components or escapes.
pub(crate) fn safe_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 4096
        && !path.starts_with('/')
        && !path.contains(['\\', '\0', '\n', '\r', '"'])
        && path
            .split('/')
            .all(|s| !s.is_empty() && s != "." && s != ".." && !s.eq_ignore_ascii_case(".git"))
}

fn within(inner: &str, outer: &str) -> bool {
    inner == outer
        || inner
            .strip_prefix(outer)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// Parse the subset of Git config syntax `.gitmodules` uses. Anything AQ
/// cannot interpret exactly (escapes, includes, other sections, boolean
/// keys, inline comments) refuses rather than being guessed at.
pub(crate) fn parse(text: &str) -> Result<Vec<Declaration>, String> {
    if text.len() > MAX_MODULES_BYTES {
        return Err(".gitmodules is larger than AQ accepts".into());
    }
    let mut sections: Vec<(String, BTreeMap<String, String>)> = Vec::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(header) = line.strip_prefix('[') {
            let name = header
                .strip_suffix(']')
                .and_then(|h| h.strip_prefix("submodule"))
                .filter(|h| h.starts_with([' ', '\t']))
                .map(str::trim)
                .and_then(|h| h.strip_prefix('"')?.strip_suffix('"'))
                .filter(|n| {
                    !n.is_empty()
                        && n.len() <= 1024
                        && !n.contains(['"', '\\'])
                        && !n.contains(char::is_control)
                })
                .ok_or_else(|| format!("unsupported .gitmodules section `{line}`"))?;
            if sections.iter().any(|(n, _)| n == name) {
                return Err(format!("submodule `{name}` is declared twice"));
            }
            sections.push((name.to_owned(), BTreeMap::new()));
            continue;
        }
        let (_, keys) = sections
            .last_mut()
            .ok_or("a .gitmodules key is outside any submodule section")?;
        let (key, value) = line
            .split_once('=')
            .ok_or_else(|| format!("unsupported .gitmodules line `{line}`"))?;
        let key = key.trim().to_ascii_lowercase();
        let value = value.trim();
        let value = match value.strip_prefix('"').and_then(|v| v.strip_suffix('"')) {
            Some(quoted) if !quoted.contains(['"', '\\']) => quoted,
            None if !value.contains(['"', '\\', '#', ';']) => value,
            _ => return Err(format!("unsupported .gitmodules value for `{key}`")),
        };
        let valid_key = key.len() <= 64
            && key.starts_with(|c: char| c.is_ascii_alphabetic())
            && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
        if !valid_key || value.contains(char::is_control) {
            return Err(format!("unsupported .gitmodules key `{key}`"));
        }
        if keys.insert(key.clone(), value.to_owned()).is_some() {
            return Err(format!("`{key}` is set twice in one submodule section"));
        }
    }
    sections
        .into_iter()
        .map(|(name, mut keys)| {
            let path = keys
                .remove("path")
                .ok_or_else(|| format!("submodule `{name}` declares no path"))?;
            Ok(Declaration { name, path, keys })
        })
        .collect()
}

/// The committed facts of one parent commit, as the trusted peer reports
/// them from its exact tree.
pub(crate) struct Facts<'a> {
    pub parent_project: Uuid,
    pub parent_repository: Uuid,
    pub parent_commit: &'a str,
    /// `(path, gitlink OID, .gitmodules blob OID)` for every mode-160000 entry.
    pub gitlinks: Vec<(&'a str, &'a str, &'a str)>,
    /// `(blob OID, text)` of the committed `.gitmodules`, if any.
    pub modules: Option<(&'a str, &'a str)>,
    /// Non-directory tree entries on a declared path or its ancestors.
    pub path_conflicts: &'a [String],
}

/// Check the parent commit's layout and return each declaration with its
/// exact gitlink, ordered by path. Only direct, distinct, non-overlapping
/// children with exactly one declaration each are accepted.
pub(crate) fn declared(facts: &Facts<'_>) -> Result<Vec<(Declaration, String)>, Box<Blocked>> {
    let parent = format!(
        "repository:{}@{}",
        facts.parent_repository, facts.parent_commit
    );
    let layout = |path: &str, oid: Option<&str>, action: String| {
        Blocked::new(Cause::LayoutUnsupported, path, oid, parent.clone(), action)
    };
    let declarations = match facts.modules {
        None if facts.gitlinks.is_empty() => return Ok(Vec::new()),
        None => {
            let (path, oid, _) = facts.gitlinks[0];
            return Err(layout(
                path,
                Some(oid),
                "Commit a .gitmodules declaration for every gitlink, or remove the gitlink.".into(),
            ));
        }
        Some((blob, text)) => {
            if blob_oid(text.as_bytes()) != blob
                || facts
                    .gitlinks
                    .iter()
                    .any(|(_, _, modules)| *modules != blob)
            {
                return Err(Blocked::new(
                    Cause::LayoutUnsupported,
                    ".gitmodules",
                    Some(blob),
                    parent.clone(),
                    "AQ-git reported .gitmodules bytes that do not match the commit; AQ rechecks the source."
                        .into(),
                ));
            }
            parse(text).map_err(|why| {
                layout(
                    ".gitmodules",
                    Some(blob),
                    format!("Rewrite .gitmodules in plain syntax: {why}."),
                )
            })?
        }
    };
    let mut paths = BTreeSet::new();
    for d in &declarations {
        if !safe_path(&d.path) || !paths.insert(d.path.as_str()) {
            return Err(layout(
                &d.path,
                None,
                "Declare each child once at a literal path inside the parent, without `..`, `.git` or absolute components."
                    .into(),
            ));
        }
        if d.keys.get("update").is_some_and(|mode| mode != "checkout") {
            return Err(Blocked::new(
                Cause::MetadataChanged,
                &d.path,
                None,
                parent.clone(),
                "Remove the submodule `update` setting: AQ checks out only the pinned gitlink and never runs update commands."
                    .into(),
            ));
        }
    }
    let mut links = BTreeMap::new();
    for (path, oid, _) in &facts.gitlinks {
        if !safe_path(path) || !hex40(oid) || links.insert(*path, *oid).is_some() {
            return Err(layout(
                path,
                Some(oid),
                "Record each child as one gitlink at a literal path.".into(),
            ));
        }
    }
    let all: Vec<&str> = paths.iter().chain(links.keys()).copied().collect();
    for a in &all {
        if let Some(b) = all.iter().find(|b| a != *b && within(b, a)) {
            return Err(layout(
                b,
                links.get(b).copied(),
                format!(
                    "Move `{b}` out of `{a}`: only direct, non-overlapping children are supported."
                ),
            ));
        }
        if let Some(conflict) = facts.path_conflicts.iter().find(|c| within(a, c)) {
            return Err(layout(
                a,
                links.get(a).copied(),
                format!(
                    "Replace the symlink or file at `{conflict}` with a directory; a child must stay inside the parent worktree."
                ),
            ));
        }
    }
    let mut out = Vec::with_capacity(declarations.len());
    for d in declarations {
        let Some(oid) = links.remove(d.path.as_str()) else {
            return Err(layout(
                &d.path,
                None,
                "Record a gitlink at the declared path, or remove the stale declaration.".into(),
            ));
        };
        out.push((d, oid.to_owned()));
    }
    if let Some((path, oid)) = links.into_iter().next() {
        return Err(layout(
            path,
            Some(oid),
            "Declare the gitlink in the committed .gitmodules, or remove it.".into(),
        ));
    }
    out.sort_by(|a, b| a.0.path.cmp(&b.0.path));
    if out.len() > MAX_CHILDREN {
        return Err(layout(
            &out[MAX_CHILDREN].0.path,
            None,
            format!("Use at most {MAX_CHILDREN} direct children."),
        ));
    }
    Ok(out)
}

/// One owner-configured mapping of a parent path.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(crate) struct Mapping {
    pub mapping_id: Uuid,
    pub parent_project_id: Uuid,
    pub path: String,
    pub declaration_sha256: String,
    pub child_project_id: Uuid,
    pub child_repository_id: Uuid,
    pub child_binding_generation: i64,
    pub configured_at_ms: i64,
}

impl FromRow<'_, PgRow> for Mapping {
    fn from_row(row: &PgRow) -> sqlx::Result<Self> {
        Ok(Self {
            mapping_id: row.try_get("mapping_id")?,
            parent_project_id: row.try_get("parent_project_id")?,
            path: row.try_get("path")?,
            declaration_sha256: row.try_get("declaration_sha256")?,
            child_project_id: row.try_get("child_project_id")?,
            child_repository_id: row.try_get("child_repository_id")?,
            child_binding_generation: row.try_get("child_binding_generation")?,
            configured_at_ms: row.try_get("configured_at_ms")?,
        })
    }
}

pub(crate) async fn mappings(db: &mut PgConnection, parent: Uuid) -> sqlx::Result<Vec<Mapping>> {
    let exists: bool =
        sqlx::query_scalar("SELECT to_regclass('project_submodule_mappings') IS NOT NULL")
            .fetch_one(&mut *db)
            .await?;
    if !exists {
        return Ok(Vec::new());
    }
    sqlx::query_as(
        "SELECT mapping_id,parent_project_id,path,declaration_sha256,child_project_id,
                child_repository_id,child_binding_generation,configured_at_ms
         FROM project_submodule_mappings WHERE parent_project_id=$1 ORDER BY path",
    )
    .bind(parent)
    .fetch_all(db)
    .await
}

/// The standing share predicate on a child binding `b` for parent `$parent`.
pub(crate) const SHARED: &str = "(b.binding->'ceilings'->'permissions' @> jsonb_build_array(jsonb_build_object('operation','workspace.share.read','scope_reference','project:'||PARENT::text))
  OR b.binding->'ceilings'->'permissions' @> jsonb_build_array(jsonb_build_object('operation','workspace.share.write','scope_reference','project:'||PARENT::text)))";

/// The current authority of one mapped child binding.
#[derive(Debug)]
struct Authority {
    revision: i64,
    enabled: bool,
    repository_id: Option<String>,
    generation: Option<String>,
    shared: bool,
}

impl FromRow<'_, PgRow> for Authority {
    fn from_row(row: &PgRow) -> sqlx::Result<Self> {
        Ok(Self {
            revision: row.try_get("revision")?,
            enabled: row.try_get::<Option<bool>, _>("enabled")?.unwrap_or(false),
            repository_id: row.try_get("repository_id")?,
            generation: row.try_get("generation")?,
            shared: row.try_get::<Option<bool>, _>("shared")?.unwrap_or(false),
        })
    }
}

async fn authority(
    db: &mut PgConnection,
    parent: Uuid,
    child: Uuid,
) -> sqlx::Result<Option<Authority>> {
    sqlx::query_as(&format!(
        "SELECT b.revision, b.binding->>'enabled'='true' AS enabled,
                b.binding->>'repository_id' AS repository_id,
                b.binding->>'repository_binding_generation' AS generation,
                {} AS shared
         FROM project_execution_bindings b WHERE b.project_id=$1",
        SHARED.replace("PARENT", "$2")
    ))
    .bind(child)
    .bind(parent)
    .fetch_optional(db)
    .await
}

/// A child resolved through its mapping and current standing authority.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Child {
    pub mapping_id: Uuid,
    pub target_project_id: Uuid,
    pub project_revision: i64,
    pub repository_id: Uuid,
    pub binding_generation: i64,
    pub declaration_sha256: String,
    pub link: Submodule,
    /// The authorized delivered commit C mounted while the parent still
    /// records the old pin (M9 pin update); otherwise the gitlink is mounted.
    pub delivered: Option<String>,
}

impl Child {
    /// The child commit this task source is checked out at.
    pub(crate) fn mount(&self) -> &str {
        self.delivered.as_deref().unwrap_or(&self.link.gitlink_oid)
    }

    pub(crate) fn repository(&self) -> Repository {
        Repository {
            id: self.repository_id,
            generation: self.binding_generation as u64,
        }
    }

    /// Keep an exact source refusal (for example a Git LFS cause) and
    /// report any other custody failure as unavailable child custody.
    pub(crate) fn custody_refused(&self, error: AppError) -> AppError {
        match error {
            AppError::WorkspaceSource(_) => error,
            _ => self.retention_unavailable(),
        }
    }
    pub(crate) fn retention_unavailable(&self) -> AppError {
        AppError::WorkspaceSource(format!(
            "Repository {} revision {}, path {:?}: aq-git could not verify exact child source custody. Restore the retained child revision and its assets in the registered child repository and recheck.",
            self.repository_id, self.link.gitlink_oid, self.link.path
        ))
    }
}

/// Resolve one declared path to its registered child. `claimed` is the
/// peer's optional statement of the child repository, which must agree.
#[allow(clippy::too_many_arguments)]
async fn resolve_one(
    state: &AppState,
    db: &mut PgConnection,
    facts: &Facts<'_>,
    mappings: &[Mapping],
    declaration: &Declaration,
    gitlink: &str,
    modules_blob: &str,
    claimed: Option<(Option<Uuid>, Option<u64>)>,
) -> Result<Child, Box<Blocked>> {
    let path = declaration.path.as_str();
    let identity = declaration.identity();
    let parent = format!("project:{}", facts.parent_project);
    let Some(m) = mappings.iter().find(|m| m.path == path) else {
        return Err(Blocked::new(
            Cause::Unregistered,
            path,
            Some(gitlink),
            parent,
            format!(
                "Map `{path}` to a registered project: POST /api/projects/{}/submodules with declaration_sha256 {identity}.",
                facts.parent_project
            ),
        ));
    };
    if m.declaration_sha256 != identity {
        return Err(Blocked::new(
            Cause::MetadataChanged,
            path,
            Some(gitlink),
            parent,
            format!(
                "Review the changed .gitmodules declaration of `{path}` and update mapping {} to declaration_sha256 {identity}.",
                m.mapping_id
            ),
        ));
    }
    let child_source = format!("project:{}", m.child_project_id);
    let unauthorized = |why: &str| {
        Blocked::new(
            Cause::Unauthorized,
            path,
            Some(gitlink),
            child_source.clone(),
            format!(
                "{why} Grant workspace.share.read scoped to project:{} on project {}, or map `{path}` to the child's current repository binding.",
                facts.parent_project, m.child_project_id
            ),
        )
    };
    let current = authority(db, facts.parent_project, m.child_project_id)
        .await
        .map_err(|_| unauthorized("The child binding could not be read."))?
        .ok_or_else(|| unauthorized("The child project is no longer registered."))?;
    if !current.enabled {
        return Err(unauthorized("The child project is disabled."));
    }
    if current.repository_id != Some(m.child_repository_id.to_string())
        || current.generation != Some(m.child_binding_generation.to_string())
    {
        return Err(unauthorized(
            "The child project was rebound to another repository or generation.",
        ));
    }
    if !current.shared {
        return Err(unauthorized(
            "The child binding does not share read access with the parent.",
        ));
    }
    if m.child_repository_id == facts.parent_repository
        || claimed.is_some_and(|(repo, generation)| {
            repo.is_some_and(|r| r != m.child_repository_id)
                || generation.is_some_and(|g| g != m.child_binding_generation as u64)
        })
    {
        return Err(Blocked::new(
            Cause::LayoutUnsupported,
            path,
            Some(gitlink),
            child_source,
            "The parent repository names a different child for this path; map it to the repository the gitlink belongs to.".into(),
        ));
    }
    let repo = Repository {
        id: m.child_repository_id,
        generation: m.child_binding_generation as u64,
    };
    let reply = super::extensions::inspect(state, repo, gitlink).await;
    let unavailable = || {
        Blocked::new(
            Cause::RevisionUnavailable,
            path,
            Some(gitlink),
            format!("repository:{}", m.child_repository_id),
            format!(
                "Make commit {gitlink} available in the child repository (push it to a retained branch), or update the parent gitlink of `{path}`."
            ),
        )
    };
    let reply = reply.map_err(|_| unavailable())?;
    if !commit_matches(&reply, gitlink) {
        return Err(unavailable());
    }
    if reply["source_inventory_v1"]["submodules"]
        .as_array()
        .is_some_and(|s| !s.is_empty())
    {
        return Err(Blocked::new(
            Cause::LayoutUnsupported,
            path,
            Some(gitlink),
            format!("repository:{}@{gitlink}", m.child_repository_id),
            "The child has its own submodules: only direct children are supported. Flatten the nested child into a direct mapping of the parent.".into(),
        ));
    }
    Ok(Child {
        mapping_id: m.mapping_id,
        target_project_id: m.child_project_id,
        project_revision: current.revision,
        repository_id: m.child_repository_id,
        binding_generation: m.child_binding_generation,
        declaration_sha256: identity,
        link: Submodule {
            parent_repository_id: facts.parent_repository,
            parent_commit: facts.parent_commit.to_owned(),
            modules_blob_oid: modules_blob.to_owned(),
            path: path.to_owned(),
            gitlink_oid: gitlink.to_owned(),
        },
        delivered: None,
    })
}

/// A refusal the owner can act on, or an internal failure AQ retries.
pub(crate) type Refused = Result<Box<Blocked>, AppError>;
/// One declared child: its declaration, exact gitlink and resolution.
pub(crate) type Resolved = (Declaration, String, Result<Child, Box<Blocked>>);

/// Every declared child of the parent commit, each resolved independently.
/// The check route reports them all; preparation stops at the first refusal.
pub(crate) async fn resolve_each(
    state: &AppState,
    facts: &Facts<'_>,
    claims: &BTreeMap<String, (Option<Uuid>, Option<u64>)>,
) -> Result<Vec<Resolved>, Refused> {
    let declared = declared(facts).map_err(Ok)?;
    if declared.is_empty() {
        return Ok(Vec::new());
    }
    let blob = facts.modules.map(|(b, _)| b).unwrap_or_default();
    let db_error = |e| Err(crate::error::db(e));
    let mut db = state.store.pool.acquire().await.map_err(db_error)?;
    let mapped = mappings(&mut db, facts.parent_project)
        .await
        .map_err(db_error)?;
    let mut out = Vec::with_capacity(declared.len());
    for (declaration, gitlink) in declared {
        let claimed = claims.get(&declaration.path).copied();
        let child = resolve_one(
            state,
            &mut db,
            facts,
            &mapped,
            &declaration,
            &gitlink,
            blob,
            claimed,
        )
        .await;
        out.push((declaration, gitlink, child));
    }
    Ok(out)
}

pub(crate) async fn resolve(
    state: &AppState,
    facts: &Facts<'_>,
    claims: &BTreeMap<String, (Option<Uuid>, Option<u64>)>,
) -> Result<Vec<Child>, Refused> {
    resolve_each(state, facts, claims)
        .await?
        .into_iter()
        .map(|(_, _, child)| child.map_err(Ok))
        .collect()
}

/// Derived (standing) child sources of one task: target -> mapping.
/// The mapping and, during an authorized pin update, the delivered commit.
type Derived = BTreeMap<Uuid, (Uuid, Option<String>)>;

async fn derived(db: &mut PgConnection, home: Uuid, task: Uuid) -> sqlx::Result<Derived> {
    // `delivered_oid` (M9) is read through the row's JSON so historical
    // fixture schemas without the column keep working.
    let rows: Vec<(Uuid, Uuid, Option<String>)> = sqlx::query_as(
        "SELECT s.target_project_id,s.mapping_id,to_jsonb(s)->>'delivered_oid'
         FROM task_workspace_submodule_sources s WHERE s.home_project_id=$1 AND s.task_id=$2",
    )
    .bind(home)
    .bind(task)
    .fetch_all(db)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(target, mapping, delivered)| (target, (mapping, delivered)))
        .collect())
}

/// What preparation found for the task's standing child sources.
pub(crate) enum Prepared {
    /// The approved scope already holds exactly these children.
    Current,
    /// Rows were added, refreshed or removed: the next poll replans from
    /// the changed scope through the ordinary source preparation.
    Changed,
}

/// Keep exactly one approved read-only task source per mapped child, pinned
/// at the gitlink, unless the task already requested the child explicitly.
/// Standing rows of children the parent no longer declares are removed.
pub(crate) async fn prepare(
    state: &AppState,
    home: Uuid,
    task: Uuid,
    children: &[Child],
    sources: &[Source],
) -> Result<Prepared, Refused> {
    let db_error = |e| Err(crate::error::db(e));
    let mut tx = state.store.pool.begin().await.map_err(db_error)?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,0))")
        .bind(format!("workspace:{home}:{task}"))
        .execute(&mut *tx)
        .await
        .map_err(db_error)?;
    let standing = derived(&mut tx, home, task).await.map_err(db_error)?;
    let explicit: Vec<(Uuid, i64, Uuid, i64, String, String, String)> = sqlx::query_as(
        "SELECT target_project_id,project_revision,repository_id,binding_generation,commit_oid,access,state
         FROM task_workspace_sources WHERE home_project_id=$1 AND task_id=$2 FOR UPDATE",
    )
    .bind(home)
    .bind(task)
    .fetch_all(&mut *tx)
    .await
    .map_err(db_error)?;
    let mut changed = false;
    for child in children {
        let row = explicit.iter().find(|r| r.0 == child.target_project_id);
        if !standing.contains_key(&child.target_project_id) {
            // An explicit request keeps its reviewed access; it must already
            // pin exactly the gitlink commit of the parent.
            if let Some(row) = row {
                let exact = row.1 == child.project_revision
                    && row.2 == child.repository_id
                    && row.3 == child.binding_generation
                    && row.4 == child.link.gitlink_oid
                    && child.delivered.is_none()
                    && row.6 == "approved";
                if !exact {
                    return Err(Ok(Blocked::new(
                        Cause::LayoutUnsupported,
                        &child.link.path,
                        Some(&child.link.gitlink_oid),
                        format!("project:{}", child.target_project_id),
                        format!(
                            "Withdraw this task's explicit workspace request for project {}: the parent pins it at the gitlink, and its mapping provides read access.",
                            child.target_project_id
                        ),
                    )));
                }
                continue;
            }
            if explicit.iter().any(|r| r.2 == child.repository_id) {
                return Err(Ok(Blocked::new(
                    Cause::LayoutUnsupported,
                    &child.link.path,
                    Some(&child.link.gitlink_oid),
                    format!("repository:{}", child.repository_id),
                    "Another workspace project of this task aliases the child repository; withdraw it.".into(),
                )));
            }
        }
        let current = sources.iter().any(|s| {
            s.target_project_id == child.target_project_id
                && s.project_revision == child.project_revision
                && s.repository_id == child.repository_id
                && s.binding_generation == child.binding_generation
                && s.commit_oid == child.mount()
                && s.access == "read"
        }) && standing
            .get(&child.target_project_id)
            .is_some_and(|d| d.0 == child.mapping_id && d.1 == child.delivered);
        if current {
            // Only the parent commit moved; the pinned source is unchanged.
            sqlx::query("UPDATE task_workspace_submodule_sources SET parent_commit=$4 WHERE home_project_id=$1 AND task_id=$2 AND target_project_id=$3")
                .bind(home).bind(task).bind(child.target_project_id).bind(&child.link.parent_commit)
                .execute(&mut *tx).await.map_err(db_error)?;
            continue;
        }
        changed = true;
        sqlx::query(
            "INSERT INTO task_workspace_sources(home_project_id,task_id,target_project_id,project_revision,repository_id,binding_generation,commit_oid,access,state)
             VALUES($1,$2,$3,$4,$5,$6,$7,'read','approved')
             ON CONFLICT(home_project_id,task_id,target_project_id) DO UPDATE SET
               project_revision=EXCLUDED.project_revision,repository_id=EXCLUDED.repository_id,
               binding_generation=EXCLUDED.binding_generation,commit_oid=EXCLUDED.commit_oid,
               access='read',state='approved',requested_attempt_id=NULL,approved_by=NULL",
        )
        .bind(home)
        .bind(task)
        .bind(child.target_project_id)
        .bind(child.project_revision)
        .bind(child.repository_id)
        .bind(child.binding_generation)
        .bind(child.mount())
        .execute(&mut *tx)
        .await
        .map_err(db_error)?;
        let pins = pin_update::tables(state);
        let (columns, update) = if pins {
            (
                ",delivered_oid) VALUES($1,$2,$3,$4,$5,$6,$7)",
                ",delivered_oid=EXCLUDED.delivered_oid",
            )
        } else {
            (") VALUES($1,$2,$3,$4,$5,$6)", "")
        };
        let statement = format!(
            "INSERT INTO task_workspace_submodule_sources(home_project_id,task_id,target_project_id,mapping_id,parent_commit,gitlink_oid{columns}
             ON CONFLICT(home_project_id,task_id,target_project_id) DO UPDATE SET
               mapping_id=EXCLUDED.mapping_id,parent_commit=EXCLUDED.parent_commit,gitlink_oid=EXCLUDED.gitlink_oid{update}"
        );
        let mut insert = sqlx::query(&statement)
            .bind(home)
            .bind(task)
            .bind(child.target_project_id)
            .bind(child.mapping_id)
            .bind(&child.link.parent_commit)
            .bind(&child.link.gitlink_oid);
        if pins {
            insert = insert.bind(child.delivered.as_deref());
        }
        insert.execute(&mut *tx).await.map_err(db_error)?;
    }
    for target in standing.keys() {
        if !children.iter().any(|c| c.target_project_id == *target) {
            changed = true;
            remove(&mut tx, home, task, *target)
                .await
                .map_err(db_error)?;
        }
    }
    let total: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM task_workspace_sources WHERE home_project_id=$1 AND task_id=$2",
    )
    .bind(home)
    .bind(task)
    .fetch_one(&mut *tx)
    .await
    .map_err(db_error)?;
    if total as usize > MAX_WORKSPACES {
        return Err(Ok(Blocked::new(
            Cause::LayoutUnsupported,
            ".gitmodules",
            None,
            format!("project:{home}"),
            format!("Use at most {MAX_WORKSPACES} sibling and child sources in one task."),
        )));
    }
    tx.commit().await.map_err(db_error)?;
    if changed {
        aq_machine_control::skip_memo::forget(task);
        Ok(Prepared::Changed)
    } else {
        Ok(Prepared::Current)
    }
}

async fn remove(db: &mut PgConnection, home: Uuid, task: Uuid, target: Uuid) -> sqlx::Result<()> {
    sqlx::query(
        "DELETE FROM task_workspace_sources WHERE home_project_id=$1 AND task_id=$2 AND target_project_id=$3
           AND EXISTS(SELECT 1 FROM task_workspace_submodule_sources d WHERE d.home_project_id=$1 AND d.task_id=$2 AND d.target_project_id=$3)",
    )
    .bind(home)
    .bind(task)
    .bind(target)
    .execute(db)
    .await?;
    Ok(())
}

/// Drop standing child sources whose mapping, binding or share is no longer
/// current, so resume and the next assignment never reuse stale authority.
/// The ordinary source preparation derives them again from current state.
pub(crate) async fn prune(db: &mut PgConnection, home: Uuid, task: Uuid) -> sqlx::Result<u64> {
    let exists: bool =
        sqlx::query_scalar("SELECT to_regclass('task_workspace_submodule_sources') IS NOT NULL")
            .fetch_one(&mut *db)
            .await?;
    if !exists {
        return Ok(0);
    }
    let pins: bool = sqlx::query_scalar("SELECT to_regclass('submodule_pin_updates') IS NOT NULL")
        .fetch_one(&mut *db)
        .await?;
    let removed = sqlx::query(&format!(
        "DELETE FROM task_workspace_sources s
         WHERE s.home_project_id=$1 AND s.task_id=$2
           AND EXISTS(SELECT 1 FROM task_workspace_submodule_sources d
                      WHERE (d.home_project_id,d.task_id,d.target_project_id)=(s.home_project_id,s.task_id,s.target_project_id))
           AND NOT EXISTS(SELECT 1 FROM task_workspace_submodule_sources d
               JOIN project_submodule_mappings m ON m.mapping_id=d.mapping_id
               JOIN project_execution_bindings b ON b.project_id=m.child_project_id
               WHERE (d.home_project_id,d.task_id,d.target_project_id)=(s.home_project_id,s.task_id,s.target_project_id)
                 AND m.parent_project_id=s.home_project_id AND m.child_project_id=s.target_project_id
                 AND m.child_repository_id=s.repository_id AND m.child_binding_generation=s.binding_generation
                 AND s.commit_oid=COALESCE(to_jsonb(d)->>'delivered_oid',d.gitlink_oid)
                 AND s.access='read' AND s.state='approved'
                 AND b.revision=s.project_revision AND b.binding->>'enabled'='true'
                 AND b.binding->>'repository_id'=s.repository_id::text
                 AND b.binding->>'repository_binding_generation'=s.binding_generation::text
                 AND {} AND {})",
        SHARED.replace("PARENT", "s.home_project_id"),
        if pins {
            // A delivered mount stays only while its pin update authorizes it.
            "(to_jsonb(d)->>'delivered_oid' IS NULL OR EXISTS(SELECT 1 FROM submodule_pin_updates u
               WHERE u.parent_task_id=d.task_id AND u.parent_project_id=d.home_project_id
                 AND u.path=m.path AND u.mapping_id=m.mapping_id AND u.old_oid=d.gitlink_oid
                 AND u.delivered_oid=to_jsonb(d)->>'delivered_oid'
                 AND u.child_repository_id=s.repository_id AND u.child_binding_generation=s.binding_generation))"
        } else {
            "to_jsonb(d)->>'delivered_oid' IS NULL"
        }
    ))
    .bind(home)
    .bind(task)
    .execute(db)
    .await?
    .rows_affected();
    if removed > 0 {
        aq_machine_control::skip_memo::forget(task);
    }
    Ok(removed)
}

/// Remove every standing task source derived from `mapping` (revocation or
/// replacement) before the mapping itself changes.
pub(crate) async fn revoke(db: &mut PgConnection, mapping: Uuid) -> sqlx::Result<Vec<Uuid>> {
    sqlx::query_scalar(
        "DELETE FROM task_workspace_sources s USING task_workspace_submodule_sources d
         WHERE d.mapping_id=$1
           AND (s.home_project_id,s.task_id,s.target_project_id)=(d.home_project_id,d.task_id,d.target_project_id)
         RETURNING s.task_id",
    )
    .bind(mapping)
    .fetch_all(db)
    .await
}

/// The peer's per-path statement of the child repository, if any.
pub(crate) fn claims(value: &Value) -> BTreeMap<String, (Option<Uuid>, Option<u64>)> {
    value["submodules"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| {
            let path = c["submodule_v1"]["path"].as_str()?.to_owned();
            let repo = c["repository_id"]
                .as_str()
                .and_then(|r| Uuid::parse_str(r).ok());
            Some((path, (repo, c["binding_generation"].as_u64())))
        })
        .collect()
}

/// Read current mapping and standing share even for an explicit workspace request.
pub(crate) async fn authorized_declaration(
    db: &mut PgConnection,
    parent: Uuid,
    source: &Source,
    link: &Submodule,
) -> sqlx::Result<Option<String>> {
    let statement = format!(
        "SELECT m.declaration_sha256 FROM project_submodule_mappings m
         JOIN project_execution_bindings b ON b.project_id=m.child_project_id
         WHERE m.parent_project_id=$1 AND m.child_project_id=$2 AND m.path=$3
           AND m.child_repository_id=$4 AND m.child_binding_generation=$5
           AND b.revision=$6 AND b.binding->>'enabled'='true'
           AND b.binding->>'repository_id'=$4::text
           AND b.binding->>'repository_binding_generation'=$5::text
           AND {} FOR SHARE OF m,b",
        SHARED.replace("PARENT", "$1")
    );
    sqlx::query_scalar(&statement)
        .bind(parent)
        .bind(source.target_project_id)
        .bind(&link.path)
        .bind(source.repository_id)
        .bind(source.binding_generation)
        .bind(source.project_revision)
        .fetch_optional(db)
        .await
}

pub(crate) mod pin_update;

#[cfg(test)]
mod tests;
