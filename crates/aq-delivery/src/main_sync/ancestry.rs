//! First-offer ancestry for the exact revision retained from the followed ref.
use super::{MainFollower, MainSync, Scope, limits};
use crate::{
    DeliveryError, OperationContext, Result,
    commands::GitTarget,
    protocol::{self, WireResult},
    source_checks::hex40,
};
use aq_role_settings::refusals::DeliveryAncestryWait as Wait;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    time::Duration,
};
use tokio::time::Instant;
use uuid::Uuid;

impl<F: Fn() -> u64> MainFollower<'_, F> {
    /// Select a retained head that includes every same-repository delivery from
    /// the task's completed direct Graph blockers. An inconclusive cached read
    /// can mean the merge object has yet to be fetched, so refresh in that case too.
    pub async fn dependent_current(
        &self,
        scope: &Scope,
        task: Uuid,
        context: &Value,
    ) -> std::result::Result<MainSync, Wait> {
        let required = OfferAncestry::load(self.pool, scope.into(), task, context).await?;
        self.dependent_on(scope, &required).await
    }

    /// As [`Self::dependent_current`], for an ancestry already loaded (for
    /// example from blockers listed by Graph when a bounded Context omitted some).
    pub async fn dependent_on(
        &self,
        scope: &Scope,
        required: &OfferAncestry,
    ) -> std::result::Result<MainSync, Wait> {
        let limits = limits(self.pool).await.map_err(sync_failed)?;
        if let Some(head) = self.cached(scope, &limits).await.map_err(sync_failed)?
            && required.check(self.socket, &head.head).await.is_ok()
        {
            return Ok(head);
        }
        required.retain_and_check(self, scope, &limits).await
    }
}

impl From<&Scope> for GitTarget {
    fn from(scope: &Scope) -> Self {
        Self {
            repository_id: scope.repository_id,
            binding_generation: scope.binding_generation,
        }
    }
}

/// Same-repository deliveries and pushed heads required by the task's Graph context.
/// Loading collects proof obligations; source selection must verify them against
/// its exact base with `dependent_on` or `verify_or_refresh` before admission.
pub struct OfferAncestry {
    repository: GitTarget,
    merges: Vec<(Uuid, String)>,
    unreceipted: Vec<(Uuid, String)>,
}

impl OfferAncestry {
    pub async fn load(
        pool: &PgPool,
        repository: GitTarget,
        task: Uuid,
        context: &Value,
    ) -> std::result::Result<Self, Wait> {
        Self::load_with_landing_check(pool, repository, task, context, true).await
    }

    pub async fn load_with_landing_check(
        pool: &PgPool,
        repository: GitTarget,
        task: Uuid,
        context: &Value,
        check_landing: bool,
    ) -> std::result::Result<Self, Wait> {
        let blockers = completed_blockers(task, context)?;
        Self::of_completed_with_landing_check(pool, repository, task, blockers, check_landing).await
    }

    /// The merges required by `blockers`, every one of them a completed direct
    /// blocker of `task`. A bounded Context that omitted relationships cannot
    /// list them; the caller then lists them from Graph's relationship pages,
    /// checked complete against Graph's blocker aggregate.
    pub async fn of_completed(
        pool: &PgPool,
        repository: GitTarget,
        task: Uuid,
        blockers: Vec<Uuid>,
    ) -> std::result::Result<Self, Wait> {
        Self::of_completed_with_landing_check(pool, repository, task, blockers, true).await
    }

