use super::*;
use crate::github::{ApiRequest, Auth, rest_quota::Budget};

#[test]
fn reserve_load_stops_at_twenty_percent_and_recovers_at_reset() {
    let now = Utc::now();
    let reset = now + Span::hours(1);
    let mut headers = HeaderMap::new();
    for (name, value) in [
        ("x-ratelimit-limit", "5000".to_owned()),
        ("x-ratelimit-remaining", "4999".to_owned()),
        ("x-ratelimit-reset", reset.timestamp().to_string()),
    ] {
        headers.insert(name, value.parse().unwrap());
    }
    let mut budget = Budget::default();
    budget.observe(&headers, 200, now);
    for _ in 0..3999 {
        budget.admit(now).unwrap();
    }
    for _ in 0..10000 {
        assert!(
            matches!(budget.admit(now), Err(GitHubApiError::Retryable { reset_at: Some(at) }) if at.timestamp() == reset.timestamp())
        );
    }
    budget.admit(reset + Span::seconds(1)).unwrap();
}

#[test]
fn secondary_limit_and_missing_reset_have_bounded_backoff() {
    let now = Utc::now();
    let mut budget = Budget::default();
    let mut headers = HeaderMap::new();
    headers.insert("retry-after", "120".parse().unwrap());
    budget.observe(&headers, 429, now);
    assert!(budget.admit(now + Span::seconds(119)).is_err());
    budget.admit(now + Span::seconds(120)).unwrap();
    headers.clear();
    headers.insert("x-ratelimit-remaining", "0".parse().unwrap());
    budget.observe(&headers, 403, now);
    assert!(budget.admit(now).is_err());
    budget.admit(now + Span::hours(2)).unwrap();
}

#[tokio::test]
async fn conditional_reads_reuse_validated_body_and_writes_invalidate() {
    let (app, mock) = app().await;
    mock.token(&Uuid::new_v4().to_string(), Utc::now() + Span::hours(1));
    let token = app.installation_token("Acme", "repo").await.unwrap();
    let path = "/repos/Acme/repo/pulls/7";
    let client = app.client();
    mock.reply(
        200,
        vec![("etag", "\"version-1\"".into())],
        json!({"number":7}),
    );
    let first: Value = client
        .send(
            ApiRequest::new(reqwest::Method::GET, path),
            Auth::Installation(&token),
        )
        .await
        .unwrap();
    mock.reply(304, vec![], Value::Null);
    // A freshly constructed client shares validators and budget.
    let other =
        GitHubClient::new(client.base().as_str(), std::time::Duration::from_secs(5)).unwrap();
    let second: Value = other
        .send(
            ApiRequest::new(reqwest::Method::GET, path),
            Auth::Installation(&token),
        )
        .await
        .unwrap();
    assert_eq!(first, second);
    assert_eq!(
        mock.seen().last().unwrap().headers["if-none-match"],
        "\"version-1\""
    );
    mock.reply(503, vec![], json!({"message":"unavailable"}));
    assert!(
        client
            .send::<Value>(
                ApiRequest::new(reqwest::Method::GET, path),
                Auth::Installation(&token)
            )
            .await
            .is_err(),
        "an error must not reuse cached success"
    );
    mock.reply(200, vec![], json!({}));
    let _: Value = client
        .send(
            ApiRequest::new(reqwest::Method::PATCH, path),
            Auth::Installation(&token),
        )
        .await
        .unwrap();
    mock.reply(200, vec![], json!({"number":7}));
    let _: Value = client
        .send(
            ApiRequest::new(reqwest::Method::GET, path),
            Auth::Installation(&token),
        )
        .await
        .unwrap();
    assert!(
        !mock
            .seen()
            .last()
            .unwrap()
            .headers
            .contains_key("if-none-match")
    );
}

#[tokio::test]
async fn reserve_blocks_concurrent_clients_without_more_network_requests() {
    for (status, remaining, reason) in [
        (200, "1000", "github_quota_reserve"),
        (403, "0", "github_quota_exhausted"),
    ] {
        let (app, mock) = app().await;
        mock.token(&Uuid::new_v4().to_string(), Utc::now() + Span::hours(1));
        let token = app.installation_token("Acme", "repo").await.unwrap();
        mock.reply(
            status,
            vec![
                ("x-ratelimit-limit", "5000".into()),
                ("x-ratelimit-remaining", remaining.into()),
                (
                    "x-ratelimit-reset",
                    (Utc::now() + Span::hours(1)).timestamp().to_string(),
                ),
            ],
            json!({}),
        );
        let path = "/repos/Acme/repo/pulls/7";
        let first = app
            .client()
            .send::<Value>(
                ApiRequest::new(reqwest::Method::GET, path),
                Auth::Installation(&token),
            )
            .await;
        assert_eq!(first.is_ok(), status == 200);
        let mut readers = tokio::task::JoinSet::new();
        for _ in 0..100 {
            let client = GitHubClient::new(
                app.client().base().as_str(),
                std::time::Duration::from_secs(5),
            )
            .unwrap();
            let token = token.clone();
            readers.spawn(async move {
                client
                    .send::<Value>(
                        ApiRequest::new(reqwest::Method::GET, path),
                        Auth::Installation(&token),
                    )
                    .await
            });
        }
        while let Some(result) = readers.join_next().await {
            assert!(matches!(
                result.unwrap(),
                Err(GitHubApiError::Retryable { .. })
            ));
        }
        assert_eq!(mock.seen().len(), 2); // mint plus one REST observation
        let diagnostics = crate::github::rest_quota::diagnostics();
        let installation = diagnostics
            .iter()
            .find(|v| v["api_base"] == app.client().base().as_str())
            .unwrap();
        assert_eq!(installation["held_requests"], 100);
        assert_eq!(installation["hold_reason"], reason);
        assert_eq!(
            installation["top_consumer"]["consumer"],
            "Acme/repo/pulls/7"
        );
        assert_eq!(installation["top_consumer"]["requests"], 1);
    }
}
