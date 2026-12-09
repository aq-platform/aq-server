//! Exercise command dispatch, the authenticated owner bridge, and retained launch scope.
use super::*;
use crate::common::profiled;
use aq_selection::TaskLineage;
use aq_session_protocol::SessionIdentity;

async fn attempt(o: &Owner, project: Uuid) -> (Uuid, Uuid) {
    let f = profiled::fixture_on(
        o.f.db.clone(),
        Some((
            o.f.user.id,
            TaskLineage {
                project_id: project,
                workspace_id: o.workspace,
                task_id: Uuid::new_v4(),
            },
        )),
    )
    .await;
    let attempt = profiled::insert(&f).await;
    let SessionIdentity::Remote { session_id, .. } = f.profiled.offer.binding.session else {
        panic!("worker session expected");
    };
    (attempt, session_id)
}

async fn reads(o: &Owner, project: Uuid, expected: StatusCode) {
    let (attempt, session) = attempt(o, project).await;
    for (name, params) in [
        ("session.events", json!({"attempt_id":attempt})),
        ("session.usage", json!({"attempt_id":attempt})),
        ("session.operations", json!({"session_id":session})),
    ] {
        let (status, out) = o.command(name, json!({"params":params})).await;
        assert_eq!(status, expected, "{name}: {out}");
        if expected == StatusCode::FORBIDDEN {
            assert_eq!(out["error"], "supervisor_refused", "{name}: {out}");
            assert!(
                out["message"].as_str().unwrap().contains("another project"),
                "{out}"
            );
        }
    }
}

#[tokio::test]
async fn own_project_session_reads_are_allowed() {
    let o = project_owner().await;
    reads(&o, o.project, StatusCode::OK).await;
}

#[tokio::test]
async fn foreign_project_session_reads_are_refused() {
    let o = project_owner().await;
    reads(&o, o.other, StatusCode::FORBIDDEN).await;
}

#[tokio::test]
async fn manual_session_mutation_is_refused() {
    let o = project_owner().await;
    let (status, out) = o
        .command(
            "session.manual.stop",
            json!({
                "operation_id":Uuid::new_v4(),
                "params":{"session_id":Uuid::new_v4()}
            }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{out}");
    assert_eq!(out["error"], "manual_session_refused", "{out}");
}

#[tokio::test]
async fn swarm_is_refused_with_a_supervisor_scope_error() {
    let o = project_owner().await;
    let (status, out) = o.command("dashboard.swarm", json!({})).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{out}");
    assert_eq!(out["error"], "supervisor_refused", "{out}");
    assert_eq!(out["message"], REFUSAL, "{out}");
}
