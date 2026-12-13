//! SQL source ownership with explicitly synthetic observation/export facts.
use crate::common;
use aq_admission::Digest;
use aq_server::profiled_execution::{
    policies,
    source_exports::{self, Reservation},
};
use aq_server::source_retention::profiled_base::{RetentionObservation, VerifiedExport};
use common::{
    profiled::NOW,
    source_exports::{setup, synthetic_fact},
};
use std::sync::{Arc, atomic::Ordering};
use uuid::Uuid;

#[tokio::test]
async fn released_failures_do_not_accumulate_metadata_quota() {
    use aq_history_caps::{Kind, source_exports as storage};

    let (f, mut request, _dir) = setup().await;
    let pool = f.db.pool().await;
    common::set_source_limits(&pool, 67_108_864, 65_536).await;
    let Reservation::Pending(verified) = source_exports::reserve(&f.state, request.clone())
        .await
        .unwrap()
    else {
        panic!("new reservation")
    };
    let fact = synthetic_fact(&verified);
    source_exports::finalize(&f.state, &verified, &fact)
        .await
        .unwrap();
    request.operation_id = Uuid::new_v4();
    let Reservation::Pending(live) = source_exports::reserve(&f.state, request.clone())
        .await
        .unwrap()
    else {
        panic!("live reservation")
    };
    let mut conn = pool.acquire().await.unwrap();
    let baseline = aq_history_caps::usage(
        &mut conn,
        Kind::SourceExports,
        Some(request.project_id),
        NOW,
    )
    .await
    .unwrap();
    let request_bytes = request.clone().encode().unwrap().bytes.len() as i64;
    let pending_bytes = request_bytes + 4_194_304;
    assert_eq!(baseline.scope_rows, 2);
    assert_eq!(
        baseline.scope_bytes,
        pending_bytes + request_bytes + fact.canonical_bytes().unwrap().len() as i64
    );
    let staging = aq_history_caps::staging_used(&mut conn, NOW as i64)
        .await
        .unwrap();

    // Twenty failures exceed the 64 MiB cap under the former ten-minute rule.
    // All operations use the same clock: no expiry or reconciliation can help.
    assert!(20 * pending_bytes > 67_108_864);
    for _ in 0..20 {
        request.operation_id = Uuid::new_v4();
        assert!(matches!(
            source_exports::reserve(&f.state, request.clone())
                .await
                .unwrap(),
            Reservation::Pending(_)
        ));
        let mut owner = source_exports::orphans::own_operation(&f.state, request.operation_id)
            .await
            .unwrap();
        storage::lock_staging(&mut owner).await.unwrap();
        assert!(
            storage::orphans::release_owned(
                &mut owner,
                request.operation_id,
                request.project_id,
                NOW as i64,
                "offer_assembly",
            )
            .await
            .unwrap()
        );
        owner.commit().await.unwrap();
        assert_eq!(
            aq_history_caps::usage(
                &mut conn,
                Kind::SourceExports,
                Some(request.project_id),
                NOW
            )
            .await
            .unwrap(),
            baseline
        );
        assert_eq!(
            aq_history_caps::staging_used(&mut conn, NOW as i64)
                .await
                .unwrap(),
            staging
        );
    }
    // The diagnostic reads the same usage above and these pending/release pages.
    let (pending, totals) = storage::pressure::pending(&mut conn, request.project_id, 64)
        .await
        .unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(totals.rows, 1);
    assert_eq!(totals.metadata_bytes, pending_bytes);
    assert_eq!(totals.reserved_bytes, live.reserved_bytes() as i64);
    let releases = storage::pressure::recent_releases(&mut conn, request.project_id, 64)
        .await
        .unwrap();
    assert_eq!(releases.len(), 20);
    assert!(releases.iter().all(|r| r["charged_bytes"] == 0));
    request.operation_id = Uuid::new_v4();
    assert!(matches!(
        source_exports::reserve(&f.state, request).await.unwrap(),
        Reservation::Pending(_)
    ));
}

