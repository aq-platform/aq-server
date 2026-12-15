use crate::{AccountingCatalog, parser_authorization::*};
use serde_json::{Value, json};
use std::collections::BTreeSet;

fn release() -> Release {
    let manifest =
        serde_json::from_str(include_str!("../../../../vendor/worker-candidate.json")).unwrap();
    Release::from_archive(
        manifest,
        include_bytes!("../../../../vendor/aq-worker-source.tar.gz"),
    )
    .unwrap()
}
fn qualification(release: &Release, harness: &str) -> (Value, String) {
    let (cli, model, transcript) = if harness == "codex" {
        ("selected-codex", "model-a", [
            json!({"type":"session_meta","payload":{"cli_version":"selected-codex"}}),
            json!({"type":"turn_context","payload":{"model":"model-a"}}),
            json!({"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":12}}}}),
        ].iter().map(Value::to_string).collect::<Vec<_>>().join("\n"))
    } else {
        ("selected-claude", "model-b", json!({"type":"assistant","version":"selected-claude","message":{"model":"model-b","usage":{"input_tokens":12}}}).to_string())
    };
    let cap = &release.parsers[harness];
    (
        json!({"schema_version":1,"harness":harness,"parser":cap.parser,"worker_source_revision":release.source_revision,"cli":{"name":harness,"version":cli},"transcript":{"path":"unused.jsonl","sha256":sha256(transcript.as_bytes())},"model_attribution":{"models":[model],"verified":true},"counter_semantics":{"counter_basis":cap.counter_basis,"verified":true},"missing_values":{"absent_fields":cap.absent_fields,"verified":true},"qualified_by":"fixture operator","qualified_at":"2026-12-12"}),
        transcript,
    )
}
#[test]
fn archive_verification_recomputes_both_harnesses_and_refuses_tampering() {
    let release = release();
    assert_eq!(release.parsers["codex"].parser.digest.as_str().len(), 64);
    let mut manifest: Manifest =
        serde_json::from_str(include_str!("../../../../vendor/worker-candidate.json")).unwrap();
    manifest.archive_sha256 = sha256(b"wrong archive");
    assert!(
        Release::from_archive(
            manifest,
            include_bytes!("../../../../vendor/aq-worker-source.tar.gz")
        )
        .unwrap_err()
        .contains("digest mismatch")
    );
}
#[test]
fn authorize_and_refuse_wrong_parser_cli_revision_and_synthetic_transcript() {
    let release = release();
    for harness in ["codex", "claude"] {
        let (record, transcript) = qualification(&release, harness);
        let selected = BTreeSet::from([record["cli"]["version"].as_str().unwrap().to_owned()]);
        assert_eq!(
            qualify(&record, transcript.as_bytes(), &release, &selected).unwrap(),
            harness
        );
        for (pointer, value, expected) in [
            (
                "/parser/digest",
                json!(sha256(b"unrelated parser")),
                "parser digest",
            ),
            ("/cli/version", json!("wrong-version"), "selected version"),
            (
                "/worker_source_revision",
                json!("0".repeat(40)),
                "worker revision",
            ),
            (
                "/transcript/sha256",
                json!(sha256(b"unrelated transcript")),
                "transcript digest",
            ),
            (
                "/model_attribution/verified",
                json!(false),
                "model attribution",
            ),
            (
                "/counter_semantics/verified",
                json!(false),
                "counter semantics",
            ),
            ("/missing_values/verified", json!(false), "missing-value"),
        ] {
            let mut invalid = record.clone();
            *invalid.pointer_mut(pointer).unwrap() = value;
            assert!(
                qualify(&invalid, transcript.as_bytes(), &release, &selected)
                    .unwrap_err()
                    .contains(expected),
                "{pointer}"
            );
        }
        let synthetic = if harness == "codex" {
            transcript.lines().skip(1).collect::<Vec<_>>().join("\n")
        } else {
            let mut row: Value = serde_json::from_str(&transcript).unwrap();
            row.as_object_mut().unwrap().remove("version");
            row.to_string()
        };
        let mut invalid = record.clone();
        invalid["transcript"]["sha256"] = json!(sha256(synthetic.as_bytes()));
        assert!(
            qualify(&invalid, synthetic.as_bytes(), &release, &selected)
                .unwrap_err()
                .contains("synthetic")
        );
    }
}
#[test]
fn runtime_merge_preserves_legacy_priority_and_refuses_category_claim() {
    let release = release();
    let parser = &release.parsers["codex"].parser;
    let mut catalog = AccountingCatalog::default();
    assert_eq!(status(&catalog, "codex", parser).unwrap(), "no_source");
    let mut legacy = parser.clone();
    legacy.digest = aq_accounting::wire::Digest::of(b"legacy");
    merge(&mut catalog, "codex", legacy.clone()).unwrap();
    catalog.sources[0].parsers[0].priority = 3;
    assert_eq!(status(&catalog, "codex", parser).unwrap(), "parser_drift");
    merge(&mut catalog, "codex", parser.clone()).unwrap();
    assert_eq!(catalog.sources[0].parsers.len(), 2);
    assert_eq!(catalog.sources[0].parsers[1].priority, 3);
    assert_eq!(status(&catalog, "codex", &legacy).unwrap(), "authorized");
    merge(&mut catalog, "codex", parser.clone()).unwrap();
    assert_eq!(catalog.sources[0].parsers.len(), 2);
    catalog.sources[0].parsers[1].category_claim = legacy;
    assert_eq!(status(&catalog, "codex", parser).unwrap(), "category_claim");
    assert!(merge(&mut catalog, "codex", parser.clone()).is_err());
}
#[test]
fn verify_fresh_requires_usage_model_basis_unknown_reasons_and_accounting() {
    let release = release();
    let cap = &release.parsers["codex"];
    let event = json!({"recorded_at_ms":100,"record":{"body":{"provenance":{"parser":cap.parser},"kind":{"kind":"usage","usage":{"call":{"model":"model-a"},"basis":{"kind":"cumulative"},"counters":{"input":{"kind":"unknown","reason":"absent"}}}}}},"accounting":{"kind":"contribution_recorded"}});
    assert_eq!(
        verify_events(std::slice::from_ref(&event), cap, 100)["verdict"],
        "verified"
    );
    assert_ne!(
        verify_events(std::slice::from_ref(&event), cap, 101)["verdict"],
        "verified"
    );
    assert_ne!(verify_events(&[], cap, 100)["verdict"], "verified");
    for (pointer, value) in [
        ("/record/body/kind/usage/call/model", Value::Null),
        ("/record/body/kind/usage/basis/kind", json!("per_call")),
        ("/record/body/kind/usage/counters/input/reason", Value::Null),
        ("/accounting/kind", json!("refused")),
    ] {
        let mut invalid = event.clone();
        *invalid.pointer_mut(pointer).unwrap() = value;
        assert_ne!(
            verify_events(&[invalid], cap, 100)["verdict"],
            "verified",
            "{pointer}"
        );
    }
}

#[test]
fn fresh_per_call_usage_cannot_hide_an_interrupted_counter_chain() {
    let mut cap = release().parsers["codex"].clone();
    cap.counter_basis = "native_message_call".into();
    let event = json!({
        "recorded_at_ms":100,
        "record":{"body":{"provenance":{"parser":cap.parser},"kind":{"kind":"usage","usage":{
            "call":{"model":"model-a"},"basis":{"kind":"per_call"},
            "counters":{"input":{"kind":"known","value":99}}
        }}}},
        "accounting":{"kind":"contribution_recorded"}
    });
    let mut gap = event.clone();
    gap["record"]["body"]["kind"] = json!({"kind":"gap","reason":"replay_unavailable"});
    gap["accounting"]["kind"] = json!("observation_only");
    let mixed = [event, gap];
    let report = verify_events(&mixed, &cap, 100);
    assert_eq!(report["usage_events"], 1);
    assert_eq!(
        report["problems"],
        json!(["fresh observations include a source gap"])
    );
    assert_ne!(report["verdict"], "verified");
    assert_eq!(verify_events(&mixed[..1], &cap, 100)["verdict"], "verified");
}
