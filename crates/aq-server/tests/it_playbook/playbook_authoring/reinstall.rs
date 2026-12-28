//! Task 7817fa9e: after a start, the active playbooks are put back in the
//! engine source by source. An engine that answers
//! `playbook_capacity_exhausted` for a while does not leave delivery out
//! until someone acts, one source that keeps failing does not keep another
//! out or undo it, and the state of each is readable while it lasts.
use super::*;
use aq_playbook_authoring::{
    builtin::{DELIVERY, DELIVERY_BINDING},
    complete::reinstall::{Reinstalls, State},
};

/// The worked example's source and the built-in delivery source, both with
/// an active, deployed run of the example's artifact. Returns the digest.
async fn two_active_sources(host: &Host) -> String {
    let pool = &host.pool;
    notify_source(host, example("source.md"), 1).await;
    let (_, task) = authored(host).await;
    authoring::completed(host, task, &answered(saved_outcome()))
        .await
        .unwrap();
    let (digest, artifact): (String, Value) = sqlx::query_as(
        "SELECT artifact_digest,artifact FROM playbook_authoring_runs WHERE source_id=$1 AND active",
    )
    .bind(NOTIFY)
    .fetch_one(pool)
    .await
    .unwrap();
    let delivery = authoring::builtin::delivery(false);
    ensure_builtin(pool, &delivery).await.unwrap();
    host.document(DELIVERY)
        .set("Settle each result.\n", 1, json!({}));
    let run = requested(host, DELIVERY).await.unwrap().expect("a run");
    let saved = Finished {
        status: Ended::Saved,
        activate: true,
        artifact_digest: Some(digest.clone()),
        artifact: Some(artifact),
        ..Finished::default()
    };
    assert!(finish(pool, run, &saved).await.unwrap());
    // Both were put into effect before the stop: only the start-up
    // reinstall puts them back (not the pass for undeployed saves).
    sqlx::query("UPDATE playbook_authoring_runs SET deployed=TRUE WHERE active")
        .execute(pool)
        .await
        .unwrap();
    digest
}

fn delivery_activations(host: &Host) -> usize {
    let engine = host.engine.lock().unwrap();
    (engine.activations.iter())
        .filter(|(binding, _)| binding == DELIVERY_BINDING)
        .count()
}

/// Fails on 448bdcf1: there `serve` tried the whole set once and then only
/// every 15th poll (30 s), so delivery stayed out of the engine.
#[tokio::test]
async fn capacity_exhausted_after_a_start_still_ends_with_delivery_active_without_an_action() {
    let (_db, mut host) = setup().await;
    let reinstalls = Reinstalls::with_backoff(Duration::from_millis(20), Duration::from_millis(80));
    host.reinstalls = Some(reinstalls.clone());
    let digest = two_active_sources(&host).await;
    // A new process: the engine lost both and refuses its first five
    // installs and activations as busy.
    *host.engine.lock().unwrap() = Engine {
        overloaded: 5,
        ..Engine::default()
    };
    let (stop, receiver) = tokio::sync::watch::channel(false);
    let serving = tokio::spawn(authoring::serve(host.clone(), receiver));
    // Waits on the condition, not for a number of seconds: a busy machine
    // only makes this slower.
    while reinstalls.view().status != "ready" {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    stop.send(true).unwrap();
    serving.await.unwrap();
    let view = reinstalls.view();
    assert_eq!(
        (view.status, view.delivery),
        ("ready", "active"),
        "{view:?}"
    );
    let engine = host.engine.lock().unwrap();
    assert_eq!(engine.overloaded, 0, "every refusal was used");
    assert!(engine.installed.contains(&digest));
    assert!(
        (engine.activations).contains(&(DELIVERY_BINDING.to_string(), digest.clone())),
        "{:?}",
        engine.activations
    );
    assert!(engine.activations.contains(&(BINDING.to_string(), digest)));
    // Delivery went first and needed retries; each source ended active.
    assert_eq!(view.sources[0].source, DELIVERY);
    assert!(view.sources[0].attempts > 1, "{view:?}");
    assert!(view.sources.iter().all(|s| s.state == State::Active));
    assert!(view.sources.iter().all(|s| s.last_error.is_none()));
}

#[tokio::test]
async fn one_source_that_keeps_failing_neither_blocks_nor_undoes_delivery_and_status_shows_each() {
    let (_db, host) = setup().await;
    two_active_sources(&host).await;
    let reinstalls = Reinstalls::with_backoff(Duration::from_millis(1), Duration::from_millis(4));
    // Delivery's first install is refused as busy; the example's source is
    // refused on every activation.
    *host.engine.lock().unwrap() = Engine {
        overloaded: 1,
        refuses_source: Some(NOTIFY.into()),
        ..Engine::default()
    };
    authoring::complete::reinstall::pass(&host, &reinstalls).await;
    let view = reinstalls.view();
    // Readiness is degraded while delivery is not active.
    assert_eq!(
        (view.status, view.delivery),
        ("degraded", "failed"),
        "{view:?}"
    );
    let (delivery, notify) = (&view.sources[0], &view.sources[1]);
    assert_eq!(
        (delivery.source.as_str(), delivery.state),
        (DELIVERY, State::Failed)
    );
    assert!(
        (delivery.last_error.as_deref()).is_some_and(|e| e.contains("playbook_capacity_exhausted")),
        "{view:?}"
    );
    assert_eq!(
        (notify.source.as_str(), notify.state),
        (NOTIFY, State::Failed)
    );
    assert_eq!((delivery.attempts, notify.attempts), (1, 1));
    assert_eq!(delivery_activations(&host), 0);

    // Delivery comes back; the other source goes on failing, on its own.
    for _ in 0..20 {
        tokio::time::sleep(Duration::from_millis(5)).await;
        authoring::complete::reinstall::pass(&host, &reinstalls).await;
    }
    let view = reinstalls.view();
    assert_eq!(
        (view.status, view.delivery),
        ("degraded", "active"),
        "{view:?}"
    );
    let (delivery, notify) = (&view.sources[0], &view.sources[1]);
    assert_eq!((delivery.state, delivery.attempts), (State::Active, 2));
    assert_eq!(notify.state, State::Failed);
    assert!(notify.attempts > 2, "{view:?}");
    assert!(notify.retry_in_ms.is_some(), "{view:?}");
    // Delivery was activated once and never again while the other retried.
    assert_eq!(delivery_activations(&host), 1);

    // The failing source recovers: everything is ready, delivery untouched.
    host.engine.lock().unwrap().refuses_source = None;
    for _ in 0..20 {
        if reinstalls.complete() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
        authoring::complete::reinstall::pass(&host, &reinstalls).await;
    }
    let view = reinstalls.view();
    assert_eq!(
        (view.status, view.delivery),
        ("ready", "active"),
        "{view:?}"
    );
    assert_eq!(view.sources[1].state, State::Active);
    assert_eq!(delivery_activations(&host), 1);
    let engine = host.engine.lock().unwrap();
    assert!(engine.activations.iter().any(|(b, _)| b == BINDING));
}
