//! Compare the complete set of paths changed between two commits.
//! The selected patch uses the original patch's own path inventory. Complete
//! directory reads establish absence as well as exact object identity and
//! executable mode for the unchanged-path proof.
use super::*;
use crate::delivered_ancestry::changed_paths;
use std::collections::BTreeMap;

const MAX_PATHS: usize = 128;
const MAX_TREE_READS: usize = 256;

/// Select every path changed by the original commits, including both sides of a move.
pub(crate) async fn selected_patch(
    socket: &Path,
    repo: Repository,
    original: &Patch,
    published: &str,
) -> Result<(Patch, String), PatchError> {
    let later = CommitRange {
        base: &original.target,
        target: published,
    };
    later_on_original_paths(socket, repo, original, later).await
}

/// The exact later patch `later` restricted to every path the `original`
/// patch changed, both sides of a move included, with the verified selection
/// digest (task e0930d7f). Judged like the full later patch: a later change
/// can only matter to the original where it touches one of its paths, so
/// main history far over the patch bound needs no full read.
pub async fn later_on_original_paths(
    socket: &Path,
    repo: Repository,
    original: &Patch,
    later: CommitRange<'_>,
) -> Result<(Patch, String), PatchError> {
    let paths = changed_paths(&original.bytes)
        .map_err(|_| PatchError::Incomplete("the original patch's paths cannot be read exactly"))?;
    paths_patch(socket, repo, later.base, later.target, paths).await
}

/// The exact patch from `base` to `published` restricted to `paths`, with the
/// verified selection digest (sorted, NUL-terminated raw paths).
pub(crate) async fn paths_patch(
    socket: &Path,
    repo: Repository,
    base: &str,
    published: &str,
    paths: Vec<Vec<u8>>,
) -> Result<(Patch, String), PatchError> {
    const OP: &str = "diff.patch.paths";
    if !hex40(base) || !hex40(published) {
        return Err(PatchError::Protocol("the request names an invalid commit"));
    }
    let capabilities = call(socket, None, "capabilities", json!({})).await?;
    let limit = supported_limit(&capabilities)?;
    if !capabilities["operations"]
        .as_array()
        .is_some_and(|ops| ops.iter().any(|op| op == OP))
    {
        return Err(PatchError::Unsupported);
    }
    let advertised = |name: &str| {
        capabilities["limits"][name]
            .as_u64()
            .filter(|v| *v > 0)
            .ok_or(PatchError::Unsupported)
    };
    let max_paths = advertised("diff_patch_max_paths")?;
    let max_bytes = advertised("diff_patch_path_bytes")?;
    let (wire, selection) = path_selection(paths, max_paths, max_bytes)?;
    let range = CommitRange {
        base,
        target: published,
    };
    let result = call(
        socket,
        Some(repo),
        OP,
        json!({
            "base":typed(range.base),"target":typed(range.target),"max_bytes":limit,
            "paths":wire,"selection_sha256":selection
        }),
    )
    .await?;
    verify_selection(&result, repo, &selection)?;
    Ok((verify(&result, range, limit)?, selection))
}

fn verify_selection(result: &Value, repo: Repository, selection: &str) -> Result<(), PatchError> {
    if result["repository_id"] != json!(repo.repository_id)
        || result["binding_generation"] != repo.binding_generation
        || result["selection_sha256"] != selection
    {
        return Err(PatchError::Protocol(
            "the path-scoped patch names another repository, binding or path selection",
        ));
    }
    Ok(())
}

