//! `project.create`: the repository is created first, then onboarded.
use super::*;
use aq_delivery::repository_onboarding::derived;

pub(super) fn create_request(o: &Onboarding, op: Uuid) -> Value {
    let mut body = request(o, op);
    let template = body["template"].as_object_mut().unwrap();
    template.remove("name");
    let mut body = body.as_object().unwrap().clone();
    body.remove("project_id");
    body.remove("repository_id");
    body.insert("name".into(), json!("Widgets"));
    // An SSH deploy key cannot call GitHub's API; the token profile creates.
    body.insert("creation_credential_profile".into(), json!("acme-token"));
    Value::Object(body)
}
pub(super) async fn create(o: &Onboarding, body: Value) -> (StatusCode, Value) {
    call(
        &o.app,
        "/api/repositories/create",
        Some(body),
        "owner@localhost",
    )
    .await
}
pub(super) fn arrange(o: &Onboarding, creation: Creation) {
    let mut f = o.fake.lock().unwrap();
    f.branch = "main".into();
    f.creation = Some(creation);
}
pub(super) fn counts(o: &Onboarding) -> (usize, usize) {
    let f = o.fake.lock().unwrap();
    let c = f.creation.as_ref().unwrap();
    (c.posts, c.puts)
}

#[tokio::test]
async fn project_create_makes_the_repository_and_binds_the_project() {
    let o = onboarding().await;
    arrange(&o, Creation::default());
    let op = Uuid::new_v4();
    let (status, v) = create(&o, create_request(&o, op)).await;
    assert_eq!(
        (
            status,
            v["disposition"].as_str(),
            v["default_branch"].as_str()
        ),
        (StatusCode::OK, Some("bound"), Some("main")),
        "{v}"
    );
    let project = derived(op, "project");
    assert_eq!(v["project_id"], project.to_string());
    assert_eq!(v["repository_creation"]["created"], true, "{v}");
    assert_eq!(counts(&o), (1, 1));
    let (status, shown) = call(
        &o.app,
        &format!("/api/projects/{project}"),
        None,
        "owner@localhost",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    assert_eq!(shown["binding"]["name"], "Widgets");
    assert_eq!(shown["validation"]["repository"], "verified", "{shown}");
    assert_eq!(shown["validation"]["graph"], "verified", "{shown}");
    let (status, listed) = call(&o.app, "/api/projects", None, "owner@localhost").await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    assert!(
        listed["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["binding"]["project_id"] == project.to_string()),
        "{listed}"
    );
    assert!(!v.to_string().contains(SECRET));
    // A replay is the same durable answer and creates nothing.
    assert_eq!(create(&o, create_request(&o, op)).await.1, v);
    assert_eq!(counts(&o), (1, 1));
}

#[tokio::test]
async fn project_create_resumes_after_a_failure_between_creation_and_binding() {
    let o = onboarding().await;
    arrange(
        &o,
        Creation {
            fail_seed: true,
            ..Creation::default()
        },
    );
    let op = Uuid::new_v4();
    let (status, v) = create(&o, create_request(&o, op)).await;
    assert_eq!(
        (status, v["disposition"].as_str(), v["step"].as_str()),
        (StatusCode::OK, Some("incomplete"), Some("started")),
        "{v}"
    );
    assert_eq!(v["error"]["code"], "github_unavailable");
    assert_eq!(counts(&o), (1, 0));
    let (status, v) = create(&o, create_request(&o, op)).await;
    assert_eq!(
        (status, v["disposition"].as_str()),
        (StatusCode::OK, Some("bound")),
        "{v}"
    );
    assert_eq!(counts(&o), (1, 1), "the repository is not created twice");
    assert_eq!(o.fake.lock().unwrap().registers.len(), 1);
}

#[tokio::test]
async fn project_create_refuses_a_non_empty_repository_and_deletes_nothing() {
    let o = onboarding().await;
    arrange(
        &o,
        Creation {
            created: true,
            seeded: Some("someone else's commit".into()),
            ..Creation::default()
        },
    );
    let (status, v) = create(&o, create_request(&o, Uuid::new_v4())).await;
    assert_eq!(
        (
            status,
            v["disposition"].as_str(),
            v["refusal"]["code"].as_str()
        ),
        (
            StatusCode::OK,
            Some("refused"),
            Some("repository_not_empty")
        ),
        "{v}"
    );
    assert_eq!(counts(&o), (0, 0));
    assert!(o.fake.lock().unwrap().registers.is_empty());
}

#[tokio::test]
async fn project_create_names_the_owner_and_profile_when_github_forbids_creation() {
    let o = onboarding().await;
    arrange(
        &o,
        Creation {
            forbidden: true,
            ..Creation::default()
        },
    );
    let (status, v) = create(&o, create_request(&o, Uuid::new_v4())).await;
    assert_eq!(
        (
            status,
            v["disposition"].as_str(),
            v["error"]["code"].as_str()
        ),
        (
            StatusCode::OK,
            Some("incomplete"),
            Some("credential_cannot_create_repository")
        ),
        "{v}"
    );
    assert_eq!(
        (
            v["error"]["owner"].as_str(),
            v["error"]["credential_profile"].as_str()
        ),
        (Some("acme"), Some("acme-token"))
    );
    assert!(!v.to_string().contains(SECRET));
}
