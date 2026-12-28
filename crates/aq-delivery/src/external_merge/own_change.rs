//! The retained result's own change when the original patch from its lineage
//! base is over the `diff.patch` limit (task 2c5918f3, owner decision
//! 454fce64). Task 7b6d5aa9 merged main into its branch five times, so the
//! patch from its first lineage base (about 7901b057) to the retained head
//! 2d8b5b5e is about 214 MB over about 3,400 paths. Most of that is main's
//! own history. Only 17 paths (116 KB) are the result's change relative to
//! the last main it merged (10c96cd0).
//!
//! [`own_base`] measures the original from that main instead: the second
//! parent of the newest merge on the retained head's first-parent chain. It
//! is accepted only as a common ancestor of the retained head and of the
//! protected main before the pull request merged (the merge commit's first
//! parent), which is the base GitHub shows a pull request's diff from. It
//! must also descend from the lineage base, so the original only shrinks by
//! history main already held, and it must not contain the branch side of its
//! merge, so no work of the branch is in it. Anything else, or a central Git
//! that cannot answer exactly, keeps the lineage base.
use super::{Lineage, Result};
use crate::{DeliveryError, diff_patch::PatchError};
use serde::Serialize;

/// First-parent commits walked back from the retained head.
const MAX_HOPS: usize = 64;

/// The commit the retained result's own change is measured from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OwnBase {
    /// The newest main commit the retained head merged.
    pub commit: String,
    /// The retained head's merge commit that brought it in.
    pub merged_by: String,
    /// Protected main just before the pull request merged.
    pub main_before_merge: String,
}

/// The base of the retained head's own change, or `None` to keep the lineage
/// base. Only an unavailable central Git is an error.
pub(super) async fn own_base(
    lineage: &dyn Lineage,
    base: &str,
    retained: &str,
    (merge_sha, pull_request_head): (&str, &str),
) -> Result<Option<OwnBase>> {
    let Some(merge) = parents(lineage, merge_sha).await? else {
        return Ok(None);
    };
    let [main_before, head] = merge.as_slice() else {
        return Ok(None);
    };
    if head != pull_request_head {
        return Ok(None);
    }
    let mut commit = retained.to_owned();
    for _ in 0..MAX_HOPS {
        if commit == base {
            return Ok(None);
        }
        let Some(of) = parents(lineage, &commit).await? else {
            return Ok(None);
        };
        match of.as_slice() {
            [first] => commit = first.clone(),
            [branch, merged] => {
                if lineage.contains(merged, main_before).await? {
                    let accepted = lineage.contains(base, merged).await?
                        && !lineage.contains(branch, merged).await?;
                    return Ok(accepted.then(|| OwnBase {
                        commit: merged.clone(),
                        merged_by: commit.clone(),
                        main_before_merge: main_before.clone(),
                    }));
                }
                commit = branch.clone();
            }
            _ => return Ok(None),
        }
    }
    Ok(None)
}

/// `None`: central Git cannot answer exactly, so nothing is narrowed.
async fn parents(lineage: &dyn Lineage, commit: &str) -> Result<Option<Vec<String>>> {
    match lineage.parents(commit).await {
        Ok(parents) => Ok(Some(parents)),
        Err(PatchError::Unavailable) => Err(DeliveryError::Transport),
        Err(_) => Ok(None),
    }
}
