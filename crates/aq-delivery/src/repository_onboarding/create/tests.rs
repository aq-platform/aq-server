use super::*;
use axum::{Router, extract::State, http::Method, http::StatusCode, response::IntoResponse};
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct Fake {
    login: &'static str,
    /// `(name, private, commit messages)`, in creation order.
    repos: Vec<(String, bool, Vec<String>)>,
    calls: Vec<String>,
    deny_create: bool,
    hidden: Vec<String>,
    fail_seed_once: bool,
}
type Shared = Arc<Mutex<Fake>>;

async fn handle(
    State(fake): State<Shared>,
    method: Method,
    uri: axum::http::Uri,
    body: String,
) -> impl IntoResponse {
    let mut fake = fake.lock().unwrap();
    let path = uri.path().to_string();
    fake.calls.push(format!("{method} {path}"));
    let body: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
    let find = |fake: &Fake, p: &str| {
        fake.repos
            .iter()
            .position(|r| format!("/repos/{}", r.0).eq_ignore_ascii_case(p))
    };
    let reply =
        |status: u16, value: Value| (StatusCode::from_u16(status).unwrap(), value.to_string());
    match (method.as_str(), path.as_str()) {
        ("GET", "/user") => reply(200, json!({"login":fake.login})),
        ("POST", "/orgs/acme/repos" | "/user/repos") => {
            let name = format!(
                "{}/{}",
                if path == "/user/repos" {
                    fake.login
                } else {
                    "acme"
                },
                body["name"].as_str().unwrap()
            );
            if fake.deny_create {
                return reply(403, json!({"message":"Resource not accessible"}));
            }
            if fake.repos.iter().any(|r| r.0 == name) || fake.hidden.contains(&name) {
                return reply(
                    422,
                    json!({"errors":[{"message":"name already exists on this account"}]}),
                );
            }
            fake.repos
                .push((name.clone(), body["private"] == true, vec![]));
            reply(201, json!({"full_name":name}))
        }
        ("GET", p) if p.ends_with("/commits") => {
            match find(&fake, p.trim_end_matches("/commits")) {
                Some(i) if fake.repos[i].2.is_empty() => {
                    reply(409, json!({"message":"Git Repository is empty."}))
                }
                Some(i) => reply(
                    200,
                    Value::Array(
                        fake.repos[i]
                            .2
                            .iter()
                            .map(|m| json!({"commit":{"message":m}}))
                            .collect(),
                    ),
                ),
                None => reply(404, json!({})),
            }
        }
        ("PUT", p) if p.ends_with("/contents/README.md") => {
            if std::mem::take(&mut fake.fail_seed_once) {
                return reply(500, json!({}));
            }
            match find(&fake, p.trim_end_matches("/contents/README.md")) {
                Some(i) => {
                    fake.repos[i]
                        .2
                        .push(body["message"].as_str().unwrap().into());
                    reply(201, json!({}))
                }
                None => reply(404, json!({})),
            }
        }
        ("GET", p) => match find(&fake, p) {
            Some(i) if !fake.hidden.contains(&fake.repos[i].0) => reply(
                200,
                json!({"full_name":fake.repos[i].0,"private":fake.repos[i].1,"default_branch":"main","archived":false}),
            ),
            _ => reply(404, json!({})),
        },
        _ => reply(404, json!({})),
    }
}

