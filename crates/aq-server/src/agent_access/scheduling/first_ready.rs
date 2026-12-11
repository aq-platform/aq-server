//! Optional Graph first-ready evidence, outside scheduling's node identity.
use serde_json::Value;
use sqlx::PgPool;
use tokio::sync::Semaphore;
use uuid::Uuid;

pub(super) struct Evidence {
    task: Uuid,
    at_ms: i64,
    class: Option<String>,
}

/// Remove the opt-in fields before comparing the ready node with its context.
/// The caller still validates the full node page and workspace before writing.
pub(super) fn take(page: &mut Value, received_ms: u64) -> Vec<Evidence> {
    page.get_mut("items")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
        .filter_map(|node| {
            let node = node.as_object_mut()?;
            let at = node.remove("first_ready_at");
            let class = node.remove("first_ready_work_class");
            let at_ms = parse_ms(&at?)?;
            let created_ms = parse_ms(node.get("created_at")?)?;
            if at_ms <= 0 || at_ms < created_ms || (at_ms as u64) > received_ms {
                return None;
            }
            let task = node.get("id")?.as_str()?.parse().ok()?;
            let class = match class {
                None => None,
                Some(class) => {
                    let class = class.as_str()?;
                    if !(1..=128).contains(&class.chars().count())
                        || class.chars().any(char::is_control)
                    {
                        return None;
                    }
                    Some(class.to_owned())
                }
            };
            Some(Evidence { task, at_ms, class })
        })
        .collect()
}

fn parse_ms(value: &Value) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(value.as_str()?)
        .ok()
        .map(|at| at.timestamp_millis())
}

// A shared, bounded queue keeps Graph observations from waiting on storage.
// Only one background job can acquire a database connection at a time.
static PENDING: Semaphore = Semaphore::const_new(32);
static WRITER: Semaphore = Semaphore::const_new(1);

pub(super) fn enqueue(pool: &PgPool, project: Uuid, workspace: Uuid, evidence: Vec<Evidence>) {
    if evidence.is_empty() {
        return;
    }
    let Ok(pending) = PENDING.try_acquire() else {
        tracing::debug!(%project, "Graph first-ready evidence queue is full");
        return;
    };
    let pool = pool.clone();
    let queued_at = std::time::Instant::now();
    tokio::spawn(async move {
        let _pending = pending;
        let Ok(_writer) = WRITER.acquire().await else {
            return;
        };
        let started = std::time::Instant::now();
        let rows = evidence.len();
        let result = record(&pool, project, workspace, evidence).await;
        if result.is_err() || queued_at.elapsed().as_millis() >= 250 {
            tracing::warn!(%project, rows, job = "graph_first_ready", statement = "performance_task_first_ready.insert",
                queued_ms = started.duration_since(queued_at).as_millis(),
                elapsed_ms = started.elapsed().as_millis(), failed = result.is_err(),
                "Graph first-ready evidence write slow or deferred");
        }
    });
}

