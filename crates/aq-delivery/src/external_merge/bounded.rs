//! Survival of a retained change whose original patch (source base to retained
//! head) is larger than `diff.patch` serves (task 2c5918f3). Task 7b6d5aa9's
//! result (report 892cf20a, retained head 2d8b5b5e) merged through its task
//! branch's pull request #484, but `result.delivery.merged` and
//! `result.delivery.ancestry` refused it only because its whole original patch
//! exceeded 4194304 bytes. Task f30f1e75 bounded only the later patch.
//!
//! [`judge`] never reads either patch whole. It lists the paths the original
//! changed (aq-git's complete name-status `diff`). It then reads both patches
//! path-scoped (`diff.patch.paths`) in groups and judges each group exactly as
//! [`crate::delivered_ancestry::survival`] (or, with `renumber`,
//! [`crate::delivered_ancestry::survival_renumbered`]) judges whole patches,
//! because that judgement is per path. Each later read also covers every
//! migration the later head holds under the description of a migration in
//! the group, so a renumbering is still read as a move. (As in task
//! f30f1e75's path-scoped later read, any other created file that the later
//! history moved out of the selection reads as deleted: refused as reverted
//! rather than as moved.) A group whose read is
//! over the limit is split. A path whose own change is over the limit on its
//! own, a revert and an ambiguous later edit are refused with that path named.
//! A group with no later edit is not read further: its paths still hold what
//! the original made.
use super::Lineage;
use crate::delivered_ancestry::{Renumbering, Survival, migration, survival, survival_renumbered};
use crate::diff_patch::{Patch, PatchError};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::VecDeque;

/// Paths one path-scoped read asks for first.
const GROUP: usize = 32;
/// The most path-scoped reads one judgement makes.
const MAX_READS: usize = 2048;

/// aq-git listed only part of the original's changed paths.
pub const LISTING_INCOMPLETE: &str =
    "central Git listed only part of the paths the original patch changed";
/// One path's own change is larger than `diff.patch.paths` serves.
pub const PATH_OVER_LIMIT: &str = "the change of this path alone exceeds the patch limit";
/// The path-scoped judgement needs more reads than one request may make.
pub const TOO_MANY_READS: &str = "the original changed too many paths to verify path by path";

/// Why the path-scoped judgement did not prove survival.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refused {
    /// A changed path (or its mode) is back at its exact pre-change state.
    Reverted { path: String },
    /// A later different change, or a path or listing that cannot be read
    /// path-scoped; `path` names the path when one is at fault.
    Unverifiable {
        path: Option<String>,
        why: &'static str,
    },
}

/// The original survived every later edit, judged path by path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proven {
    /// What was read: the path count, the reads and one digest over every
    /// read's selection and patch digests, in order.
    pub evidence: Value,
    pub renumbered: Vec<Renumbering>,
}

/// Whether the change `base..retained` survived the edits `retained..head`,
/// read path by path. `Ok(Err(refused))`: a revert, an ambiguous edit, or a
/// path or listing that cannot be read path-scoped, naming the path when one
/// is at fault. `Err`: aq-git did not answer or broke its contract.
pub async fn judge(
    lineage: &dyn Lineage,
    base: &str,
    retained: &str,
    head: &str,
    renumber: bool,
) -> Result<Result<Proven, Refused>, PatchError> {
    let unverifiable = |path: Option<&[u8]>, why| {
        Ok(Err(Refused::Unverifiable {
            path: path.map(|p| String::from_utf8_lossy(p).into_owned()),
            why,
        }))
    };
    let Some(paths) = lineage.changed(base, retained).await? else {
        return unverifiable(None, LISTING_INCOMPLETE);
    };
    if paths.is_empty() {
        // A patch over the limit changes something.
        return Err(PatchError::Protocol(
            "the changed-path listing of a patch over the limit is empty",
        ));
    }
    let catalog = if paths.iter().any(|p| migration(p).is_some()) {
        lineage.migrations(head).await?
    } else {
        Vec::new()
    };
    let mut queue: VecDeque<Vec<Vec<u8>>> = paths.chunks(GROUP).map(<[_]>::to_vec).collect();
    let (mut digest, mut reads, mut renumbered) = (Sha256::new(), 0, Vec::new());
    while let Some(group) = queue.pop_front() {
        if reads + 2 > MAX_READS {
            return unverifiable(None, TOO_MANY_READS);
        }
        reads += 1;
        let later = lineage
            .paths_patch(retained, head, with_renumberings(&group, &catalog))
            .await;
        let (later, selection) = match later {
            Ok(later) => later,
            Err(PatchError::LimitExceeded { .. }) => match split(group, &mut queue) {
                Ok(()) => continue,
                Err(path) => return unverifiable(Some(&path), PATH_OVER_LIMIT),
            },
            Err(e) => return Err(e),
        };
        if later.bytes.is_empty() {
            digest.update(format!("{selection} {} -\n", later.sha256));
            continue;
        }
        reads += 1;
        let original = match lineage.paths_patch(base, retained, group.clone()).await {
            Ok((original, _)) => original,
            Err(PatchError::LimitExceeded { .. }) => match split(group, &mut queue) {
                Ok(()) => continue,
                Err(path) => return unverifiable(Some(&path), PATH_OVER_LIMIT),
            },
            Err(e) => return Err(e),
        };
        empty_means_protocol(&original)?;
        let judged = if renumber {
            survival_renumbered(&original.bytes, &later.bytes)
        } else {
            (survival(&original.bytes, &later.bytes), Vec::new())
        };
        match judged {
            (Survival::Intact, found) => renumbered.extend(found),
            (Survival::Reverted { path }, _) => return Ok(Err(Refused::Reverted { path })),
            (Survival::Unverifiable { path, why }, _) => {
                return Ok(Err(Refused::Unverifiable { path, why }));
            }
        }
        digest.update(format!(
            "{selection} {} {}\n",
            later.sha256, original.sha256
        ));
    }
    Ok(Ok(Proven {
        evidence: json!({"paths":paths.len(),"reads":reads,
            "sha256":hex::encode(digest.finalize())}),
        renumbered,
    }))
}

/// The paths of `group` and every migration `catalog` holds under the
/// description of a migration in `group`.
fn with_renumberings(group: &[Vec<u8>], catalog: &[String]) -> Vec<Vec<u8>> {
    let described: Vec<&str> = group
        .iter()
        .filter_map(|p| migration(p).map(|(_, d)| d))
        .collect();
    let mut paths = group.to_vec();
    for path in catalog {
        if migration(path.as_bytes()).is_some_and(|(_, d)| described.contains(&d)) {
            paths.push(path.as_bytes().to_vec());
        }
    }
    paths
}

/// Puts both halves of `group` back at the front of the queue, or names the
/// one path that is over the limit on its own.
fn split(mut group: Vec<Vec<u8>>, queue: &mut VecDeque<Vec<Vec<u8>>>) -> Result<(), Vec<u8>> {
    if group.len() == 1 {
        return Err(group.remove(0));
    }
    let second = group.split_off(group.len() / 2);
    queue.push_front(second);
    queue.push_front(group);
    Ok(())
}

/// Every listed path changed, so its path-scoped original patch is not empty.
fn empty_means_protocol(original: &Patch) -> Result<(), PatchError> {
    if original.bytes.is_empty() {
        return Err(PatchError::Protocol(
            "a listed path's path-scoped original patch is empty",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