async fn serve(fake: Fake) -> (String, Shared) {
    let shared = Arc::new(Mutex::new(fake));
    let app = Router::new().fallback(handle).with_state(shared.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
    (url, shared)
}

fn operation() -> Uuid {
    Uuid::from_u128(7)
}
async fn ensure(api: &str, owner: &str, private: bool) -> Result<Value, Transition> {
    let repo = GithubRepository {
        owner: owner.into(),
        name: "widget".into(),
    };
    let plan = CreatePlan {
        private,
        credential_profile: "gh-create".into(),
    };
    Target {
        api,
        token: "synthetic-test-value",
        repo: &repo,
        branch: "main",
        plan: &plan,
        operation_id: operation(),
    }
    .ensure()
    .await
}
fn calls(fake: &Shared) -> Vec<String> {
    fake.lock().unwrap().calls.clone()
}
fn count(fake: &Shared, call: &str) -> usize {
    calls(fake).iter().filter(|c| c.as_str() == call).count()
}
fn stop(result: Result<Value, Transition>) -> Value {
    match result {
        Err(Transition::Refused(v) | Transition::Retry(v)) => v,
        _ => panic!("expected a refusal or a resumable error"),
    }
}

#[tokio::test]
async fn an_organization_repository_is_created_private_and_seeded() {
    let (api, fake) = serve(Fake {
        login: "me",
        ..Fake::default()
    })
    .await;
    let receipt = ensure(&api, "acme", true).await.ok().unwrap();
    assert_eq!(
        (receipt["created"].clone(), receipt["private"].clone()),
        (json!(true), json!(true))
    );
    assert_eq!(count(&fake, "POST /orgs/acme/repos"), 1);
    let fake = fake.lock().unwrap();
    assert!(fake.repos[0].1);
    assert_eq!(fake.repos[0].2, vec![seed_message(operation())]);
}

#[tokio::test]
async fn the_authenticated_users_repository_uses_the_user_endpoint() {
    let (api, fake) = serve(Fake {
        login: "Me",
        ..Fake::default()
    })
    .await;
    assert!(ensure(&api, "me", false).await.is_ok());
    assert_eq!(count(&fake, "POST /user/repos"), 1);
    assert!(!fake.lock().unwrap().repos[0].1);
}

#[tokio::test]
async fn a_retry_after_a_failure_between_creation_and_seeding_resumes() {
    let (api, fake) = serve(Fake {
        login: "me",
        fail_seed_once: true,
        ..Fake::default()
    })
    .await;
    assert_eq!(
        stop(ensure(&api, "acme", true).await)["code"],
        "github_unavailable"
    );
    let receipt = ensure(&api, "acme", true).await.ok().unwrap();
    assert_eq!(receipt["adopted"], true);
    assert_eq!(count(&fake, "POST /orgs/acme/repos"), 1);
    assert_eq!(fake.lock().unwrap().repos[0].2.len(), 1);
    // A third attempt finds its own seed and writes nothing more.
    assert!(ensure(&api, "acme", true).await.is_ok());
    assert_eq!(count(&fake, "PUT /repos/acme/widget/contents/README.md"), 2);
    assert_eq!(fake.lock().unwrap().repos[0].2.len(), 1);
}

#[tokio::test]
async fn a_non_empty_repository_is_refused_and_left_alone() {
    let existing = (
        "acme/widget".to_string(),
        true,
        vec!["someone's work".to_string()],
    );
    let (api, fake) = serve(Fake {
        login: "me",
        repos: vec![existing],
        ..Fake::default()
    })
    .await;
    assert_eq!(
        stop(ensure(&api, "acme", true).await)["code"],
        "repository_not_empty"
    );
    let fake = fake.lock().unwrap();
    assert!(fake.calls.iter().all(|c| c.starts_with("GET ")));
    assert_eq!(fake.repos[0].2, vec!["someone's work".to_string()]);
}

#[tokio::test]
async fn an_empty_repository_of_another_visibility_is_not_adopted() {
    let existing = ("acme/widget".to_string(), false, vec![]);
    let (api, fake) = serve(Fake {
        login: "me",
        repos: vec![existing],
        ..Fake::default()
    })
    .await;
    assert_eq!(
        stop(ensure(&api, "acme", true).await)["code"],
        "repository_visibility_differs"
    );
    assert_eq!(count(&fake, "PUT /repos/acme/widget/contents/README.md"), 0);
}

#[tokio::test]
async fn an_empty_repository_of_the_requested_visibility_is_adopted() {
    let existing = ("acme/widget".to_string(), true, vec![]);
    let (api, fake) = serve(Fake {
        login: "me",
        repos: vec![existing],
        ..Fake::default()
    })
    .await;
    let receipt = ensure(&api, "acme", true).await.ok().unwrap();
    assert_eq!(
        (receipt["created"].clone(), receipt["adopted"].clone()),
        (json!(false), json!(true))
    );
    assert_eq!(count(&fake, "POST /orgs/acme/repos"), 0);
}

#[tokio::test]
async fn a_name_taken_by_a_repository_the_credential_cannot_see_is_refused() {
    let hidden = ("acme/widget".to_string(), true, vec!["x".to_string()]);
    let (api, _) = serve(Fake {
        login: "me",
        repos: vec![hidden],
        hidden: vec!["acme/widget".into()],
        ..Fake::default()
    })
    .await;
    assert_eq!(
        stop(ensure(&api, "acme", true).await)["code"],
        "repository_name_taken"
    );
}

#[tokio::test]
async fn a_credential_that_cannot_create_names_the_owner_and_profile_only() {
    let (api, _) = serve(Fake {
        login: "me",
        deny_create: true,
        ..Fake::default()
    })
    .await;
    let error = stop(ensure(&api, "acme", true).await);
    assert_eq!(error["code"], "credential_cannot_create_repository");
    assert_eq!(
        (error["owner"].clone(), error["credential_profile"].clone()),
        (json!("acme"), json!("gh-create"))
    );
    assert_eq!(error["retry"], true);
    let message = error["message"].as_str().unwrap();
    assert!(message.contains("acme") && message.contains("gh-create"));
    assert!(!error.to_string().contains("synthetic-test-value"));
}

#[test]
fn the_ids_follow_the_operation_and_the_name_has_one_home() {
    let request: CreateRequest = serde_json::from_value(json!({
        "operation_id":operation(),"name":"Widget","github":{"owner":"acme","name":"widget"},
        "transport":"https","publication":{"mode":"pull_request"},"template":{}
    }))
    .unwrap();
    assert!(request.private);
    let (a, b) = (request.onboarding().unwrap(), request.onboarding().unwrap());
    assert_eq!(
        (a.project_id, a.repository_id),
        (b.project_id, b.repository_id)
    );
    assert_ne!(a.project_id, a.repository_id);
    assert_eq!(
        (a.default_branch.as_deref(), a.template["name"].clone()),
        (Some("main"), json!("Widget"))
    );
    let mut named = request;
    named.template.insert("name".into(), json!("other"));
    assert!(named.onboarding().is_err());
}
