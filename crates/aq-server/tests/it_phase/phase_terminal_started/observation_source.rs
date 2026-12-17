//! Task 0890c907 (after a4c7e2b9): an accepted-preparation launch reports
//! Started only on the phase route, never on the legacy one. That route did not
//! enroll the catalog observation source, so Codex attempts on worker 0.5.1
//! showed `observation_source=false` and no progress in `attempt.activity`.
use super::*;
use aq_accounting::wire::*;
use aq_server::{
    intelligence::config::AccountingCatalog,
    observations::{self, OwnerSource, catalog},
};

/// The production example's commented `openai`/`codex` source, as an operator
/// enables it (see `transcript_catalog.rs` in `it_access`).
fn codex_catalog() -> AccountingCatalog {
    let example = include_str!("../../../../../vault.production.example/config.toml");
    let block = &example[example
        .find("# [[intelligence.accounting.sources]]")
        .unwrap()..];
    let text: String = block
        .lines()
        .map(|line| line.strip_prefix('#').unwrap().trim_start().to_owned() + "\n")
        .collect();
    let root: Value = toml::from_str(&text).unwrap();
    let mut catalog: AccountingCatalog =
        serde_json::from_value(root["intelligence"]["accounting"].clone()).unwrap();
    catalog
        .sources
        .retain(|s| s.provider == "openai" && s.harness == "codex");
    assert_eq!(catalog.sources.len(), 1, "the example lists a Codex source");
    catalog
}

/// One Codex usage record, as the worker's engine stamps it.
fn usage(source: &OwnerSource, sequence: u64, observed_at_ms: u64) -> ObservationRecord {
    let parser = &source.policy.parsers[0];
    ObservationRecord::seal(
        Uuid::new_v4(),
        Observation {
            binding: source.binding.clone(),
            provenance: Provenance {
                source_id: source.source_id,
                source_generation: source.generation,
                source_kind: SourceKind::NativeTranscript,
                native_session_key: source.native_session_key.clone(),
                cursor: SourceCursor::Record {
                    id: Text::new(format!("rollout-{sequence}")).unwrap(),
                },
                parser: parser.parser.clone(),
                raw_record: RawRecordEvidence::Available {
                    digest: Digest::of(b"codex rollout line"),
                    byte_length: 18,
                },
            },
            sequence,
            observed_at_ms,
            kind: ObservationKind::Usage {
                usage: Box::new(Usage {
                    call: ProviderCall {
                        provider: source.policy.provider.clone(),
                        account_reference: source.account_claim.clone(),
                        model: Text::new("gpt-5.1-codex").unwrap(),
                        native_call_id: Text::new(format!("call-{sequence}")).unwrap(),
                    },
                    basis: CounterBasis::PerCall,
                    counters: Counters {
                        input: Counter::Known { value: 12 },
                        output: Counter::Known { value: 4 },
                        cache_read: Counter::Known { value: 0 },
                        cache_write: Counter::Known { value: 0 },
                        reasoning: Counter::Known { value: 0 },
                    },
                    category_semantics: CategorySemantics::DeclaredDisjoint {
                        policy: parser.category_claim.clone(),
                    },
                    cost: Cost::Unknown {
                        reason: UnknownReason::NotReported,
                    },
                    completeness: Completeness::ReportedComplete,
                    correction_of: None,
                }),
            },
        },
    )
    .unwrap()
}

/// A Codex turn boundary: the progress kind a usage record alone is not
/// (`aq_stall_ladder::evidence::is_progress`).
fn turn(source: &OwnerSource, sequence: u64, observed_at_ms: u64) -> ObservationRecord {
    let mut body = usage(source, sequence, observed_at_ms).body;
    body.kind = ObservationKind::TurnBoundary { in_turn: true };
    ObservationRecord::seal(Uuid::new_v4(), body).unwrap()
}

