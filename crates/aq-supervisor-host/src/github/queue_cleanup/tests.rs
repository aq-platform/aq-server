use super::*;
use journal::Pending;
use std::{collections::BTreeMap, sync::Mutex};

fn sha(ch: char) -> String {
    ch.to_string().repeat(40)
}

fn branch(pr: u64, base: char) -> String {
    format!("gh-readonly-queue/main/pr-{pr}-{}", sha(base))
}

fn run(id: u64, event: &str, name: &str, head: char) -> Value {
    json!({
        "id":id, "run_attempt":1,"event":event,"head_branch":name,"head_sha":sha(head),
        "repository":{"id":7},"head_repository":{"id":7},
        "status":"queued","conclusion":null,"updated_at":"2026-12-07T12:00:00Z",
    })
}

#[derive(Clone, Copy, Default)]
enum Fault {
    #[default]
    None,
    MissingActions,
    MissingRefs,
    PartialRunPage,
    PartialRefPage,
    StaleRefs,
    DeniedCancellation,
    RefRestored,
    RunChanged,
}

struct Remote {
    fault: Fault,
    refs: BTreeMap<String, String>,
    runs: Vec<Value>,
    reachable: BTreeSet<(String, String)>,
    calls: Vec<String>,
    scans: usize,
}

impl Gh for Mutex<Remote> {
    async fn call(&self, args: Vec<String>) -> Result<Reply> {
        assert_eq!(
            &args[..7],
            [
                "api",
                "--hostname",
                "github.com",
                "--include",
                "--method",
                &args[5],
                "--header",
            ]
        );
        assert_eq!(args[7], "Cache-Control: no-cache");
        let path = &args[8];
        let mut remote = self.lock().unwrap();
        remote.calls.push(format!("{} {path}", args[5]));
        let mut status = 200;
        let mut headers = String::new();
        let body = if path == "graphql" {
            remote.scans += 1;
            if matches!(remote.fault, Fault::RefRestored) && remote.scans == 2 {
                remote.refs.insert(branch(7, 'a'), sha('a'));
            }
            if matches!(remote.fault, Fault::StaleRefs) {
                headers.push_str("Age: 20\n");
            }
            let nodes: Vec<_> = remote
                .refs
                .iter()
                .map(|(name, sha)| {
                    json!({
                        "name":name,"target":{"oid":sha}
                    })
                })
                .collect();
            let total = nodes.len() + usize::from(matches!(remote.fault, Fault::PartialRefPage));
            json!({"data":{"repository":{
                "databaseId":7,"nameWithOwner":"Acme/widgets","defaultBranchRef":{"name":"main"},
                "refs":{"totalCount":total,"nodes":nodes,"pageInfo":{"hasNextPage":false,"endCursor":null}},
            }}})
        } else if path.contains("/git/matching-refs/") {
            if matches!(remote.fault, Fault::MissingRefs) {
                status = 503;
            }
            json!(remote.refs.iter().filter(|(name, _)| name.starts_with("gh-readonly-queue/"))
                .map(|(name, sha)| json!({"ref":format!("refs/heads/{name}"),"object":{"sha":sha,"type":"commit"}}))
                .collect::<Vec<_>>())
        } else if path.contains("/compare/") {
            assert!(path.ends_with("?per_page=1&page=2"), "{path}");
            let (candidate, head) = path
                .split("/compare/")
                .nth(1)
                .unwrap()
                .split('?')
                .next()
                .unwrap()
                .split_once("...")
                .unwrap();
            let reachable = remote
                .reachable
                .contains(&(candidate.to_owned(), head.to_owned()));
            json!({
                "status": if reachable { "ahead" } else { "diverged" },
                "base_commit":{"sha":candidate},
                "merge_base_commit":{"sha":if reachable {candidate.to_owned()} else {sha('0')}},
            })
        } else if path.contains("/actions/runs?") {
            if matches!(remote.fault, Fault::MissingActions) {
                status = 403;
            }
            let runs: Vec<_> = if path.contains("status=queued") {
                remote
                    .runs
                    .iter()
                    .filter(|run| run["status"] != "completed")
                    .cloned()
                    .collect()
            } else {
                vec![]
            };
            let page: usize = path.rsplit_once("&page=").unwrap().1.parse().unwrap();
            let start = (page - 1) * 5;
            if start + 5 < runs.len() {
                headers.push_str("Link: <https://api.github.com/next>; rel=\"next\"\n");
            }
            json!({
                "total_count":runs.len() + usize::from(matches!(remote.fault, Fault::PartialRunPage)),
                "workflow_runs":runs.iter().skip(start).take(5).collect::<Vec<_>>(),
            })
        } else if let Some((_, target)) = path.split_once("/actions/runs/") {
            let id: u64 = target.split('/').next().unwrap().parse().unwrap();
            if target.ends_with("/cancel") || target.ends_with("/force-cancel") {
                assert_eq!(args[5], "POST");
                if matches!(remote.fault, Fault::DeniedCancellation) {
                    status = 403;
                    json!({"message":"resource not accessible by integration"})
                } else {
                    status = 202;
                    if target.ends_with("/force-cancel") {
                        remote.finish(id, "cancelled");
                    }
                    Value::Null
                }
            } else {
                assert_eq!(args[5], "GET");
                let mut current = remote.runs.iter().find(|r| r["id"] == id).unwrap().clone();
                if matches!(remote.fault, Fault::RunChanged) {
                    current["run_attempt"] = json!(2);
                }
                current
            }
        } else {
            panic!("unexpected GitHub API call {path}");
        };
        let date = Utc::now().format("%a, %d %b %Y %H:%M:%S GMT");
        Ok(Reply {
            stdout: format!(
                "HTTP/2.0 {status} Fixture\nDate: {date}\nX-GitHub-Request-Id: fixture-id\n{headers}\n{body}"
            ),
            stderr: String::new(),
            code: i32::from(status >= 400),
        })
    }
}

