//! What a task gives its agent (catalog 2.13.0 `input_revision`): its title,
//! description and acceptance criteria, the tasks it depends on and their
//! states, its workspace grants (repositories and the commit each is pinned
//! at, services, those it was created with), the comments marked as input and
//! the owner questions answered for it. Its digest is recorded when an
//! attempt is offered (`profiled_launches.input_revision`) and read again by
//! delivery, so that a playbook can tell a result made without some input
//! from one whose task has nothing new. A status note or an agent's own
//! comment is not input.
use crate::Result;
use serde_json::{Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

/// Migration 0327 adds `profiled_launches.input_revision`; an older schema has
/// no column to record it in.
pub const INPUT_REVISION_FORMAT: u32 = 327;

/// The tasks `task` depends on in a Graph context (`blocks` edges into it),
/// each with its state (`""` when the context does not hold the node), sorted.
/// Reads both a raw Graph context and the startup projection of one.
pub fn blockers(context: &Value, task: Uuid) -> Vec<(String, String)> {
    let task = task.to_string();
    let nodes = context["nodes"].as_array().map_or(&[][..], Vec::as_slice);
    let mut out: Vec<(String, String)> = (context["edges"].as_array().into_iter().flatten())
        .filter(|e| e["edge_type"] == "blocks" && e["target"] == task.as_str())
        .filter(|e| e["deleted"] != true)
        .filter_map(|e| {
            let source = e["source"].as_str()?;
            let state = (nodes.iter())
                .find(|n| n["id"] == source && n["deleted"] != true)
                .and_then(|n| n["task_state"].as_str())
                .unwrap_or("");
            Some((source.to_owned(), state.to_owned()))
        })
        .collect();
    out.sort();
    out.dedup();
    out
}

/// The digest of `task`'s input: `node` (its Graph node) for the text,
/// `blockers` ([`blockers`]) and the server's own records of the rest.
pub async fn revision(
    db: &mut PgConnection,
    task: Uuid,
    node: &Value,
    blockers: &[(String, String)],
) -> Result<String> {
    // `task_workspace_git_grants` is left out: each attempt writes its own after its offer
    // records this digest, so it would make every attempt look like new input. What it copies,
    // the pinned commit of each source, is here instead.
    let recorded: Value = sqlx::query_scalar(
        "SELECT jsonb_build_object(
           'comments',COALESCE((SELECT jsonb_agg(jsonb_build_array(c.comment_id,c.revision) ORDER BY c.comment_id)
              FROM task_comments c WHERE c.task_id=$1 AND c.input AND c.deleted_at IS NULL),'[]'::jsonb),
           'answers',COALESCE((SELECT jsonb_agg(q.decision_id ORDER BY q.decision_id)
              FROM question_decisions q WHERE q.task_id=$1 AND q.state='answered'),'[]'::jsonb),
           'grants',COALESCE((SELECT jsonb_agg(jsonb_build_array(s.target_project_id,s.access,s.state,s.commit_oid)
              ORDER BY s.target_project_id) FROM task_workspace_sources s WHERE s.task_id=$1),'[]'::jsonb))
         || jsonb_strip_nulls(jsonb_build_object(
           'services',(SELECT jsonb_agg(s.service ORDER BY s.service)
              FROM task_workspace_services s WHERE s.task_id=$1),
           'creation',(SELECT c.requirements FROM task_workspace_creations c WHERE c.task_id=$1)))",
    )
    .bind(task)
    .fetch_one(db)
    .await?;
    Ok(digest(node, blockers, &recorded))
}

fn digest(node: &Value, blockers: &[(String, String)], recorded: &Value) -> String {
    let text = |field: &str| node[field].as_str().unwrap_or("");
    let value = json!({
        "title": text("title"),
        "body": text("body"),
        "acceptance_criteria": text("acceptance_criteria"),
        "blockers": blockers,
        "recorded": recorded,
    });
    aq_playbook_host::model::digest(&value).unwrap_or_default()
}

/// Whether an owner question of `task` waits for its answer.
pub async fn pending_question(db: &mut PgConnection, task: Uuid) -> Result<bool> {
    aq_profiled_state::replacement_sql::pending_owner_question(db, task, None)
        .await
        .map(|question| question.is_some())
        .map_err(|_| crate::Error::Unknown)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context(edges: Value) -> Value {
        json!({
            "nodes": [
                {"id": Uuid::from_u128(1).to_string(), "task_state": "active"},
                {"id": Uuid::from_u128(2).to_string(), "task_state": "completed"},
            ],
            "edges": edges,
        })
    }

    #[test]
    fn blockers_are_the_live_blocks_edges_into_the_task_with_their_states() {
        let (task, done, other) = (Uuid::from_u128(1), Uuid::from_u128(2), Uuid::from_u128(3));
        let edge = |source: Uuid, target: Uuid, kind: &str, deleted: bool| json!({"source": source.to_string(), "target": target.to_string(), "edge_type": kind, "deleted": deleted});
        let ctx = context(json!([
            edge(done, task, "blocks", false),
            edge(other, task, "blocks", false),
            edge(done, task, "references", false),
            edge(task, done, "blocks", false),
            edge(other, task, "blocks", true),
        ]));
        assert_eq!(
            blockers(&ctx, task),
            vec![
                (done.to_string(), "completed".to_owned()),
                (other.to_string(), String::new()),
            ]
        );
        // The startup projection leaves `deleted` out of its edges.
        let projected = context(
            json!([{"source": done.to_string(), "target": task.to_string(), "edge_type": "blocks"}]),
        );
        assert_eq!(blockers(&projected, task).len(), 1);
    }

    #[test]
    fn the_digest_moves_with_text_dependencies_and_records_and_nothing_else() {
        let node = json!({"title": "T", "body": "B", "acceptance_criteria": "C", "version": 3, "priority": 1});
        let deps = vec![("d".to_owned(), "active".to_owned())];
        let none = json!({"comments": [], "answers": [], "grants": []});
        let base = digest(&node, &deps, &none);
        let mut moved = node.clone();
        moved["version"] = json!(4);
        moved["priority"] = json!(9);
        assert_eq!(digest(&moved, &deps, &none), base);
        for field in ["title", "body", "acceptance_criteria"] {
            let mut edited = node.clone();
            edited[field] = json!("changed");
            assert_ne!(digest(&edited, &deps, &none), base, "{field}");
        }
        let done = vec![("d".to_owned(), "completed".to_owned())];
        assert_ne!(digest(&node, &done, &none), base);
        let commented = json!({"comments": [["c", 1]], "answers": [], "grants": []});
        assert_ne!(digest(&node, &deps, &commented), base);
    }
}
