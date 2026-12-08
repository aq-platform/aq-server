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
            json!({
                "total_count":runs.len() + usize::from(matches!(remote.fault, Fault::PartialRunPage)),
                "workflow_runs":runs,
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
