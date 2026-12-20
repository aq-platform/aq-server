//! Task adb92701: a small original change whose later main history is over
//! the 4 MiB patch bound. The server proves delivery from exact tree entries
//! (identity, mode and type) of every original path, read one literal entry at
//! a time, so a directory whose full listing is larger than aq-git's reply
//! bound still answers exactly. Anything incomplete or different stays held.
use super::*;

fn oid(hex: &str) -> Value {
    json!({"algorithm":"sha1","hex":hex})
}
fn name(s: &str) -> Value {
    json!({"encoding":"utf8","value":s})
}

/// What later main did to the original paths.
pub(super) enum LaterPath {
    Intact,
    /// `exec` loses the executable bit the original gave it.
    Reverted,
    /// `sub/edit` is edited again.
    Edited,
    /// The created file `created` is deleted again.
    Deleted,
    /// The symlink `link` becomes a regular file with the same target text.
    Retyped,
}

/// How aq-git answers the path inventory and exact-entry reads.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Evidence {
    Complete,
    TruncatedDiff,
    Truncated,
    /// Replies without an entry list.
    Missing,
}

/// Every path component the original change touches.
const COMPONENTS: [&str; 10] = [
    "old", "renamed", "exec", "sub", "edit", "deleted", "created", "link", "nested", "child",
];

pub(super) fn history(held: &Held, later: LaterPath, evidence: Evidence) {
    history_at(held, &held.head, later, evidence);
}

pub(super) fn history_at(held: &Held, wire_head: &str, later: LaterPath, evidence: Evidence) {
    let repo = Repo::new();
    let dir = repo.0.path();
    std::fs::create_dir(dir.join("sub")).unwrap();
    let base = repo
        .write("old", "move\n")
        .write("exec", "x")
        .write("sub/edit", "old")
        .write("deleted", "d")
        .write("link", "target")
        .write("nested", "file")
        .commit();
    // Rename (as a deletion and a creation), deletion, creation, content
    // edit, mode change, blob-to-symlink and file-to-directory changes.
    std::fs::rename(dir.join("old"), dir.join("renamed")).unwrap();
    std::fs::remove_file(dir.join("deleted")).unwrap();
    std::fs::remove_file(dir.join("link")).unwrap();
    std::os::unix::fs::symlink("target", dir.join("link")).unwrap();
    std::fs::remove_file(dir.join("nested")).unwrap();
    std::fs::create_dir(dir.join("nested")).unwrap();
    let head = repo
        .write("nested/child", "c")
        .write("created", "new")
        .write("sub/edit", "new")
        .mode("exec", 0o755)
        .commit();
    match later {
        LaterPath::Intact => {}
        LaterPath::Reverted => {
            repo.mode("exec", 0o644);
        }
        LaterPath::Edited => {
            repo.write("sub/edit", "later edit");
        }
        LaterPath::Deleted => std::fs::remove_file(dir.join("created")).unwrap(),
        LaterPath::Retyped => {
            std::fs::remove_file(dir.join("link")).unwrap();
            repo.write("link", "target");
        }
    }
    // Unrelated later history: over 4 MiB, and a directory holding an
    // original path whose full listing is far over a 64 KiB reply.
    for i in 0..1500 {
        repo.write(&format!("sub/unrelated-{i:05}-{}", "x".repeat(40)), "u");
    }
    let main = repo.write("unrelated", &"text\n".repeat(900_000)).commit();
    let patches = repo.history(&base, &head, &main);
    assert!(patches.0.len() < 4096);
    assert!(patches.1.len() > 4_194_304);
    let listing = repo.git(&["ls-tree", &format!("{main}:sub")]);
    assert!(listing.len() > 64 * 1024);
    {
        let (original, later) = patches;
        let mut patches = held.git.patches.lock().unwrap();
        patches.insert((held.base.clone(), wire_head.into()), original);
        patches.insert((wire_head.into(), MAIN.into()), later);
    }
    let mut reads = held.git.path_reads.lock().unwrap();
    let diff =
        String::from_utf8(repo.git(&["diff", "--no-renames", "--name-status", &base, &head]))
            .unwrap();
    let paths: Vec<_> = diff
        .lines()
        .map(|line| {
            let (status, path) = line.split_once('\t').unwrap();
            json!({"status":status,"path":name(path)})
        })
        .collect();
    let statuses: Vec<_> = paths
        .iter()
        .map(|p| p["status"].as_str().unwrap())
        .collect();
    for status in ["A", "D", "M", "T"] {
        assert!(statuses.contains(&status), "{diff}");
    }
    reads.insert(
        (
            "diff".into(),
            json!({"base":oid(&held.base),"target":oid(wire_head),"limit":128}).to_string(),
        ),
        json!({"truncated":evidence == Evidence::TruncatedDiff,"entries":paths}),
    );
    let mut todo = vec![(head, wire_head.to_owned()), (main, MAIN.into())];
    while let Some((real, wire)) = todo.pop() {
        let out = String::from_utf8(repo.git(&["ls-tree", &real])).unwrap();
        let mut entries = vec![];
        for line in out.lines() {
            let (header, path) = line.split_once('\t').unwrap();
            let fields: Vec<_> = header.split_whitespace().collect();
            if fields[1] == "tree" {
                todo.push((fields[2].into(), fields[2].into()));
            }
            entries.push(
                json!({"mode":fields[0],"type":fields[1],"oid":oid(fields[2]),"path":name(path)}),
            );
        }
        for component in COMPONENTS {
            let exact: Vec<_> = entries
                .iter()
                .filter(|row| row["path"]["value"] == component)
                .collect();
            let params = json!({"oid":oid(&wire),"limit":1,"entry":{"encoding":"hex","value":hex::encode(component)}});
            let reply = match evidence {
                Evidence::Missing if wire == MAIN => json!({"truncated":false}),
                _ => {
                    json!({"truncated":evidence == Evidence::Truncated && wire == MAIN,"entries":exact})
                }
            };
            reads.insert(("tree".into(), params.to_string()), reply);
        }
    }
}

