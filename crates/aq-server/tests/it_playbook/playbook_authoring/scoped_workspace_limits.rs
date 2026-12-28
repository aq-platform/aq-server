use super::*;

/// The cases of each member of the live `delivery` family on 2026-12-24, the
/// parent first. Its compile was refused for bringing more than 256 files.
const CASES: [usize; 7] = [63, 6, 7, 14, 14, 7, 10];

/// Records member `id` as saved and active with `cases` cases.
async fn member(host: &Host, id: &str, cases: usize, parent_run: Option<i64>) -> i64 {
    let artifact: Value = serde_json::from_str(example("previous.artifact.json")).unwrap();
    let cases: Vec<Value> = (0..cases)
        .map(|i| json!({"name": format!("case {i}")}))
        .collect();
    sqlx::query_scalar(
        "INSERT INTO playbook_authoring_runs(source_id,source_revision,source_digest,facts_digest,
            record_digest,status,active,artifact_digest,artifact,markdown,case_files,created_at_ms,
            finished_at_ms,parent_run_id)
         VALUES($1,1,'before','before','before','saved',TRUE,$2,$3,$4,$5,1,2,$6) RETURNING id",
    )
    .bind(id)
    .bind(artifact["digest"].as_str())
    .bind(&artifact)
    .bind(parent_run.is_none().then_some("Before.\n"))
    .bind(Value::from(cases))
    .bind(parent_run)
    .fetch_one(&host.pool)
    .await
    .unwrap()
}

async fn set_limits(host: &Host, workspace_files: u64, workspace_bytes: u64) {
    let limits = authoring::Config {
        workspace_files,
        workspace_bytes,
        ..Default::default()
    };
    sqlx::query("UPDATE role_settings SET authoring_limits=$1 WHERE singleton")
        .bind(sqlx::types::Json(limits))
        .execute(&host.pool)
        .await
        .unwrap();
}

/// Authors a new text of the document; the files its agent was given, or why
/// the work was refused.
async fn compiled(host: &Host, revision: u64) -> Result<BTreeMap<String, String>, String> {
    let text = format!("{}\nRevision {revision}.\n", example("source.md"));
    host.document(NOTIFY).set(&text, revision, notify_facts());
    // Scoped playbooks read the stored description, not the host's document.
    sqlx::query("UPDATE playbook_sources SET description_markdown=$2 WHERE id=$1")
        .bind(NOTIFY)
        .bind(&text)
        .execute(&host.pool)
        .await
        .unwrap();
    let (run, task) = authored(host).await;
    match internal::get(&host.pool, task).await.unwrap() {
        Some(row) => Ok(row.request.agent.unwrap().files),
        None => Err(sqlx::query_scalar(
            "SELECT refusal FROM playbook_authoring_runs WHERE id=$1 AND status='failed'",
        )
        .bind(run)
        .fetch_one(&host.pool)
        .await
        .unwrap()),
    }
}

#[tokio::test]
async fn a_family_of_the_live_size_compiles_unless_the_settings_are_lower() {
    let (_db, host) = setup().await;
    notify_source(&host, example("source.md"), 1).await;
    let parent = member(&host, NOTIFY, CASES[0], None).await;
    for (i, cases) in CASES.into_iter().enumerate().skip(1) {
        let id = format!("{NOTIFY}.child-{i}");
        sqlx::query(
            "INSERT INTO playbook_sources(id,kind,binding,scope,purpose,judgment_purpose,commands,
                events,capabilities,facts,revision,updated_at_ms,parent_source_id,child_name)
             SELECT $2,kind,binding||'.'||$3,scope,purpose,judgment_purpose,commands,events,
                capabilities,facts,1,1,id,$3 FROM playbook_sources WHERE id=$1",
        )
        .bind(NOTIFY)
        .bind(&id)
        .bind(format!("child-{i}"))
        .execute(&host.pool)
        .await
        .unwrap();
        member(&host, &id, cases, Some(parent)).await;
    }

    let files = compiled(&host, 2).await.expect("the defaults take it");
    let cases = |p: &&String| p.starts_with("previous/") && p.contains("/cases/");
    assert_eq!(files.keys().filter(cases).count(), 121);
    assert!(files.len() > 256, "{}", files.len());

    set_limits(&host, 256, 0).await;
    let refused = compiled(&host, 3).await.unwrap_err();
    assert!(refused.contains("authoring_limits.workspace_files allows 256"));
    set_limits(&host, 0, 1_000).await;
    let refused = compiled(&host, 4).await.unwrap_err();
    assert!(refused.contains("authoring_limits.workspace_bytes allows 1000"));

    set_limits(&host, 0, 0).await;
    assert_eq!(compiled(&host, 5).await.unwrap().len(), files.len());
}
