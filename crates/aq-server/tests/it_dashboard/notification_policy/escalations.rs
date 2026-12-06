//! Owner-required supervisor escalations: routing, duplicate suppression,
//! no flood collapse, and the route and delivery state the supervisor reads.
use super::*;
use aq_notifications::escalation::OwnerEscalation;
use aq_server::notifications::Error;

fn escalation(e: &Env, decision: Uuid, revision: u64) -> OwnerEscalation {
    OwnerEscalation {
        project_id: e.scope.project_id,
        task_id: Some(Uuid::from_u128(77)),
        task_title: None,
        decision_id: decision,
        revision,
        decision: "Release 2.0 with the known migration risk?".into(),
        choices: vec!["release".into(), "hold".into()],
        recommended_choice: "hold".into(),
        rationale: Some("rollback is untested".into()),
        resolved: false,
    }
}

async fn deliveries(e: &Env) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM notification_deliveries")
        .fetch_one(&e.policy.service().pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn an_escalation_is_routed_once_per_revision_and_never_collapsed() {
    let e = Env::new(true).await;
    let decision = Uuid::new_v4();
    let first = e
        .policy
        .escalate_to_owner(escalation(&e, decision, 1))
        .await
        .unwrap();
    assert_eq!(first["outcome"], "notified");
    assert_eq!(first["route"], "configured");
    assert_eq!(first["external_state"], "routed");
    assert_eq!(first["delivery"], "pending");
    assert_eq!(first["approval"], "none");
    assert_eq!(first["open"], true);
    let messages = e.messages().await;
    assert_eq!(messages.len(), 1);
    for part in [
        "AQ owner decision needed",
        &format!("Project: unnamed ({})", e.scope.project_id),
        &format!("Decision {decision} revision 1: Release 2.0"),
        "1. release\n2. hold",
        "Recommendation: hold (rollback is untested)",
        &format!(
            "AQ: https://aq.example/api/human/projects/{}/tasks/{}",
            e.scope.project_id,
            Uuid::from_u128(77)
        ),
        "not an approval",
    ] {
        assert!(messages[0].contains(part), "{part:?} in {}", messages[0]);
    }

    // A retry of the same revision replays: no second message or delivery.
    let again = e
        .policy
        .escalate_to_owner(escalation(&e, decision, 1))
        .await
        .unwrap();
    assert_eq!(again["message_id"], first["message_id"]);
    assert_eq!(e.messages().await.len(), 1);
    assert_eq!(deliveries(&e).await, 1);

    // Changed content under the same revision is refused, not re-sent.
    let mut changed = escalation(&e, decision, 1);
    changed.recommended_choice = "release".into();
    assert_eq!(
        e.policy.escalate_to_owner(changed).await.unwrap_err(),
        Error::Conflict
    );

    // A burst of revisions each reaches the owner with its own decision text.
    for revision in 2..=5 {
        let next = e
            .policy
            .escalate_to_owner(escalation(&e, decision, revision))
            .await
            .unwrap();
        assert_eq!(next["outcome"], "notified", "revision {revision}");
    }
    assert_eq!(e.messages().await.len(), 5);

    let mut resolved = escalation(&e, decision, 1);
    resolved.resolved = true;
    let closed = e.policy.escalate_to_owner(resolved).await.unwrap();
    assert_eq!(closed["outcome"], "resolved");
    assert_eq!(closed["open"], false);
}

#[tokio::test]
async fn a_missing_route_is_reported_and_the_aq_notification_is_kept() {
    let e = Env::new(false).await;
    let decision = Uuid::new_v4();
    let answer = e
        .policy
        .escalate_to_owner(escalation(&e, decision, 1))
        .await
        .unwrap();
    assert_eq!(answer["outcome"], "notified");
    assert_eq!(answer["route"], "missing");
    assert_eq!(answer["external_state"], "no_external_route");
    assert_eq!(answer["delivery"], "not_routed");
    assert_eq!(answer["attention"], "route_missing");
    assert_eq!(e.messages().await.len(), 1);
    assert_eq!(
        e.policy.owner_escalation(decision, 1).await.unwrap(),
        answer
            .as_object()
            .map(|a| {
                let mut a = a.clone();
                a.remove("outcome");
                serde_json::Value::Object(a)
            })
            .unwrap()
    );
    assert_eq!(
        e.policy.owner_escalation(decision, 2).await.unwrap_err(),
        Error::NotFound
    );
}

#[tokio::test]
async fn failed_and_accepted_deliveries_are_exposed_with_the_reply_correlation() {
    let e = Env::new(true).await;
    let decision = Uuid::new_v4();
    e.policy
        .escalate_to_owner(escalation(&e, decision, 1))
        .await
        .unwrap();
    let pool = &e.policy.service().pool;
    sqlx::query(r#"UPDATE notification_deliveries SET state=jsonb_set(state,'{status}','{"kind":"permanently_failed","reason":"destination_unavailable"}')"#)
        .execute(pool).await.unwrap();
    let failed = e.policy.owner_escalation(decision, 1).await.unwrap();
    assert_eq!(failed["delivery"], "failed");
    assert_eq!(failed["attention"], "delivery_failed");

    // Accepted by Discord: the snowflake a reply refers to is kept and shown,
    // and acceptance is still no approval.
    let attempt = Uuid::new_v4();
    sqlx::query("UPDATE notification_deliveries SET state=state||jsonb_build_object('attempts',1,'first_attempt_ms',state->'message'->'created_at_ms','last_transition_ms',state->'message'->'created_at_ms','status',jsonb_build_object('kind','accepted_by_transport','attempt_id',$1::text,'message_id','1234567890123456789','accepted_at_ms',state->'message'->'created_at_ms'))")
        .bind(attempt.to_string()).execute(pool).await.unwrap();
    let accepted = e.policy.owner_escalation(decision, 1).await.unwrap();
    assert_eq!(accepted["delivery"], "accepted");
    assert_eq!(accepted["attention"], serde_json::Value::Null);
    assert_eq!(
        accepted["deliveries"][0]["transport_message_id"],
        "1234567890123456789"
    );
    assert_eq!(accepted["approval"], "none");
}
