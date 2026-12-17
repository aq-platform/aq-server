//! `tasks dependencies`: the owner's cross-project dependency routes.
use super::*;

const PROJECT: &str = "00000000-0000-4000-8000-000000000010";
const TASK: &str = "00000000-0000-4000-8000-000000000020";
const BLOCKER_PROJECT: &str = "00000000-0000-4000-8000-000000000030";
const BLOCKER: &str = "00000000-0000-4000-8000-000000000040";
const EDGE: &str = "00000000-0000-4000-8000-000000000050";
const OPERATION: &str = "00000000-0000-4000-8000-000000000060";

fn task_path() -> String {
    format!("/api/human/projects/{PROJECT}/tasks/{TASK}/cross-project-dependencies")
}
fn page() -> Value {
    json!({"task_id":TASK,"version":"4","can_add":true,"next_cursor":null,"items":[
        {"edge_id":EDGE,"direction":"incoming","satisfied":false,"other":{
            "task_id":BLOCKER,"title":"Ship the schema","task_state":"active",
            "project_id":BLOCKER_PROJECT,"project_name":"Platform","enabled":true}},
        {"edge_id":OPERATION,"direction":"outgoing","satisfied":true,"other":null}]})
}
fn add_args<'a>(extra: &[&'a str]) -> Vec<&'a str> {
    let mut args = vec![
        "tasks",
        "dependencies",
        "add",
        TASK,
        "--project",
        PROJECT,
        "--blocker-project-id",
        BLOCKER_PROJECT,
        "--blocker-id",
        BLOCKER,
    ];
    args.extend_from_slice(extra);
    args
}

#[tokio::test]
async fn show_and_list_read_both_directions_with_project_identity() {
    let project_page = json!({"project_id":PROJECT,"next_cursor":null,"items":[
        {"task_id":TASK,"edge_id":EDGE,"direction":"incoming","satisfied":false,"other":null}]});
    let mut srv = server(vec![
        (StatusCode::OK, page()),
        (StatusCode::OK, project_page.clone()),
    ])
    .await;
    let shown = aqv2::execute(
        srv.client.clone(),
        &[
            "tasks",
            "dependencies",
            "show",
            TASK,
            "--project",
            PROJECT,
            "--cursor",
            EDGE,
        ],
    )
    .await
    .unwrap();
    assert_eq!(shown, page());
    let seen = srv.next().await;
    assert_eq!(seen.method, "GET");
    assert_eq!(seen.path, format!("{}?cursor={EDGE}", task_path()));

    let listed = aqv2::execute(
        srv.client.clone(),
        &["tasks", "dependencies", "list", "--project-id", PROJECT],
    )
    .await
    .unwrap();
    assert_eq!(listed, project_page);
    assert_eq!(
        srv.next().await.path,
        format!("/api/human/projects/{PROJECT}/cross-project-dependencies")
    );
}

#[tokio::test]
async fn add_reads_the_version_then_posts_once_and_prints_the_receipt() {
    let mut srv = server(vec![
        (StatusCode::OK, page()),
        (StatusCode::OK, json!({"edge_id":EDGE,"version":"5"})),
    ])
    .await;
    let receipt = aqv2::execute(srv.client.clone(), &add_args(&[]))
        .await
        .unwrap();
    let read = srv.next().await;
    assert_eq!((read.method.as_str(), read.path), ("GET", task_path()));
    let sent = srv.next().await;
    assert_eq!(sent.method, "POST");
    assert_eq!(sent.path, task_path());
    assert_eq!(sent.headers["x-aq-request"], "1");
    let id = sent.body["operation_id"].as_str().unwrap().to_owned();
    assert!(!uuid::Uuid::parse_str(&id).unwrap().is_nil());
    assert_eq!(
        sent.body,
        json!({"action":"add","operation_id":id,"expected_version":"4",
            "blocker_project_id":BLOCKER_PROJECT,"blocker_id":BLOCKER})
    );
    assert_eq!(
        receipt,
        json!({"operation_id":id,"project_id":PROJECT,"task_id":TASK,"edge_id":EDGE,
            "expected_version":"4","version":"5"})
    );
    assert!(srv.seen.try_recv().is_err());
}

#[tokio::test]
async fn remove_sends_the_edge_revision_and_operation_id_given() {
    let mut srv = server(vec![(
        StatusCode::OK,
        json!({"edge_id":EDGE,"version":"6"}),
    )])
    .await;
    let receipt = aqv2::execute(
        srv.client.clone(),
        &[
            "tasks",
            "dependencies",
            "remove",
            TASK,
            "--project",
            PROJECT,
            "--edge-id",
            EDGE,
            "--expected-version",
            "5",
            "--operation-id",
            OPERATION,
        ],
    )
    .await
    .unwrap();
    let sent = srv.next().await;
    assert_eq!(sent.path, task_path());
    assert_eq!(
        sent.body,
        json!({"action":"remove","edge_id":EDGE,"operation_id":OPERATION,"expected_version":"5"})
    );
    assert_eq!(receipt["operation_id"], OPERATION);
    assert_eq!(receipt["version"], "6");
    assert!(srv.seen.try_recv().is_err());
}