impl Remote {
    fn finish(&mut self, id: u64, conclusion: &str) {
        let run = self.runs.iter_mut().find(|r| r["id"] == id).unwrap();
        run["status"] = json!("completed");
        run["conclusion"] = json!(conclusion);
    }
}

#[derive(Default)]
struct History(Mutex<BTreeMap<Uuid, Value>>);

impl Journal for History {
    async fn pending(&self, repo: u64) -> Result<Vec<Pending>> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .values()
            .filter(|v| v["repository_id"] == repo && v.get("terminal").is_none())
            .cloned()
            .map(serde_json::from_value)
            .collect::<serde_json::Result<_>>()?)
    }

    async fn claim(
        &self,
        id: Uuid,
        _: &str,
        run: &RunKey,
        evidence: Value,
        force: bool,
    ) -> Result<bool> {
        let mut entries = self.0.lock().unwrap();
        if force {
            let row = entries.get_mut(&id).unwrap();
            if row.get("force_evidence").is_some() || row.get("terminal").is_some() {
                return Ok(false);
            }
            row["force_evidence"] = evidence;
        } else {
            let std::collections::btree_map::Entry::Vacant(entry) = entries.entry(id) else {
                return Ok(false);
            };
            entry.insert(json!({
                "id":id,"run":run,"repository_id":run.repository.id,"normal_evidence":evidence
            }));
        }
        Ok(true)
    }

    async fn update(&self, id: Uuid, patch: Value) -> Result<()> {
        self.0
            .lock()
            .unwrap()
            .get_mut(&id)
            .unwrap()
            .as_object_mut()
            .unwrap()
            .extend(patch.as_object().unwrap().clone());
        Ok(())
    }
}

fn fixtures(fault: Fault) -> (Forge<Mutex<Remote>>, History) {
    let remote = Remote {
        fault,
        refs: BTreeMap::from([
            ("main".into(), sha('d')),
            (branch(7, 'b'), sha('b')),
            ("another-live-branch".into(), sha('e')),
        ]),
        runs: vec![run(1, "merge_group", &branch(7, 'a'), 'a')],
        reachable: BTreeSet::new(),
        calls: Vec::new(),
        scans: 0,
    };
    (
        Forge {
            gh: Mutex::new(remote),
            repo: "Acme/widgets".into(),
        },
        History::default(),
    )
}