#[tokio::test]
async fn durable_reservation_precedes_io_exact_retry_survives_capacity_without_grant() {
    let (f, request, _dir) = setup().await;
    let pool = f.db.pool().await;
    let before: i64 = sqlx::query_scalar("SELECT count(*) FROM execution_attempts")
        .fetch_one(&pool)
        .await
        .unwrap();
    let Reservation::Pending(token) = source_exports::reserve(&f.state, request.clone())
        .await
        .unwrap()
    else {
        panic!("no I/O completion exists")
    };
    assert_eq!(token.request_digest(), &request.digest().unwrap());
    assert_eq!(token.reserved_bytes(), 1_114_112);
    assert!(matches!(
        source_exports::reserve(&f.state, request.clone())
            .await
            .unwrap(),
        Reservation::Pending(_)
    ));
    let mut another = request.clone();
    another.operation_id = Uuid::new_v4();
    assert!(source_exports::reserve(&f.state, another).await.is_err());
    let mut conflict = request.clone();
    conflict.logical_identity = "different".into();
    assert!(source_exports::reserve(&f.state, conflict).await.is_err());
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM execution_attempts")
            .fetch_one(&pool)
            .await
            .unwrap(),
        before
    );
    assert_eq!(sqlx::query_scalar::<_,i64>("SELECT count(*) FROM profiled_source_exports WHERE state='pending' AND verified_bytes IS NULL AND charged_bytes=reserved_bytes").fetch_one(&pool).await.unwrap(),1);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM profiled_owner_journals")
            .fetch_one(&pool)
            .await
            .unwrap(),
        0
    );
}
#[tokio::test]
async fn pending_unknown_export_is_not_pruned_and_stale_observation_cannot_reserve_new_operation() {
    let (f, request, _dir) = setup().await;
    let pool = f.db.pool().await;
    source_exports::reserve(&f.state, request.clone())
        .await
        .unwrap();
    f.time.store((NOW + 31000) as i64, Ordering::SeqCst);
    assert!(matches!(
        source_exports::reserve(&f.state, request.clone())
            .await
            .unwrap(),
        Reservation::Pending(_)
    ));
    let mut another = request.clone();
    another.operation_id = Uuid::new_v4();
    assert!(source_exports::reserve(&f.state, another).await.is_err());
    assert!(
        sqlx::query("DELETE FROM profiled_source_exports WHERE operation_id=$1")
            .bind(request.operation_id)
            .execute(&pool)
            .await
            .is_err()
    );
    assert!(
        sqlx::query("UPDATE profiled_source_exports SET charged_bytes=1 WHERE operation_id=$1")
            .bind(request.operation_id)
            .execute(&pool)
            .await
            .is_err()
    );
    assert!(
        sqlx::query("UPDATE profiled_source_exports SET request_digest=$2 WHERE operation_id=$1")
            .bind(request.operation_id)
            .bind("f".repeat(64))
            .execute(&pool)
            .await
            .is_err()
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT sum(charged_bytes)::BIGINT FROM profiled_source_exports"
        )
        .fetch_one(&pool)
        .await
        .unwrap(),
        1_114_112
    );
}
#[tokio::test]
async fn unknown_source_scope_and_unretained_observation_never_mint_owned_io_token() {
    let (f, request, _dir) = setup().await;
    let mut changed = request.clone();
    changed.source_observation.digest = Digest::of(b"missing");
    assert!(source_exports::reserve(&f.state, changed).await.is_err());
    changed = request.clone();
    changed.base.hex = "c".repeat(40);
    assert!(source_exports::reserve(&f.state, changed).await.is_err());
    changed = request;
    changed.source_retention_handle = Uuid::new_v4();
    assert!(source_exports::reserve(&f.state, changed).await.is_err());
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM profiled_source_exports")
            .fetch_one(&f.db.pool().await)
            .await
            .unwrap(),
        0
    );
}
#[tokio::test]
async fn reservation_clock_is_rechecked_after_observed_quota_lock_wait() {
    let (f, request, _dir) = setup().await;
    let pool = f.db.pool().await;
    let mut blocker = pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(719247031)")
        .execute(&mut *blocker)
        .await
        .unwrap();
    let blocker_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *blocker)
        .await
        .unwrap();
    let state = f.state.clone();
    let pending = tokio::spawn(async move { source_exports::reserve(&state, request).await });
    observed_lock_wait(&pool, blocker_pid)
        .await
        .expect("observed actual quota lock wait");
    f.time.store((NOW + 31000) as i64, Ordering::SeqCst);
    blocker.commit().await.unwrap();
    assert!(pending.await.unwrap().is_err());
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM profiled_source_exports")
            .fetch_one(&pool)
            .await
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn retired_policy_allows_only_original_fixed_scope_pending_reconciliation() {
    let (mut f, request, _dir) = setup().await;
    source_exports::reserve(&f.state, request.clone())
        .await
        .unwrap();
    let mut config = (*f.state.config).clone();
    let mut native = (**config.profiled_execution.as_ref().unwrap()).clone();
    native.revision += 1;
    native.projects[0].enabled = false;
    config.profiled_execution = Some(Arc::new(native));
    f.state.config = Arc::new(config);
    policies::install(&f.state).await.unwrap();
    f.time.store((NOW + 31000) as i64, Ordering::SeqCst);
    let Reservation::Pending(original) = source_exports::reserve(&f.state, request.clone())
        .await
        .unwrap()
    else {
        panic!("reconciliation is not completion")
    };
    assert_eq!(original.request_digest(), &request.digest().unwrap());
    let mut changed = request.clone();
    changed.operation_id = Uuid::new_v4();
    assert!(source_exports::reserve(&f.state, changed).await.is_err());
    changed = request;
    changed.logical_identity = "different-scope".into();
    assert!(source_exports::reserve(&f.state, changed).await.is_err());
    assert_eq!(sqlx::query_scalar::<_,i64>("SELECT count(*) FROM profiled_source_exports WHERE state='pending' AND verified_bytes IS NULL AND charged_bytes=reserved_bytes").fetch_one(&f.db.pool().await).await.unwrap(),1);
}
// Structural component fixture only. Actual Git export/hash/retention is
// independently qualified by source_retention::profiled_base's pinned-peer test.
#[tokio::test]
async fn completion_retains_original_fact_releases_only_excess_reservation_and_refuses_refresh() {
    let (f, request, _dir) = setup().await;
    let pool = f.db.pool().await;
    let Reservation::Pending(token) = source_exports::reserve(&f.state, request.clone())
        .await
        .unwrap()
    else {
        panic!()
    };
    let fact = synthetic_fact(&token);
    let original = fact.canonical_bytes().unwrap();
    source_exports::finalize(&f.state, &token, &fact)
        .await
        .unwrap();
    source_exports::finalize(&f.state, &token, &fact)
        .await
        .unwrap();
    let charged: i64 = sqlx::query_scalar(
        "SELECT charged_bytes FROM profiled_source_exports WHERE operation_id=$1",
    )
    .bind(request.operation_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        charged as u64,
        fact.bundle_bytes() + fact.manifest_bytes().len() as u64
    );
    let mut another = request.clone();
    another.operation_id = Uuid::new_v4();
    assert!(matches!(
        source_exports::reserve(&f.state, another).await.unwrap(),
        Reservation::Pending(_)
    ));
    let mut altered: serde_json::Value = serde_json::from_slice(&original).unwrap();
    altered["observed_at_ms"] = serde_json::json!(NOW + 1);
    altered["expires_at_ms"] = serde_json::json!(NOW + 30001);
    altered.sort_all_objects();
    let changed = aq_server::source_retention::profiled_base::VerifiedExport::decode_stored(
        &token,
        &serde_json::to_vec(&altered).unwrap(),
    )
    .unwrap();
    assert!(
        source_exports::finalize(&f.state, &token, &changed)
            .await
            .is_err()
    );
    f.time.store((NOW + 31000) as i64, Ordering::SeqCst);
    let mut historical = f.state.clone();
    historical.source_retention = None;
    let Reservation::Verified {
        canonical_verified, ..
    } = source_exports::reserve(&historical, request).await.unwrap()
    else {
        panic!()
    };
    assert_eq!(canonical_verified, original);
}
#[tokio::test]
async fn linked_attempt_wrapper_has_zero_extra_charge_only_for_exact_verified_export() {
    let (f, request, _dir) = setup().await;
    let pool = f.db.pool().await;
    let Reservation::Pending(token) = source_exports::reserve(&f.state, request.clone())
        .await
        .unwrap()
    else {
        panic!()
    };
    let fact = synthetic_fact(&token);
    source_exports::finalize(&f.state, &token, &fact)
        .await
        .unwrap();
    let retained = observation(&token, &fact);
    let mut tx = pool.begin().await.unwrap();
    let manifest = source_exports::link_locked(
        &f.state,
        &mut tx,
        &f.profiled.offer.binding.session,
        source_exports::LinkEvidence::new(&token, &fact, &retained),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(manifest.artifact_id, request.operation_id);
    assert_unscoped_routes_forbidden(&f).await;
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT reserved_bytes FROM source_bases WHERE attempt_id=$1")
            .bind(f.profiled.offer.binding.attempt_id)
            .fetch_one(&pool)
            .await
            .unwrap(),
        0
    );
    assert!(sqlx::query("UPDATE source_bases SET manifest=jsonb_set(manifest,'{bundle_digest}',to_jsonb($2::TEXT)) WHERE attempt_id=$1").bind(f.profiled.offer.binding.attempt_id).bind("f".repeat(64)).execute(&pool).await.is_err());
    assert!(
        sqlx::query("UPDATE profiled_source_exports SET charged_bytes=1 WHERE operation_id=$1")
            .bind(request.operation_id)
            .execute(&pool)
            .await
            .is_err()
    );
    assert!(sqlx::query("UPDATE source_bases SET profiled_export_operation_id=NULL,reserved_bytes=1 WHERE attempt_id=$1").bind(f.profiled.offer.binding.attempt_id).execute(&pool).await.is_err());
    assert!(
        sqlx::query("DELETE FROM source_bases WHERE attempt_id=$1")
            .bind(f.profiled.offer.binding.attempt_id)
            .execute(&pool)
            .await
            .is_err()
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM profiled_owner_journals")
            .fetch_one(&pool)
            .await
            .unwrap(),
        0
    );
}
#[tokio::test]
async fn source_link_rechecks_freshness_after_observed_owned_export_lock_wait() {
    let (f, request, _dir) = setup().await;
    let pool = f.db.pool().await;
    let Reservation::Pending(token) = source_exports::reserve(&f.state, request.clone())
        .await
        .unwrap()
    else {
        panic!()
    };
    let fact = synthetic_fact(&token);
    source_exports::finalize(&f.state, &token, &fact)
        .await
        .unwrap();
    let retained = observation(&token, &fact);
    let mut blocker = pool.begin().await.unwrap();
    sqlx::query(
        "SELECT operation_id FROM profiled_source_exports WHERE operation_id=$1 FOR UPDATE",
    )
    .bind(request.operation_id)
    .execute(&mut *blocker)
    .await
    .unwrap();
    let blocker_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *blocker)
        .await
        .unwrap();
    let state = f.state.clone();
    let session = f.profiled.offer.binding.session.clone();
    let pending_pool = f.db.pool().await;
    let pending = tokio::spawn(async move {
        let mut tx = pending_pool.begin().await.unwrap();
        let result = source_exports::link_locked(
            &state,
            &mut tx,
            &session,
            source_exports::LinkEvidence::new(&token, &fact, &retained),
        )
        .await;
        if result.is_ok() {
            tx.commit().await.unwrap();
        }
        result
    });
    let observed = observed_lock_wait(&pool, blocker_pid).await;
    if observed.is_err() {
        blocker.rollback().await.unwrap();
        panic!(
            "no observed owner wait; task outcome {:?}",
            pending.await.unwrap()
        );
    }
    f.time.store((NOW + 31000) as i64, Ordering::SeqCst);
    blocker.commit().await.unwrap();
    assert!(pending.await.unwrap().is_err());
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM profiled_launch_source_exports")
            .fetch_one(&pool)
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM source_bases")
            .fetch_one(&pool)
            .await
            .unwrap(),
        0
    );
}
#[tokio::test]
async fn worst_case_pending_metadata_is_bounded_and_original_replay_remains_available() {
    let (f, request, _dir) = setup().await;
    common::set_source_limits(&f.db.pool().await, 268_435_456, 65536).await;
    let mut accepted = 0;
    for _ in 0..64 {
        let mut next = request.clone();
        next.operation_id = if accepted == 0 {
            request.operation_id
        } else {
            Uuid::new_v4()
        };
        match source_exports::reserve(&f.state, next).await {
            Ok(Reservation::Pending(_)) => accepted += 1,
            Err(aq_server::error::AppError::PayloadTooLarge(_)) => break,
            _ => panic!("unexpected source reservation outcome"),
        }
    }
    assert!(accepted > 0 && accepted < 64);
    let bytes:i64=sqlx::query_scalar("SELECT sum(octet_length(request_bytes)+COALESCE(octet_length(verified_bytes),4194304))::BIGINT FROM profiled_source_exports").fetch_one(&f.db.pool().await).await.unwrap();
    assert!(bytes <= 67_108_864);
    assert!(matches!(
        source_exports::reserve(&f.state, request).await.unwrap(),
        Reservation::Pending(_)
    ));
}

