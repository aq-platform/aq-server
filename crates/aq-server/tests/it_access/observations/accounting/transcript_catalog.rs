//! The native worker engine output is the input to the server's batch route.
use super::*;
use aq_observation_admission::{BatchReply, RefusalReason, RefusedSource};
use aq_server::platform_diagnostics::{LogRing, RingLayer};
use aq_server::stall::{freshness, policy::ExecutionPolicy};
use serde::Deserialize;
use tracing::instrument::WithSubscriber;
use tracing_subscriber::prelude::*;

#[derive(Deserialize)]
struct Transcript {
    harness: String,
    events: Vec<NativeEvent>,
}

#[derive(Deserialize)]
struct NativeEvent {
    provenance: Provenance,
    kind: ObservationKind,
}

fn transcripts() -> Vec<Transcript> {
    serde_json::from_str(include_str!(
        "../../../fixtures/observations/normalized.json"
    ))
    .unwrap()
}

impl Transcript {
    fn target(&self) -> (&str, &str, &str, &str) {
        match self.harness.as_str() {
            "codex" => (
                "openai",
                "0.166.0",
                "gpt-5.1-codex",
                include_str!("../../../fixtures/observations/codex-0.166.0.jsonl"),
            ),
            "claude" => (
                "anthropic",
                "2.1.318",
                "claude-sonnet-5-5",
                include_str!("../../../fixtures/observations/claude-2.1.318.jsonl"),
            ),
            harness => panic!("unexpected transcript for {harness}"),
        }
    }

    fn parser(&self) -> &ArtifactRef {
        &self.events[0].provenance.parser
    }

    fn records(
        &self,
        source: &OwnerSource,
        (source_id, session_key): (Uuid, Text),
    ) -> Vec<ObservationRecord> {
        let (_, _, _, transcript) = self.target();
        let raw_digests: Vec<_> = transcript
            .split_inclusive('\n')
            .map(|line| Digest::of(line.as_bytes()))
            .collect();
        self.events
            .iter()
            .zip(1..)
            .map(|(event, sequence)| {
                let mut provenance = event.provenance.clone();
                assert_eq!(&provenance.parser, self.parser());
                let RawRecordEvidence::Available { digest, .. } = &provenance.raw_record else {
                    panic!("missing fixture row evidence");
                };
                assert!(
                    raw_digests.contains(digest),
                    "fixture row digest {}",
                    digest.as_str()
                );
                provenance.source_id = source_id;
                provenance.native_session_key = session_key.clone();
                let mut kind = event.kind.clone();
                if let ObservationKind::Usage { usage } = &mut kind {
                    assert_eq!(usage.call.provider, source.policy.provider);
                    usage.call.account_reference = source.account_claim.clone();
                }
                ObservationRecord::seal(
                    Uuid::new_v4(),
                    Observation {
                        binding: source.binding.clone(),
                        provenance,
                        sequence,
                        observed_at_ms: NOW,
                        kind,
                    },
                )
                .unwrap()
            })
            .collect()
    }
}

fn example_catalog() -> AccountingCatalog {
    let example = include_str!("../../../../../../vault.production.example/config.toml");
    let block = &example[example
        .find("# [[intelligence.accounting.sources]]")
        .unwrap()..];
    let text: String = block
        .lines()
        .map(|line| line.strip_prefix('#').unwrap().trim_start().to_owned() + "\n")
        .collect();
    let root: Value = toml::from_str(&text).unwrap();
    serde_json::from_value(root["intelligence"]["accounting"].clone()).unwrap()
}

// Keep the historical pins while testing the pinned candidate's exact parser.
fn catalog_for(transcript: &Transcript, authorize: bool) -> AccountingCatalog {
    let mut catalog = example_catalog();
    let (provider, _, _, _) = transcript.target();
    let source = catalog
        .sources
        .iter_mut()
        .find(|s| s.provider == provider && s.harness == transcript.harness)
        .unwrap();
    source.parsers.retain(|p| &p.parser != transcript.parser());
    if authorize {
        source.parsers.push(ParserAuthority {
            parser: transcript.parser().clone(),
            category_claim: transcript.parser().clone(),
            priority: 1,
            complete_accounting_evidence: None,
        });
    } else if source.parsers.is_empty() {
        let mut other = transcript.parser().clone();
        other.digest = Digest::of(b"unlisted release");
        source.parsers.push(ParserAuthority {
            parser: other.clone(),
            category_claim: other,
            priority: 1,
            complete_accounting_evidence: None,
        });
    }
    catalog
}