    /// Even when a caller supplies a base directly, completed blockers and
    /// any recorded merge ancestry still apply.
    pub async fn of_completed_with_landing_check(
        pool: &PgPool,
        repository: GitTarget,
        task: Uuid,
        blockers: Vec<Uuid>,
        check_landing: bool,
    ) -> std::result::Result<Self, Wait> {
        // A completed Graph task can have been merged outside AQ, including
        // through supervisor task.complete. Keep its pushed head as a proof
        // obligation instead of requiring a manually recorded delivery receipt.
        let unreceipted = if check_landing
            && !blockers.is_empty()
            && limits(pool)
                .await
                .map_err(sync_failed)?
                .require_landed_results
        {
            unreceipted(pool, &blockers, &repository)
                .await
                .map_err(|error| {
                    tracing::warn!(%task, %error, "reading prerequisite delivery failed");
                    Wait::MergeEvidenceUnavailable
                })?
        } else {
            Vec::new()
        };
        let merges = if blockers.is_empty() {
            Vec::new()
        } else {
            // An ancestry proof requires its original head. A squash proof
            // relies on the merge SHA already in delivery_merge_evidence.
            sqlx::query_as(
                "SELECT DISTINCT task_id, merge_sha FROM ( \
                 SELECT task_id, merge_sha FROM delivery_merge_evidence \
                 WHERE task_id=ANY($1) AND target #>> '{git,repository_id}'=$2 \
                 UNION SELECT task_id, original_head FROM delivery_ancestry_receipts \
                 WHERE task_id=ANY($1) AND repository_id::text=$2 AND evidence->>'kind'=$4 \
                 UNION SELECT d.task_id,d.merge_sha FROM reviewed_revision_deliveries d \
                 JOIN profiled_auto_settlements s USING(report_id) \
                 WHERE d.task_id=ANY($1) AND d.repository_id::text=$2 AND d.binding_generation=$3 \
                   AND s.disposition='confirmed' AND s.evidence->>'reviewed_revision'=d.operation_id::text \
                 UNION SELECT d.task_id,d.delivered_head FROM independent_delivery_decisions d \
                 JOIN profiled_auto_settlements s USING(report_id,attempt_id) \
                 WHERE d.task_id=ANY($1) AND d.repository_id::text=$2 AND d.binding_generation=$3 \
                   AND s.disposition='confirmed' AND s.evidence->>'independent_delivery'=d.operation_id::text \
                 UNION SELECT a.task_id,d.original_head FROM profiled_delivery_landings d \
                 JOIN profiled_auto_settlements s USING(report_id,attempt_id) \
                 JOIN execution_attempts a USING(attempt_id) \
                 WHERE a.task_id=ANY($1) AND d.evidence#>>'{main_sync,repository_id}'=$2 \
                   AND (d.evidence#>>'{main_sync,binding_generation}')::bigint=$3 \
                   AND s.disposition='confirmed' \
                   AND s.evidence#>>'{delivery,landing,operation_id}'=d.operation_id::text) m \
                 ORDER BY task_id, merge_sha",
            )
            .bind(blockers)
            .bind(repository.repository_id.to_string())
            .bind(i64::try_from(repository.binding_generation).map_err(|_| Wait::MergeEvidenceUnavailable)?)
            .bind(crate::delivered_ancestry::KIND)
            .fetch_all(pool)
            .await
            .map_err(|error| {
                tracing::warn!(%task, %error, "reading prerequisite merge evidence failed");
                Wait::MergeEvidenceUnavailable
            })?
        };
        Ok(Self {
            repository,
            merges,
            unreceipted,
        })
    }

    /// Preserve the selected base when its ancestry is sufficient. A moving
    /// source can refresh after a failed proof. An immutable source can wait.
    pub async fn verify_or_refresh(
        &self,
        follower: &MainFollower<'_, impl Fn() -> u64>,
        base: &str,
        moving: Option<&Scope>,
    ) -> std::result::Result<Option<MainSync>, Wait> {
        match self.check(follower.socket, base).await {
            Ok(()) => Ok(None),
            Err(wait) => {
                let Some(scope) = moving else {
                    return Err(wait);
                };
                let limits = limits(follower.pool).await.map_err(sync_failed)?;
                self.retain_and_check(follower, scope, &limits)
                    .await
                    .map(Some)
            }
        }
    }

    async fn retain_and_check(
        &self,
        follower: &MainFollower<'_, impl Fn() -> u64>,
        scope: &Scope,
        limits: &super::DeliveryLimits,
    ) -> std::result::Result<MainSync, Wait> {
        if GitTarget::from(scope) != self.repository {
            return Err(Wait::MainSyncUnavailable);
        }
        let head = follower.refresh(scope, limits).await.map_err(sync_failed)?;
        self.check(follower.socket, &head.head).await?;
        Ok(head)
    }