/// `max_staging_bytes` is the Settings value `source-retention-limits`: the
/// setup leaves room for one export, an owner or global supervisor raises
/// the cap through HTTP or its registry command, and the next reservation honours both byte limits.
#[tokio::test]
async fn a_staging_cap_saved_in_settings_applies_to_the_next_reservation() {
    for supervisor in [false, true] {
        save_staging_cap_and_reserve(supervisor).await;
    }
}

async fn save_staging_cap_and_reserve(supervisor: bool) {
    use axum::{body::Body, http::Request};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    const PATH: &str = "/api/settings/source-retention-limits";
    let (f, request, _dir) = setup().await;
    let pool = f.db.pool().await;
    let first = source_exports::reserve(&f.state, request.clone()).await;
    assert!(matches!(first, Ok(Reservation::Pending(_))));
    let mut second = request.clone();
    second.operation_id = Uuid::new_v4();
    let refused = source_exports::reserve(&f.state, second.clone()).await;
    assert!(matches!(
        refused,
        Err(aq_server::error::AppError::PayloadTooLarge(_))
    ));
    let (app, request) = if supervisor {
        let token = common::supervisor::supervisor_token(&f.state, &pool, None).await;
        #[cfg(feature = "supervisor_full_access")]
        let (app, path) = (
            aq_server::build_worker_router_with_owner_app(
                f.state.clone(),
                aq_server::build_admin_router(f.state.clone()),
            ),
            "/api/v1/commands/settings.source_retention_limits.set".to_owned(),
        );
        #[cfg(not(feature = "supervisor_full_access"))]
        let (app, path) = (
            aq_server::build_worker_router(f.state.clone()),
            format!("/v1/supervisor/admin{PATH}"),
        );
        (app, {
            let request = if cfg!(feature = "supervisor_full_access") {
                Request::post(path)
            } else {
                Request::put(path)
            };
            request.header("authorization", format!("Bearer {token}"))
        })
    } else {
        (
            aq_server::build_admin_router(f.state.clone()),
            Request::put(PATH)
                .header("x-aq-dev-email", "owner@localhost")
                .header("x-aq-request", "1"),
        )
    };
    let request = request
        .header("content-type", "application/json")
        .body(())
        .unwrap();
    let write_body = |params: serde_json::Value| {
        let value = if supervisor && cfg!(feature = "supervisor_full_access") {
            serde_json::json!({"params": params})
        } else {
            params
        };
        Body::from(value.to_string())
    };
    let saved = app
        .clone()
        .oneshot(request.clone().map(|()| {
            write_body(serde_json::json!({
                "limits": {"max_staging_bytes": 68_719_476_736_u64, "max_bundle_bytes": 65536_u64},
                "expected_revision": "0",
                "operation_id": Uuid::new_v4(),
            }))
        }))
        .await
        .unwrap();
    let status = saved.status();
    let body = saved.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(status, 200, "supervisor={supervisor}: {body:?}");
    let receipt: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let read = aq_role_settings::http::read(&pool, PATH).await.unwrap();
    assert_eq!(read["limits"]["max_staging_bytes"], 68_719_476_736_u64);
    assert_eq!(read["limits"]["max_bundle_bytes"], 65536_u64);
    let admitted = source_exports::reserve(&f.state, second.clone()).await;
    let Ok(Reservation::Pending(token)) = admitted else {
        panic!("the next reservation must use the saved staging cap")
    };
    assert_eq!(token.reserved_bytes(), 65536 + 1_048_576);

    // Change only the bundle cap on the same running server. The next fresh
    // reservation must charge that value rather than the earlier one.
    let saved = app
        .clone()
        .oneshot(request.clone().map(|()| {
            write_body(serde_json::json!({
                "limits": {"max_staging_bytes": 68_719_476_736_u64, "max_bundle_bytes": 32768_u64},
                "expected_revision": receipt["revision"],
                "operation_id": Uuid::new_v4(),
            }))
        }))
        .await
        .unwrap();
    let status = saved.status();
    let body = saved.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(status, 200, "supervisor={supervisor}: {body:?}");
    let receipt: serde_json::Value = serde_json::from_slice(&body).unwrap();
    second.operation_id = Uuid::new_v4();
    let admitted = source_exports::reserve(&f.state, second.clone()).await;
    let Ok(Reservation::Pending(token)) = admitted else {
        panic!("the next reservation must use the saved bundle cap")
    };
    assert_eq!(token.reserved_bytes(), 32768 + 1_048_576);

    // Lowering the staging cap also applies immediately, including when the
    // existing reservations already exceed the new cap.
    let saved = app
        .oneshot(request.map(|()| {
            write_body(serde_json::json!({
                "limits": {"max_staging_bytes": 1_u64, "max_bundle_bytes": 32768_u64},
                "expected_revision": receipt["revision"],
                "operation_id": Uuid::new_v4(),
            }))
        }))
        .await
        .unwrap();
    let status = saved.status();
    let body = saved.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(status, 200, "supervisor={supervisor}: {body:?}");
    let read = aq_role_settings::http::read(&pool, PATH).await.unwrap();
    assert_eq!(read["limits"]["max_staging_bytes"], 1_u64);
    second.operation_id = Uuid::new_v4();
    assert!(matches!(
        source_exports::reserve(&f.state, second).await,
        Err(aq_server::error::AppError::PayloadTooLarge(_))
    ));
}