#[tokio::test]
async fn oversized_later_diff_checks_original_paths_and_settles_once() {
    let held = Box::pin(granted()).await;
    for later in [
        LaterPath::Reverted,
        LaterPath::Edited,
        LaterPath::Deleted,
        LaterPath::Retyped,
    ] {
        history(&held, later, Evidence::Complete);
        held.refused(
            held.receipt(Uuid::new_v4(), 0),
            "an original path changed on published main",
        )
        .await;
    }
    for evidence in [Evidence::Truncated, Evidence::Missing] {
        history(&held, LaterPath::Intact, evidence);
        held.refused(held.receipt(Uuid::new_v4(), 0), observed::UNVERIFIABLE)
            .await;
    }
    assert_eq!(held.receipts().await, 0);
    history(&held, LaterPath::Intact, Evidence::Complete);
    let body = held.receipt(Uuid::new_v4(), 0);
    let (a, b) = tokio::join!(held.observe(body.clone()), held.observe(body.clone()));
    assert!([&a, &b].iter().any(|r| r.0.is_success()), "{a:?}, {b:?}");
    let (status, result) = held.observe(body).await;
    assert!(status.is_success(), "{result}");
    assert_eq!(held.receipts().await, 1);
    assert_eq!(held.env.writes.load(Ordering::SeqCst), 1);
    assert!(!held.env.holds_task().await);
    // Every tree read named one literal entry; no directory was listed.
    for request in held.git.requests.lock().unwrap().iter() {
        if request["operation"] == "tree" {
            assert_eq!(request["params"]["limit"], 1, "{request}");
            assert_eq!(request["params"]["entry"]["encoding"], "hex", "{request}");
        }
    }
    let proof: Value = sqlx::query_scalar(
        "SELECT evidence->'patches' FROM delivery_ancestry_receipts WHERE report_id=$1",
    )
    .bind(held.env.report.report_id)
    .fetch_one(&held.env.f.db.pool().await)
    .await
    .unwrap();
    assert!(proof.get("later_sha256").is_none());
    assert_eq!(proof["original_sha256"].as_str().map(str::len), Some(64));
    let path_proof = &proof["later_path_proof"];
    assert_eq!(path_proof["kind"], "original_paths_v1");
    assert_eq!(path_proof["base"], json!(held.base));
    assert_eq!(path_proof["original_head"], json!(held.head));
    assert_eq!(path_proof["published_head"], MAIN);
    let entries = path_proof["entries"].as_object().unwrap();
    let key = |path: &str| hex::encode(path);
    // old, renamed, exec, sub/edit, deleted, created, link, nested, nested/child
    assert_eq!(entries.len(), 9, "{path_proof}");
    assert_eq!(entries[&key("exec")]["mode"], "100755");
    assert_eq!(entries[&key("link")]["mode"], "120000");
    assert_eq!(entries[&key("nested")]["mode"], "040000");
    assert_eq!(entries[&key("created")]["mode"], "100644");
    assert_eq!(entries[&key("nested/child")]["mode"], "100644");
    assert!(entries[&key("old")].is_null());
    assert!(entries[&key("deleted")].is_null());
}
