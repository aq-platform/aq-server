//! Compare the complete set of paths touched by a bounded original patch.
//! aq-git's non-renaming diff lists both sides of a move. Complete directory
//! reads establish absence as well as exact object identity and executable mode.
use super::*;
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
    const OP: &str = "diff.patch.paths";
    if !hex40(published) {
        return Err(PatchError::Protocol);
    }
    let capabilities = call(socket, None, "capabilities", json!({})).await?;
    let limit = supported_limit(&capabilities)?;
    if !capabilities["operations"]
        .as_array()
        .is_some_and(|ops| ops.iter().any(|op| op == OP))
    {
        return Err(PatchError::Unsupported);
    }
    // The diff name listing accepts at most 1000 entries per complete response.
    let advertised = |name: &str| {
        capabilities["limits"][name]
            .as_u64()
            .filter(|v| *v > 0)
            .ok_or(PatchError::Unsupported)
    };
    let max_paths = advertised("diff_patch_max_paths")?.min(1000) as usize;
    let max_bytes = advertised("diff_patch_path_bytes")?;
    let changed = call(
        socket,
        Some(repo),
        "diff",
        json!({
            "base":typed(&original.base), "target":typed(&original.target), "limit":max_paths
        }),
    )
    .await?;
    let (wire, selection) = path_selection(&changed, max_paths, max_bytes)?;
    let range = CommitRange {
        base: &original.target,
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
        return Err(PatchError::Protocol);
    }
    Ok(())
}

fn path_selection(
    changed: &Value,
    max_paths: usize,
    max_bytes: u64,
) -> Result<(Vec<Value>, String), PatchError> {
    let mut paths = std::collections::BTreeSet::new();
    let mut bytes = 0;
    for row in entries(changed, max_paths)? {
        let path = path_bytes(row)?;
        bytes += path.len() as u64 + 1;
        if bytes > max_bytes
            || !matches!(row["status"].as_str(), Some("A" | "M" | "T" | "D"))
            || !paths.insert(path)
        {
            return Err(PatchError::Protocol);
        }
    }
    if paths.is_empty() {
        return Err(PatchError::Protocol);
    }
    let mut digest = Sha256::new();
    let mut wire = Vec::with_capacity(paths.len());
    for path in paths {
        digest.update(&path);
        digest.update([0]);
        wire.push(json!({"encoding":"hex","value":hex::encode(path)}));
    }
    Ok((wire, hex::encode(digest.finalize())))
}

fn entries(reply: &Value, max: usize) -> Result<&Vec<Value>, PatchError> {
    reply["entries"]
        .as_array()
        .filter(|v| reply["truncated"] == false && v.len() <= max)
        .ok_or(PatchError::Protocol)
}

fn path_bytes(entry: &Value) -> Result<Vec<u8>, PatchError> {
    let path = &entry["path"];
    let value = path["value"].as_str().ok_or(PatchError::Protocol)?;
    let bytes = match path["encoding"].as_str() {
        Some("utf8") => value.as_bytes().to_vec(),
        Some("hex") => hex::decode(value).map_err(|_| PatchError::Protocol)?,
        _ => return Err(PatchError::Protocol),
    };
    if bytes.len() > 4096
        || bytes.contains(&0)
        || bytes
            .split(|b| *b == b'/')
            .any(|s| s.is_empty() || s == b"." || s == b"..")
    {
        return Err(PatchError::Protocol);
    }
    Ok(bytes)
}

#[derive(Clone, PartialEq, Eq, serde::Serialize)]
struct Entry {
    mode: String,
    oid: String,
}
fn selected_entry(reply: &Value, name: &[u8]) -> Result<Option<Entry>, PatchError> {
    let Some(row) = entries(reply, 1)?.first() else {
        return Ok(None);
    };
    let mode = row["mode"].as_str().ok_or(PatchError::Protocol)?;
    if path_bytes(row)? != name
        || !matches!(
            (mode, row["type"].as_str()),
            ("040000", Some("tree"))
                | ("160000", Some("commit"))
                | ("100644" | "100755" | "120000", Some("blob"))
        )
    {
        return Err(PatchError::Protocol);
    }
    let oid = oid_hex(&row["oid"])
        .filter(|v| hex40(v))
        .ok_or(PatchError::Protocol)?;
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
                    return Err(PatchError::Protocol);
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
        Err(PatchError::Protocol)
    }
}

/// Only called after the entire original patch passed its normal size and
/// digest checks. Incomplete observations and later changes cannot prove delivery.
pub async fn unchanged_paths(
    socket: &Path,
    repo: Repository,
    original: &Patch,
    published: &str,
) -> Result<Option<Value>, PatchError> {
    if !hex40(&original.base)
        || !hex40(&original.target)
        || !hex40(published)
        || original.bytes.is_empty()
    {
        return Err(PatchError::Protocol);
    }
    let verify = async {
        let reply = call(socket, Some(repo), "diff", json!({"base":typed(&original.base),"target":typed(&original.target),"limit":MAX_PATHS})).await?;
        let mut trees = Trees {
            socket,
            repo,
            cache: BTreeMap::new(),
        };
        let mut paths = BTreeMap::new();
        for row in entries(&reply, MAX_PATHS)? {
            let path = path_bytes(row)?;
            let deleted = match row["status"].as_str() {
                Some("D") => true,
                Some("A" | "M" | "T") => false,
                _ => return Err(PatchError::Protocol),
            };
            let original_entry = trees.lookup(&original.target, &path).await?;
            // A file-to-directory transition is represented as a deleted file
            // plus added descendants. Exact equality of the whole directory is
            // sufficient for that deleted file path.
            if deleted && original_entry.as_ref().is_some_and(|e| e.mode != "040000")
                || !deleted && original_entry.is_none()
            {
                return Err(PatchError::Protocol);
            }
            if original_entry != trees.lookup(published, &path).await? {
                return Ok(None);
            }
            if paths.insert(hex::encode(path), original_entry).is_some() {
                return Err(PatchError::Protocol);
            }
        }
        if paths.is_empty() {
            return Err(PatchError::Protocol);
        }
        Ok(Some(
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
        let a = json!({"status":"D","path":{"encoding":"utf8","value":"a"}});
        let b = json!({"status":"A","path":{"encoding":"hex","value":"ff"}});
        let rows = json!({"entries":[b,a],"truncated":false});
        let (wire, digest) = path_selection(&rows, 2, 4).unwrap();
        assert_eq!(wire[0]["value"], "61");
        assert_eq!(wire[1]["value"], "ff");
        assert_eq!(digest, hex::encode(Sha256::digest([b'a', 0, 255, 0])));
        assert!(path_selection(&rows, 2, 3).is_err());
        assert!(path_selection(&rows, 1, 4).is_err());
        for invalid in [
            json!({"entries":[a,a],"truncated":false}),
            json!({"entries":[a,b],"truncated":true}),
            json!({"entries":[],"truncated":false}),
        ] {
            assert!(path_selection(&invalid, 2, 4).is_err());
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
                Err(PatchError::Protocol)
            );
        }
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
