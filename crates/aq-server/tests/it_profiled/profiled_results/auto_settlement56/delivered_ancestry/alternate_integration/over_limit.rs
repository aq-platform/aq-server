//! Task 2c5918f3: task 7b6d5aa9's result (report 892cf20a, retained head
//! 2d8b5b5e) merged through its task branch's pull request #484 at an
//! owner-amended head, but `result.delivery.merged` refused it with "the
//! patch exceeds 4194304 bytes": its task branch had merged main before the
//! result was retained, so the patch from the lineage base carried main's
//! history. The original is now measured from the newest main the retained
//! head merged. The merge is recorded once, a replay answers the same
//! receipt, and the task completes. A revert is refused with its path named.
use super::*;
use common::supervisor::{supervised, supervisor_token};

const MERGED: &str = "result.delivery.merged";
/// The task branch head that merged: the retained head updated with main.
const UPDATED: &str = "1ae8a6341ae8a6341ae8a6341ae8a6341ae8a634";
/// Protected main just before the pull request merged.
const MAIN_BEFORE: &str = "f3ed8e8bf3ed8e8bf3ed8e8bf3ed8e8bf3ed8e8b";
/// The task branch's merge of main the retained head was made on.
const MERGE_OF_MAIN: &str = "deb6d69adeb6d69adeb6d69adeb6d69adeb6d69a";
/// The branch side of that merge (the result's earlier work).
const BRANCH: &str = "9cb8201c9cb8201c9cb8201c9cb8201c9cb8201c";
/// The main it merged: the result's own change is measured from here.
const MERGED_MAIN: &str = "10c96cd010c96cd010c96cd010c96cd010c96cd0";

/// Real commits standing for the fixture's object IDs.
struct History {
    base: String,
    merged_main: String,
    retained: String,
    intact: String,
    reverted: String,
}

/// base -> the result edits `lib.rs` -> main gains `large.txt` (over the
/// patch limit) and the branch merges it -> the retained head adds
/// `notes.md` -> main gains `other.txt`, the branch merges it again (intact),
/// or also puts `lib.rs` back (reverted).
fn history(repo: &Repo) -> History {
    let base = repo.write("lib.rs", "one\n").commit();
    repo.git(&["checkout", "-q", "-B", "task"]);
    repo.write("lib.rs", "two\n").commit();
    repo.git(&["checkout", "-q", "main"]);
    let large: String = (0..200_000)
        .map(|n| format!("line {n:08} of main\n"))
        .collect();
    assert!(large.len() > 4_194_304);
    let merged_main = repo.write("large.txt", &large).commit();
    repo.git(&["checkout", "-q", "task"]);
    repo.git(&["merge", "-q", "--no-ff", "--no-edit", "main"]);
    let retained = repo.write("notes.md", "attempt\n").commit();
    repo.git(&["checkout", "-q", "main"]);
    repo.write("other.txt", "later\n").commit();
    repo.git(&["checkout", "-q", "task"]);
    repo.git(&["merge", "-q", "--no-ff", "--no-edit", "main"]);
    let intact = repo.oid("HEAD");
    let reverted = repo.write("lib.rs", "one\n").commit();
    History {
        base,
        merged_main,
        retained,
        intact,
        reverted,
    }
}

