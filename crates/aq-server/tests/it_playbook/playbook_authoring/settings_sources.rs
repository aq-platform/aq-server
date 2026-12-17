//! Settings commands, increment 4: a playbook source's document set with
//! `settings.set` starts authoring as `playbook.source.edit` does, its record
//! is read-only, and the document edit route replays an operation ID.
use super::*;
use aq_playbook_authoring::settings_backend::{SOURCES_KEY, Sources, after_set};
use aq_settings::{Actor, Caller, Service, Set};

fn owner() -> Actor {
    Actor {
        caller: Caller::Owner,
        id: Uuid::from_u128(7),
        on_behalf_of: None,
    }
}

fn set(key: &str, value: Value, revision: &str) -> Set {
    Set {
        key: key.into(),
        value,
        expected_revision: revision.into(),
        operation_id: Uuid::new_v4(),
        reason: Some("Settings".into()),
    }
}

async fn registered(api: &Api, host: &Host) -> Uuid {
    let (status, view) = api
        .call("POST", SOURCES, Some(registration(example("source.md"))))
        .await;
    assert_eq!(status, 200, "{view}");
    let task = latest_task(host).await;
    authoring::completed(host, task, &answered(saved_outcome()))
        .await
        .unwrap();
    task
}

#[tokio::test]
async fn a_document_set_starts_authoring_and_the_record_is_read_only() {
    let (_db, host, api) = api().await;
    let first = registered(&api, &host).await;
    let service = Service::new(&host.pool).with(Sources::new(&host));
    let key = format!("{SOURCES_KEY}.{NOTIFY}");
    let read = service.get(Caller::Owner, &key, None).await.unwrap();
    assert_eq!(read["value"]["markdown"], example("source.md"));
    assert_eq!(
        read["value"]["commands"],
        json!(["message.send", "work.read"])
    );
    assert_eq!(read["parsed"]["latest"]["status"], "saved");
    let revision = read["revision"].as_str().unwrap().to_owned();

    for field in ["commands", "events"] {
        let field = format!("{key}.{field}");
        let refused = service
            .set(owner(), &set(&field, json!([]), &revision), clock_ms())
            .await
            .unwrap_err();
        assert_eq!(
            refused.details(None),
            json!({"key": field, "use": "playbook.source.register"})
        );
    }
    let mut unit = read["value"].clone();
    unit["events"] = json!([]);
    let refused = service
        .set(owner(), &set(&key, unit, &revision), clock_ms())
        .await
        .unwrap_err();
    assert_eq!(refused.details(None)["use"], "playbook.source.register");
    assert_eq!(runs(&host.pool).await, 1);

    let request = set(&format!("{key}.markdown"), json!(reworded(2)), &revision);
    let receipt = service.set(owner(), &request, clock_ms()).await.unwrap();
    // What the server does once a set has committed.
    after_set(&host, &receipt).await;
    assert_eq!(receipt.previous_revision, revision);
    let next = (revision.parse::<u64>().unwrap() + 1).to_string();
    assert_eq!(receipt.revision, next);
    // As `playbook.source.edit`: a new authoring run is under way.
    let view = source_view(&host).await;
    assert_eq!(view["latest"]["status"], "running");
    assert_eq!(view["revision"], json!(next.parse::<u64>().unwrap()));
    assert_ne!(latest_task(&host).await, first);
    assert_eq!(
        authoring::stored_markdown(&host.pool, NOTIFY)
            .await
            .unwrap()
            .unwrap()
            .0,
        reworded(2)
    );

    let replay = service.set(owner(), &request, clock_ms()).await.unwrap();
    after_set(&host, &replay).await;
    assert!(replay.replayed);
    assert_eq!(replay.revision, receipt.revision);
    assert_eq!(runs(&host.pool).await, 2);
    let stale = service
        .set(
            owner(),
            &set(&format!("{key}.markdown"), json!(reworded(3)), &revision),
            clock_ms(),
        )
        .await
        .unwrap_err();
    assert_eq!(stale.details(None)["current_revision"], json!(next));
}

#[tokio::test]
async fn the_document_edit_route_replays_an_operation_id() {
    let (_db, host, api) = api().await;
    registered(&api, &host).await;
    let revision = authoring::get(&host.pool, NOTIFY)
        .await
        .unwrap()
        .unwrap()
        .revision;
    let path = format!("{SOURCES}/{NOTIFY}/markdown");
    let operation = Uuid::new_v4();
    let body =
        json!({"markdown": reworded(2), "expected_revision": revision, "operation_id": operation});
    let (status, first) = api.call("PUT", &path, Some(body.clone())).await;
    assert_eq!(status, 200, "{first}");
    assert_eq!(first["revision"], revision + 1);
    // The same edit again answers as the first did; it is not a stale save.
    let (status, again) = api.call("PUT", &path, Some(body)).await;
    assert_eq!(status, 200, "{again}");
    assert_eq!(again["revision"], first["revision"]);
    let other = json!({"markdown": reworded(3), "expected_revision": revision + 1, "operation_id": operation});
    assert_eq!(api.call("PUT", &path, Some(other)).await.0, 409);
    // Without an operation ID the edit is fenced as before.
    let plain = json!({"markdown": reworded(3), "expected_revision": revision});
    assert_eq!(api.call("PUT", &path, Some(plain)).await.0, 409);
}
