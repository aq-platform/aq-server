//! Parser qualification and runtime catalog overlays. Mirrors the operator
//! check-observation-parsers.py rules without filesystem or process access.
use crate::{AccountingCatalog, SourcePolicy};
use aq_accounting::{reconcile::ParserAuthority, wire::ArtifactRef};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Read,
};

type Result<T> = std::result::Result<T, String>;
const ENGINE: &str = "crates/aq-observation-engine/";
const MAX_MEMBER: u64 = 4 * 1024 * 1024;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Release {
    pub source_revision: String,
    pub archive_sha256: String,
    pub parsers: BTreeMap<String, Capability>,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Capability {
    pub parser: ArtifactRef,
    pub counter_basis: String,
    pub absent_fields: String,
}
#[derive(Deserialize)]
pub struct Manifest {
    pub source_revision: String,
    pub archive_sha256: String,
}
pub fn sha256(bytes: &[u8]) -> String {
    use sha2::Digest;
    hex::encode(sha2::Sha256::digest(bytes))
}
fn need(condition: bool, reason: &str) -> Result<()> {
    condition.then_some(()).ok_or_else(|| reason.into())
}
fn regex(pattern: &str) -> regex::Regex {
    regex::Regex::new(pattern).expect("static expression")
}
impl Release {
    /// Read the bytes that were hashed; never extract caller-controlled paths.
    pub fn from_archive(manifest: Manifest, bytes: &[u8]) -> Result<Self> {
        need(
            regex("^[0-9a-f]{40}$").is_match(&manifest.source_revision),
            "full worker revision required",
        )?;
        need(
            bytes.len() <= 64 * 1024 * 1024 && sha256(bytes) == manifest.archive_sha256,
            "worker archive digest mismatch",
        )?;
        let archive = flate2::read::GzDecoder::new(bytes);
        // Bound decompression as well as each selected regular member.
        let mut tar = tar::Archive::new(archive.take(256 * 1024 * 1024));
        let mut files = BTreeMap::new();
        for entry in tar.entries().map_err(|_| "invalid worker archive")? {
            let mut entry = entry.map_err(|_| "invalid archive member")?;
            let path = entry
                .path()
                .map_err(|_| "invalid member path")?
                .to_string_lossy()
                .into_owned();
            let Some(name) = path.strip_prefix(ENGINE) else {
                continue;
            };
            if entry.header().entry_type().is_dir() {
                continue;
            }
            if !(matches!(
                name,
                "src/normalize.rs"
                    | "src/framing.rs"
                    | "src/json.rs"
                    | "src/rows.rs"
                    | "artifacts/capabilities.json"
            ) || (name.starts_with("src/formats/") && name.ends_with(".rs")))
            {
                continue;
            }
            need(
                entry.header().entry_type().is_file() && entry.size() <= MAX_MEMBER,
                "invalid engine member",
            )?;
            let mut data = Vec::new();
            entry
                .read_to_end(&mut data)
                .map_err(|_| "invalid engine bytes")?;
            need(
                files.insert(name.to_owned(), data).is_none(),
                "duplicate engine member",
            )?;
        }
        let member = |name: &str| {
            files
                .get(name)
                .ok_or_else(|| format!("worker release lacks {name}"))
        };
        let normalize =
            std::str::from_utf8(member("src/normalize.rs")?).map_err(|_| "invalid normalize.rs")?;
        let start = normalize
            .find("pub fn parser(&self) -> ArtifactRef")
            .ok_or("parser derivation changed")?;
        let body: String = normalize[start..].chars().take(4096).collect();
        let formats: BTreeMap<_, _> =
            regex(r#"(?:"([a-z0-9.-]+)"|aq_harness_catalog::ANTIGRAVITY_PARSER_ID),\s*include_bytes!\("formats/([a-z0-9_]+)\.rs"\)"#)
                .captures_iter(&body)
                // The worker names the Antigravity parser by its catalog constant; a
                // worker whose catalog names another id fails the capability lookup below.
                .map(|c| {
                    let id = c.get(1).map_or(aq_harness_catalog::ANTIGRAVITY_PARSER_ID, |m| m.as_str());
                    (id.to_owned(), c[2].to_owned())
                })
                .collect();
        let version = regex(r#"version:\s*Text::new\("([^"]+)"\)"#)
            .captures(&body)
            .ok_or("parser version derivation changed")?[1]
            .to_owned();
        let digest_expr = regex(r"(?s)digest:\s*Digest::of\(\s*&\[\s*bytes,(.*?)\]\s*\.concat\(\)");
        let digest = digest_expr
            .captures(&body)
            .ok_or("parser digest derivation changed")?;
        let shared: Vec<String> = regex(r#"include_bytes!\("([a-z0-9_]+\.rs)"\)"#)
            .captures_iter(&digest[1])
            .map(|c| c[1].to_owned())
            .collect();
        need(
            !formats.is_empty() && shared == ["normalize.rs", "framing.rs", "json.rs", "rows.rs"],
            "parser digest derivation changed",
        )?;
        let artifact: Value = serde_json::from_slice(member("artifacts/capabilities.json")?)
            .map_err(|_| "invalid capability artifact")?;
        let mut parsers = BTreeMap::new();
        for entry in artifact["parsers"]
            .as_array()
            .ok_or("missing parser capabilities")?
        {
            let cap: Capability =
                serde_json::from_value(entry.clone()).map_err(|_| "invalid parser capability")?;
            let format = formats
                .get(cap.parser.id.as_str())
                .ok_or("unknown parser derivation")?;
            let mut data = member(&format!("src/formats/{format}.rs"))?.clone();
            for name in &shared {
                data.extend(member(&format!("src/{name}"))?);
            }
            need(
                cap.parser.version.as_str() == version
                    && cap.parser.digest.as_str() == sha256(&data),
                "capability parser differs from computed digest",
            )?;
            let harness = entry["harness"].as_str().ok_or("missing harness")?;
            need(
                parsers.insert(harness.into(), cap).is_none(),
                "duplicate harness capability",
            )?;
        }
        for h in ["codex", "claude"] {
            need(parsers.contains_key(h), "release lacks required harness")?;
        }
        Ok(Self {
            source_revision: manifest.source_revision,
            archive_sha256: manifest.archive_sha256,
            parsers,
        })
    }
}
pub fn provider(harness: &str) -> Result<&'static str> {
    match harness {
        "codex" => Ok("openai"),
        "claude" => Ok("anthropic"),
        _ => Err("unsupported harness".into()),
    }
}
pub fn status(
    catalog: &AccountingCatalog,
    harness: &str,
    parser: &ArtifactRef,
) -> Result<&'static str> {
    let Some(source) = catalog.source(provider(harness)?, harness) else {
        return Ok("no_source");
    };
    Ok(match source.parsers.iter().find(|p| p.parser == *parser) {
        None => "parser_drift",
        Some(p) if p.category_claim != *parser => "category_claim",
        Some(_) => "authorized",
    })
}

fn codex_sample(value: &Value) -> Option<[u64; 6]> {
    let input = value["input_tokens"].as_u64()?;
    let output = value["output_tokens"].as_u64()?;
    let cached = value["cached_input_tokens"].as_u64()?;
    let write = value["cache_write_input_tokens"].as_u64()?;
    let reasoning = value["reasoning_output_tokens"].as_u64()?;
    let total = value["total_tokens"].as_u64()?;
    (input.checked_add(output)? == total && total > 0 && cached <= input && reasoning <= output)
        .then_some([input, output, cached, write, reasoning, total])
}

/// Mirror the selected worker's per-call proof. Only an unchanged endpoint
/// may repeat without new evidence. A broken chain invalidates the transcript.
fn codex_call(info: &Value, previous: Option<[u64; 6]>) -> Result<[u64; 6]> {
    let total =
        codex_sample(&info["total_token_usage"]).ok_or("invalid Codex cumulative counters")?;
    if previous == Some(total) {
        return Ok(total);
    }
    let last = codex_sample(&info["last_token_usage"]).ok_or("invalid Codex last call counters")?;
    let consistent = match previous {
        None => total == last,
        Some(old) => old
            .into_iter()
            .zip(last)
            .zip(total)
            .all(|((prior, increment), next)| prior.checked_add(increment) == Some(next)),
    };
    need(
        info["last_usage_includes_reasoning"] == true && consistent,
        "Codex last call does not prove the cumulative change",
    )?;
    Ok(total)
}

/// Validate the JSON qualification against the verified release, selected CLI
/// versions, and submitted transcript bytes. No caller-supplied path is read.
pub fn qualify(
    record: &Value,
    transcript: &[u8],
    release: &Release,
    selected: &BTreeSet<String>,
) -> Result<String> {
    need(
        serde_json::to_vec(record)
            .map_err(|_| "invalid qualification JSON")?
            .len()
            <= 65536,
        "qualification record exceeds 64 KiB",
    )?;
    let harness = record["harness"]
        .as_str()
        .ok_or("qualification harness missing")?;
    provider(harness)?;
    let cap = release
        .parsers
        .get(harness)
        .ok_or("unknown release harness")?;
    need(
        record["schema_version"] == 1,
        "qualification schema_version must be 1",
    )?;
    let parser: ArtifactRef = serde_json::from_value(record["parser"].clone())
        .map_err(|_| "invalid qualification parser")?;
    need(
        parser == cap.parser,
        "qualification parser digest differs from release",
    )?;
    need(
        record["worker_source_revision"] == release.source_revision,
        "qualification worker revision differs from release",
    )?;
    let cli = record["cli"]["version"]
        .as_str()
        .ok_or("qualification CLI version missing")?;
    need(
        selected.len() == 1 && selected.contains(cli),
        "qualification CLI differs from selected version",
    )?;
    need(
        transcript.len() <= 32 * 1024 * 1024
            && record["transcript"]["sha256"] == sha256(transcript),
        "transcript digest mismatch",
    )?;
    let text = std::str::from_utf8(transcript).map_err(|_| "invalid transcript encoding")?;
    let (mut versions, mut models, mut usage) = (BTreeSet::new(), BTreeSet::new(), 0);
    let per_call = match (harness, cap.counter_basis.as_str()) {
        ("codex", "native_message_call") => true,
        ("codex", "native_cumulative") | ("claude", "native_message_call") => false,
        _ => return Err("unsupported parser counter basis".into()),
    };
    let mut previous = None;
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let row: Value = serde_json::from_str(line).map_err(|_| "invalid transcript JSON")?;
        if harness == "codex" {
            let payload = &row["payload"];
            if per_call {
                need(row.is_object(), "invalid Codex row")?;
                if row["type"] == "session_meta" {
                    need(
                        versions.is_empty()
                            && payload["id"].as_str().is_some_and(|k| !k.trim().is_empty())
                            && payload["cli_version"]
                                .as_str()
                                .is_some_and(|v| !v.is_empty())
                            && payload["forked_from_id"].is_null()
                            && payload["forked_from"].is_null(),
                        "a single non-forked Codex session is required",
                    )?;
                } else {
                    need(!versions.is_empty(), "missing Codex session metadata")?;
                }
            }
            if row["type"] == "session_meta"
                && let Some(v) = payload["cli_version"].as_str()
            {
                versions.insert(v.to_owned());
            }
            if row["type"] == "turn_context" && !payload["model"].is_null() {
                let model = payload["model"].as_str();
                if per_call {
                    need(
                        model.is_some_and(|v| {
                            !v.trim().is_empty() && (models.is_empty() || models.contains(v))
                        }),
                        "a single Codex model is required",
                    )?;
                }
                if let Some(v) = model {
                    models.insert(v.to_owned());
                }
            }
            if row["type"] == "event_msg" && payload["type"] == "token_count" {
                let info = &payload["info"];
                if per_call && !info.is_null() {
                    need(!models.is_empty(), "unattributed Codex call")?;
                    let current = codex_call(info, previous)?;
                    usage += usize::from(previous != Some(current));
                    previous = Some(current);
                } else if info["total_token_usage"]
                    .as_object()
                    .is_some_and(|v| !v.is_empty())
                {
                    usage += 1;
                }
            }
        } else {
            if let Some(v) = row["version"].as_str() {
                versions.insert(v.to_owned());
            }
            if row["type"] == "assistant"
                && let Some(v) = row["message"]["model"].as_str()
            {
                models.insert(v.to_owned());
                usage += usize::from(row["message"]["usage"].is_object());
            }
        }
    }
    need(
        versions == BTreeSet::from([cli.to_owned()]),
        "synthetic or other-version transcript does not qualify",
    )?;
    let claimed: BTreeSet<String> =
        serde_json::from_value(record["model_attribution"]["models"].clone())
            .map_err(|_| "invalid model attribution")?;
    need(
        record["model_attribution"]["verified"] == true && !models.is_empty() && claimed == models,
        "model attribution not proven",
    )?;
    need(
        record["counter_semantics"]["verified"] == true
            && record["counter_semantics"]["counter_basis"] == cap.counter_basis
            && usage > 0,
        "counter semantics not proven",
    )?;
    need(
        record["missing_values"]["verified"] == true
            && record["missing_values"]["absent_fields"] == cap.absent_fields,
        "missing-value policy not proven",
    )?;
    need(
        ["qualified_by", "qualified_at"]
            .iter()
            .all(|k| record[k].as_str().is_some_and(|v| !v.trim().is_empty())),
        "qualification must name who and when",
    )?;
    Ok(harness.into())
}
/// Add authority without replacing legacy policy or changing category claims.
pub fn merge(catalog: &mut AccountingCatalog, harness: &str, parser: ArtifactRef) -> Result<()> {
    let state = status(catalog, harness, &parser)?;
    need(
        state != "category_claim",
        "catalog lists parser with another category claim",
    )?;
    if state == "authorized" {
        return Ok(());
    }
    let provider = provider(harness)?;
    if state == "no_source" {
        let named = |kind| {
            let name = format!("aq.accounting.{kind}/{provider}-{harness}");
            json!({"id":name,"version":"1","digest":sha256(format!("{name}/v1").as_bytes())})
        };
        let source: SourcePolicy = serde_json::from_value(json!({"provider":provider,"harness":harness,"reference":named("source"),"layout":{"policy":named("layout"),"input_includes_cache_read":harness=="codex","input_includes_cache_write":false,"output_includes_reasoning":true},"parsers":[]})).map_err(|_| "invalid source policy")?;
        catalog.sources.push(source);
    }
    let source = catalog
        .sources
        .iter_mut()
        .find(|s| s.provider == provider && s.harness == harness)
        .ok_or("missing source")?;
    let priority = source.parsers.iter().map(|p| p.priority).max().unwrap_or(1);
    source.parsers.push(ParserAuthority {
        parser: parser.clone(),
        category_claim: parser,
        priority,
        complete_accounting_evidence: None,
    });
    catalog.validate()
}
/// Verify already-authorized session.events views, including accounting marks.
pub fn verify_events(events: &[Value], cap: &Capability, after_ms: u64) -> Value {
    let (mut fresh, mut usage, mut models, mut problems) = (0, 0, BTreeSet::new(), Vec::new());
    for view in events {
        let body = &view["record"]["body"];
        if view["recorded_at_ms"].as_u64().unwrap_or(0) < after_ms
            || body["provenance"]["parser"] != json!(cap.parser)
        {
            continue;
        }
        fresh += 1;
        if body["kind"]["kind"] == "gap" {
            problems.push("fresh observations include a source gap");
        }
        if body["kind"]["kind"] != "usage" {
            continue;
        }
        usage += 1;
        let u = &body["kind"]["usage"];
        if let Some(model) = u["call"]["model"].as_str().filter(|m| !m.is_empty()) {
            models.insert(model.to_owned());
        } else {
            problems.push("usage has no model");
        }
        let basis = match cap.counter_basis.as_str() {
            "native_cumulative" => "cumulative",
            "native_message_call" => "per_call",
            _ => "unsupported",
        };
        if u["basis"]["kind"] != basis {
            problems.push("usage counter basis differs from qualification");
        }
        if u["counters"].as_object().is_none_or(|c| {
            c.values()
                .any(|v| v["kind"] == "unknown" && v["reason"].as_str().is_none_or(str::is_empty))
        }) {
            problems.push("unknown counter without a reason");
        }
        if !matches!(
            view["accounting"]["kind"].as_str(),
            Some("contribution_recorded" | "not_charged")
        ) {
            problems.push("usage accounting mark not accepted");
        }
    }
    if fresh == 0 {
        problems.push("no fresh event under qualified parser");
    }
    if usage == 0 {
        problems.push("no accepted usage event");
    }
    json!({"fresh_events":fresh,"usage_events":usage,"models":models,"problems":problems,"verdict":if problems.is_empty() {"verified"} else {"not verified; roll back the catalog change"}})
}

#[cfg(test)]
mod tests;
