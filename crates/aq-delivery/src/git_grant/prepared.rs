//! Custody for independent delivery only. A retry can push the merge made
//! during checkout without producing any edits. Keep the original report and
//! identify the exact source tree in protected history. Never publish this
//! ref or attribute the independent edits to this attempt.
use crate::{
    commands::{GitTarget, SocketGit, task_branch},
    main_sync::{MainSync, commit_contains},
    offer_source::read,
    source_checks::{Repository, commit_matches, hex40, retention_holds},
};
use aq_admission::transport::{ProcessOutcome, ResultReport, StopReason};
use serde_json::{Value, json};
use sqlx::PgConnection;
use std::{path::Path, time::Duration};
use uuid::Uuid;

pub async fn retained_checkout(
    db: &mut PgConnection,
    socket: &Path,
    task: Uuid,
    report: &ResultReport,
    main: &MainSync,
    delivered: &str,
) -> sqlx::Result<Option<Value>> {
    let done = super::unchanged::eligible(report);
    let blocked = matches!(report.outcome, ProcessOutcome::Failed)
        && report
            .conclusion
            .as_str()
            .starts_with("Outcome: blocked; Changes: none; Copied: none; ");
    if !main.validate()
        || !hex40(delivered)
        || !(blocked || done)
        || !matches!(report.stop.reason, StopReason::Reconciliation)
        || !report.source_receipt_ids.is_empty()
        || !report.pending_effect_ids.is_empty()
        || report.supersedes.is_some()
    {
        return Ok(None);
    }
    let reference = task_branch(task);
    let refs_only = |launch: &str| {
        crate::binding_refs::refs_only_sql(
            "g.repository_id",
            &format!(
                "({launch}.execution_spec#>>'{{source,repository_binding_generation}}')::bigint"
            ),
            "$7::bigint",
        )
    };
    let sql = include_str!("prepared.sql")
        .replace("{same_launch}", &refs_only("l"))
        .replace("{same_prior}", &refs_only("pl"));
    let rows = sqlx::query_as::<_, (String, String, Uuid)>(&sql)
        .bind(report.binding.attempt_id)
        .bind(task)
        .bind(report.report_id)
        .bind(main.repository_id)
        .bind(&reference)
        .bind(main.project_id.to_string())
        .bind(i64::try_from(main.binding_generation).unwrap_or(-1))
        .bind(done)
        .fetch_all(db)
        .await?;
    let [(lease, base, prior)] = rows.as_slice() else {
        return Ok(None);
    };
    if !hex40(lease) || !hex40(base) {
        return Ok(None);
    }
    Ok(verify(socket, &reference, main, delivered, (lease, base, *prior)).await)
}

