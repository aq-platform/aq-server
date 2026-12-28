//! Real-owner entry barrier for retained-publication qualification. No simulated
//! Git responses, injected retained input, publication or production references.
use super::*;
#[allow(dead_code)] // Shared owner also supports other qualification protocols.
#[path = "../../support/actual_git_owner.rs"]
mod actual_git_owner;
use actual_git_owner::{Owner, git};

#[tokio::test]
#[ignore = "requires explicitly pinned aq-git and Git executables; run with --ignored --nocapture"]
async fn named_main_admits_the_exact_external_commit_before_retained_recovery() {
    qualify_admission(false).await;
}

#[tokio::test]
#[ignore = "requires explicitly pinned aq-git and Git executables; run with --ignored --nocapture"]
async fn unchanged_main_refreshes_before_retained_recovery_admission() {
    qualify_admission(true).await;
}

async fn qualify_admission(refresh_unchanged: bool) {
    actual_git_owner::verify_pins();
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    git(
        root,
        &["init", "--bare", "--initial-branch=main", "remote.git"],
    )
    .await;
    git(root, &["clone", "remote.git", "worker"]).await;
    let worker = root.join("worker");
    std::fs::write(worker.join("source"), b"old\n").unwrap();
    git(&worker, &["add", "."]).await;
    git(&worker, &["commit", "-m", "initial main"]).await;
    git(&worker, &["push", "origin", "HEAD:main"]).await;
    // The named source has advanced outside AQ before admission.
    std::fs::write(worker.join("external"), b"first external advance\n").unwrap();
    git(&worker, &["add", "."]).await;
    git(&worker, &["commit", "-m", "external source"]).await;
    let source = git(&worker, &["rev-parse", "HEAD"]).await;
    git(&worker, &["push", "origin", "HEAD:main"]).await;
    git(root, &["clone", "remote.git", "external"]).await;
    std::fs::write(worker.join("source"), b"retained implementation\n").unwrap();
    git(&worker, &["add", "."]).await;
    git(&worker, &["commit", "-m", "retained work"]).await;
    let retained = git(&worker, &["rev-parse", "HEAD"]).await;

    let mut f = common::profiled::fixture().await;
    f.state.clock = Arc::new(chrono::Utc::now);
    common::profiled::insert(&f).await;
    let pool = f.db.pool().await;
    let mut frozen = frozen_binding(&pool, &f).await;
    // The shared fixture starts at a synthetic clock. Real Git timestamps use
    // wall time, so its independently seeded binding proof must be current too.
    let now = chrono::Utc::now().timestamp_millis() as u64;
    frozen.binding_observation.observed_at_ms = now;
    frozen.binding_observation.expires_at_ms = now + 30_000;
    frozen.project.validation = frozen.binding_observation.clone();
    frozen.project.validated_at_ms = now;
    frozen.project.binding.publication = Some(aq_server::delivery::PublicationPolicy {
        mode: aq_server::delivery::PublicationMode::FastForward,
        target: "refs/heads/main".into(),
        wait_for_checks: None,
    });
    let policy = configure_main(&mut f, Uuid::new_v4());
    common::set_source_limits(&pool, 4_194_304, 1_048_576).await;
    let repository = frozen.project.binding.repository_id;
    let mut owner = Owner::start(root, "central").await;
    // The socket path can exist before the foreground service accepts clients.
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if tokio::net::UnixStream::connect(&owner.socket).await.is_ok() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("foreground Git owner must accept connections");
    let capabilities = owner.call(repository, "capabilities", json!({})).await;
    println!("RETAINED_RECOVERY_ENTRY capabilities={capabilities}");
    assert!(
        capabilities["operations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|operation| operation == "repo.retain_ref"),
        "qualified Git binary must advertise named-ref retention"
    );
    let registration = owner
        .call(
            repository,
            "repo.register",
            json!({
                "identity":"retained-recovery-qualification", "mode":"central",
                "remote_url":root.join("remote.git"), "allow_file_transport":true,
                "allowed_refs":["refs/heads/main"], "allowed_targets":["refs/heads/main"]
            }),
        )
        .await;
    println!("RETAINED_RECOVERY_ENTRY binding={registration}");
    f.state.source_retention = Some(Arc::new(
        Runtime::new(SourceRetentionConfig {
            keep_per_task: 2,
            max_age: 30 * 86400,
            git_socket: owner.socket.clone(),
            git_root: owner.root.clone(),
            staging_root: root.join("staging"),
            bulk_concurrency: 1,
            incomplete_ttl_secs: 60,
            git_deadline_ms: 30_000,
        })
        .unwrap(),
    ));
    // Use the actual admission owner, which must sync and retain named main.
    // Close the foreground owner before asserting a negative qualification.
    let admitted = source::observe(&f.state, &frozen, &policy, false).await;
    if admitted.is_err() {
        let scope = aq_delivery::main_sync::Scope::new(
            f.selection.lineage.project_id,
            repository,
            1,
            "refs/heads/main",
        );
        let diagnostic = aq_delivery::main_sync::MainFollower::new(&pool, &owner.socket, || {
            chrono::Utc::now().timestamp_millis() as u64
        })
        .current(&scope)
        .await;
        println!(
            "RETAINED_RECOVERY_ENTRY main_follower_error={:?}",
            diagnostic.err()
        );
    }
    let external = root.join("external");
    std::fs::write(external.join("unrelated"), b"concurrent unrelated edit\n").unwrap();
    git(&external, &["add", "."]).await;
    git(&external, &["commit", "-m", "external target advance"]).await;
    let target = git(&external, &["rev-parse", "HEAD"]).await;
    git(&external, &["push", "origin", "HEAD:main"]).await;
    println!(
        "RETAINED_RECOVERY_ENTRY task={} fixture_attempt={} source={source} retained={retained} target={target}",
        f.selection.lineage.task_id, f.profiled.offer.binding.attempt_id
    );
    println!(
        "RETAINED_RECOVERY_ENTRY admission_error={:?}",
        admitted.as_ref().err()
    );
    let refreshed = if refresh_unchanged {
        let limits = aq_role_settings::delivery::DeliveryLimits {
            main_freshness_ms: 1_000,
            ..Default::default()
        };
        let edit =
            aq_role_settings::Writer::new(&pool, f.actor, chrono::Utc::now().timestamp_millis())
                .edit(0, Uuid::new_v4());
        aq_role_settings::save_delivery_limits(edit, &limits)
            .await
            .unwrap();
        // The concurrent edit becomes the next admission's exact source.
        let next = source::observe(&f.state, &frozen, &policy, false)
            .await
            .unwrap();
        assert_eq!(next.admission.resolved_object.hex, target);
        // Refresh the same remote head after the configured freshness window.
        // A live retention handle does not make an old sync observation fresh.
        tokio::time::sleep(std::time::Duration::from_millis(1_100)).await;
        let next = source::observe(&f.state, &frozen, &policy, false).await;
        println!(
            "RETAINED_RECOVERY_ENTRY unchanged_main_admission_error={:?}",
            next.as_ref().err()
        );
        Some(next)
    } else {
        None
    };
    owner.stop().await;
    // Admission cannot change main or the retained work. No recovery attempt
    // or settlement can be claimed until this real boundary succeeds.
    assert_eq!(git(&worker, &["rev-parse", "HEAD"]).await, retained);
    assert_eq!(
        git(&external, &["ls-remote", "origin", "refs/heads/main"])
            .await
            .split_whitespace()
            .next(),
        Some(target.as_str())
    );
    let observed = admitted.unwrap_or_else(|error| {
        panic!("real named-main admission is required before supervisor recovery: {error:?}")
    });
    assert_eq!(observed.admission.resolved_object.hex, source);
    if let Some(refreshed) = refreshed {
        let observed = refreshed.unwrap_or_else(|error| {
            panic!("unchanged named-main refresh must admit retained recovery: {error:?}")
        });
        assert_eq!(observed.admission.resolved_object.hex, target);
    }
}
