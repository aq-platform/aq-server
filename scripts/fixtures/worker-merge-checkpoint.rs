// aq-server regression tests, run inside the verified worker test module.
/// A task behind main supplies the complete clean merge, including new migrations.
#[test]
fn clean_merge_checkpoint_includes_migrations_and_both_parents() {
    clean_merge_checkpoint(false, false);
}

#[test]
fn effect_unknown_merge_rereads_task_ref_and_retries_without_duplicate_commit() {
    clean_merge_checkpoint(true, true);
}

#[test]
fn effect_unknown_merge_rereads_task_ref_before_retry_when_commit_did_not_land() {
    clean_merge_checkpoint(true, false);
}

fn clean_merge_checkpoint(lose_reply: bool, record_before_failure: bool) {
    use aq_node_git::test_support::{self as git, Central};
    let central = Central::start();
    let initial = central.head("refs/heads/main").unwrap();
    let base = central.commit(
        "refs/heads/main",
        &initial,
        "a.txt",
        "first\n\nsecond\n\nthird\n",
    );
    let task = central.commit(
        "refs/heads/aq/merge-clean",
        &base,
        "a.txt",
        "task\n\nsecond\n\nthird\n",
    );
    std::fs::create_dir_all(central.dir.path().join("seed/migrations")).unwrap();
    let migration = "migrations/0001_new.sql";
    let main = central.commit("refs/heads/main", &base, migration, "SELECT 1;\n");
    let main = central.commit(
        "refs/heads/main",
        &main,
        "a.txt",
        "first\n\nsecond\n\nmain\n",
    );
    let state = tempfile::tempdir().unwrap();
    git::node(state.path())
        .seed(&git::remote(&central), Uuid::from_u128(7), &|| false)
        .unwrap();
    let node = Arc::new(git::config(state.path()).node(git::remote(&central)));
    let path = git::at(state.path(), 103);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let mut grant = central.grant("merge-clean", Some(task.clone()));
        grant.base = base;
        grant.allow_merge = true;
        node.start(Uuid::from_u128(103), path.clone(), grant)
            .await
            .unwrap();
        let (origin, seen) = recorder().await;
        let root = tempfile::tempdir().unwrap();
        let channel = open(&origin, root.path()).await;
        let (snapshot, at) = (node.clone(), path.clone());
        let calls = Arc::new(AtomicU64::new(0));
        channel.set_checkpoint(Arc::new(move |guard, record| {
            let (node, at) = (snapshot.clone(), at.clone());
            let lose_reply = lose_reply && calls.fetch_add(1, Ordering::SeqCst) == 0;
            Box::pin(async move {
                if lose_reply && !record_before_failure {
                    return Err(CheckpointError::PushFailed);
                }
                let commit = node
                    .checkpoint(
                        at,
                        record.map(|r| (r.message, r.merge)),
                        None,
                        move |tree| {
                            std::fs::create_dir_all(tree.join("migrations"))?;
                            std::fs::write(tree.join(migration), "SELECT 1;\n")?;
                            std::fs::write(tree.join("a.txt"), "task\n\nsecond\n\nmain\n")?;
                            Ok(())
                        },
                        guard,
                    )
                    .await
                    .map_err(|error| {
                        eprintln!("checkpoint error: {error:#}");
                        CheckpointError::PushFailed
                    })?;
                if lose_reply {
                    Err(CheckpointError::PushFailed)
                } else {
                    Ok(commit)
                }
            })
        }));
        let body = r#"{"message":"Merge main","merge":"main"}"#;
        if lose_reply {
            let (status, answer) =
                send(&channel.socket_path(), "POST", crate::COMMIT_PATH, body).await;
            let answer = json(answer.as_bytes());
            assert_eq!(status, 502);
            assert_eq!(answer["effect"], "unknown");
            assert_eq!(answer["cause_code"], "checkpoint_unconfirmed");
            Uuid::parse_str(answer["request_id"].as_str().unwrap()).unwrap();
            node.pushed(&path).await;
            let (fetcher, at) = (node.clone(), path.clone());
            channel.set_fetcher(Arc::new(move |guard, reference| {
                let (node, path) = (fetcher.clone(), at.clone());
                Box::pin(async move {
                    node.fetch(path, reference, |_, _| Ok(()), guard)
                        .await
                        .map_err(|_| CheckpointError::PushFailed)
                })
            }));
            // Re-read through the same channel available to the agent, rather
            // than treating an unknown effect as proof nothing was recorded.
            let (status, answer) = send(
                &channel.socket_path(),
                "POST",
                crate::FETCH_PATH,
                r#"{"ref":"aq/merge-clean"}"#,
            )
            .await;
            assert_eq!(status, 200, "{answer}");
            let landed = json(answer.as_bytes())["commit"]
                .as_str()
                .unwrap()
                .to_owned();
            if record_before_failure {
                assert_ne!(
                    landed, task,
                    "the merge landed despite the lost confirmation"
                );
            } else {
                assert_eq!(
                    landed, task,
                    "the task ref still points to the original head"
                );
            }
            let (status, answer) =
                send(&channel.socket_path(), "POST", crate::COMMIT_PATH, body).await;
            assert_eq!(status, 200, "{answer}");
            if record_before_failure {
                assert_eq!(
                    json(answer.as_bytes())["commit"],
                    landed,
                    "same snapshot is idempotent"
                );
            } else {
                assert_ne!(json(answer.as_bytes())["commit"], landed);
            }
            assert_eq!(
                git::git(
                    &path,
                    &[
                        "rev-list",
                        "--count",
                        &format!("{task}..HEAD"),
                        &format!("^{main}")
                    ]
                ),
                "1"
            );
        }
        let (status, answer) = send(&channel.socket_path(), "POST", crate::COMMIT_PATH, body).await;
        assert_eq!(status, 200, "{answer}");
        let answer = json(answer.as_bytes());
        let commit = answer["commit"].as_str().unwrap();
        node.pushed(&path).await;
        assert_eq!(
            central.head("refs/heads/aq/merge-clean").as_deref(),
            Some(commit)
        );
        assert_eq!(
            git::git(&path, &["show", "-s", "--format=%P", commit]),
            format!("{task} {main}")
        );
        assert_eq!(
            git::git(&path, &["show", &format!("{commit}:{migration}")]),
            "SELECT 1;"
        );
        assert_eq!(
            git::git(&path, &["show", &format!("{commit}:a.txt")]),
            "task\n\nsecond\n\nmain"
        );
        assert!(seen.lock().unwrap().is_empty());
        channel.stop().await.unwrap();
    });
}