fn path_selection(
    mut paths: Vec<Vec<u8>>,
    max_paths: u64,
    max_bytes: u64,
) -> Result<(Vec<Value>, String), PatchError> {
    paths.sort_unstable();
    paths.dedup();
    let path_bytes = paths.iter().map(|p| p.len() as u64 + 1).sum::<u64>();
    if paths.is_empty() {
        return Err(PatchError::Incomplete("the original change names no path"));
    }
    if paths.len() as u64 > max_paths || path_bytes > max_bytes {
        return Err(PatchError::Incomplete(
            "the original change names more paths than aq-git's diff.patch.paths serves",
        ));
    }
    let mut digest = Sha256::new();
    let mut wire = Vec::with_capacity(paths.len());
    for path in paths {
        validate_path(&path)?;
        digest.update(&path);
        digest.update([0]);
        wire.push(json!({"encoding":"hex","value":hex::encode(path)}));
    }
    Ok((wire, hex::encode(digest.finalize())))
}

/// A complete listing of at most `max` entries. `over` names the bound when
/// aq-git truncated it or listed more.
fn entries<'a>(
    reply: &'a Value,
    max: usize,
    over: &'static str,
) -> Result<&'a Vec<Value>, PatchError> {
    let (Some(rows), Some(truncated)) = (reply["entries"].as_array(), reply["truncated"].as_bool())
    else {
        return Err(PatchError::Protocol(
            "a listing has no entries or truncation flag",
        ));
    };
    if truncated || rows.len() > max {
        return Err(PatchError::Incomplete(over));
    }
    Ok(rows)
}

fn path_bytes(entry: &Value) -> Result<Vec<u8>, PatchError> {
    let malformed = PatchError::Protocol("a listed path is not utf8 or hex encoded");
    let path = &entry["path"];
    let value = path["value"].as_str().ok_or(malformed.clone())?;
    let bytes = match path["encoding"].as_str() {
        Some("utf8") => value.as_bytes().to_vec(),
        Some("hex") => hex::decode(value).map_err(|_| malformed)?,
        _ => return Err(malformed),
    };
    validate_path(&bytes)
        .map_err(|_| PatchError::Protocol("a listed path is not a literal relative path"))?;
    Ok(bytes)
}

fn validate_path(bytes: &[u8]) -> Result<(), PatchError> {
    if bytes.len() > 4096
        || bytes.contains(&0)
        || bytes
            .split(|b| *b == b'/')
            .any(|s| s.is_empty() || s == b"." || s == b"..")
    {
        return Err(PatchError::Incomplete(
            "a changed path is not a literal relative path",
        ));
    }
    Ok(())
}

#[derive(Clone, PartialEq, Eq, serde::Serialize)]
struct Entry {
    mode: String,
    oid: String,
}
fn selected_entry(reply: &Value, name: &[u8]) -> Result<Option<Entry>, PatchError> {
    let Some(row) = entries(
        reply,
        1,
        "an exact tree entry read listed more than one entry",
    )?
    .first() else {
        return Ok(None);
    };
    let mode = row["mode"]
        .as_str()
        .ok_or(PatchError::Protocol("a tree entry has no mode"))?;
    if path_bytes(row)? != name
        || !matches!(
            (mode, row["type"].as_str()),
            ("040000", Some("tree"))
                | ("160000", Some("commit"))
                | ("100644" | "100755" | "120000", Some("blob"))
        )
    {
        return Err(PatchError::Protocol(
            "a tree entry is not the requested name or has an unknown mode or type",
        ));
    }
    let oid = oid_hex(&row["oid"])
        .filter(|v| hex40(v))
        .ok_or(PatchError::Protocol(
            "a tree entry has no commit or object ID",
        ))?;
    Ok(Some(Entry {
        mode: mode.to_owned(),
        oid: oid.to_owned(),
    }))
}