/// Moved from the lib's unit tests (the lib line ratchet): the export request
/// identity is exact and the synthetic token fabricates no execution binding.
mod request_identity {
    use aq_admission::{ArtifactRef, Digest};
    use aq_server::profiled_execution::source_exports::{Request, synthetic_reserved_export};
    use aq_worker_protocol::{ObjectAlgorithm, ObjectId};
    use uuid::Uuid;
    fn request() -> Request {
        Request {
            schema_version: 1,
            operation_id: Uuid::from_u128(1),
            project_id: Uuid::from_u128(2),
            project_revision: 1,
            repository_id: Uuid::from_u128(3),
            logical_identity: "fixture-repository".into(),
            binding_generation: 1,
            base: ObjectId {
                algorithm: ObjectAlgorithm::Sha1,
                hex: "a".repeat(40),
            },
            source_retention_handle: Uuid::from_u128(4),
            source_observation: ArtifactRef {
                id: aq_admission::Text::new("synthetic-observation").unwrap(),
                version: aq_admission::Text::new("1").unwrap(),
                digest: Digest::of(b"observation"),
            },
        }
    }
    #[test]
    fn export_identity_is_exact_and_no_execution_binding_is_fabricated() {
        let r = request();
        let token = synthetic_reserved_export(r.clone(), 2_097_152).unwrap();
        assert_eq!(token.request_digest(), &r.digest().unwrap());
        assert_eq!(token.reserved_bytes(), 2_097_152);
        let mut changed = r.clone();
        changed.project_revision += 1;
        assert_ne!(r.digest().unwrap(), changed.digest().unwrap());
        changed = r.clone();
        changed.base.hex = "A".repeat(40);
        assert!(changed.validate().is_err());
        changed = r.clone();
        changed.base.hex = "0".repeat(40);
        assert!(changed.validate().is_err());
        changed = r.clone();
        changed.operation_id = Uuid::nil();
        assert!(changed.validate().is_err());
        changed = r;
        changed.logical_identity = "x\n".into();
        assert!(changed.validate().is_err());
        assert!(
            serde_json::from_str::<Request>("{\"schema_version\":1,\"chosen_path\":\"x\"}")
                .is_err()
        );
    }
}

