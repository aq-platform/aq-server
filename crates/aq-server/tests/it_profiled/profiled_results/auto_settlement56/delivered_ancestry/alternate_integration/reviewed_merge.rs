//! Task d864d725: the owner merged the task branch's own pull request after
//! updating it with main, and the conflict resolutions edited the retained
//! hunks again (aq-server PR 1039, task add07564). The strict survival proof
//! refuses and names each overlapping path; a supervisor's per-path review on
//! the synced main head settles the result through `result.delivery.merged`,
//! and the receipt keeps the reviewer, the head and each path's evidence.
use super::*;
use common::supervisor::{supervised, supervisor_token};

const MERGED: &str = "result.delivery.merged";
/// The task branch head after the update with main.
const UPDATED: &str = "1039103910391039103910391039103910391039";

fn review(main: &str, paths: &[&str]) -> Value {
    let paths: serde_json::Map<_, _> = paths
        .iter()
        .map(|path| {
            let evidence = format!(
                "{path} on main {main} keeps the retained change; https://github.com/aq/fixture/pull/1039"
            );
            ((*path).to_owned(), json!({"verdict":"survives","evidence":evidence}))
        })
        .collect();
    json!({"synced_main":main,"paths":paths})
}

#[test]
fn d864d725_a_supervisor_review_settles_an_owner_merge_refused_for_overlapping_edits() {
    common::on_large_stack(|| async {
        let c = Box::pin(Case::new(|_| Vec::new())).await;
        let mut task_pull = pull(1039, &format!("aq/{}", c.id.task_id), UPDATED, &c.held.base);
        task_pull["html_url"] = json!("https://github.com/aq/fixture/pull/1039");
        c.forge.lock().unwrap().task_pulls = vec![task_pull];
        // The updated branch edited both retained hunks again.
        let later = c.repo.git(&[
            "diff",
            "--binary",
            "--full-index",
            &c.original,
            &c.mains["edited"],
        ]);
        c.held
            .git
            .patches
            .lock()
            .unwrap()
            .insert((c.id.head.clone(), UPDATED.into()), later);

        let state = &c.held.env.f.state;
        let global = supervisor_token(state, &c.pool, None).await;
        let router = aq_server::build_worker_router_with_owner_app(
            state.clone(),
            aq_server::build_admin_router(state.clone()),
        );
        let params = |review: Option<Value>| {
            let mut params = json!({"project_id":c.id.project_id,"report_id":c.id.report_id,
                "revision":c.id.revision,"repository_id":c.id.repository_id,
                "operation_id":Uuid::new_v4(),"attempt_id":c.id.attempt_id,
                "assignment_generation":c.held.env.report.binding.assignment_generation,
                "pull_request":1039});
            if let Some(review) = review {
                params["review"] = review;
            }
            params
        };
        let refuses = |out: &Value, reason: &str| {
            assert!(out.to_string().contains(reason), "{reason}: {out}");
        };

        // The strict proof still refuses, naming every overlapping path.
        let (status, out) = supervised(&router, &global, MERGED, params(None)).await;
        assert_eq!(status, StatusCode::CONFLICT, "{out}");
        refuses(&out, "delivery_unverifiable");
        for path in ["host_rejection.rs", "results.rs", "overlapping_paths"] {
            refuses(&out, path);
        }

        // Refusals: a path without a verdict or a stale main records nothing.
        let partial = review(MAIN, &["host_rejection.rs"]);
        let (status, out) = supervised(&router, &global, MERGED, params(Some(partial))).await;
        assert_eq!(status, StatusCode::CONFLICT, "{out}");
        refuses(&out, "review_verdict_missing");
        let both = ["host_rejection.rs", "results.rs"];
        let stale = review(&"6".repeat(40), &both);
        let (status, out) = supervised(&router, &global, MERGED, params(Some(stale))).await;
        assert_eq!(status, StatusCode::CONFLICT, "{out}");
        refuses(&out, "review_main_stale");
        let recorded: i64 =
            sqlx::query_scalar("SELECT count(*) FROM delivery_external_merges WHERE report_id=$1")
                .bind(c.id.report_id)
                .fetch_one(&c.pool)
                .await
                .unwrap();
        assert_eq!(recorded, 0, "a refused review records nothing");
        assert!(c.held.env.holds_task().await);

        // The complete review on synced main records the merge.
        let accepted = params(Some(review(MAIN, &both)));
        let (status, out) = supervised(&router, &global, MERGED, accepted.clone()).await;
        assert_eq!(status, StatusCode::OK, "{out}");
        let merged = &out["receipt"]["merged"];
        assert_eq!(merged["fit"], "updated");
        assert_eq!(merged["pull_request"], 1039);
        assert_eq!(merged["pull_request_head"], UPDATED);
        let audit = &merged["patches"]["review"];
        assert_eq!(audit["reviewer"], out["receipt"]["actor_id"]);
        assert_eq!(audit["synced_main"], MAIN);
        assert_eq!(
            audit["pull_request_url"],
            "https://github.com/aq/fixture/pull/1039"
        );
        for path in both {
            assert_eq!(audit["paths"][path]["verdict"], "survives", "{path}");
            assert_eq!(
                audit["paths"][path]["evidence"],
                accepted["review"]["paths"][path]["evidence"]
            );
        }
        // A replay answers the same receipt.
        let (status, again) = supervised(&router, &global, MERGED, accepted).await;
        assert_eq!(status, StatusCode::OK, "{again}");
        assert_eq!(again["receipt"], out["receipt"]);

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