async fn verify(
    socket: &Path,
    reference: &str,
    main: &MainSync,
    delivered: &str,
    (lease, base, prior): (&str, &str, Uuid),
) -> Option<Value> {
    let repo = Repository {
        id: main.repository_id,
        generation: main.binding_generation,
    };
    let target = GitTarget {
        repository_id: repo.id,
        binding_generation: repo.generation,
    };
    let git = SocketGit::new(socket);
    // Share one short deadline across the bounded, local read-only checks.
    let check = async {
        let head = git.show_ref(&target, reference).await.ok()??;
        let prepared = inspect(socket, repo, &head).await?;
        let parents = json!([oid(lease), oid(base)]);
        if head != lease && (lease == base || prepared["parents"] != parents) {
            return None;
        }
        let retained = read(
            socket,
            repo,
            "retention.inspect",
            json!({"handle_id":main.retention_handle,"limit":1}),
        )
        .await
        .ok()?;
        if !retention_holds(&retained, main.retention_handle, repo, &main.head) {
            return None;
        }
        // The caller independently verified delivered is on retained main.
        // When the checkout already included the base, there was no merge
        // to push. Prove the predecessor's exact commit remains retained.
        if head == lease {
            if (base != lease && !commit_contains(socket, &target, base, lease).await.ok()?)
                || !commit_contains(socket, &target, lease, delivered)
                    .await
                    .ok()?
                || git.show_ref(&target, reference).await.ok()?? != head
            {
                return None;
            }
            return Some(json!({"repository_id":repo.id,"generation":repo.generation,
                "task_ref":reference,"inherited_lease":lease,"base":base,
                "predecessor_report":prior,"tree":prepared["tree"],"retained_commit":lease,
                "delivered_head":delivered,"protected_head":main.head,"handle":main.retention_handle}));
        }
        // Follow only the PR side of the merge, then first parents of edits.
        let merge = inspect(socket, repo, delivered).await?;
        let mut current = parent(&merge, 2, 1)?;
        for _ in 0..8 {
            let commit = inspect(socket, repo, &current).await?;
            if same_source(&prepared, &commit, &parents) {
                if git.show_ref(&target, reference).await.ok()?? != head {
                    return None;
                }
                return Some(json!({"repository_id":repo.id,"generation":repo.generation,
                    "task_ref":reference,"prepared_head":head,"parents":parents,
                    "predecessor_report":prior,"tree":commit["tree"],"retained_commit":current,
                    "delivered_head":delivered,"protected_head":main.head,"handle":main.retention_handle}));
            }
            current = parent(&commit, 1, 0)?;
        }
        None
    };
    tokio::time::timeout(Duration::from_secs(2), check)
        .await
        .ok()
        .flatten()
}

fn oid(hex: &str) -> Value {
    json!({"algorithm":"sha1","hex":hex})
}

async fn inspect(socket: &Path, repo: Repository, hex: &str) -> Option<Value> {
    if !hex40(hex) {
        return None;
    }
    let value = read(socket, repo, "inspect", json!({"oid":oid(hex)}))
        .await
        .ok()?;
    commit_matches(&value, hex).then_some(value)
}

fn parent(commit: &Value, count: usize, index: usize) -> Option<String> {
    let parents = commit["parents"].as_array()?;
    let hex = parents.get(index)?["hex"].as_str()?;
    (parents.len() == count && hex40(hex) && parents[index] == oid(hex)).then(|| hex.into())
}