async fn activate_transport(state: &AppState, node_id: Uuid, boot_id: Uuid) {
    let prepare = aq_observation_admission::Request {
        version: 1,
        operation_id: Uuid::new_v4(),
        node_id,
        operation: aq_observation_admission::Operation::Prepare {
            boot_id,
            store_id: Uuid::new_v4(),
        },
    };
    let prepared = observations::transport::mutate(state, node_id, &prepare)
        .await
        .unwrap();
    let activate = aq_observation_admission::Request {
        version: 1,
        operation_id: Uuid::new_v4(),
        node_id,
        operation: aq_observation_admission::Operation::Activate {
            marker: prepared.current_owner.marker,
        },
    };
    observations::transport::mutate(state, node_id, &activate)
        .await
        .unwrap();
}

#[tokio::test]
async fn codex_phase_started_enrolls_the_catalog_source_and_reports_progress() {
    let c = Box::pin(setup()).await;
    let pool = &c.f.c.env.env.pool;
    let attempt = c.request.original.binding.attempt_id;
    let aq_admission::SessionIdentity::Remote {
        node_id,
        boot_id,
        session_id,
        ..
    } = c.request.original.binding.session
    else {
        panic!("a phase launch runs on a remote node");
    };
    // The phase fixture selects its synthetic harness; the launch path does not
    // depend on the harness, so the attempt's sealed selection is relabelled as
    // the Codex pair the worker stamps, and the owner's catalog covers it. The
    // selection row is sealed (`profiled_selection_guard`), so the fixture edit
    // bypasses its trigger for this one statement.
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE intelligence_attempt_selections SET selection=jsonb_set(jsonb_set(selection,'{choice,provider}','\"openai\"'),'{choice,harness}','\"codex\"') WHERE attempt_id=$1",
    )
    .bind(attempt)
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let mut state = c.f.c.env.env.state.clone();
    let mut config = (*state.config).clone();
    let mut intelligence = config.intelligence.as_ref().unwrap().config.clone();
    intelligence.accounting = codex_catalog();
    crate::common::selection::replace_startup_registry(&mut config, intelligence.load().unwrap());
    state.config = Arc::new(config);
    // The worker's observation store is Active on the session's boot.
    activate_transport(&state, node_id, boot_id).await;

    let source = catalog::source_for_attempt(&state, attempt)
        .await
        .unwrap()
        .expect("the catalog covers the Codex attempt");
    assert_eq!(source.policy.provider.as_str(), "openai");
    let facts = |pool: sqlx::PgPool| async move {
        observations::freshness(&pool, &[session_id]).await.unwrap()[&session_id]
    };
    let before = facts(pool.clone()).await;
    assert!(!before.enrolled);
    assert_eq!(before.last_progress_ms, None);

    let receipt = call(&c, &state, &c.request).await.unwrap();
    receipt.validate_for(&c.request).unwrap();
    // Enrolled by Started itself, before any batch arrives.
    assert!(facts(pool.clone()).await.enrolled, "observation_source");

    // `ingest` enrolls nothing: the records are admitted only because Started
    // enrolled their source (otherwise they are refused as an unknown source).
    // Usage is telemetry only; the turn boundary is what reports progress.
    let now = (state.clock)().timestamp_millis() as u64;
    let packet = Packet::seal(
        Uuid::new_v4(),
        Message::Batch(ObservationBatch {
            node_id,
            boot_id,
            first_sequence: 1,
            last_sequence: 2,
            events: vec![usage(&source, 1, now), turn(&source, 2, now)],
        }),
    )
    .unwrap();
    let reply = observations::ingest(&state, node_id, &packet)
        .await
        .unwrap();
    assert!(
        reply.refused_sources.is_empty(),
        "{:?}",
        reply.refused_sources
    );
    assert_eq!(reply.receipt.through_sequence, Some(2));
    let after = facts(pool.clone()).await;
    assert!(after.enrolled, "observation_source");
    assert!(after.last_observation_ms.is_some(), "telemetry");
    assert!(after.last_progress_ms.is_some(), "progress");

    // An exact replay of Started keeps the one enrollment.
    let replay = call(&c, &state, &c.request).await.unwrap();
    assert_eq!(canonical(&receipt), canonical(&replay));
    let sources: i64 =
        sqlx::query_scalar("SELECT count(*) FROM observation_sources WHERE attempt_id=$1")
            .bind(attempt)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(sources, 1);
}
