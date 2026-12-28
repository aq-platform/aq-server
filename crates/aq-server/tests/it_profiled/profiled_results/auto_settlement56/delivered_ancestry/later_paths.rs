//! Task e0930d7f (aq-server PR 1090, result d8ed6186): the exact retained
//! head merged into main, and main then moved on by far more than one
//! `diff.patch` serves. The task branch had merged main itself, so its change
//! from the retained base names more than 128 paths: the tree-entry proof's
//! listing is truncated, which was refused as "aq-git answered outside the
//! diff.patch contract". The later edits are now read path-scoped over the
//! change's own paths and judged like the full later patch. A refusal that
//! remains names the path, or the read and its exact failure.
use super::*;

/// Paths the task branch carries from its own merge of main.
const MERGED_PATHS: usize = 130;

/// A real history of that shape. The wire commits stay the fixture's
/// (`held.base`, `held.head`, [`MAIN`]); the patches are real Git output.
struct Shape {
    original: Vec<u8>,
    later: Vec<u8>,
    /// Every path the original changed, sorted as `diff.patch.paths` names them.
    paths: Vec<String>,
    /// The later patch restricted to `paths`.
    scoped: Vec<u8>,
}

fn document() -> String {
    (1..=40).map(|line| format!("Line {line}\n")).collect()
}

/// `later_doc` edits the document on main after the retained head merged.
fn shape(later_doc: impl Fn(&str) -> String) -> Shape {
    let repo = Repo::new();
    std::fs::create_dir(repo.0.path().join("merged")).unwrap();
    let base = repo.write("doc", &document()).commit();
    // The task's own change, then the task branch merges main.
    repo.git(&["checkout", "-q", "-b", "task"]);
    repo.write("doc", &document().replace("Line 5\n", "Task edit\n"))
        .commit();
    repo.git(&["checkout", "-q", "main"]);
    for i in 0..MERGED_PATHS {
        repo.write(&format!("merged/{i:03}"), &format!("main {i}\n"));
    }
    repo.commit();
    repo.git(&["checkout", "-q", "task"]);
    repo.git(&["merge", "-q", "--no-edit", "main"]);
    let head = repo.oid("HEAD");
    // Main merges the exact retained head, then moves on: many unrelated
    // commits (over 4 MiB in all) and the given edit of the task's file.
    repo.git(&["checkout", "-q", "main"]);
    repo.git(&["merge", "-q", "--no-ff", "--no-edit", &head]);
    for i in 0..12 {
        repo.write(&format!("later-{i:02}"), &format!("{i}\n").repeat(200_000))
            .commit();
    }
    let edited = later_doc(&std::fs::read_to_string(repo.0.path().join("doc")).unwrap());
    let main = repo.write("doc", &edited).commit();
    let (original, later) = repo.history(&base, &head, &main);
    assert!(
        later.len() > 4_194_304,
        "later main is over the patch bound"
    );
    let mut paths: Vec<String> =
        String::from_utf8(repo.git(&["diff", "--name-only", &base, &head]))
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
    paths.sort();
    assert_eq!(paths.len(), MERGED_PATHS + 1, "over the 128-path listing");
    let mut scoped = vec!["diff", "--binary", "--full-index", &head, &main, "--"];
    scoped.extend(paths.iter().map(String::as_str));
    let scoped = repo.git(&scoped);
    assert!(scoped.len() < 4096);
    Shape {
        original,
        later,
        paths,
        scoped,
    }
}

impl Held {
    /// Serves `shape` under the fixture's wire commits, with or without
    /// `diff.patch.paths`. The change's path listing is truncated at 128 like
    /// aq-git's.
    fn serve(&self, shape: &Shape, path_patches: bool) {
        self.history((shape.original.clone(), shape.later.clone()));
        let later = (self.head.clone(), MAIN.to_owned());
        let mut served = self.git.path_patches.lock().unwrap();
        served.clear();
        if path_patches {
            served.insert(later, (shape.paths.clone(), shape.scoped.clone()));
        }
        let oid = |hex: &str| json!({"algorithm":"sha1","hex":hex});
        let rows: Vec<Value> = shape.paths[..128]
            .iter()
            .map(|path| json!({"status":"M","path":{"encoding":"utf8","value":path}}))
            .collect();
        self.git.path_reads.lock().unwrap().insert(
            (
                "diff".into(),
                json!({"base":oid(&self.base),"target":oid(&self.head),"limit":128}).to_string(),
            ),
            json!({"truncated":true,"entries":rows}),
        );
    }
}

/// The JSON detail of a `delivery_ancestry_unverifiable` refusal.
fn unverifiable(answer: &Value) -> Value {
    let prefix = format!(
        "delivery ancestry observation refused: {} ",
        observed::UNVERIFIABLE
    );
    let message = answer
        .as_object()
        .into_iter()
        .flat_map(|o| o.values())
        .filter_map(Value::as_str)
        .find_map(|text| text.strip_prefix(prefix.as_str()))
        .unwrap_or_else(|| panic!("no unverifiable refusal: {answer}"));
    serde_json::from_str(message).unwrap()
}