fn cancellations(forge: &Forge<Mutex<Remote>>) -> Vec<String> {
    forge
        .gh
        .lock()
        .unwrap()
        .calls
        .iter()
        .filter(|call| call.ends_with("/cancel") || call.ends_with("/force-cancel"))
        .cloned()
        .collect()
}

#[tokio::test]
async fn rebuild_cancels_only_obsolete_attempt_and_records_later_terminal_outcome() {
    let (forge, journal) = fixtures(Fault::None);
    {
        let mut remote = forge.gh.lock().unwrap();
        remote.runs.extend([
            run(2, "merge_group", &branch(7, 'b'), 'b'),
            run(3, "merge_group", &branch(8, 'a'), 'b'),
            run(4, "merge_group", &branch(9, 'a'), 'd'),
            run(5, "pull_request", &branch(10, 'a'), 'a'),
            run(6, "push", &branch(11, 'a'), 'a'),
            run(7, "push", "main", 'd'),
            run(8, "merge_group", &branch(8, 'c'), 'c'),
            run(9, "merge_group", &branch(9, 'e'), 'e'),
            run(10, "merge_group", &branch(11, 'a'), 'f'),
            run(11, "merge_group", &branch(7, 'b'), '9'),
        ]);
        remote.reachable.insert((sha('c'), sha('b')));
        remote.reachable.insert((sha('f'), sha('d')));
    }

    let result = scan(&forge, &journal, false).await.unwrap();
    assert_eq!(result["runs"][0]["state"], "pending");
    assert_eq!(result["runs"][0]["cancellation"]["receipt"]["status"], 202);
    assert_eq!(
        cancellations(&forge),
        ["POST repos/Acme/widgets/actions/runs/1/cancel"]
    );
    {
        let remote = forge.gh.lock().unwrap();
        let cancel = remote
            .calls
            .iter()
            .position(|call| call.ends_with("/1/cancel"))
            .unwrap();
        assert_eq!(
            remote.calls[cancel - 3..cancel],
            [
                "POST graphql",
                "GET repos/Acme/widgets/git/matching-refs/heads/gh-readonly-queue",
                "GET repos/Acme/widgets/actions/runs/1",
            ]
        );
    }
    let row = journal.0.lock().unwrap().values().next().unwrap().clone();
    assert_eq!(row["normal_evidence"]["absent_branch"], branch(7, 'a'));
    assert_eq!(
        row["normal_evidence"]["live_queue_refs"][branch(7, 'b')],
        sha('b')
    );
    assert_eq!(row["normal_evidence"]["main_head"], sha('d'));

    let again = scan(&forge, &journal, false).await.unwrap();
    assert_eq!(again["runs"][0]["state"], "pending");
    forge.gh.lock().unwrap().finish(1, "cancelled");
    let settled = scan(&forge, &journal, false).await.unwrap();
    assert_eq!(settled["runs"][0]["status"], "completed");
    assert_eq!(settled["runs"][0]["conclusion"], "cancelled");
    scan(&forge, &journal, false).await.unwrap();
    assert_eq!(cancellations(&forge).len(), 1);
    assert_eq!(
        journal.0.lock().unwrap().values().next().unwrap()["terminal"]["conclusion"],
        "cancelled"
    );
}

#[tokio::test]
async fn missing_partial_or_stale_inventories_and_changed_refs_fail_closed() {
    for (fault, diagnostic) in [
        (Fault::MissingActions, "HTTP 403"),
        (Fault::MissingRefs, "HTTP 503"),
        (
            Fault::PartialRunPage,
            "workflow run inventory is incomplete",
        ),
        (Fault::PartialRefPage, "ref inventory is incomplete"),
        (Fault::StaleRefs, "read is stale"),
        (
            Fault::RefRestored,
            "ref inventory changed before cancellation",
        ),
    ] {
        let (forge, journal) = fixtures(fault);
        let error = scan(&forge, &journal, false).await.unwrap_err();
        assert!(error.to_string().contains(diagnostic), "{error}");
        assert!(cancellations(&forge).is_empty());
        assert!(journal.0.lock().unwrap().is_empty());
    }
    let (forge, journal) = fixtures(Fault::RunChanged);
    let result = scan(&forge, &journal, false).await.unwrap();
    assert_eq!(result["runs"][0]["state"], "run_changed");
    assert!(cancellations(&forge).is_empty());
}

