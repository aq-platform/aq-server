//! Review delivery on protected main after a corrected revision, alternate-branch integration,
//! or a fast-forward with overlapping edits.
use crate::{
    ChecksState, DeliveryError, PullRequestState, Result, alternate_integration,
    commands::{Delivery, DeliveryTarget},
    delivered_ancestry::{self, Survival},
    diff_patch::{Patch, PatchError},
    external_merge::{self, Lineage, Verdict},
    github::{GitHubApp, ProtectedChecks},
    host_ci::VerifiedReceipt,
    retained_publication::Identity,
};
use serde_json::{Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

pub struct Candidate {
    pub change: Patch,
    pub correction: Patch,
    pub evidence: Value,
}

fn invalid(reason: &'static str) -> DeliveryError {
    DeliveryError::InvalidInput(reason)
}

fn patch_error(error: PatchError) -> DeliveryError {
    match error {
        PatchError::Unavailable => DeliveryError::Transport,
        _ => invalid("exact patch evidence is unavailable"),
    }
}

/// Required checks from branch protection or a verified host watcher receipt.
pub enum OverlapChecks<'a> {
    Protected(&'a GitHubApp, &'a DeliveryTarget),
    HostCi(&'a VerifiedReceipt),
}

/// Observe fast-forward delivery with later overlapping edits. The exact
/// original and later patches are inputs to the review, not proof of delivery.
pub async fn observe_overlap(
    checks: OverlapChecks<'_>,
    identity: &Identity,
    base: &str,
    main: &str,
    lineage: &dyn Lineage,
) -> Result<Candidate> {
    let head = &identity.head;
    if head == main || !lineage.contains(head, main).await? || !lineage.contains(base, head).await?
    {
        return Err(invalid(
            "synced main must descend from the exact original head and base",
        ));
    }
    let original = lineage.patch(base, head).await.map_err(patch_error)?;
    let later = lineage.patch(head, main).await.map_err(patch_error)?;
    let paths =
        delivered_ancestry::reviewable_overlaps(&original.bytes, &later.bytes).map_err(invalid)?;
    let (required_checks, host_receipt) = match checks {
        OverlapChecks::Protected(forge, target) => {
            (protected_checks(forge, target, main).await?, None)
        }
        OverlapChecks::HostCi(receipt) => {
            if !receipt.matches(identity, main) {
                return Err(invalid(
                    "host CI receipt does not match the reviewed revision",
                ));
            }
            (vec![receipt.suite().to_owned()], Some(json!(receipt)))
        }
    };
    let mut evidence = json!({
        "kind":"fast_forward_overlap","source_base":base,"original_head":head,"main_head":main,
        "merge_sha":main,"original_patch_sha256":original.sha256,"later_patch_sha256":later.sha256,
        "overlaps":paths,"required_checks":required_checks,"main_ci":"passed"
    });
    if let Some(receipt) = host_receipt {
        evidence["host_ci_receipt"] = receipt;
    }
    Ok(Candidate {
        change: original,
        correction: later,
        evidence,
    })
}

pub async fn protected_checks(
    forge: &GitHubApp,
    target: &DeliveryTarget,
    main: &str,
) -> Result<Vec<String>> {
    match forge
        .protected_checks(&target.github, &target.default_branch, main)
        .await
        .map_err(|_| DeliveryError::Transport)?
    {
        ProtectedChecks::Passed(checks) => Ok(checks),
        ProtectedChecks::HeadMoved => Err(invalid("the protected branch head changed")),
        ProtectedChecks::Failed(_) => Err(invalid("required main CI failed")),
        ProtectedChecks::Pending | ProtectedChecks::NoRequiredChecks => {
            Err(invalid("required main CI is missing or pending"))
        }
        ProtectedChecks::Unprotected => Err(invalid("the default branch is unprotected")),
    }
}

/// Verify protection, distinct commits from the task base, survival on the
/// protected branch, and forge CI on both the amended PR and integrated main.
/// When the task PR is absent or cannot amend the retained attempt, verify an integration
/// of the exact retained commit through another branch instead: its
/// `reviewed` patch is then the original change and its `correction` patch
/// every later edit on synced main.
pub async fn observe(
    delivery: &Delivery,
    target: &DeliveryTarget,
    identity: &Identity,
    base: &str,
    main: &str,
    lineage: &dyn Lineage,
) -> Result<Candidate> {
    let merged = match external_merge::find(delivery, target, identity, None).await? {
        Verdict::Merged(merged) => {
            let head = &merged.pull_request_head;
            if head == &identity.head {
                return Err(invalid("expected an amended head of the retained task"));
            }
            if !lineage.contains(base, head).await?
                || lineage.contains(head, &identity.head).await?
            {
                None
            } else {
                Some(merged)
            }
        }
        Verdict::Refused {
            reason: external_merge::NO_MERGED_PULL_REQUEST,
            ..
        } => None,
        Verdict::Refused { .. } => {
            return Err(invalid(
                "no scoped pull request merged into the protected branch",
            ));
        }
    };
    let Some(merged) = merged else {
        let found =
            alternate_integration::observe(delivery, target, identity, base, main, lineage).await?;
        return Ok(Candidate {
            change: found.original,
            correction: found.later,
            evidence: found.evidence,
        });
    };
    let head = merged.pull_request_head.as_str();
    if !lineage.contains(&merged.merge_sha, main).await? {
        return Err(invalid("the protected merge is absent from synced main"));
    }
    let original = lineage
        .patch(base, &identity.head)
        .await
        .map_err(patch_error)?;
    let change = lineage.patch(base, head).await.map_err(patch_error)?;
    let correction = lineage
        .patch(&identity.head, head)
        .await
        .map_err(patch_error)?;
    if correction.bytes.is_empty() || !delivered_ancestry::related(&original.bytes, &change.bytes) {
        return Err(invalid(
            "the amended head does not correct the retained change",
        ));
    }
    // A squash or rebase can carry the amended patch without its head in
    // main's ancestry. Compare the exact amended patch against both trees.
    if head != main {
        let integrated = lineage.patch(head, main).await.map_err(patch_error)?;
        if delivered_ancestry::survival(&change.bytes, &integrated.bytes) != Survival::Intact {
            return Err(invalid("the amended change did not survive on synced main"));
        }
    }
    if merged.merge_sha != main && merged.merge_sha != head {
        let at_merge = lineage
            .patch(head, &merged.merge_sha)
            .await
            .map_err(patch_error)?;
        if delivered_ancestry::survival(&change.bytes, &at_merge.bytes) != Survival::Intact {
            return Err(invalid(
                "the amended change did not survive its protected merge",
            ));
        }
    }
    let forge = delivery.forge();
    let pr = forge
        .checks(
            &target.github,
            merged.pull_request,
            Some(&merged.required_checks),
        )
        .await
        .map_err(|_| DeliveryError::Transport)?;
    if pr.pull_request.number != merged.pull_request
        || pr.pull_request.base_branch != target.default_branch
        || pr.pull_request.head_sha != head
        || pr.pull_request.state != PullRequestState::Merged
    {
        return Err(invalid(
            "the merged pull request changed during verification",
        ));
    }
    let integrated = forge
        .protected_branch_checks(&target.github, &target.default_branch)
        .await
        .map_err(|_| DeliveryError::Transport)?;
    if integrated.head != main {
        return Err(invalid("the protected branch head changed"));
    }
    if pr.state != ChecksState::Passed
        || integrated.state != ChecksState::Passed
        || !pr.failed.is_empty()
        || !integrated.failing.is_empty()
    {
        return Err(invalid(
            "passing CI is required on the amended head and synced main",
        ));
    }
    let evidence = json!({
        "source_base":base, "amended_head":head, "merge_sha":merged.merge_sha, "main_head":main,
        "pull_request":merged.pull_request, "pull_request_url":merged.url,
        "original_patch_sha256":original.sha256, "reviewed_patch_sha256":change.sha256,
        "correction_patch_sha256":correction.sha256, "required_checks":pr.required,
        "pull_request_ci":"passed", "main_ci":"passed"
    });
    Ok(Candidate {
        change,
        correction,
        evidence,
    })
}

/// Read a retained correction receipt. The report UUID is the same one used
/// by the publication and settlement locks.
pub async fn receipt(db: &mut PgConnection, report: Uuid) -> Result<Option<Value>> {
    Ok(
        sqlx::query_scalar("SELECT receipt FROM reviewed_revision_deliveries WHERE report_id=$1")
            .bind(report)
            .fetch_optional(db)
            .await?,
    )
}