struct Trees<'a> {
    socket: &'a Path,
    repo: Repository,
    cache: BTreeMap<(String, Vec<u8>), Option<Entry>>,
}
impl Trees<'_> {
    async fn lookup(&mut self, commit: &str, path: &[u8]) -> Result<Option<Entry>, PatchError> {
        let mut oid = commit.to_owned();
        let mut components = path.split(|b| *b == b'/').peekable();
        while let Some(name) = components.next() {
            let key = (oid.clone(), name.to_vec());
            if !self.cache.contains_key(&key) {
                if self.cache.len() >= MAX_TREE_READS {
                    return Err(PatchError::Incomplete(
                        "the original paths need more than 256 tree reads",
                    ));
                }
                let reply = call(self.socket, Some(self.repo), "tree", json!({
                    "oid":typed(&oid),"entry":{"encoding":"hex","value":hex::encode(name)},"limit":1
                })).await?;
                self.cache
                    .insert(key.clone(), selected_entry(&reply, name)?);
            }
            let Some(entry) = &self.cache[&key] else {
                return Ok(None);
            };
            if components.peek().is_none() {
                return Ok(Some(entry.clone()));
            }
            if entry.mode != "040000" {
                return Ok(None);
            }
            oid = entry.oid.clone();
        }
        Err(PatchError::Incomplete("a changed path is empty"))
    }
}

/// The most entries one migration directory listing may hold.
const MAX_CATALOG_ENTRIES: usize = 1000;

/// Every migration path `commit` holds, read from central aq-git's tree of
/// [`crate::delivered_ancestry::MIGRATIONS`] (task a0e401db). Used when the
/// patch between two commits is larger than `diff.patch` serves: the two
/// listings answer which migration numbers each side holds without reading a
/// single blob. A commit without that directory holds no migrations. A listing
/// aq-git truncated, or any entry outside the contract, proves nothing.
pub async fn migration_catalog(
    socket: &Path,
    repo: Repository,
    commit: &str,
) -> Result<Vec<String>, PatchError> {
    use crate::delivered_ancestry::MIGRATIONS;
    if !hex40(commit) {
        return Err(PatchError::Protocol("the request names an invalid commit"));
    }
    let read = async {
        let mut trees = Trees {
            socket,
            repo,
            cache: BTreeMap::new(),
        };
        let directory = MIGRATIONS.trim_end_matches('/').as_bytes();
        let Some(entry) = trees.lookup(commit, directory).await? else {
            return Ok(Vec::new());
        };
        if entry.mode != "040000" {
            return Ok(Vec::new());
        }
        let reply = call(
            socket,
            Some(repo),
            "tree",
            json!({"oid":typed(&entry.oid),"limit":MAX_CATALOG_ENTRIES}),
        )
        .await?;
        let mut paths = Vec::new();
        let over = "the migration directory lists more than 1000 entries";
        for row in entries(&reply, MAX_CATALOG_ENTRIES, over)? {
            let path = path_bytes(row)?;
            let name = path.strip_prefix(MIGRATIONS.as_bytes()).unwrap_or(&path);
            let name = std::str::from_utf8(name)
                .map_err(|_| PatchError::Protocol("a migration name is not utf8"))?;
            if name.contains('/') {
                return Err(PatchError::Protocol(
                    "a migration listing names a nested path",
                ));
            }
            if row["type"] == "blob" {
                paths.push(format!("{MIGRATIONS}{name}"));
            }
        }
        Ok(paths)
    };
    tokio::time::timeout(Duration::from_secs(45), read)
        .await
        .map_err(|_| PatchError::Unavailable)?
}

/// What exact tree entries prove about the original paths on published main.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathProof {
    /// Every original path holds the original head's exact entry; the
    /// recorded proof.
    Unchanged(Value),
    /// The first original path (lossy UTF-8) whose entry differs on
    /// published main.
    Changed { path: String },
}

/// The most paths one complete changed-path listing may hold.
pub const MAX_LISTED_PATHS: usize = 1024;

/// Every path changed from `range.base` to `range.target`, from aq-git's
/// complete name-status `diff` (task 2c5918f3): what a patch over the
/// `diff.patch` limit changed, without reading it whole. `Ok(None)`: aq-git
/// listed only part of them, which proves nothing.
pub async fn changed_listing(
    socket: &Path,
    repo: Repository,
    range: CommitRange<'_>,
) -> Result<Option<Vec<Vec<u8>>>, PatchError> {
    if !range.is_valid() {
        return Err(PatchError::Protocol("the request names an invalid commit"));
    }
    let reply = call(
        socket,
        Some(repo),
        "diff",
        json!({"base":typed(range.base),"target":typed(range.target),"limit":MAX_LISTED_PATHS}),
    )
    .await?;
    listed_paths(&reply)
}