#[tokio::test]
async fn rejected_cancel_and_failed_workflow_remain_visible_without_resubmission() {
    let (forge, journal) = fixtures(Fault::DeniedCancellation);
    let error = scan(&forge, &journal, false).await.unwrap_err();
    assert!(error.to_string().contains("HTTP 403"));
    let row = journal.0.lock().unwrap().values().next().unwrap().clone();
    assert_eq!(row["normal"]["status"], 403);
    assert!(
        row["normal"]["error"]
            .as_str()
            .unwrap()
            .contains("resource not accessible")
    );
    assert!(row.get("terminal").is_none());

    forge.gh.lock().unwrap().finish(1, "failure");
    let result = scan(&forge, &journal, true).await.unwrap();
    assert_eq!(result["runs"][0]["conclusion"], "failure");
    assert_eq!(result["runs"][0]["receipts"]["normal"]["status"], 403);
    assert_eq!(cancellations(&forge).len(), 1);
    assert!(
        forge
            .gh
            .lock()
            .unwrap()
            .calls
            .iter()
            .all(|call| !call.starts_with("DELETE"))
    );
}

#[tokio::test]
async fn force_requires_aged_receipt_and_fresh_identity_and_reachability() {
    let (forge, journal) = fixtures(Fault::None);
    scan(&forge, &journal, true).await.unwrap();
    scan(&forge, &journal, true).await.unwrap();
    assert_eq!(cancellations(&forge).len(), 1);
    journal.0.lock().unwrap().values_mut().next().unwrap()["normal"]["recorded_at"] =
        json!(Utc::now() - chrono::Duration::minutes(6));

    forge
        .gh
        .lock()
        .unwrap()
        .refs
        .insert(branch(7, 'c'), sha('a'));
    let kept = scan(&forge, &journal, true).await.unwrap();
    assert_eq!(kept["runs"][0]["state"], "advertised_ref");
    assert_eq!(cancellations(&forge).len(), 1);
    forge.gh.lock().unwrap().refs.remove(&branch(7, 'c'));

    let settled = scan(&forge, &journal, true).await.unwrap();
    assert_eq!(settled["runs"][0]["conclusion"], "cancelled");
    assert_eq!(
        cancellations(&forge)[1],
        "POST repos/Acme/widgets/actions/runs/1/force-cancel"
    );
    let row = journal.0.lock().unwrap().values().next().unwrap().clone();
    assert_eq!(row["force"]["status"], 202);
    assert_eq!(row["terminal"]["conclusion"], "cancelled");
}

#[tokio::test]
async fn database_retains_one_intent_per_run_attempt_and_terminal_evidence() {
    let db = aq_server::test_support::TestDb::create().await;
    drop(db.store().await);
    let pool = db.pool().await;
    let audit = Audit {
        pool: &pool,
        actor: Uuid::new_v4(),
        project: None,
    };
    let other = Audit {
        pool: &pool,
        actor: Uuid::new_v4(),
        project: None,
    };
    let obsolete: Run =
        serde_json::from_value(run(1, "merge_group", &branch(7, 'a'), 'a')).unwrap();
    let id = audit_id(&obsolete.key);
    let evidence = json!({"absent_branch":branch(7, 'a')});
    assert!(
        audit
            .claim(id, "Acme/widgets", &obsolete.key, evidence.clone(), false)
            .await
            .unwrap()
    );
    assert!(
        !other
            .claim(id, "Acme/widgets", &obsolete.key, evidence.clone(), false)
            .await
            .unwrap()
    );
    assert_eq!(audit.pending(7).await.unwrap().len(), 1);
    assert!(other.pending(7).await.unwrap().is_empty());
    audit
        .update(
            id,
            json!({"normal":{
                "status":202,"request_id":"test-receipt","error":null,
                "recorded_at":Utc::now() - chrono::Duration::minutes(6),
            }}),
        )
        .await
        .unwrap();
    assert!(audit.pending(7).await.unwrap()[0].force_ready());
    assert!(
        audit
            .claim(id, "Acme/widgets", &obsolete.key, evidence.clone(), true)
            .await
            .unwrap()
    );
    assert!(!audit.pending(7).await.unwrap()[0].force_ready());
    audit
        .update(
            id,
            json!({"terminal":{"status":"completed","conclusion":"cancelled"}}),
        )
        .await
        .unwrap();
    assert!(audit.pending(7).await.unwrap().is_empty());
    let saved: Value = sqlx::query_scalar("SELECT target FROM command_audit WHERE audit_id=$1")
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(saved["normal_evidence"], evidence);
    assert_eq!(saved["force_evidence"], evidence);
    assert_eq!(saved["normal"]["request_id"], "test-receipt");
    assert_eq!(saved["terminal"]["conclusion"], "cancelled");
}