#[tokio::test]
async fn a_merged_head_far_behind_main_settles_once_from_its_own_paths() {
    let held = Box::pin(granted()).await;
    let shape = shape(|doc| doc.replace("Line 35\n", "Later edit\n"));

    // An aq-git without path-scoped patches leaves only the tree-entry proof,
    // whose listing of the 131 changed paths is truncated: refused by name.
    held.serve(&shape, false);
    let (status, answer) = held.observe(held.receipt(Uuid::new_v4(), 0)).await;
    assert_eq!(status, axum::http::StatusCode::CONFLICT, "{answer}");
    assert_eq!(
        unverifiable(&answer),
        json!({"read":"original_paths","base":held.base,"target":held.head,
            "why":"the path proof is incomplete: the original change lists more than 128 paths",
            "later_paths":"aq-git does not offer diff.patch.paths"})
    );
    assert!(
        !answer
            .to_string()
            .contains("outside the diff.patch contract"),
        "{answer}"
    );
    assert_eq!(held.receipts().await, 0);
    assert!(held.env.holds_task().await);

    // With path-scoped patches the later edits of the change's own paths are
    // judged: a disjoint edit of the task's file keeps the change.
    held.serve(&shape, true);
    held.git.requests.lock().unwrap().clear();
    let operation = Uuid::new_v4();
    let (status, first) = held.observe(held.receipt(operation, 0)).await;
    assert_eq!(status, axum::http::StatusCode::OK, "{first}");
    assert_eq!(first["verdict"], "delivered");
    assert_eq!(first["settlement"]["settled"], "completed", "{first}");
    assert_eq!(held.decision().await.as_deref(), Some("completed"));
    assert_eq!(
        held.git.operations(),
        [
            "contains",
            "capabilities",
            "diff.patch",
            "capabilities",
            "diff.patch",
            "capabilities",
            "diff.patch.paths"
        ],
        "the full later patch is refused over the bound, then read path-scoped"
    );
    let patches: Value = sqlx::query_scalar(
        "SELECT evidence->'patches' FROM delivery_ancestry_receipts WHERE report_id=$1",
    )
    .bind(held.env.report.report_id)
    .fetch_one(&held.env.f.db.pool().await)
    .await
    .unwrap();
    assert_eq!(
        patches["original_sha256"],
        Digest::of(&shape.original).as_str()
    );
    assert_eq!(patches["later_sha256"], Digest::of(&shape.scoped).as_str());
    let mut selection = Vec::new();
    for path in &shape.paths {
        selection.extend_from_slice(path.as_bytes());
        selection.push(0);
    }
    assert_eq!(
        patches["later_paths_selection_sha256"],
        Digest::of(&selection).as_str()
    );

    // Delivery is recorded once: the same or a new request answers the same
    // receipt with no further read or Graph write.
    let reads = held.git.operations();
    let (status, again) = held.observe(held.receipt(operation, 0)).await;
    assert_eq!(status, axum::http::StatusCode::OK, "{again}");
    assert_eq!(again, first);
    let (status, other) = held.observe(held.receipt(Uuid::new_v4(), 0)).await;
    assert_eq!(status, axum::http::StatusCode::OK, "{other}");
    assert_eq!(other["delivery"], first["delivery"]);
    assert_eq!(held.git.operations(), reads);
    assert_eq!(held.receipts().await, 1);
    assert_eq!(held.env.writes.load(Ordering::SeqCst), 1);
    assert!(!held.env.holds_task().await);
}

#[tokio::test]
async fn a_later_edit_of_the_changed_lines_is_refused_by_path() {
    let held = Box::pin(granted()).await;
    let shape = shape(|doc| doc.replace("Task edit\n", "Rewritten later\n"));
    held.serve(&shape, true);
    // aq-git refuses the full later read with a code of its own (a Git
    // output limit): still read path-scoped, never a contract violation.
    held.git
        .patch_refusals
        .lock()
        .unwrap()
        .insert((held.head.clone(), MAIN.to_owned()), "git_output_limit");
    let (status, answer) = held.observe(held.receipt(Uuid::new_v4(), 0)).await;
    assert_eq!(status, axum::http::StatusCode::CONFLICT, "{answer}");
    assert_eq!(
        unverifiable(&answer),
        json!({"path":"doc","why":"the same file changed again later"})
    );
    assert!(
        held.git
            .operations()
            .iter()
            .any(|op| op == "diff.patch.paths")
    );
    assert_eq!(held.receipts().await, 0);
    assert_eq!(held.decision().await, None);
    assert_eq!(held.env.writes.load(Ordering::SeqCst), 0);
    assert!(held.env.holds_task().await);

    // A patch read that fails names the read, its commits and the failure.
    held.git
        .patch_refusals
        .lock()
        .unwrap()
        .insert((held.base.clone(), held.head.clone()), "object_unavailable");
    let (status, answer) = held.observe(held.receipt(Uuid::new_v4(), 0)).await;
    assert_eq!(status, axum::http::StatusCode::CONFLICT, "{answer}");
    assert_eq!(
        unverifiable(&answer),
        json!({"read":"original","base":held.base,"target":held.head,
            "why":"aq-git does not hold the base or target commit"})
    );
    assert_eq!(held.receipts().await, 0);
}