fn observation(
    token: &source_exports::ReservedExport,
    fact: &VerifiedExport,
) -> RetentionObservation {
    let export: serde_json::Value =
        serde_json::from_slice(&fact.canonical_bytes().unwrap()).unwrap();
    let mut observation = serde_json::json!({"request_digest":token.request_digest(),"export_operation_id":token.request().operation_id,"inspection":export["retention_inspection"],"observed_at_ms":NOW,"expires_at_ms":NOW+30000});
    observation.sort_all_objects();
    serde_json::from_value(observation).unwrap()
}
async fn observed_lock_wait(
    pool: &sqlx::PgPool,
    blocker: i32,
) -> Result<(), tokio::time::error::Elapsed> {
    tokio::time::timeout(std::time::Duration::from_secs(1), async {
        loop {
            let waiting: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE datname=current_database() AND $1=ANY(pg_blocking_pids(pid)) AND wait_event_type='Lock')")
                .bind(blocker).fetch_one(pool).await.unwrap();
            if waiting { return; }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }).await
}
async fn assert_unscoped_routes_forbidden(f: &common::profiled::Fixture) {
    use tower::ServiceExt;
    let router = aq_server::build_worker_router(f.state.clone());
    for suffix in [String::new(), "/objects.bundle?offset=0&limit=1024".into()] {
        let response = router
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri(format!(
                        "/v1/execution/sources/base/{}{}",
                        f.profiled.offer.binding.attempt_id, suffix
                    ))
                    .header("authorization", format!("Bearer {}", f.credential))
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::FORBIDDEN);
    }
}