// Responses recorded from api.github.com for aq-platform/aq-server on
// 2026-12-09, when gh queue-cleanup refused with "malformed GitHub inventory":
// run 48237296995 (pr-628, base 4d01703a) was left after #628 was removed
// from the queue, and run 48238957467 (pr-627) was still queued. The run was
// recorded after it was cancelled, so the inventory restores its in-progress
// state. GraphQL needs a credential, so its page is built from the recorded
// refs. The comparison of the obsolete run against the live queue head holds
// patches with escaped source such as `token: format!(\"...`, which the
// line-based credential scrubber cut into invalid JSON.
mod recorded {
    use super::*;
    use crate::{
        github::{execute_as, execute_raw},
        subscription::Identity,
    };

    const REPO: &str = "aq-platform/aq-server";
    const OBSOLETE: u64 = 48237296995;
    const CANDIDATE: &str = "b68ef3093c23729f38e44a3986bc6356196c861d";
    const QUEUE_HEAD: &str = "304f5fb02d0e10806a4c7ef9c5dac5c61fbf927b";
    const MAIN_HEAD: &str = "4d01703a020614161d05bfad3bea51d7c10ddd2c";
    const RUN: &str = include_str!("fixtures/run-48237296995.json");
    const RUNS: &str = include_str!("fixtures/runs-in_progress.json");
    // Expanded from the two recorded responses above: queued state restored,
    // live run IDs varied to exercise pagination; repository objects unchanged.
    const LARGE_RUNS: &str = include_str!("fixtures/runs-queued-large.json");
    const REFS: &str = include_str!("fixtures/matching-refs.json");
    const COMPARE_QUEUE: &str = include_str!("fixtures/compare-b68ef309-304f5fb0.json");
    const COMPARE_MAIN: &str = include_str!("fixtures/compare-b68ef309-4d01703a.json");

    fn obsolete_in_progress() -> Value {
        let mut run: Value = serde_json::from_str(RUN).unwrap();
        run["status"] = json!("in_progress");
        run["conclusion"] = Value::Null;
        run
    }

    /// Serves the recorded bodies through the proxy's real child-process
    /// path: `cat` of a file stands in for `gh api --include`.
    struct Recorded {
        dir: tempfile::TempDir,
        old_scrub: bool,
        large: bool,
        malformed_last_page: bool,
        large_comparison: bool,
        cancelled: Mutex<bool>,
        calls: Mutex<Vec<String>>,
    }

    impl Recorded {
        fn new(old_scrub: bool) -> Self {
            Self {
                dir: tempfile::tempdir().unwrap(),
                old_scrub,
                large: false,
                malformed_last_page: false,
                large_comparison: false,
                cancelled: Mutex::new(false),
                calls: Mutex::new(Vec::new()),
            }
        }