#[tokio::test]
async fn refusals_map_to_exit_codes_without_server_text() {
    let secret = json!({"error":"conflict","message":"private server detail"});
    for (status, code, exit, recovery) in [
        (StatusCode::CONFLICT, "dependency_conflict", 11, false),
        (StatusCode::BAD_REQUEST, "dependency_rejected", 12, false),
        (StatusCode::NOT_FOUND, "not_found", 1, false),
        (StatusCode::FORBIDDEN, "owner_only", 14, false),
        (
            StatusCode::SERVICE_UNAVAILABLE,
            "dependency_outcome_unknown",
            10,
            true,
        ),
    ] {
        let mut srv = server(vec![(status, secret.clone())]).await;
        let err = aqv2::execute(
            srv.client.clone(),
            &add_args(&["--revision", "3", "--operation-id", OPERATION]),
        )
        .await
        .unwrap_err();
        assert_eq!(err["code"], code, "{status}");
        assert_eq!(aqv2::exit_code(&err), exit, "{status}");
        assert_eq!(err["operation_id"], OPERATION);
        assert_eq!(err["expected_version"], "3");
        assert_eq!(err["http_status"], status.as_u16());
        assert!(!err.to_string().contains("private server detail"));
        let replay = err["recovery"].as_str();
        assert_eq!(replay.is_some(), recovery, "{status}: {err}");
        if let Some(replay) = replay {
            for needle in [
                "tasks dependencies add",
                "--blocker-project-id",
                BLOCKER_PROJECT,
                "--revision 3",
                &format!("--operation-id {OPERATION}"),
            ] {
                assert!(replay.contains(needle), "{needle}: {replay}");
            }
        }
        assert_eq!(srv.next().await.method, "POST");
    }
    // A receipt without an edge or version is an invalid response, and the
    // outcome is unknown.
    let srv = server(vec![(StatusCode::OK, json!({"version":"4"}))]).await;
    let err = aqv2::execute(srv.client.clone(), &add_args(&["--revision", "3"]))
        .await
        .unwrap_err();
    assert_eq!(aqv2::exit_code(&err), 15);
    assert!(err["recovery"].as_str().unwrap().contains("--operation-id"));
    // A read refusal is not a mutation.
    let srv = server(vec![(StatusCode::NOT_FOUND, secret)]).await;
    let err = aqv2::execute(
        srv.client.clone(),
        &["tasks", "dependencies", "show", TASK, "--project", PROJECT],
    )
    .await
    .unwrap_err();
    assert_eq!(err["code"], "not_found");
    assert!(err.get("operation_id").is_none());
}

#[tokio::test]
async fn same_project_and_invalid_edits_are_refused_before_sending() {
    let mut srv = server(vec![]).await;
    for args in [
        vec![
            "tasks",
            "dependencies",
            "add",
            TASK,
            "--project",
            PROJECT,
            "--blocker-project-id",
            PROJECT,
            "--blocker-id",
            BLOCKER,
        ],
        vec![
            "tasks",
            "dependencies",
            "add",
            TASK,
            "--project",
            PROJECT,
            "--blocker-project-id",
            BLOCKER_PROJECT,
            "--blocker-id",
            TASK,
        ],
        add_args(&["--revision", "0"]),
        add_args(&["--operation-id", "00000000-0000-0000-0000-000000000000"]),
        vec![
            "tasks",
            "dependencies",
            "add",
            TASK,
            "--project",
            PROJECT,
            "--blocker-id",
            BLOCKER,
        ],
        vec![
            "tasks",
            "dependencies",
            "remove",
            TASK,
            "--project",
            PROJECT,
        ],
    ] {
        let err = aqv2::execute(srv.client.clone(), &args).await.unwrap_err();
        assert_eq!(err["code"], "invalid_arguments", "{args:?}");
        assert_eq!(aqv2::exit_code(&err), 2);
    }
    let err = aqv2::execute(
        srv.client.clone(),
        &[
            "tasks",
            "dependencies",
            "add",
            TASK,
            "--project",
            PROJECT,
            "--blocker-project-id",
            PROJECT,
            "--blocker-id",
            BLOCKER,
        ],
    )
    .await
    .unwrap_err();
    assert!(
        err["message"]
            .as_str()
            .unwrap()
            .contains("task dependency add")
    );
    assert!(srv.seen.try_recv().is_err());
}

#[tokio::test]
async fn single_project_dependency_commands_keep_the_registry_route() {
    let mut srv = server(vec![(
        StatusCode::OK,
        json!({"data":{"operation_id":"echo-request-id","disposition":"confirmed"}}),
    )])
    .await;
    aqv2::execute(
        srv.client.clone(),
        &[
            "task",
            "dependency",
            "add",
            "--task-id",
            TASK,
            "--project-id",
            PROJECT,
            "--expected-version",
            "1",
            "--blocker-id",
            BLOCKER,
        ],
    )
    .await
    .unwrap();
    let add = srv.next().await;
    assert_eq!(add.path, "/api/v1/commands/task.dependency.add");
    assert_eq!(add.body["params"]["blocker_id"], BLOCKER);
    assert!(add.body["params"].get("blocker_project_id").is_none());
    // The registry command's owner help points to the cross-project commands.
    let help = aqv2::execute(srv.client.clone(), &["task", "dependency", "add", "--help"])
        .await
        .unwrap();
    let help = help["help"].as_str().unwrap();
    assert!(
        help.contains("tasks dependencies add TASK --project PROJECT --blocker-project-id"),
        "{help}"
    );
    assert!(srv.seen.try_recv().is_err());
}