    /// The first completed blocker still needing a Git proof of delivery.
    pub fn pending_delivery(&self) -> Option<Wait> {
        self.unreceipted
            .first()
            .map(|(prerequisite, _)| Wait::PrerequisiteNotDelivered {
                prerequisite: *prerequisite,
            })
    }

    /// Reconcile old receipt-based waits using the same exact-base ancestry
    /// proof as admission. Failure keeps the prerequisite-specific wait.
    async fn check_unreceipted(&self, socket: &Path, base: &str) -> std::result::Result<(), Wait> {
        check(socket, &self.repository, base, &self.unreceipted)
            .await
            .map_err(|wait| match wait {
                Wait::MergeMissingFromBase { prerequisite, .. }
                | Wait::AncestryUnavailable { prerequisite, .. } => {
                    Wait::PrerequisiteNotDelivered { prerequisite }
                }
                other => other,
            })
    }

    async fn check(&self, socket: &Path, base: &str) -> std::result::Result<(), Wait> {
        self.check_unreceipted(socket, base).await?;
        check(socket, &self.repository, base, &self.merges).await
    }
}

/// Heads of `blockers` that pushed a result for `repository` (spec 0016
/// section 5.2) with no recorded merge into that repository. Use the latest
/// changed pushed result; older attempts may be superseded by a rebased PR.
/// A blocker without a pushed result, or one that only published its base with no earlier
/// changes on the leased branch, has no code to land. A delivery recorded
/// from observed ancestry (`delivery_ancestry_receipts`) has landed.
async fn unreceipted(
    pool: &PgPool,
    blockers: &[Uuid],
    repository: &GitTarget,
) -> sqlx::Result<Vec<(Uuid, String)>> {
    sqlx::query_as(
        "SELECT DISTINCT ON (a.task_id) a.task_id,p.head FROM delivery_pushed_results p \
         JOIN execution_attempts a ON a.attempt_id=p.attempt_id \
         JOIN delivery_git_grants g ON g.attempt_id=p.attempt_id \
         WHERE a.task_id=ANY($1) AND g.repository_id=$2 AND p.head IS NOT NULL \
           AND (p.head<>g.base OR (g.lease IS NOT NULL AND g.lease<>g.base)) \
           AND NOT EXISTS (SELECT 1 FROM delivery_merge_evidence m WHERE m.task_id=a.task_id \
                           AND m.target #>> '{git,repository_id}'=$3) \
           AND NOT EXISTS (SELECT 1 FROM delivery_ancestry_receipts d WHERE d.task_id=a.task_id \
                           AND d.repository_id=$2) \
           AND NOT EXISTS (SELECT 1 FROM reviewed_revision_deliveries d \
                           JOIN profiled_auto_settlements s USING(report_id) \
                           WHERE d.task_id=a.task_id AND d.repository_id=$2 AND d.binding_generation=$4 \
                           AND s.disposition='confirmed' AND s.evidence->>'reviewed_revision'=d.operation_id::text) \
           AND NOT EXISTS (SELECT 1 FROM independent_delivery_decisions d \
                           JOIN profiled_auto_settlements s USING(report_id,attempt_id) \
                           WHERE d.task_id=a.task_id AND d.repository_id=$2 AND d.binding_generation=$4 \
                           AND s.disposition='confirmed' AND s.evidence->>'independent_delivery'=d.operation_id::text) \
         ORDER BY a.task_id,p.created_at DESC,p.report_id DESC",
    )
    .bind(blockers)
    .bind(repository.repository_id)
    .bind(repository.repository_id.to_string())
    .bind(i64::try_from(repository.binding_generation).unwrap_or_default())
    .fetch_all(pool)
    .await
}

fn sync_failed(error: DeliveryError) -> Wait {
    Wait::MainSyncFailed {
        failure: super::source_failure(&error),
    }
}