        fn body(&self, method: &str, path: &str) -> (u16, String) {
            let runs = format!("repos/{REPO}/actions/runs");
            if path == "graphql" {
                let refs: Value = serde_json::from_str(REFS).unwrap();
                let mut nodes = vec![json!({"name":"main","target":{"oid":MAIN_HEAD}})];
                for entry in refs.as_array().unwrap() {
                    let name = entry["ref"].as_str().unwrap().strip_prefix("refs/heads/");
                    nodes.push(json!({"name":name,"target":{"oid":entry["object"]["sha"]}}));
                }
                let id = obsolete_in_progress()["repository"]["id"].clone();
                let page = json!({"data":{"repository":{
                    "databaseId":id,"nameWithOwner":REPO,"defaultBranchRef":{"name":"main"},
                    "refs":{"totalCount":nodes.len(),"nodes":nodes,
                        "pageInfo":{"hasNextPage":false,"endCursor":null}},
                }}});
                (200, page.to_string())
            } else if path.ends_with("/git/matching-refs/heads/gh-readonly-queue") {
                (200, REFS.into())
            } else if let Some(query) = path.strip_prefix(&format!("{runs}?")) {
                if self.large {
                    if !query.contains("status=queued") {
                        return (200, json!({"total_count":0,"workflow_runs":[]}).to_string());
                    }
                    assert!(query.contains("per_page=5&"), "{query}");
                    let number: usize = query.rsplit_once("&page=").unwrap().1.parse().unwrap();
                    let mut page: Value = serde_json::from_str(LARGE_RUNS).unwrap();
                    let runs = page["workflow_runs"].as_array().unwrap();
                    page["workflow_runs"] = json!(
                        runs.iter()
                            .skip((number - 1) * 5)
                            .take(5)
                            .collect::<Vec<_>>()
                    );
                    let mut body = page.to_string();
                    assert!(body.len() < 100_000);
                    if self.malformed_last_page && number == 3 {
                        body.pop();
                    }
                    return (200, body);
                }
                if !query.contains("status=in_progress") {
                    return (200, json!({"total_count":0,"workflow_runs":[]}).to_string());
                }
                let mut page: Value = serde_json::from_str(RUNS).unwrap();
                page["workflow_runs"]
                    .as_array_mut()
                    .unwrap()
                    .insert(0, obsolete_in_progress());
                page["total_count"] = json!(2);
                (200, page.to_string())
            } else if path.contains("/compare/") {
                let recorded = if path.contains(QUEUE_HEAD) {
                    COMPARE_QUEUE
                } else {
                    assert!(path.contains(MAIN_HEAD), "{path}");
                    COMPARE_MAIN
                };
                let mut comparison: Value = serde_json::from_str(recorded).unwrap();
                if self.large_comparison {
                    comparison["files"] = json!([{
                        "filename": "large.patch", "patch": "x".repeat(110_000),
                    }]);
                    assert!(comparison.to_string().len() > 100_000);
                }
                if path.ends_with("&page=2") {
                    // GitHub sends files only on page one. Metadata is present
                    // even if this comparison has no second commit page.
                    comparison.as_object_mut().unwrap().remove("files");
                    comparison["commits"] = json!([]);
                    let body = comparison.to_string();
                    assert!(body.len() < 100_000);
                    (200, body)
                } else {
                    assert!(path.ends_with("?per_page=1"), "{path}");
                    // Preserve formatting for the historical scrubber fixture.
                    let mut body = if self.large_comparison {
                        comparison.to_string()
                    } else {
                        recorded.to_owned()
                    };
                    body.truncate(body.floor_char_boundary(100_001));
                    (200, body)
                }
            } else if path == format!("{runs}/{OBSOLETE}/cancel") {
                assert_eq!(method, "POST");
                *self.cancelled.lock().unwrap() = true;
                (202, String::new())
            } else if path == format!("{runs}/{OBSOLETE}")
                || path == format!("{runs}/{OBSOLETE}/attempts/1")
            {
                if *self.cancelled.lock().unwrap() {
                    (200, RUN.into())
                } else {
                    let mut run = obsolete_in_progress();
                    if self.large {
                        run["status"] = json!("queued");
                    }
                    (200, run.to_string())
                }
            } else {
                panic!("unexpected GitHub API call {method} {path}")
            }
        }
    }