async fn transcript_fixture(transcript: &Transcript, accounting: AccountingCatalog) -> Fixture {
    let (provider, cli, model, _) = transcript.target();
    seeded_with(Some(true), |f| {
        let choice = &mut f.selection.choice;
        choice.provider = provider.into();
        choice.harness = transcript.harness.clone();
        choice.cli_version = cli.into();
        choice.model = model.into();
        install_catalog(
            f,
            aq_selection::CredentialKind::SubscriptionLogin,
            accounting,
        );
        f.profiled = common::profiled::state_from_selection(&f.selection, &f.node);
        if let Some((module, _)) = catalog::offer_module(&f.state, &f.selection.choice).unwrap() {
            f.profiled.offer.manifest.modules.push(module);
        }
        f.profiled.offer.binding.launch_manifest_digest =
            aq_session_protocol::canonical_digest(&f.profiled.offer.manifest).unwrap();
    })
    .await
    .0
}

async fn post_batch(f: &Fixture, packet: &Packet) -> BatchReply {
    let response = aq_server::build_worker_router(f.state.clone())
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/worker/observations/batch")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {}", f.credential))
                .body(Body::from(serde_json::to_vec(packet).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .unwrap();
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    serde_json::from_slice(&bytes).unwrap()
}

async fn source(f: &Fixture) -> OwnerSource {
    catalog::source_for_attempt(&f.state, f.profiled.offer.binding.attempt_id)
        .await
        .unwrap()
        .unwrap()
}

async fn facts(f: &Fixture) -> freshness::Facts {
    let SessionIdentity::Remote { session_id, .. } = f.profiled.offer.binding.session else {
        unreachable!();
    };
    observations::freshness(&f.db.pool().await, &[session_id])
        .await
        .unwrap()[&session_id]
}

async fn accepted(transcript: &Transcript, accounting: AccountingCatalog) {
    let f = transcript_fixture(transcript, accounting).await;
    let s = source(&f).await;
    let (source_id, session_key) =
        worker_identity(&f.profiled.offer.manifest.modules, s.binding.attempt_id);
    assert_eq!(
        (source_id, &session_key),
        (s.source_id, &s.native_session_key)
    );
    let records = transcript.records(&s, (source_id, session_key));
    assert!(
        records
            .iter()
            .any(|r| matches!(r.body.kind, ObservationKind::Usage { .. }))
    );
    assert!(
        !records
            .iter()
            .any(|r| matches!(r.body.kind, ObservationKind::Gap { .. }))
    );
    assert_eq!(
        freshness::state(&facts(&f).await, &ExecutionPolicy::v1(), NOW),
        (freshness::State::Unknown, Some("no_observation_source"))
    );

    let total = records.len() as u64;
    let reply = post_batch(&f, &packet(&f, records)).await;
    assert!(
        reply.refused_sources.is_empty(),
        "{:?}",
        reply.refused_sources
    );
    assert_eq!(reply.receipt.through_sequence, Some(total));
    assert_eq!(counts(&f).await, (total as i64, total as i64));
    let refusals: i64 =
        sqlx::query_scalar("SELECT count(*) FROM observation_source_refusals WHERE source_id=$1")
            .bind(s.source_id)
            .fetch_one(&f.db.pool().await)
            .await
            .unwrap();
    assert_eq!(refusals, 0);
    let facts = facts(&f).await;
    assert!(facts.enrolled);
    assert_eq!(
        freshness::state(&facts, &ExecutionPolicy::v1(), NOW),
        (freshness::State::Working, None)
    );
}

#[tokio::test]
async fn codex_rollout_is_accepted_from_a_catalog_offer() {
    let transcript = transcripts()
        .into_iter()
        .find(|t| t.harness == "codex")
        .unwrap();
    accepted(&transcript, catalog_for(&transcript, true)).await;
}

#[tokio::test]
async fn codex_worker_05b2ca9a_is_accepted_by_the_example_catalog() {
    let mut transcript = transcripts()
        .into_iter()
        .find(|t| t.harness == "codex")
        .unwrap();
    // The release's capabilities artifact and source hash agree. The shared
    // fixture's rows retain the same wire semantics on this release.
    let digest: Digest = serde_json::from_value(json!(
        "a6855e88540d36fff894720f6ee66abd805689fdd7b4823f5ae4d272e343e901"
    ))
    .unwrap();
    for event in &mut transcript.events {
        event.provenance.parser.digest = digest.clone();
        if let ObservationKind::Usage { usage } = &mut event.kind {
            let CategorySemantics::MayOverlap { policy } = &mut usage.category_semantics else {
                panic!("Codex fixture must carry the parser's category claim");
            };
            policy.digest = digest.clone();
        }
    }
    accepted(&transcript, example_catalog()).await;
}

#[tokio::test]
async fn claude_transcript_is_accepted_from_a_catalog_offer() {
    let transcript = transcripts()
        .into_iter()
        .find(|t| t.harness == "claude")
        .unwrap();
    accepted(&transcript, catalog_for(&transcript, true)).await;
}

#[tokio::test]
async fn missing_entry_and_unlisted_digest_are_distinct_for_both_harnesses() {
    for transcript in transcripts() {
        let mut without = catalog_for(&transcript, false);
        // An entry with the correct harness but the wrong provider is uncovered.
        without
            .sources
            .iter_mut()
            .find(|s| s.harness == transcript.harness)
            .unwrap()
            .provider = "other".into();
        let f = transcript_fixture(&transcript, without).await;
        assert!(
            aq_admission::observation_source::entry(&f.profiled.offer.manifest.modules)
                .unwrap()
                .is_none()
        );
        assert!(
            !catalog::register_attempt(&f.state, f.profiled.offer.binding.attempt_id, None)
                .await
                .unwrap()
        );
        assert!(!facts(&f).await.enrolled);
        drop(f);

        let f = transcript_fixture(&transcript, catalog_for(&transcript, false)).await;
        let s = source(&f).await;
        let identity = worker_identity(&f.profiled.offer.manifest.modules, s.binding.attempt_id);
        let records = transcript.records(&s, identity);
        let total = records.len() as i64;
        let reply = post_batch(&f, &packet(&f, records))
            .with_subscriber(tracing_subscriber::registry().with(RingLayer))
            .await;
        assert_eq!(
            reply.refused_sources,
            [RefusedSource {
                source_id: s.source_id,
                generation: 1,
                reason: RefusalReason::Parser,
            }]
        );
        assert_eq!(counts(&f).await, (total, 0));
        let refusal: String =
            sqlx::query_scalar("SELECT reason FROM observation_source_refusals WHERE source_id=$1")
                .bind(s.source_id)
                .fetch_one(&f.db.pool().await)
                .await
                .unwrap();
        assert_eq!(refusal, "parser");
        let attempt_id = s.binding.attempt_id.to_string();
        let (lines, _, _) = LogRing::global().recent(10_000);
        assert!(lines.iter().any(|line| {
            line.level == "WARN"
                && line.text.contains(&attempt_id)
                && line.text.contains(transcript.parser().digest.as_str())
                && line
                    .text
                    .contains("parser reference missing from the observation catalog")
        }));
        let facts = facts(&f).await;
        assert!(facts.enrolled);
        assert_eq!(facts.last_observation_ms, None);
        drop(f);
    }
}

#[tokio::test]
async fn parser_authorization_overlay_applies_to_new_attempts_and_preserves_enrolled_generations() {
    let transcript = transcripts()
        .into_iter()
        .find(|t| t.harness == "codex")
        .unwrap();
    let f = transcript_fixture(&transcript, catalog_for(&transcript, false)).await;
    let old = source(&f).await;
    observations::register_source(&f.state, &old).await.unwrap();
    let change = Uuid::new_v4();
    sqlx::query("INSERT INTO observation_parser_changes(change_id,actor,request_digest,reason,kind,harness,parser,qualification,transcript_sha256,recorded_at_ms) VALUES($1,$2,$3,'qualified','authorize','codex',$4,'{}',$3,1)")
        .bind(change).bind(json!({"kind":"owner","id":f.actor})).bind(Digest::of(b"qualification").as_str()).bind(json!(transcript.parser())).execute(&f.db.pool().await).await.unwrap();
    let effective = aq_server::intelligence::parser_authorization::effective_catalog(&f.state)
        .await
        .unwrap();
    assert_eq!(
        aq_intelligence_config::parser_authorization::status(
            &effective,
            "codex",
            transcript.parser()
        )
        .unwrap(),
        "authorized"
    );
    let same = source(&f).await;
    assert_eq!(same.digest().unwrap(), old.digest().unwrap());
    let mut registry = (*f.state.intelligence().unwrap()).clone();
    registry.config.accounting = effective;
    let new = catalog::owner_source(&registry, old.binding.clone(), &f.selection, 2)
        .unwrap()
        .unwrap();
    assert!(
        new.policy
            .parsers
            .iter()
            .any(|p| &p.parser == transcript.parser())
    );
    assert!(
        !old.policy
            .parsers
            .iter()
            .any(|p| &p.parser == transcript.parser())
    );
    observations::register_source(&f.state, &new).await.unwrap();
    sqlx::query("INSERT INTO observation_parser_changes(change_id,actor,request_digest,reason,kind,harness,parser,rolls_back,recorded_at_ms) VALUES($1,$2,$3,'rollback','rollback','codex',$4,$5,2)")
        .bind(Uuid::new_v4()).bind(json!({"kind":"owner"})).bind(Digest::of(b"rollback").as_str()).bind(json!(transcript.parser())).bind(change).execute(&f.db.pool().await).await.unwrap();
    let rolled_back = aq_server::intelligence::parser_authorization::effective_catalog(&f.state)
        .await
        .unwrap();
    assert_eq!(
        aq_intelligence_config::parser_authorization::status(
            &rolled_back,
            "codex",
            transcript.parser()
        )
        .unwrap(),
        "parser_drift"
    );
    assert_eq!(source(&f).await.digest().unwrap(), new.digest().unwrap());
}