fn completed_blockers(task: Uuid, context: &Value) -> std::result::Result<Vec<Uuid>, Wait> {
    if context["truncated"] != false {
        return Err(Wait::GraphContextIncomplete);
    }
    let nodes: BTreeMap<_, _> = context["nodes"]
        .as_array()
        .ok_or(Wait::GraphContextIncomplete)?
        .iter()
        .filter_map(|node| node["id"].as_str().map(|id| (id, node)))
        .collect();
    let target = task.to_string();
    let edges = context["edges"]
        .as_array()
        .ok_or(Wait::GraphContextIncomplete)?;
    let mut blockers = BTreeSet::new();
    for edge in edges.iter().filter(|edge| {
        edge["edge_type"] == "blocks" && edge["deleted"] == false && edge["target"] == target
    }) {
        let source = edge["source"]
            .as_str()
            .ok_or(Wait::GraphContextIncomplete)?;
        let node = nodes.get(source).ok_or(Wait::GraphContextIncomplete)?;
        let prerequisite = Uuid::parse_str(source).map_err(|_| Wait::GraphContextIncomplete)?;
        if !completed_task(node) {
            return Err(Wait::PrerequisiteIncomplete { prerequisite });
        }
        blockers.insert(prerequisite);
    }
    Ok(blockers.into_iter().collect())
}

fn completed_task(node: &Value) -> bool {
    node["kind"] == "task" && node["task_state"] == "completed" && node["deleted"] == false
}

async fn check(
    socket: &Path,
    repository: &GitTarget,
    base: &str,
    merges: &[(Uuid, String)],
) -> std::result::Result<(), Wait> {
    let deadline = Instant::now() + Duration::from_secs(5);
    for (prerequisite, sha) in merges {
        let result = contains(
            socket,
            repository,
            AncestryPair {
                ancestor: sha,
                descendant: base,
            },
            deadline.saturating_duration_since(Instant::now()),
        )
        .await;
        let prerequisite = *prerequisite;
        match result {
            Ok(true) => {}
            Ok(false) => {
                return Err(Wait::MergeMissingFromBase {
                    prerequisite,
                    merge_sha: sha.clone(),
                    base: base.into(),
                });
            }
            Err(_) => {
                return Err(Wait::AncestryUnavailable {
                    prerequisite,
                    merge_sha: sha.clone(),
                    base: base.into(),
                });
            }
        }
    }
    Ok(())
}

#[derive(Deserialize)]
struct Ancestry {
    contains: bool,
    semantics: String,
}
impl WireResult for Ancestry {
    fn validate(&self, _: &OperationContext, _: &str, _: &Value) -> bool {
        self.semantics == "strict_commit_ancestry_v1"
    }
}

/// Whether `ancestor` is `descendant` or one of its ancestors in the bound
/// repository (aq-git's `contains`, `git merge-base --is-ancestor`). A read.
pub async fn commit_contains(
    socket: &Path,
    repository: &GitTarget,
    ancestor: &str,
    descendant: &str,
) -> Result<bool> {
    if !hex40(descendant) {
        return Err(DeliveryError::Protocol);
    }
    let pair = AncestryPair {
        ancestor,
        descendant,
    };
    contains(socket, repository, pair, Duration::from_secs(5)).await
}

struct AncestryPair<'a> {
    ancestor: &'a str,
    descendant: &'a str,
}

async fn contains(
    socket: &Path,
    repository: &GitTarget,
    pair: AncestryPair<'_>,
    wait: Duration,
) -> Result<bool> {
    if !hex40(pair.ancestor) || wait.as_millis() == 0 {
        return Err(DeliveryError::Protocol);
    }
    let context = OperationContext {
        operation_id: Uuid::new_v4(),
        repository_id: repository.repository_id,
        binding_generation: repository.binding_generation,
    };
    let params = json!({
        "ancestor": {"algorithm": "sha1", "hex": pair.ancestor},
        "descendant": {"algorithm": "sha1", "hex": pair.descendant},
    });
    // The v1 aq-git repository ancestry operation is spelled "contains".
    let mut request = serde_json::to_vec(&json!({
        "protocol_version": 1, "request_id": context.operation_id, "operation": "contains",
        "repository_id": repository.repository_id, "expected_binding_generation": repository.binding_generation,
        "params": params, "deadline_ms": wait.as_millis(),
    }))?;
    request.push(b'\n');
    let raw = protocol::exchange_within(socket, &request, wait).await?;
    protocol::decode::<Ancestry>(raw, &context, "contains", &params)?
        .outcome
        .map(|ancestry| ancestry.contains)
        .map_err(|_| DeliveryError::Transport)
}

#[cfg(test)]
mod tests;