#[tokio::test]
async fn orphan_reservation_reaper_uses_setting_clock_and_durable_release() {
    let (f, request, _dir) = setup().await;
    let pool = f.db.pool().await;
    // Exercise a nondefault Setting, without sleeping or waiting on wall time.
    aq_role_settings::startup(&pool, NOW as i64).await.unwrap();
    let settings = aq_role_settings::settings(&pool).await.unwrap();
    let mut defaults = settings.selection_defaults;
    defaults.source_export_orphan_age_ms = 1234;
    aq_role_settings::save_selection_defaults(
        aq_role_settings::Writer::new(&pool, f.actor, NOW as i64)
            .edit(settings.selection_defaults_revision, Uuid::new_v4()),
        &defaults,
    )
    .await
    .unwrap();
    let Reservation::Pending(token) = source_exports::reserve(&f.state, request.clone())
        .await
        .unwrap()
    else {
        panic!()
    };
    let fact = synthetic_fact(&token);
    let usage = |now| {
        let pool = pool.clone();
        async move {
            let mut conn = pool.acquire().await.unwrap();
            aq_history_caps::staging_used(&mut conn, now).await.unwrap()
        }
    };
    let before = usage(NOW as i64).await;
    assert!(before >= token.reserved_bytes() as i64);
    f.time.store((NOW + 1233) as i64, Ordering::SeqCst);
    assert_eq!(
        source_exports::orphans::reconcile(&f.state, false, "reaper")
            .await
            .unwrap()["items"],
        serde_json::json!([])
    );
    f.time.store((NOW + 1234) as i64, Ordering::SeqCst);
    let dry = source_exports::orphans::reconcile(&f.state, true, "owner")
        .await
        .unwrap();
    assert_eq!(
        dry["items"][0]["operation_id"],
        serde_json::json!(request.operation_id)
    );
    assert_eq!(dry["items"][0]["released"], false);
    assert_eq!(usage((NOW + 1234) as i64).await, before);
    let released = source_exports::orphans::reconcile(&f.state, false, "reaper")
        .await
        .unwrap();
    assert_eq!(released["items"][0]["released"], true);
    assert_eq!(
        usage((NOW + 1234) as i64).await,
        before - token.reserved_bytes() as i64
    );
    let receipt: (String, i64, String, i64) = sqlx::query_as("SELECT state,released_at_ms,release_actor,charged_bytes FROM profiled_source_exports WHERE operation_id=$1")
        .bind(request.operation_id).fetch_one(&pool).await.unwrap();
    assert_eq!(
        receipt,
        ("released".into(), (NOW + 1234) as i64, "reaper".into(), 0)
    );
    assert!(
        source_exports::reserve(&f.state, request.clone())
            .await
            .is_err()
    );
    assert!(
        source_exports::finalize(&f.state, &token, &fact)
            .await
            .is_err()
    );
    assert!(
        sqlx::query(
            "UPDATE profiled_source_exports SET release_actor='changed' WHERE operation_id=$1"
        )
        .bind(request.operation_id)
        .execute(&pool)
        .await
        .is_err()
    );
    assert!(
        source_exports::orphans::reconcile(&f.state, false, "reaper")
            .await
            .unwrap()["items"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    // An ordinary offer retry gets a new ID; old tokens remain fenced.
    let (owner, next) = source_exports::orphans::own_offer(&f.state, request.operation_id)
        .await
        .unwrap();
    assert_ne!(next, request.operation_id);
    let mut retry = request.clone();
    retry.operation_id = next;
    assert!(matches!(
        source_exports::reserve(&f.state, retry).await.unwrap(),
        Reservation::Pending(_)
    ));
    owner.rollback().await.unwrap();
    let (owner, same_next) = source_exports::orphans::own_offer(&f.state, request.operation_id)
        .await
        .unwrap();
    assert_eq!(same_next, next);
    owner.rollback().await.unwrap();
}

#[tokio::test]
async fn orphan_reaper_never_releases_a_live_operation_even_past_age() {
    let (f, request, _dir) = setup().await;
    let owner = source_exports::orphans::own_operation(&f.state, request.operation_id)
        .await
        .unwrap();
    let Reservation::Pending(token) = source_exports::reserve(&f.state, request.clone())
        .await
        .unwrap()
    else {
        panic!()
    };
    source_exports::finalize(&f.state, &token, &synthetic_fact(&token))
        .await
        .unwrap();
    f.time
        .store((NOW + 8 * 24 * 3_600_000) as i64, Ordering::SeqCst);
    for dry_run in [true, false] {
        assert!(
            source_exports::orphans::reconcile(&f.state, dry_run, "reaper")
                .await
                .unwrap()["items"]
                .as_array()
                .unwrap()
                .is_empty()
        );
    }
    assert_eq!(
        sqlx::query_scalar::<_, String>(
            "SELECT state FROM profiled_source_exports WHERE operation_id=$1"
        )
        .bind(request.operation_id)
        .fetch_one(&f.db.pool().await)
        .await
        .unwrap(),
        "verified"
    );
    owner.rollback().await.unwrap();
    assert_eq!(
        source_exports::orphans::reconcile(&f.state, false, "reaper")
            .await
            .unwrap()["items"][0]["operation_id"],
        serde_json::json!(request.operation_id)
    );
}

/// Task d71e4a92: an export owner sits idle in its transaction while its
/// assembly works on other connections. That was unbounded (`0`), so a
/// stalled assembly kept its control connection `idle in transaction`. The
/// bound now holds, PostgreSQL ends a session idle past it (releasing the
/// lock), and the producer's confirmation before publication sees the loss.
#[tokio::test]
async fn an_idle_export_owner_is_ended_by_its_bound_and_publication_sees_the_loss() {
    use source_exports::orphans::{OWNER_IDLE, confirm_owner, own_operation};
    let (f, request, _dir) = setup().await;
    let operation = request.operation_id;
    let mut owner = own_operation(&f.state, operation).await.unwrap();
    let (idle, pid): (String, i32) = sqlx::query_as(
        "SELECT setting,pg_backend_pid() FROM pg_settings WHERE name='idle_in_transaction_session_timeout'",
    )
    .fetch_one(&mut *owner)
    .await
    .unwrap();
    assert_eq!(idle, OWNER_IDLE.as_millis().to_string());
    confirm_owner(&mut owner).await.unwrap();
    // PostgreSQL enforces the bound; a short one here instead of 15 minutes.
    sqlx::query("SELECT set_config('idle_in_transaction_session_timeout','200ms',true)")
        .execute(&mut *owner)
        .await
        .unwrap();
    let pool = f.db.pool().await;
    let ended = async {
        while sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE pid=$1)",
        )
        .bind(pid)
        .fetch_one(&pool)
        .await
        .unwrap()
        {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(10), ended)
        .await
        .expect("PostgreSQL ends the idle owner session");
    assert!(confirm_owner(&mut owner).await.is_err());
    drop(owner);
    // The lock went with the session: a new owner takes it without waiting.
    let next = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        own_operation(&f.state, operation),
    )
    .await
    .expect("the ended owner released its lock")
    .unwrap();
    next.rollback().await.unwrap();
}