#[test]
fn task_2c5918f3_a_task_branch_merge_over_the_patch_limit_is_recorded_once_and_completes() {
    common::on_large_stack(|| async {
        let c = Box::pin(Case::new(|_| Vec::new())).await;
        let task_pull = pull(484, &format!("aq/{}", c.id.task_id), UPDATED, &c.held.base);
        c.forge.lock().unwrap().task_pulls = vec![task_pull];
        let repo = Repo::new();
        let h = history(&repo);
        let diff = |a: &str, b: &str| repo.git(&["diff", "--binary", "--full-index", a, b]);
        let whole = diff(&h.base, &h.retained);
        assert!(whole.len() > 4_194_304, "the original is over the limit");
        let later = (c.id.head.clone(), UPDATED.to_owned());
        {
            let mut patches = c.held.git.patches.lock().unwrap();
            patches.insert((c.held.base.clone(), c.id.head.clone()), whole);
            patches.insert(
                (MERGED_MAIN.into(), c.id.head.clone()),
                diff(&h.merged_main, &h.retained),
            );
            patches.insert(later.clone(), diff(&h.retained, &h.reverted));
        }
        {
            let mut parents = c.held.git.parents.lock().unwrap();
            parents.insert(MAIN.into(), vec![MAIN_BEFORE.into(), UPDATED.into()]);
            parents.insert(c.id.head.clone(), vec![MERGE_OF_MAIN.into()]);
            parents.insert(
                MERGE_OF_MAIN.into(),
                vec![BRANCH.into(), MERGED_MAIN.into()],
            );
        }
        // The merged main does not hold the result's earlier work.
        c.held
            .git
            .ancestry
            .lock()
            .unwrap()
            .insert((BRANCH.into(), MERGED_MAIN.into()), false);

        let state = &c.held.env.f.state;
        let global = supervisor_token(state, &c.pool, None).await;
        let router = aq_server::build_worker_router_with_owner_app(
            state.clone(),
            aq_server::build_admin_router(state.clone()),
        );
        let params = || {
            json!({"project_id":c.id.project_id,"report_id":c.id.report_id,
                "revision":c.id.revision,"repository_id":c.id.repository_id,
                "operation_id":Uuid::new_v4(),"attempt_id":c.id.attempt_id,
                "assignment_generation":c.held.env.report.binding.assignment_generation})
        };
        let recorded = || async {
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM delivery_external_merges WHERE report_id=$1",
            )
            .bind(c.id.report_id)
            .fetch_one(&c.pool)
            .await
            .unwrap()
        };

        // The update put the result's own change back: refused by path, not size.
        let (status, out) = supervised(&router, &global, MERGED, params()).await;
        assert_eq!(status, StatusCode::CONFLICT, "{out}");
        let text = out.to_string();
        assert!(text.contains("delivered_change_reverted"), "{out}");
        assert!(text.contains("lib.rs"), "{out}");
        assert!(!text.contains("exceeds"), "{out}");
        assert_eq!(recorded().await, 0, "a refusal records nothing");
        assert!(c.held.env.holds_task().await);

        // The change survived the update: the merge is recorded.
        c.held
            .git
            .patches
            .lock()
            .unwrap()
            .insert(later, diff(&h.retained, &h.intact));
        let (status, out) = supervised(&router, &global, MERGED, params()).await;
        assert_eq!(status, StatusCode::OK, "{out}");
        let merged = &out["receipt"]["merged"];
        assert_eq!(
            (
                &merged["fit"],
                &merged["pull_request"],
                &merged["pull_request_head"]
            ),
            (&json!("updated"), &json!(484), &json!(UPDATED))
        );
        let patches = &merged["patches"];
        assert_eq!(patches["source_base"], json!(c.held.base));
        assert_eq!(
            patches["own_base"],
            json!({"commit":MERGED_MAIN,"merged_by":MERGE_OF_MAIN,"main_before_merge":MAIN_BEFORE})
        );
        assert_eq!(recorded().await, 1);

        // A repeated request answers the same receipt and records nothing.
        let (status, again) = supervised(&router, &global, MERGED, params()).await;
        assert_eq!(status, StatusCode::OK, "{again}");
        assert_eq!(again["receipt"], out["receipt"]);
        assert_eq!(recorded().await, 1);

        // Settlement completes the task as merged and releases the claim.
        let settled = settlement::complete_by_playbook(state, c.id.report_id)
            .await
            .unwrap();
        assert_eq!(
            settled,
            aq_playbook_domain::delivery_decisions::Settled::Completed
        );
        assert!(!c.held.env.holds_task().await);
    });
}