async fn record(
    pool: &PgPool,
    project: Uuid,
    workspace: Uuid,
    evidence: Vec<Evidence>,
) -> sqlx::Result<()> {
    let tasks: Vec<_> = evidence.iter().map(|row| row.task).collect();
    let times: Vec<_> = evidence.iter().map(|row| row.at_ms).collect();
    let classes: Vec<_> = evidence.into_iter().map(|row| row.class).collect();
    sqlx::query(include_str!("first_ready.sql"))
        .bind(project)
        .bind(workspace.to_string())
        .bind(tasks)
        .bind(times)
        .bind(classes)
        .execute(pool)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn records_only_novel_tasks_in_the_workspace_at_their_first_ready_clock() {
        let db = crate::test_support::TestDb::create().await;
        let store = db.store().await;
        let pool = &store.report_pool;
        let project = Uuid::new_v4();
        let workspace = Uuid::new_v4();
        let other_workspace = Uuid::new_v4();
        let actor = Uuid::new_v4();
        sqlx::query("INSERT INTO users(id,email,role,created_at) VALUES($1,'ready@localhost','owner',now())")
            .bind(actor).execute(pool).await.unwrap();
        sqlx::query("INSERT INTO project_execution_bindings(project_id,revision,binding,validated_at_ms,binding_observation) VALUES($1,3,'{}',30,'{}')")
            .bind(project).execute(pool).await.unwrap();
        // At time 20 the greater revision wins. At time 30 the workspace changes back.
        for (revision, at, id) in [
            (1_i64, 20_i64, other_workspace),
            (2, 20, workspace),
            (3, 30, other_workspace),
        ] {
            sqlx::query("INSERT INTO project_execution_binding_history(project_id,revision,record,actor_id,created_at_ms) VALUES($1,$2,$3,$4,$5)")
                .bind(project).bind(revision).bind(json!({"binding":{"graph_workspace_id":id}}))
                .bind(actor).bind(at).execute(pool).await.unwrap();
        }
        let first = Uuid::new_v4();
        let second = Uuid::new_v4();
        let row = |task, at_ms| Evidence {
            task,
            at_ms,
            class: Some("intake".into()),
        };
        record(
            pool,
            project,
            workspace,
            vec![
                row(first, 20),
                row(second, 20),
                row(Uuid::new_v4(), 19),
                row(Uuid::new_v4(), 30),
            ],
        )
        .await
        .unwrap();
        record(pool, project, workspace, vec![row(first, 21)])
            .await
            .unwrap();
        let records: Vec<(Uuid, i64, Option<String>)> = sqlx::query_as(
            "SELECT task_id,ready_at_ms,work_class FROM performance_task_first_ready WHERE project_id=$1 ORDER BY task_id",
        ).bind(project).fetch_all(pool).await.unwrap();
        let mut expected = vec![
            (first, 20, Some("intake".into())),
            (second, 20, Some("intake".into())),
        ];
        expected.sort();
        assert_eq!(records, expected);
    }

    #[tokio::test]
    async fn enqueue_stays_bounded_while_the_database_writer_is_busy() {
        let _writer = WRITER.acquire().await.unwrap();
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://localhost:1/unused")
            .unwrap();
        let project = Uuid::new_v4();
        let workspace = Uuid::new_v4();
        let capacity = PENDING.available_permits();
        assert!(capacity > 0);
        for _ in 0..=capacity {
            enqueue(
                &pool,
                project,
                workspace,
                vec![Evidence {
                    task: Uuid::new_v4(),
                    at_ms: 1,
                    class: None,
                }],
            );
        }
        assert_eq!(PENDING.available_permits(), 0);
    }

    #[test]
    fn only_explicit_credible_graph_clocks_survive_and_node_identity_is_preserved() {
        let id = Uuid::new_v4();
        let original = json!({
            "id": id,
            "created_at": "2026-11-24T09:00:00Z",
            "metadata": {"work_class": "current"}
        });
        let receive = parse_ms(&json!("2026-11-24T09:05:00Z")).unwrap() as u64;
        let mut legacy = json!({"items": [original.clone()]});
        assert!(take(&mut legacy, receive).is_empty());
        for malformed in ["unexpected", "2026-11-24T09:06:00Z", "2026-11-24T08:59:59Z"] {
            let mut node = original.clone();
            node["first_ready_at"] = json!(malformed);
            let mut page = json!({"items": [node]});
            assert!(take(&mut page, receive).is_empty());
            assert_eq!(page, legacy);
        }
        let mut node = original.clone();
        node["first_ready_at"] = json!("2026-11-24T09:02:00Z");
        node["first_ready_work_class"] = json!("intake");
        let mut page = json!({"items": [node]});
        let evidence = take(&mut page, receive);
        assert_eq!(evidence.len(), 1);
        assert_eq!(evidence[0].task, id);
        assert_eq!(evidence[0].at_ms, receive as i64 - 180_000);
        assert_eq!(evidence[0].class.as_deref(), Some("intake"));
        assert_eq!(page, legacy);
    }
}
