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

async fn supervisor_conversation(o: &Owner, project: Option<Uuid>) -> Uuid {
    sqlx::query_scalar(
        "SELECT conversation_id FROM supervisor_conversation_ids WHERE project_id IS NOT DISTINCT FROM $1",
    )
    .bind(project)
    .fetch_one(&o.f.pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn supervisor_telemetry_global_and_owner_read_any_conversation_with_windows() {
    let o = owner().await;
    let conversation = supervisor_conversation(&o, Some(o.other)).await;
    let instance = Uuid::new_v4();
    let mut tx = o.f.pool.begin().await.unwrap();
    let events = [
        ("wake_ready", 100),
        ("wake_delivered", 200),
        ("turn_started", 300),
    ]
    .map(|(kind, at_ms)| aq_supervisor_control::telemetry::Event {
        key: kind.into(),
        at_ms,
        kind,
        detail: json!({}),
    });
    for _ in 0..2 {
        aq_supervisor_control::telemetry::append(&mut tx, conversation, instance, &events)
            .await
            .unwrap();
    }
    for (time, mail) in [(310_i64, Some(Uuid::new_v4())), (320, None)] {
        sqlx::query("INSERT INTO supervisor_digests(conversation_id,composed_at_ms,findings_digest,message_id,findings) VALUES($1,$2,$3,$4,'[]')")
            .bind(conversation)
            .bind(time)
            .bind(format!("sha256:{}", "a".repeat(64)))
            .bind(mail)
            .execute(&mut *tx)
            .await
            .unwrap();
    }
    tx.commit().await.unwrap();

    let name = "session.supervisor.telemetry";
    let (status, first) = o
        .command(
            name,
            json!({"params":{
                "conversation_id":conversation,"limit":1,"from_ms":200,"until_ms":320
            }}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(first["events"][0]["kind"], "wake_delivered");
    assert_eq!(first["events"][0]["instance_id"], json!(instance));
    assert_eq!(first["events"][0]["at_ms"], 200);
    assert_eq!(first["has_more"], true);

    let (status, second) = o
        .command(
            name,
            json!({"params":{
                "conversation_id":conversation,"session_id":first["session_id"],"limit":2,
                "after_sequence":first["next_after_sequence"],"from_ms":200,"until_ms":320
            }}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{second}");
    assert_eq!(second["events"][0]["kind"], "turn_started");
    assert_eq!(second["events"][1]["kind"], "digest_composed");
    assert_eq!(second["events"][1]["detail"]["wake_suppressed"], false);
    assert_eq!(second["has_more"], false);

    let (status, bounded) = o
        .command(
            name,
            json!({"params":{
                "conversation_id":conversation,"through_sequence":first["next_after_sequence"]
            }}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{bounded}");
    assert_eq!(bounded["events"].as_array().unwrap().len(), 2);
    assert_eq!(bounded["events"][0]["kind"], "wake_ready");
    assert_eq!(bounded["events"][0].get("cause_at_ms"), Some(&Value::Null));

    let (status, owner_page) = call(
        &o.owner,
        "POST",
        &format!("/api/v1/commands/{name}"),
        As::Owner { csrf: true },
        Some(json!({"params":{"conversation_id":conversation,"from_ms":320}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{owner_page}");
    assert_eq!(owner_page["events"][0]["detail"]["wake_suppressed"], true);
    assert!(owner_page["events"][0]["detail"]["message_id"].is_null());
}

#[tokio::test]
async fn supervisor_telemetry_project_reads_only_its_own_conversations() {
    let o = project_owner().await;
    let name = "session.supervisor.telemetry";
    for (project, expected) in [
        (Some(o.project), StatusCode::OK),
        (Some(o.other), StatusCode::FORBIDDEN),
        (None, StatusCode::FORBIDDEN),
    ] {
        let conversation = supervisor_conversation(&o, project).await;
        let (status, body) = o
            .command(name, json!({"params":{"conversation_id":conversation}}))
            .await;
        assert_eq!(status, expected, "{body}");
        if status == StatusCode::OK {
            assert_eq!(body["conversation_id"], json!(conversation));
            assert_eq!(body["events"], json!([]));
        } else {
            assert!(
                body["message"]
                    .as_str()
                    .unwrap()
                    .contains("caller's project"),
                "{body}"
            );
        }
    }
}

/// The registered command must preserve recorded epoch milliseconds, including
/// the distinction between a missing timestamp and the event's own time.
#[tokio::test]
async fn supervisor_telemetry_exports_recorded_cause_time_without_message_bodies() {
    let o = project_owner().await;
    let conversation = supervisor_conversation(&o, Some(o.project)).await;
    let wake = Uuid::new_v4();
    let cause = 1_797_000_000_123_u64;
    let ready = cause + 700;
    let delivered = ready + 30;
    let events = [
        (
            "wake_ready",
            ready,
            json!({"wake_id":wake,"messages":[
                {"message_id":Uuid::new_v4(),"cause":"inbox_mail","cause_at_ms":cause - 100},
                {"message_id":wake,"cause":"owner_mail","cause_at_ms":cause}
            ]}),
        ),
        ("wake_delivered", delivered, json!({"wake_id":wake})),
        (
            "wake_ready",
            delivered + 10,
            json!({"wake_id":Uuid::new_v4(),"messages":[]}),
        ),
        (
            "wake_throttled",
            delivered + 20,
            json!({"wake_id":wake,"cause_at_ms":cause}),
        ),
        (
            "wake_ready",
            delivered + 30,
            json!({"wake_id":wake,"messages":[
                {"message_id":wake,"cause":"owner_mail"}
            ]}),
        ),
        ("turn_started", delivered + 40, json!({"wake_id":wake})),
    ]
    .map(
        |(kind, at_ms, detail)| aq_supervisor_control::telemetry::Event {
            key: format!("{kind}:{at_ms}"),
            at_ms,
            kind,
            detail,
        },
    );
    let mut tx = o.f.pool.begin().await.unwrap();
    aq_supervisor_control::telemetry::append(&mut tx, conversation, Uuid::new_v4(), &events)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    let name = "session.supervisor.telemetry";
    let (status, first) = o
        .command(
            name,
            json!({"params":{
                "conversation_id":conversation,"limit":1
            }}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(first["events"][0]["cause_at_ms"], cause);
    assert_eq!(first["events"][0]["detail"], events[0].detail);
    assert_eq!(first["has_more"], true);

    let (status, rest) = o
        .command(
            name,
            json!({"params":{
                "conversation_id":conversation,"session_id":first["session_id"],
                "after_sequence":first["next_after_sequence"]
            }}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{rest}");
    assert_eq!(rest["has_more"], false);
    let rows = rest["events"].as_array().unwrap();
    assert_eq!(rows.len(), 5);
    assert_eq!(
        rows[0]["at_ms"].as_u64().unwrap() - first["events"][0]["cause_at_ms"].as_u64().unwrap(),
        730
    );
    assert_eq!(
        rows[0]["at_ms"].as_u64().unwrap() - first["events"][0]["at_ms"].as_u64().unwrap(),
        30
    );
    for (row, event) in rows.iter().zip(&events[1..]) {
        assert_eq!(row["detail"], event.detail);
    }
    for i in [0, 1, 3, 4] {
        assert_eq!(rows[i].get("cause_at_ms"), Some(&Value::Null));
    }
    assert_eq!(rows[2]["cause_at_ms"], cause);
}