    impl Gh for Recorded {
        async fn call(&self, args: Vec<String>) -> Result<Reply> {
            let (method, path) = (&args[5], &args[8]);
            self.calls.lock().unwrap().push(format!("{method} {path}"));
            let (status, body) = self.body(method, path);
            let date = Utc::now().format("%a, %d %b %Y %H:%M:%S GMT");
            let file = self.dir.path().join("reply");
            let next = if self.large && path.contains("status=queued") && !path.ends_with("&page=3")
            {
                "Link: <https://api.github.com/next>; rel=\"next\"\r\n"
            } else {
                ""
            };
            std::fs::write(
                &file,
                format!("HTTP/2.0 {status} OK\r\nDate: {date}\r\n{next}\r\n{body}"),
            )
            .unwrap();
            let args = [file.to_string_lossy().into_owned()];
            let cat = Path::new("/bin/cat");
            let token = "unused-test-token";
            if self.old_scrub {
                execute_as(cat, &args, token, Identity::current(), None).await
            } else {
                // The same call `Proxy` makes.
                execute_raw(cat, &args, token, Identity::current(), None).await
            }
        }
    }

    fn forge(old_scrub: bool) -> Forge<Recorded> {
        Forge {
            gh: Recorded::new(old_scrub),
            repo: REPO.into(),
        }
    }

    async fn first_comparison(forge: &Forge<Recorded>) -> forge::Http {
        let args = [
            "api".to_owned(),
            "--hostname".into(),
            "github.com".into(),
            "--include".into(),
            "--method".into(),
            "GET".into(),
            "--header".into(),
            "Cache-Control: no-cache".into(),
            format!("repos/{REPO}/compare/{CANDIDATE}...{QUEUE_HEAD}?per_page=1"),
        ];
        forge::Http::from_reply(forge.gh.call(args.into()).await.unwrap()).unwrap()
    }

    #[tokio::test]
    async fn recorded_obsolete_merge_group_run_is_cancelled() {
        let forge = forge(false);
        let journal = History::default();
        let result = scan(&forge, &journal, false).await.unwrap();
        assert_eq!(result["base"], "main");
        let runs = result["runs"].as_array().unwrap();
        assert_eq!(runs.len(), 2, "{result}");
        assert_eq!(runs[0]["run_id"], OBSOLETE);
        assert_eq!(runs[0]["cancellation"]["receipt"]["status"], 202);
        assert_eq!(runs[0]["conclusion"], "cancelled");
        assert_eq!(runs[1]["run_id"], 48238957467_u64);
        assert_eq!(runs[1]["state"], "advertised_ref");
        let calls = forge.gh.calls.lock().unwrap();
        assert!(calls.contains(&format!(
            "GET repos/{REPO}/compare/{CANDIDATE}...{QUEUE_HEAD}?per_page=1&page=2"
        )));
        assert_eq!(
            calls
                .iter()
                .filter(|call| call.ends_with("/cancel"))
                .collect::<Vec<_>>(),
            [&format!("POST repos/{REPO}/actions/runs/{OBSOLETE}/cancel")]
        );
        let row = journal.0.lock().unwrap().values().next().unwrap().clone();
        assert_eq!(
            row["normal_evidence"]["absent_branch"],
            obsolete_in_progress()["head_branch"]
        );
    }

    #[tokio::test]
    async fn large_comparison_omits_files_and_returns_cancellation_receipt() {
        let mut forge = forge(false);
        forge.gh.large_comparison = true;
        // Reproduce the proxy cap on page one, before exercising cleanup.
        let first = first_comparison(&forge).await;
        let error = first.decode::<Value>("comparison").unwrap_err().to_string();
        assert!(error.contains("truncated JSON"), "{error}");

        let journal = History::default();
        let result = scan(&forge, &journal, false).await.unwrap();
        let run = &result["runs"][0];
        assert_eq!(run["run_id"], OBSOLETE);
        assert_eq!(run["cancellation"]["receipt"]["status"], 202);
        assert_eq!(run["conclusion"], "cancelled");
        let row = journal.0.lock().unwrap().values().next().unwrap().clone();
        assert_eq!(row["normal"]["status"], 202);
    }