fn same_source(prepared: &Value, commit: &Value, parents: &Value) -> bool {
    prepared["parents"] == *parents
        && commit["parents"] == *parents
        && prepared["tree"] == commit["tree"]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn custody_requires_the_exact_tree_and_both_ordered_parents() {
        let lease = oid(&"a".repeat(40));
        let base = oid(&"b".repeat(40));
        let parents = json!([lease, base]);
        let a = json!({"tree":oid(&"c".repeat(40)),"parents":parents});
        assert!(same_source(&a, &a, &parents));
        for other in [
            json!([base, lease]),
            json!([lease]),
            json!([lease, base, lease]),
            Value::Null,
        ] {
            let mut b = a.clone();
            b["parents"] = other;
            assert!(!same_source(&a, &b, &parents));
            assert!(!same_source(&b, &a, &parents));
        }
        let mut b = a.clone();
        b["tree"] = oid(&"d".repeat(40));
        assert!(!same_source(&a, &b, &parents));
        assert_eq!(parent(&a, 2, 1), Some("b".repeat(40)));
        assert_eq!(parent(&a, 1, 0), None);
    }

    #[tokio::test]
    async fn only_a_stable_checkout_with_an_active_retained_twin_has_custody() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let tmp = tempfile::tempdir().unwrap();
        let main = MainSync {
            schema_version: 1,
            project_id: Uuid::new_v4(),
            repository_id: Uuid::new_v4(),
            binding_generation: 1,
            reference: "refs/heads/main".into(),
            head: "f".repeat(40),
            retention_handle: Uuid::new_v4(),
            synced_at_ms: 1,
        };
        let reference = task_branch(Uuid::new_v4());
        let prior = Uuid::new_v4();
        for scenario in [
            "ok",
            "gone",
            "moved",
            "extra_edit",
            "foreign_base",
            "lease",
            "lease_moved",
            "lease_unrelated",
            "lease_missing",
            "lease_gone",
            "lease_base",
            "lease_base_moved",
            "lease_base_missing",
            "lease_base_gone",
        ] {
            let socket = tmp.path().join(scenario);
            let listener = tokio::net::UnixListener::bind(&socket).unwrap();
            let serve = tokio::spawn(async move {
                let mut seen = false;
                while let Ok((stream, _)) = listener.accept().await {
                    let mut stream = BufReader::new(stream);
                    let mut line = String::new();
                    stream.read_line(&mut line).await.unwrap();
                    let request: Value = serde_json::from_str(&line).unwrap();
                    let p = &request["params"];
                    let id = |c: &str| oid(&c.repeat(40));
                    let result = match request["operation"].as_str().unwrap() {
                        "ref.show" => {
                            let changed = seen && scenario.ends_with("moved");
                            seen = true;
                            json!({"ref":p["ref"],"oid":id(if changed {"9"} else if scenario.starts_with("lease") {"a"} else {"1"})})
                        }
                        "retention.inspect" => json!({"version":1,"id":p["handle_id"],
                            "repository_id":request["repository_id"],"binding_generation":1,"generation":1,
                            "state":if scenario.ends_with("gone") {"released"} else {"active"},
                            "refs":[{"name":"refs/aq/retained","oid":"f".repeat(40)}],
                            "release_operation":null,"release_reason":null}),
                        "contains" => {
                            let contains = (p["ancestor"] == id("b")
                                && p["descendant"] == id("a")
                                && scenario != "lease_unrelated")
                                || (p["ancestor"] == id("a")
                                    && p["descendant"] == id("2")
                                    && !scenario.ends_with("missing"));
                            json!({"contains":contains,"semantics":"strict_commit_ancestry_v1"})
                        }
                        "inspect" => {
                            let (tree, parents) = match &p["oid"]["hex"].as_str().unwrap()[..1] {
                                "a" => ("e", vec![id("b")]),
                                "1" => ("c", vec![id("a"), id("b")]),
                                "2" => ("d", vec![id("7"), id("3")]),
                                "3" => ("d", vec![id("4")]),
                                "4" => (
                                    if scenario == "extra_edit" { "d" } else { "c" },
                                    vec![
                                        id("a"),
                                        id(if scenario == "foreign_base" { "7" } else { "b" }),
                                    ],
                                ),
                                _ => panic!("unexpected lookup"),
                            };
                            json!({"oid":p["oid"],"tree":id(tree),"parents":parents})
                        }
                        _ => panic!("unexpected operation"),
                    };
                    let reply = json!({"protocol_version":1,"request_id":request["request_id"],"ok":true,"result":result});
                    stream
                        .get_mut()
                        .write_all(format!("{reply}\n").as_bytes())
                        .await
                        .unwrap();
                }
            });
            let proof = verify(
                &socket,
                &reference,
                &main,
                &"2".repeat(40),
                (
                    &"a".repeat(40),
                    &if scenario.starts_with("lease_base") {
                        "a"
                    } else {
                        "b"
                    }
                    .repeat(40),
                    prior,
                ),
            )
            .await;
            serve.abort();
            assert!(serve.await.unwrap_err().is_cancelled());
            assert_eq!(
                proof.is_some(),
                matches!(scenario, "ok" | "lease" | "lease_base"),
                "{scenario}"
            );
            if matches!(scenario, "lease" | "lease_base") {
                let proof = proof.unwrap();
                assert_eq!(proof["retained_commit"], "a".repeat(40));
                assert_eq!(proof["predecessor_report"], json!(prior));
                assert!(proof.get("prepared_head").is_none());
                continue;
            }
            if let Some(proof) = proof {
                assert_eq!(proof["retained_commit"], "4".repeat(40));
                assert_eq!(proof["prepared_head"], "1".repeat(40));
            }
        }
    }
}
