//! a4c7e2b9: a Codex launch is observed only when the owner's accounting
//! catalog has a source for the exact pair the worker stamps, `openai` and
//! `codex`, listing the parser digest of the deployed worker's engine.
//! These tests run the example catalog an operator pastes
//! (`vault.production.example`) through the production path: the launch's
//! catalog module, the source the worker derives from it, enrollment, and
//! ingestion of the records a codex-cli 0.166.0 rollout yields.
use super::*;
use aq_observation_admission::{RefusalReason, RefusedSource};

const EXAMPLE: &str = include_str!("../../../../../../vault.production.example/config.toml");

/// The example's `[[intelligence.accounting.sources]]` block, uncommented.
fn example_catalog() -> AccountingCatalog {
    let block = &EXAMPLE[EXAMPLE
        .find("# [[intelligence.accounting.sources]]")
        .expect("example accounting block")..];
    let text: String = (block.lines())
        .map(|l| l.trim_start_matches('#').trim_start().to_owned() + "\n")
        .collect();
    let root: Value = toml::from_str(&text).unwrap();
    serde_json::from_value(root["intelligence"]["accounting"].clone()).unwrap()
}

/// A fixture whose selected Codex launch uses the `openai` provider, as a
/// Codex subscription-login credential does.
async fn codex_fixture(catalog: AccountingCatalog) -> (Fixture, Uuid) {
    let (mut f, _) = seeded_with(Some(true), |f| {
        f.selection.choice.provider = "openai".into();
    })
    .await;
    assert_eq!(f.selection.choice.harness, "codex");
    install_catalog(
        &mut f,
        aq_selection::CredentialKind::SubscriptionLogin,
        catalog,
    );
    let attempt = f.profiled.offer.binding.attempt_id;
    (f, attempt)
}

/// The records the worker's engine makes of one codex-cli 0.166.0 rollout
/// turn (`task_started`, a tool call, the cumulative `token_count` total,
/// `task_complete`), stamped with `parser`.
fn rollout(s: &OwnerSource, parser: &ArtifactRef, first: u64) -> Vec<ObservationRecord> {
    let counter_id = text(&format!("codex-total:{}", s.native_session_key.as_str()));
    let kinds = [
        ObservationKind::TurnBoundary { in_turn: true },
        ObservationKind::ToolStarted {
            call_id: text("call_shell_1"),
            tool_name: text("shell"),
        },
        ObservationKind::Usage {
            usage: Box::new(Usage {
                call: ProviderCall {
                    provider: s.policy.provider.clone(),
                    account_reference: s.account_claim.clone(),
                    model: text("gpt-5.1-codex"),
                    native_call_id: counter_id.clone(),
                },
                basis: CounterBasis::Cumulative {
                    counter_id,
                    counter_generation: 1,
                },
                counters: Counters {
                    input: Counter::Known { value: 12_400 },
                    output: Counter::Known { value: 310 },
                    cache_read: Counter::Known { value: 9_984 },
                    cache_write: Counter::Unknown {
                        reason: UnknownReason::NotReported,
                    },
                    reasoning: Counter::Known { value: 128 },
                },
                category_semantics: CategorySemantics::DeclaredDisjoint {
                    policy: parser.clone(),
                },
                cost: Cost::Unknown {
                    reason: UnknownReason::NotReported,
                },
                completeness: Completeness::ReportedComplete,
                correction_of: None,
            }),
        },
        ObservationKind::TurnBoundary { in_turn: false },
    ];
    (kinds.into_iter().zip(first..))
        .map(|(kind, sequence)| {
            let mut body = event(s, sequence, 0).body;
            body.provenance.parser = parser.clone();
            body.kind = kind;
            ObservationRecord::seal(Uuid::new_v4(), body).unwrap()
        })
        .collect()
}

async fn refusals(f: &Fixture) -> Vec<String> {
    sqlx::query_scalar("SELECT reason FROM observation_source_refusals")
        .fetch_all(&f.db.pool().await)
        .await
        .unwrap()
}

#[tokio::test]
async fn codex_launch_carries_the_catalog_source_and_its_rollout_is_accepted() {
    let catalog = example_catalog();
    let entry = (catalog.source("openai", "codex"))
        .expect("the example catalog covers openai/codex")
        .clone();
    assert!(!entry.parsers.is_empty());
    // Every parser the entry lists (a legacy digest kept for historical
    // attribution and the deployed worker's) is admitted end to end.
    for authority in &entry.parsers {
        let (f, attempt) = codex_fixture(catalog.clone()).await;
        // The module the producer appends to the launch, and the source the
        // worker derives from it (`observation_source=true`).
        let (module, _) = aq_admission::observation_source::module(&entry.reference).unwrap();
        let (source_id, session_key) = worker_identity(&[module], attempt);
        assert!(
            catalog::register_attempt(&f.state, attempt, None)
                .await
                .unwrap()
        );
        let s = catalog::source_for_attempt(&f.state, attempt)
            .await
            .unwrap()
            .expect("the attempt has an observation source");
        assert_eq!(
            (s.source_id, &s.native_session_key, s.generation),
            (source_id, &session_key, 1)
        );
        assert_eq!(s.policy.provider.as_str(), "openai");
        assert_eq!(s.policy.parsers, entry.parsers);
        let records = rollout(&s, &authority.parser, 1);
        let reply = observations::ingest(&f.state, f.node.node_id, &packet(&f, records))
            .await
            .unwrap();
        assert_eq!(reply.refused_sources, []);
        assert_eq!(reply.receipt.through_sequence, Some(4));
        assert_eq!(counts(&f).await, (4, 4), "{:?}", authority.parser);
        assert!(refusals(&f).await.is_empty());
        drop(f);
    }
}

/// The two ways a Codex attempt ends up unobserved: (a) is what the
/// registry's coverage warning and the producer's launch warning name, (b)
/// is a recorded `parser` refusal.
#[tokio::test]
async fn missing_codex_entry_or_unlisted_digest_leaves_the_attempt_unobserved() {
    // (a) No openai/codex entry: the launch carries no module and nothing is
    // enrolled.
    let mut without = example_catalog();
    without.sources.retain(|s| s.harness != "codex");
    let (f, attempt) = codex_fixture(without).await;
    assert!(
        catalog::source_for_attempt(&f.state, attempt)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        !catalog::register_attempt(&f.state, attempt, None)
            .await
            .unwrap()
    );
    drop(f);
    // (b) The entry exists but lists another digest than the worker stamps:
    // the source is enrolled and its records are refused `parser`.
    let catalog = example_catalog();
    let (f, attempt) = codex_fixture(catalog).await;
    assert!(
        catalog::register_attempt(&f.state, attempt, None)
            .await
            .unwrap()
    );
    let s = catalog::source_for_attempt(&f.state, attempt)
        .await
        .unwrap()
        .unwrap();
    let mut unlisted = s.policy.parsers[0].parser.clone();
    unlisted.digest = Digest::of(b"a worker digest the catalog does not list");
    let reply = observations::ingest(
        &f.state,
        f.node.node_id,
        &packet(&f, rollout(&s, &unlisted, 1)),
    )
    .await
    .unwrap();
    assert_eq!(
        reply.refused_sources,
        [RefusedSource {
            source_id: s.source_id,
            generation: 1,
            reason: RefusalReason::Parser
        }]
    );
    assert_eq!(counts(&f).await, (4, 0));
    assert_eq!(refusals(&f).await, ["parser"]);
    drop(f);
}