    #[tokio::test]
    async fn recorded_large_queued_page_is_paged_and_only_obsolete_run_is_cancelled() {
        assert!(LARGE_RUNS.len() > 100_000);
        let page: Value = serde_json::from_str(LARGE_RUNS).unwrap();
        let recorded_runs = page["workflow_runs"].as_array().unwrap();
        assert!(recorded_runs.len() > 7);
        assert!(recorded_runs.iter().all(|run| {
            let repository = run["head_repository"].as_object().unwrap();
            repository.len() == 46 && repository.contains_key("git_commits_url")
        }));
        // Also verify the existing bounded native reader keeps a full large body.
        let mut forge = forge(false);
        let file = forge.gh.dir.path().join("large");
        std::fs::write(&file, LARGE_RUNS).unwrap();
        let reply = execute_raw(
            Path::new("/bin/cat"),
            &[file.to_string_lossy().into_owned()],
            "unused-test-token",
            Identity::current(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(reply.stdout, LARGE_RUNS);

        forge.gh.large = true;
        let journal = History::default();
        let result = scan(&forge, &journal, false).await.unwrap();
        let runs = result["runs"].as_array().unwrap();
        assert_eq!(runs.len(), 11);
        assert_eq!(runs[0]["run_id"], OBSOLETE);
        assert_eq!(runs[0]["conclusion"], "cancelled");
        assert!(runs[1..].iter().all(|run| run["state"] == "advertised_ref"));
        let calls = forge.gh.calls.lock().unwrap();
        for page in 1..=3 {
            assert!(calls.contains(&format!(
                "GET repos/{REPO}/actions/runs?event=merge_group&status=queued&per_page=5&page={page}"
            )));
        }
        let cancellations: Vec<_> = calls
            .iter()
            .filter(|call| call.ends_with("/cancel"))
            .collect();
        assert_eq!(
            cancellations,
            [&format!("POST repos/{REPO}/actions/runs/{OBSOLETE}/cancel")]
        );
    }

    #[tokio::test]
    async fn malformed_later_queued_page_refuses_before_any_cancellation() {
        let mut forge = forge(false);
        forge.gh.large = true;
        forge.gh.malformed_last_page = true;
        let journal = History::default();
        let error = scan(&forge, &journal, false).await.unwrap_err().to_string();
        assert!(
            error.starts_with(
                "malformed GitHub queued workflow run inventory page 3: truncated JSON"
            ),
            "{error}"
        );
        assert!(
            forge
                .gh
                .calls
                .lock()
                .unwrap()
                .iter()
                .all(|call| !call.ends_with("/cancel"))
        );
        assert!(journal.0.lock().unwrap().is_empty());
    }

    // The root cause: the generic scrubber turned the recorded comparison into
    // invalid JSON. The refusal now names the response and the field.
    #[tokio::test]
    async fn scrubbed_recorded_comparison_was_the_malformed_inventory() {
        let error = first_comparison(&forge(true))
            .await
            .decode::<Value>(&format!("comparison {CANDIDATE}...{QUEUE_HEAD}"))
            .unwrap_err()
            .to_string();
        assert!(
            error.starts_with(&format!(
                "malformed GitHub comparison {CANDIDATE}...{QUEUE_HEAD}: invalid JSON at `files"
            )),
            "{error}"
        );
    }

    #[test]
    fn refusals_name_the_field_without_its_value() {
        let http = |body: &str| {
            forge::Http::from_reply(Reply {
                stdout: format!("HTTP/2.0 200 OK\n\n{body}"),
                stderr: String::new(),
                code: 0,
            })
            .unwrap()
        };
        let mut run = obsolete_in_progress();
        run["run_attempt"] = json!("private-value");
        let error = http(&run.to_string())
            .decode::<Run>("workflow run 1")
            .unwrap_err()
            .to_string();
        assert!(
            error.starts_with("malformed GitHub workflow run 1: unexpected value at `run_attempt`"),
            "{error}"
        );
        assert!(!error.contains("private-value"), "{error}");
        run["run_attempt"] = json!(1);
        run.as_object_mut().unwrap().remove("head_sha");
        let error = http(&run.to_string())
            .decode::<Run>("workflow run 1")
            .unwrap_err()
            .to_string();
        assert!(
            error.starts_with("malformed GitHub workflow run 1: missing field `head_sha` at"),
            "{error}"
        );
        let error = http(r#"{"total_count":1,"workflow_runs":[{"id":1}"#)
            .decode::<Value>("workflow run inventory")
            .unwrap_err()
            .to_string();
        assert!(error.contains("truncated JSON"), "{error}");
    }
}