fn listed_paths(reply: &Value) -> Result<Option<Vec<Vec<u8>>>, PatchError> {
    if reply["truncated"] == true {
        return Ok(None);
    }
    let mut paths = Vec::new();
    let over = "aq-git listed more than 1024 changed paths";
    for row in entries(reply, MAX_LISTED_PATHS, over)? {
        if !matches!(row["status"].as_str(), Some("A" | "M" | "T" | "D")) {
            return Err(PatchError::Protocol(
                "a changed path has a status other than A, D, M or T",
            ));
        }
        paths.push(path_bytes(row)?);
    }
    paths.sort_unstable();
    let listed = paths.len();
    paths.dedup();
    if paths.len() != listed {
        return Err(PatchError::Protocol(
            "the changed-path listing repeats a path",
        ));
    }
    Ok(Some(paths))
}

/// The ordered parents of `commit`, from aq-git's `inspect` (task 2c5918f3).
pub async fn parents(
    socket: &Path,
    repo: Repository,
    commit: &str,
) -> Result<Vec<String>, PatchError> {
    if !hex40(commit) {
        return Err(PatchError::Protocol("the request names an invalid commit"));
    }
    let reply = call(socket, Some(repo), "inspect", json!({"oid":typed(commit)})).await?;
    commit_parents(&reply, commit)
}

fn commit_parents(reply: &Value, commit: &str) -> Result<Vec<String>, PatchError> {
    if !crate::source_checks::commit_matches(reply, commit) {
        return Err(PatchError::Protocol(
            "the inspected commit is not the requested one",
        ));
    }
    let malformed = PatchError::Protocol("the commit's parents are not typed commit IDs");
    let parents = reply["parents"].as_array().ok_or(malformed.clone())?;
    parents
        .iter()
        .map(|parent| match oid_hex(parent) {
            Some(hex) if hex40(hex) && *parent == typed(hex) => Ok(hex.to_owned()),
            _ => Err(malformed.clone()),
        })
        .collect()
}

/// A complete, nonempty name-status diff identifies every path to compare.
/// An incomplete listing or a later edit cannot establish preservation.
pub async fn unchanged_paths(
    socket: &Path,
    repo: Repository,
    original: CommitRange<'_>,
    published: &str,
) -> Result<PathProof, PatchError> {
    if !original.is_valid() || !hex40(published) {
        return Err(PatchError::Protocol("the request names an invalid commit"));
    }
    let verify = async {
        let reply = call(
            socket,
            Some(repo),
            "diff",
            json!({"base":typed(original.base),"target":typed(original.target),"limit":MAX_PATHS}),
        )
        .await?;
        let mut trees = Trees {
            socket,
            repo,
            cache: BTreeMap::new(),
        };
        let mut paths = BTreeMap::new();
        let over = "the original change lists more than 128 paths";
        for row in entries(&reply, MAX_PATHS, over)? {
            let path = path_bytes(row)?;
            let deleted = match row["status"].as_str() {
                Some("D") => true,
                Some("A" | "M" | "T") => false,
                _ => {
                    return Err(PatchError::Protocol(
                        "a changed path has a status other than A, D, M or T",
                    ));
                }
            };
            let original_entry = trees.lookup(original.target, &path).await?;
            // A file-to-directory transition is represented as a deleted file
            // plus added descendants. Exact equality of the whole directory is
            // sufficient for that deleted file path.
            if deleted && original_entry.as_ref().is_some_and(|e| e.mode != "040000")
                || !deleted && original_entry.is_none()
            {
                return Err(PatchError::Protocol(
                    "a changed path's status disagrees with the original head's tree",
                ));
            }
            if original_entry != trees.lookup(published, &path).await? {
                let path = String::from_utf8_lossy(&path).into_owned();
                return Ok(PathProof::Changed { path });
            }
            if paths.insert(hex::encode(path), original_entry).is_some() {
                return Err(PatchError::Protocol(
                    "the changed-path listing repeats a path",
                ));
            }
        }
        if paths.is_empty() {
            return Err(PatchError::Protocol("the changed-path listing is empty"));
        }
        Ok(PathProof::Unchanged(
            json!({"kind":"original_paths_v1","repository_id":repo.repository_id,"binding_generation":repo.binding_generation,"base":original.base,"original_head":original.target,"published_head":published,"path_encoding":"hex","entries":paths}),
        ))
    };
    tokio::time::timeout(Duration::from_secs(45), verify)
        .await
        .map_err(|_| PatchError::Unavailable)?
}

