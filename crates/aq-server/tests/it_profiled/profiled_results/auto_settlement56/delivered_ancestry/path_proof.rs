use super::*;

fn oid(hex: &str) -> Value {
    json!({"algorithm":"sha1","hex":hex})
}
fn name(s: &str) -> Value {
    json!({"encoding":"utf8","value":s})
}

pub(super) enum LaterPath {
    Intact,
    Reverted,
    #[cfg(feature = "supervisor_full_access")]
    Edited,
}

pub(super) fn history(held: &Held, later: LaterPath, truncate: bool) {
    let repo = Repo::new();
    std::fs::create_dir(repo.0.path().join("sub")).unwrap();
    let base = repo
        .write("old", "move\n")
        .write("exec", "x")
        .write("sub/edit", "old")
        .write("deleted", "d")
        .commit();
    std::fs::rename(repo.0.path().join("old"), repo.0.path().join("renamed")).unwrap();
    std::fs::remove_file(repo.0.path().join("deleted")).unwrap();
    let head = repo.write("sub/edit", "new").mode("exec", 0o755).commit();
    match later {
        LaterPath::Intact => {}
        LaterPath::Reverted => {
            repo.mode("exec", 0o644);
        }
        #[cfg(feature = "supervisor_full_access")]
        LaterPath::Edited => {
            repo.write("sub/edit", "later edit");
        }
    }
    let main = repo.write("unrelated", &"text\n".repeat(900_000)).commit();
    let patches = repo.history(&base, &head, &main);
    assert!(patches.1.len() > 4_194_304);
    held.history(patches);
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
    reads.insert(
        (
            "diff".into(),
            json!({"base":oid(&held.base),"target":oid(&held.head),"limit":128}).to_string(),
        ),
        json!({"truncated":false,"entries":paths}),
    );
    let mut todo = vec![(head, held.head.clone()), (main, MAIN.into())];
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
        for component in ["old", "renamed", "exec", "sub", "edit", "deleted"] {
            let exact: Vec<_> = entries
                .iter()
                .filter(|row| row["path"]["value"] == component)
                .collect();
            let params = json!({"oid":oid(&wire),"limit":1,"entry":{"encoding":"hex","value":hex::encode(component)}});
            reads.insert(
                ("tree".into(), params.to_string()),
                json!({"truncated":truncate && wire==MAIN,"entries":exact}),
            );
        }
    }
}

#[tokio::test]
async fn oversized_later_diff_checks_original_paths_and_settles_once() {
    let held = Box::pin(granted()).await;
    history(&held, LaterPath::Reverted, false);
    held.refused(held.receipt(Uuid::new_v4(), 0), observed::UNVERIFIABLE)
        .await;
    history(&held, LaterPath::Intact, true);
    held.refused(held.receipt(Uuid::new_v4(), 0), observed::UNVERIFIABLE)
        .await;
    assert_eq!(held.receipts().await, 0);
    history(&held, LaterPath::Intact, false);
    let body = held.receipt(Uuid::new_v4(), 0);
    let (a, b) = tokio::join!(held.observe(body.clone()), held.observe(body.clone()));
    assert!([&a, &b].iter().any(|r| r.0.is_success()), "{a:?}, {b:?}");
    let (status, result) = held.observe(body).await;
    assert!(status.is_success(), "{result}");
    assert_eq!(held.receipts().await, 1);
    assert_eq!(held.env.writes.load(Ordering::SeqCst), 1);
    assert!(!held.env.holds_task().await);
    let proof: Value = sqlx::query_scalar(
        "SELECT evidence->'patches' FROM delivery_ancestry_receipts WHERE report_id=$1",
    )
    .bind(held.env.report.report_id)
    .fetch_one(&held.env.f.db.pool().await)
    .await
    .unwrap();
    assert!(proof.get("later_sha256").is_none());
    let path_proof = &proof["later_path_proof"];
    assert_eq!(path_proof["kind"], "original_paths_v1");
    assert_eq!(path_proof["entries"].as_object().unwrap().len(), 5);
    assert_eq!(path_proof["entries"]["65786563"]["mode"], "100755");
    assert!(path_proof["entries"]["6f6c64"].is_null());
}