#[tokio::test]
async fn independent_housekeeping_reaps_orphans_on_successive_ticks_without_execution_services() {
    let (mut f, request, _dir) = setup().await;
    let pool = f.db.pool().await;
    let (limits, _) = aq_role_settings::source_retention_limits(&mut pool.acquire().await.unwrap())
        .await
        .unwrap();
    common::set_source_limits(&pool, limits.max_staging_bytes * 2, limits.max_bundle_bytes).await;
    let Reservation::Pending(token) = source_exports::reserve(&f.state, request.clone())
        .await
        .unwrap()
    else {
        panic!()
    };
    // A crashed assembler can have verified its bundle before linking it.
    source_exports::finalize(&f.state, &token, &synthetic_fact(&token))
        .await
        .unwrap();
    let mut live = request.clone();
    live.operation_id = Uuid::new_v4();
    let owner = source_exports::orphans::own_operation(&f.state, live.operation_id)
        .await
        .unwrap();
    source_exports::reserve(&f.state, live.clone())
        .await
        .unwrap();
    let orphan_bundle = bundles::bundle(&f, request.operation_id);
    let live_bundle = bundles::bundle(&f, live.operation_id);
    for path in [&orphan_bundle, &live_bundle] {
        std::fs::write(path, bundles::BUNDLE).unwrap();
    }

    // Synchronize with committed deletions rather than sleeping or polling.
    let mut listener = sqlx::postgres::PgListener::connect_with(&pool)
        .await
        .unwrap();
    listener.listen("source_bundle_deleted").await.unwrap();
    sqlx::raw_sql(
        "CREATE FUNCTION test_source_bundle_deleted_notify() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN PERFORM pg_notify('source_bundle_deleted',NEW.operation_id::TEXT); RETURN NEW; END $$;
         CREATE TRIGGER test_source_bundle_deleted_notify AFTER UPDATE ON profiled_source_bundle_deletions
         FOR EACH ROW WHEN (NEW.deleted_at_ms IS NOT NULL) EXECUTE FUNCTION test_source_bundle_deleted_notify();",
    )
    .execute(&pool)
    .await
    .unwrap();

    f.time.store((NOW + 3_600_000) as i64, Ordering::SeqCst);
    let mut config = (*f.state.config).clone();
    config.profiled_execution = None;
    f.state.config = Arc::new(config);
    let (stop, receiver) = tokio::sync::watch::channel(false);
    let task = tokio::spawn(aq_server::profiled_execution::expiry::run(
        f.state, receiver,
    ));
    let first = tokio::time::timeout(std::time::Duration::from_secs(10), listener.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first.payload(), request.operation_id.to_string());
    assert!(!orphan_bundle.exists());
    assert!(live_bundle.is_file());
    assert_eq!(
        sqlx::query_scalar::<_, String>(
            "SELECT state FROM profiled_source_exports WHERE operation_id=$1"
        )
        .bind(live.operation_id)
        .fetch_one(&pool)
        .await
        .unwrap(),
        "pending"
    );
    owner.rollback().await.unwrap();
    let second = tokio::time::timeout(std::time::Duration::from_secs(10), listener.recv())
        .await
        .unwrap()
        .unwrap();
    stop.send(true).unwrap();
    task.await.unwrap();
    assert_eq!(second.payload(), live.operation_id.to_string());
    assert!(!live_bundle.exists());
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM profiled_source_exports WHERE state='released' AND charged_bytes=0 AND release_actor='reaper'"
        )
        .fetch_one(&pool)
        .await
        .unwrap(),
        2
    );
    assert!(
        sqlx::query_scalar::<_, bool>(
            "SELECT holds_task FROM execution_attempts WHERE attempt_id=$1"
        )
        .bind(f.profiled.offer.binding.attempt_id)
        .fetch_one(&pool)
        .await
        .unwrap()
    );
}

#[path = "profiled_source_exports/pressure.rs"]
mod pressure;

#[path = "profiled_source_exports/bundles.rs"]
mod bundles;