#[cfg(test)]
mod tests {
    use super::*;
    fn reply(mode: &str, kind: &str) -> Value {
        json!({"truncated":false,"entries":[{"path":{"encoding":"hex","value":"ff2a"},"mode":mode,
              "type":kind,"oid":typed(&"a".repeat(40))}]})
    }

    #[test]
    fn path_selection_requires_the_complete_raw_path_set() {
        let original =
            b"diff --git \"a/\\377\" b/a\nsimilarity index 100%\nrename from \"\\377\"\nrename to a\n";
        let select = |patch: &[u8], max_paths, max_bytes| {
            let paths = changed_paths(patch).map_err(|_| PatchError::Incomplete("unparsed"))?;
            path_selection(paths, max_paths, max_bytes)
        };
        let (wire, digest) = select(original, 2, 4).unwrap();
        assert_eq!(wire.len(), 2);
        assert_eq!(wire[0]["value"], "61");
        assert_eq!(wire[1]["value"], "ff");
        assert_eq!(digest, hex::encode(Sha256::digest([b'a', 0, 255, 0])));
        assert!(select(original, 2, 3).is_err());
        assert!(select(original, 1, 4).is_err());
        assert!(select(&original[..original.len() - b"rename to a\n".len()], 2, 4).is_err());
        assert!(select(b"", 2, 4).is_err());
        // An explicit selection is sorted and deduplicated before its digest.
        let explicit = vec![b"b".to_vec(), b"a".to_vec(), b"b".to_vec()];
        let (wire, digest) = path_selection(explicit, 2, 4).unwrap();
        assert_eq!(
            (wire[0]["value"].as_str(), wire[1]["value"].as_str()),
            (Some("61"), Some("62"))
        );
        assert_eq!(digest, hex::encode(Sha256::digest(b"a\0b\0")));
    }

    #[test]
    fn commit_parents_are_the_inspected_commits_own() {
        let (commit, one, two) = ("a".repeat(40), "b".repeat(40), "c".repeat(40));
        let reply = json!({"oid":typed(&commit),"tree":typed(&"d".repeat(40)),
            "parents":[typed(&one),typed(&two)]});
        assert_eq!(
            commit_parents(&reply, &commit).unwrap(),
            vec![one.clone(), two]
        );
        assert_eq!(
            commit_parents(&reply, &one),
            Err(PatchError::Protocol(
                "the inspected commit is not the requested one"
            ))
        );
        for parents in [json!(null), json!([one.clone()]), json!([typed("b")])] {
            let mut bad = reply.clone();
            bad["parents"] = parents;
            assert_eq!(
                commit_parents(&bad, &commit),
                Err(PatchError::Protocol(
                    "the commit's parents are not typed commit IDs"
                ))
            );
        }
    }

    #[test]
    fn a_changed_path_listing_is_complete_and_exact() {
        let row = |status: &str, hex: &str| json!({"status":status,"path":{"encoding":"hex","value":hex}});
        let reply =
            json!({"truncated":false,"entries":[row("M","62"),row("A","61"),row("D","ff2a")]});
        assert_eq!(
            listed_paths(&reply).unwrap(),
            Some(vec![b"a".to_vec(), b"b".to_vec(), vec![255, b'*']])
        );
        assert_eq!(listed_paths(&json!({"truncated":true})).unwrap(), None);
        for bad in [
            json!({"entries":[row("M","61")]}),
            json!({"truncated":false,"entries":[row("R","61")]}),
            json!({"truncated":false,"entries":[row("M","61"),row("A","61")]}),
            json!({"truncated":false,"entries":[row("M","2e2e")]}),
        ] {
            assert!(
                matches!(listed_paths(&bad), Err(PatchError::Protocol(_))),
                "{bad}"
            );
        }
    }

    #[test]
    fn patch_response_must_match_repository_generation_and_selection() {
        let repo = Repository {
            repository_id: Uuid::from_u128(17),
            binding_generation: 3,
        };
        let digest = "a".repeat(64);
        let reply = json!({"selection_sha256":digest,"repository_id":repo.repository_id,"binding_generation":3});
        assert!(verify_selection(&reply, repo, &digest).is_ok());
        for (key, wrong) in [
            ("repository_id", json!(Uuid::nil())),
            ("binding_generation", json!(2)),
            ("selection_sha256", json!("b".repeat(64))),
        ] {
            let mut bad = reply.clone();
            bad[key] = wrong;
            assert_eq!(
                verify_selection(&bad, repo, &digest),
                Err(PatchError::Protocol(
                    "the path-scoped patch names another repository, binding or path selection"
                ))
            );
        }
    }

    /// Task e0930d7f: a listing aq-git truncated at the requested bound is a
    /// well-formed answer that proves nothing, named by its bound; a reply
    /// without the listing is the contract violation.
    #[test]
    fn a_truncated_listing_names_its_bound_not_a_contract_violation() {
        let over = "the original change lists more than 128 paths";
        let row = json!({"status":"M","path":{"encoding":"utf8","value":"f"}});
        let truncated = json!({"truncated":true,"entries":vec![row.clone(); 128]});
        assert_eq!(
            entries(&truncated, MAX_PATHS, over),
            Err(PatchError::Incomplete(over))
        );
        let longer = json!({"truncated":false,"entries":vec![row.clone(); 129]});
        assert_eq!(
            entries(&longer, MAX_PATHS, over),
            Err(PatchError::Incomplete(over))
        );
        assert_eq!(
            PatchError::Incomplete(over).to_string(),
            "the path proof is incomplete: the original change lists more than 128 paths"
        );
        for broken in [json!({"truncated":false}), json!({"entries":[row.clone()]})] {
            assert_eq!(
                entries(&broken, MAX_PATHS, over),
                Err(PatchError::Protocol(
                    "a listing has no entries or truncation flag"
                ))
            );
        }
        let complete = json!({"truncated":false,"entries":[row]});
        assert_eq!(entries(&complete, MAX_PATHS, over).unwrap().len(), 1);
    }

    #[test]
    fn literal_raw_names_require_complete_exact_evidence() {
        let name = [255, b'*'];
        for (mode, kind) in [
            ("040000", "tree"),
            ("160000", "commit"),
            ("120000", "blob"),
            ("100755", "blob"),
            ("100644", "blob"),
        ] {
            assert_eq!(
                selected_entry(&reply(mode, kind), &name)
                    .unwrap()
                    .unwrap()
                    .mode,
                mode
            );
        }
        let row = reply("100644", "blob");
        assert!(selected_entry(&row, b"*").is_err());
        assert!(selected_entry(&reply("120000", "tree"), &name).is_err());
        for value in [
            json!({}),
            json!({"truncated":true,"entries":[]}),
            json!({"truncated":false,"entries":[row["entries"][0],row["entries"][0]]}),
        ] {
            assert!(selected_entry(&value, &name).is_err());
        }
        assert!(
            selected_entry(&json!({"truncated":false,"entries":[]}), &name)
                .unwrap()
                .is_none()
        );
    }
}
