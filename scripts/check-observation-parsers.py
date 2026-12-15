#!/usr/bin/env python3
"""Deploy-time parser/catalog compatibility check for worker observations.

The worker's observation engine stamps every event with a parser reference
whose digest is SHA-256 over the format module plus normalize.rs, framing.rs,
json.rs and rows.rs of crates/aq-observation-engine. The server admits an
enrolled source's records only when its accounting catalog
([[intelligence.accounting.sources]] parsers) lists that exact reference;
otherwise it records a terminal `parser` refusal and drops the source's
records, and the session looks silent.

  check-observation-parsers.py --config VAULT/config.toml check
      Compare the immutable worker release selected for deployment (the
      digest-pinned source archive named by vendor/worker-candidate.json, or
      --manifest) with the configured Codex and Claude sources and any
      Google/Antigravity or Ollama/OpenCode sources. For the effective runtime
      catalog, use check --catalog FILE with only the observation_catalog
      object from GET /api/intelligence/registry. This checks parser authority
      only. Collection and accepted usage require separate verification.

  check-observation-parsers.py --config ... authorize --qualification FILE
      Given an owner's qualification record of the release's parser against
      the selected real CLI (its own transcript, model attribution, counter
      semantics, missing values), print the versioned catalog change and its
      rollback. Existing parser entries are kept; nothing is written.

  check-observation-parsers.py --config ... verify-fresh --harness codex \
      --after-ms MS --events PAGE.json [--events ...]
      After the change and a restart, check `session.events` pages of a fresh
      end-to-end attempt: accepted events under the release's parser, with
      model attribution, the qualified counter basis and no refusal.

Exit status: 0 compatible / authorized / verified; 1 incompatible or refused;
2 usage or input error. Host-specific files (config.toml, records, event
pages) are read from the paths given; nothing is copied into the repository.
See docs/operations/observation-parser-drift.md.
"""
import argparse
import hashlib
import io
import json
import re
import sys
import tarfile
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
DEFAULT_MANIFEST = ROOT / "vendor/worker-candidate.json"
ENGINE = "crates/aq-observation-engine/"
HARNESS_CATALOG = "crates/aq-harness-catalog/harness-catalog.json"
PROVIDERS = {"claude": "anthropic", "codex": "openai"}
HARNESSES = tuple(PROVIDERS)
# Only the original two formats have qualification checks for real CLI
# transcripts. Never route the new diagnostic pairs through those checks.
CHECK_PROVIDERS = {**PROVIDERS, "antigravity": "google", "opencode": "ollama"}
# Bounds: these are deploy inputs, not data to stream.
MAX_ARCHIVE = 128 << 20
MAX_MEMBER = 1 << 20
MAX_CONFIG = 1 << 20
MAX_RECORD = 64 << 10
MAX_TRANSCRIPT = 32 << 20
MAX_PAGE = 8 << 20
MAX_PAGES = 64
# The worker capability's counter basis, and the wire basis of its usage events.
WIRE_BASIS = {"native_cumulative": "cumulative", "native_message_call": "per_call"}


class Refused(Exception):
    """The inputs are well formed and the answer is no."""


def sha256(data):
    return hashlib.sha256(data).hexdigest()


def bounded_read(path, limit, what):
    path = Path(path)
    size = path.stat().st_size
    if size > limit:
        raise ValueError(f"{what} {path} is {size} bytes, over the {limit} byte bound")
    return path.read_bytes()


def ref(value):
    """A parser reference as a comparable (id, version, digest) triple."""
    if not isinstance(value, dict):
        raise ValueError("parser reference must be a table")
    triple = tuple(value.get(k) for k in ("id", "version", "digest"))
    if not all(isinstance(v, str) and v for v in triple) or not re.fullmatch(r"[0-9a-f]{64}", triple[2]):
        raise ValueError(f"malformed parser reference {value!r}")
    return triple


def as_ref(triple):
    return {"id": triple[0], "version": triple[1], "digest": triple[2]}


# ------------------------------------------------------------------ release


def member(tar, name):
    try:
        info = tar.getmember(name)
    except KeyError:
        raise ValueError(f"worker release lacks {name}") from None
    if not info.isfile() or info.size > MAX_MEMBER:
        raise ValueError(f"worker release member {name} is not a bounded regular file")
    return tar.extractfile(info).read()


def derivation(tar):
    """Parse the parser identity derivation out of normalize.rs, failing closed
    when its shape is not the one this check reproduces."""
    text = member(tar, ENGINE + "src/normalize.rs").decode()
    start = text.find("pub fn parser(&self) -> ArtifactRef")
    body = text[start:start + 4096] if start >= 0 else ""
    formats = dict(re.findall(r'"([a-z0-9.-]+)",\s*include_bytes!\("formats/([a-z0-9_]+)\.rs"\)', body))
    if re.search(r'aq_harness_catalog::ANTIGRAVITY_PARSER_ID,\s*include_bytes!\("formats/antigravity\.rs"\)', body):
        catalog = json.loads(member(tar, HARNESS_CATALOG))
        antigravity = next((h for h in catalog["harnesses"] if h["name"] == "antigravity"), {})
        observations = antigravity.get("observations")
        if not observations:
            raise ValueError("worker harness catalog lacks the Antigravity parser")
        parser_id = ref(observations[0]["parser"])[0]
        if parser_id in formats:
            raise ValueError(f"worker harness catalog repeats parser id {parser_id}")
        formats[parser_id] = "antigravity"
    version = re.search(r'version:\s*Text::new\("([^"]+)"\)', body)
    digest = re.search(r"digest:\s*Digest::of\(\s*&\[\s*bytes,(.*?)\]\s*\.concat\(\)", body, re.S)
    shared = re.findall(r'include_bytes!\("([a-z0-9_]+\.rs)"\)', digest.group(1)) if digest else []
    if not formats or not version or shared != ["normalize.rs", "framing.rs", "json.rs", "rows.rs"]:
        raise ValueError("the worker's parser digest derivation in normalize.rs changed; update this check")
    return formats, version.group(1), shared


def release(manifest_path):
    """The worker release's parser for each harness, computed from its own
    source and cross-checked with its capability artifact."""
    manifest_path = Path(manifest_path)
    manifest = json.loads(bounded_read(manifest_path, MAX_RECORD, "worker manifest"))
    name = manifest["archive"]
    if "/" in name or name in ("", ".", ".."):
        raise ValueError("worker manifest archive must be a file name next to the manifest")
    if not re.fullmatch(r"[0-9a-f]{40}", manifest.get("source_revision", "")):
        raise ValueError("worker release must name a full immutable source revision")
    archive = manifest_path.parent / name
    data = bounded_read(archive, MAX_ARCHIVE, "worker archive")
    if sha256(data) != manifest["archive_sha256"]:
        raise ValueError("worker archive digest disagrees with its manifest: not the selected release")
    # Read the bytes that were hashed, not the path again.
    with tarfile.open(fileobj=io.BytesIO(data)) as tar:
        formats, version, shared = derivation(tar)
        common = b"".join(member(tar, ENGINE + "src/" + f) for f in shared)
        capabilities = json.loads(member(tar, ENGINE + "artifacts/capabilities.json"))
        parsers = {}
        for entry in capabilities["parsers"]:
            parser = ref(entry["parser"])
            module = formats.get(parser[0])
            if module is None:
                raise ValueError(f"capabilities name parser {parser[0]}, which normalize.rs does not derive")
            computed = (parser[0], version, sha256(member(tar, f"{ENGINE}src/formats/{module}.rs") + common))
            if computed != parser:
                raise ValueError(f"worker release is inconsistent: capabilities.json says {parser[0]} digest "
                                 f"{parser[2]}, its source computes {computed[2]}")
            parsers[entry["harness"]] = {
                "parser": computed,
                "format_id": entry["format_id"],
                "counter_basis": entry["counter_basis"],
                "absent_fields": entry["absent_fields"],
                "release_qualified": entry["selected_released_cli_qualified"],
            }
    return {
        "source_revision": manifest["source_revision"],
        "version": manifest.get("version"),
        "archive_sha256": manifest["archive_sha256"],
        "fixture_provenance": capabilities.get("fixture_provenance"),
        "parsers": parsers,
    }


# ------------------------------------------------------------------ catalog


def catalog(config_path):
    root = tomllib.loads(bounded_read(config_path, MAX_CONFIG, "server config").decode())
    intelligence = root.get("intelligence") or {}
    sources = (intelligence.get("accounting") or {}).get("sources") or []
    selected = {}
    for h in intelligence.get("qualified_harnesses") or []:
        selected.setdefault(h["harness"], set()).add(h["cli_version"])
    return sources, selected


def source_for(sources, harness):
    provider = CHECK_PROVIDERS[harness]
    found = [s for s in sources if (s.get("provider"), s.get("harness")) == (provider, harness)]
    if len(found) > 1:
        raise ValueError(f"the catalog has {len(found)} sources for {provider}/{harness}")
    return found[0] if found else None


def compare(worker, source):
    """`authorized`, `parser_drift`, `category_claim` or `no_source`, with the evidence."""
    if source is None:
        return "no_source", []
    listed = [(ref(p["parser"]), ref(p["category_claim"])) for p in source.get("parsers", [])]
    for parser, claim in listed:
        if parser == worker:
            # The worker's usage events name the parser as their category claim.
            return ("authorized" if claim == worker else "category_claim"), listed
    return "parser_drift", listed


def check(args):
    rel = release(args.manifest)
    if args.catalog:
        obj = json.loads(bounded_read(args.catalog, MAX_CONFIG, "runtime observation catalog"))
        if not isinstance(obj, dict) or not isinstance(obj.get("sources"), list) \
                or obj.keys() - {"sources", "warnings"}:
            raise ValueError("provide the observation_catalog object alone")
        sources, selected = obj["sources"], {}
    else:
        sources, selected = catalog(args.config)
    report = {"worker_release": {k: rel[k] for k in ("source_revision", "version", "archive_sha256")},
              "fixture_provenance": rel["fixture_provenance"], "harnesses": {}}
    ok = True
    defaults = [h for h in CHECK_PROVIDERS
                if h in PROVIDERS or h in selected or source_for(sources, h) is not None]
    for harness in args.harness or defaults:
        if harness not in rel["parsers"]:
            raise ValueError(f"the worker release has no parser for harness {harness}")
        worker = rel["parsers"][harness]["parser"]
        source = source_for(sources, harness)
        status, listed = compare(worker, source)
        ok &= status == "authorized"
        same_name = [p for p, _ in listed if p[:2] == worker[:2] and p != worker]
        entry = {
            "status": status,
            "worker_parser": as_ref(worker),
            "catalog_parsers": [as_ref(p) for p, _ in listed],
            "provider": CHECK_PROVIDERS[harness],
            "selected_cli_versions": sorted(selected.get(harness, ())),
        }
        if status == "parser_drift":
            entry["consequence"] = (f"the server refuses {harness} events under this reference "
                                    "with reason parser, including usage and progress")
            if same_name:
                entry["drift"] = f"same parser id and version, different digest ({worker[2][:16]} vs {same_name[0][2][:16]})"
            elif versions := sorted({p[1] for p, _ in listed if p[0] == worker[0]}):
                entry["drift"] = f"same parser id, worker version {worker[1]}, catalog versions {', '.join(versions)}"
        if status == "no_source":
            entry["consequence"] = "the offer carries no observation source for this provider and harness"
        report["harnesses"][harness] = entry
        print(f"{harness}: {status} (worker {worker[0]} {worker[2][:16]})", file=sys.stderr)
    print(json.dumps(report, indent=2))
    return 0 if ok else 1


# ------------------------------------------------------------ qualification


def codex_sample(row):
    if not isinstance(row, dict):
        raise Refused("missing Codex call counters")
    fields = ("input_tokens", "output_tokens", "cached_input_tokens", "cache_write_input_tokens",
              "reasoning_output_tokens", "total_tokens")
    sample = tuple(row.get(key) for key in fields)
    if any(type(v) is not int or not 0 <= v < 2**64 for v in sample):
        raise Refused("invalid Codex call counters")
    inputs, outputs, cached, _, reasoning, total = sample
    if not total or inputs + outputs != total or cached > inputs or reasoning > outputs:
        raise Refused("inconsistent Codex call categories")
    return sample


def codex_call(info, previous):
    """Match the native-message-call parser, including quota-only repeats."""
    if not isinstance(info, dict):
        raise Refused("invalid Codex token count")
    total = codex_sample(info.get("total_token_usage"))
    if total == previous:
        return previous
    last = codex_sample(info.get("last_token_usage"))
    expected = last if previous is None else tuple(a + b for a, b in zip(previous, last))
    if info.get("last_usage_includes_reasoning") is not True or expected != total:
        raise Refused("Codex last call does not prove the cumulative change")
    return total


def transcript_facts(harness, data, counter_basis=None):
    """CLI versions, models and counter evidence the selected CLI itself wrote."""
    versions, models, cumulative, usage = set(), set(), 0, 0
    per_call = harness == "codex" and counter_basis == "native_message_call"
    previous = None
    for line in data.decode().splitlines():
        if not line.strip():
            continue
        row = json.loads(line)
        if not isinstance(row, dict):
            if per_call:
                raise Refused("invalid Codex row")
            continue
        payload = row.get("payload") if isinstance(row.get("payload"), dict) else {}
        if harness == "codex":
            if per_call:
                if row.get("type") == "session_meta":
                    key = payload.get("id")
                    if versions or not isinstance(key, str) or not key.strip() \
                            or not isinstance(payload.get("cli_version"), str) or not payload["cli_version"] \
                            or any(payload.get(k) is not None for k in ("forked_from_id", "forked_from")):
                        raise Refused("a single non-forked Codex session is required")
                elif not versions:
                    raise Refused("missing Codex session metadata")
            if row.get("type") == "session_meta" and payload.get("cli_version"):
                versions.add(payload["cli_version"])
            if row.get("type") == "turn_context" and payload.get("model") is not None:
                model = payload["model"]
                if per_call and (not isinstance(model, str) or not model.strip() or models and model not in models):
                    raise Refused("a single Codex model is required")
                if model:
                    models.add(model)
            if row.get("type") == "event_msg" and payload.get("type") == "token_count":
                info = payload.get("info")
                if info is None:
                    continue
                if per_call:
                    if not models:
                        raise Refused("unattributed Codex call")
                    current = codex_call(info, previous)
                    usage += current != previous
                    previous = current
                if isinstance(info, dict) and isinstance(info.get("total_token_usage"), dict) and info["total_token_usage"]:
                    cumulative += 1
        else:
            if row.get("version"):
                versions.add(row["version"])
            message = row.get("message") if isinstance(row.get("message"), dict) else {}
            if row.get("type") == "assistant" and message.get("model"):
                models.add(message["model"])
                usage += isinstance(message.get("usage"), dict)
    return {"cli_versions": versions, "models": models, "cumulative_totals": cumulative, "message_usage": usage}


def qualify(record, rel, selected, record_dir):
    """Refuse unless the record qualifies exactly this release's parser
    against the selected real CLI. Returns the record's harness."""
    harness = record.get("harness")
    if harness not in HARNESSES:
        raise Refused("only Claude and Codex have supported CLI qualification checks")
    if record.get("schema_version") != 1 or harness not in rel["parsers"]:
        raise Refused("qualification record must be schema_version 1 for a harness of the release")
    cap = rel["parsers"][harness]
    worker = cap["parser"]
    if ref(record.get("parser")) != worker:
        raise Refused(f"the record qualifies parser {record['parser']}, not the selected release's {as_ref(worker)}: "
                      "a digest the release does not compute is never authorized")
    if record.get("worker_source_revision") != rel["source_revision"]:
        raise Refused("the record was made for another worker release")
    cli = record.get("cli") or {}
    versions = selected.get(harness, set())
    if len(versions) != 1 or cli.get("version") not in versions:
        raise Refused(f"the record's CLI {cli.get('version')!r} is not the one selected CLI version of "
                      f"harness {harness} in the effective config ({sorted(versions)})")
    transcript = record.get("transcript") or {}
    path = Path(transcript.get("path", ""))
    path = path if path.is_absolute() else record_dir / path
    data = bounded_read(path, MAX_TRANSCRIPT, "CLI transcript")
    if sha256(data) != transcript.get("sha256"):
        raise Refused("the CLI transcript does not match the record's digest")
    if cap["counter_basis"] not in WIRE_BASIS:
        raise Refused("unsupported parser counter basis")
    facts = transcript_facts(harness, data, cap["counter_basis"])
    if facts["cli_versions"] != {cli["version"]}:
        raise Refused(f"the transcript was written by CLI {sorted(facts['cli_versions'])}, not the selected "
                      f"{cli['version']}: a synthetic or other-version fixture does not qualify")
    attribution = record.get("model_attribution") or {}
    if attribution.get("verified") is not True or not facts["models"] \
            or set(attribution.get("models") or ()) != facts["models"]:
        raise Refused(f"model attribution is not proven: the transcript names {sorted(facts['models'])}")
    counters = record.get("counter_semantics") or {}
    if counters.get("verified") is not True or counters.get("counter_basis") != cap["counter_basis"]:
        raise Refused(f"counter semantics are not proven as {cap['counter_basis']}")
    evidence = facts["cumulative_totals"] if cap["counter_basis"] == "native_cumulative" else facts["message_usage"]
    if evidence == 0:
        raise Refused("the transcript carries no usage counters for the claimed counter basis")
    missing = record.get("missing_values") or {}
    if missing.get("verified") is not True or missing.get("absent_fields") != cap["absent_fields"]:
        raise Refused(f"missing-value handling is not proven as {cap['absent_fields']}")
    if not record.get("qualified_by") or not record.get("qualified_at"):
        raise Refused("the record must name who qualified it and when")
    return harness


def toml_ref(triple):
    return f'{{ id = "{triple[0]}", version = "{triple[1]}", digest = "{triple[2]}" }}'


def toml_parsers(parsers):
    items = []
    for p in parsers:
        fields = [f"parser = {toml_ref(ref(p['parser']))}", f"category_claim = {toml_ref(ref(p['category_claim']))}",
                  f"priority = {p['priority']}"]
        if p.get("complete_accounting_evidence"):
            fields.append(f"complete_accounting_evidence = {toml_ref(ref(p['complete_accounting_evidence']))}")
        items.append("{ " + ", ".join(fields) + " }")
    return "parsers = [" + ", ".join(items) + "]"


def toml_source(harness, parsers):
    provider = PROVIDERS[harness]

    def named(kind):
        name = f"aq.accounting.{kind}/{provider}-{harness}"
        return toml_ref((name, "1", sha256(f"{name}/v1".encode())))

    cache_read = "true" if harness == "codex" else "false"
    return "\n".join([
        "[[intelligence.accounting.sources]]",
        f'provider = "{provider}"',
        f'harness = "{harness}"',
        f'reference = {named("source")}',
        f'layout = {{ policy = {named("layout")}, input_includes_cache_read = {cache_read}, '
        'input_includes_cache_write = false, output_includes_reasoning = true }',
        toml_parsers(parsers),
    ])


def authorize(args):
    rel = release(args.manifest)
    sources, selected = catalog(args.config)
    record_bytes = bounded_read(args.qualification, MAX_RECORD, "qualification record")
    record = json.loads(record_bytes)
    harness = qualify(record, rel, selected, Path(args.qualification).resolve().parent)
    worker = rel["parsers"][harness]["parser"]
    source = source_for(sources, harness)
    status, _ = compare(worker, source)
    if status == "authorized":
        print(json.dumps({"harness": harness, "status": "authorized", "change": None}, indent=2))
        return 0
    if status == "category_claim":
        raise Refused("the catalog lists the parser with another category claim; fix that entry by hand")
    before = source["parsers"] if source else []
    # Same priority as the legacy entries: a replay parsed by either parser
    # yields identical facts, which the ledger deduplicates instead of recounting.
    priority = max((p["priority"] for p in before), default=1)
    after = before + [{"parser": as_ref(worker), "category_claim": as_ref(worker), "priority": priority}]
    previous = toml_parsers(before) if source else ""
    replacement = toml_parsers(after) if source else toml_source(harness, after)
    change = {
        "harness": harness,
        "provider": PROVIDERS[harness],
        "status": "qualified; apply, restart, then verify-fresh",
        "change_id": sha256(json.dumps([previous, replacement, sha256(record_bytes)]).encode()),
        "worker_source_revision": rel["source_revision"],
        "qualification_sha256": sha256(record_bytes),
        "selected_cli_version": record["cli"]["version"],
        "kept_parsers": [as_ref(ref(p["parser"])) for p in before],
        "added_parser": as_ref(worker),
        "before": previous,
        "after": replacement,
        "rollback": previous,
    }
    print(json.dumps(change, indent=2))
    return 0


# ------------------------------------------------------------ fresh run


def verify_fresh(args):
    rel = release(args.manifest)
    sources, _ = catalog(args.config)
    cap = rel["parsers"].get(args.harness)
    if cap is None:
        raise ValueError(f"the worker release has no parser for harness {args.harness}")
    worker = cap["parser"]
    status, _ = compare(worker, source_for(sources, args.harness))
    if status != "authorized":
        raise Refused(f"the effective catalog does not authorize {as_ref(worker)} ({status}); apply the change first")
    if len(args.events) > MAX_PAGES:
        raise ValueError(f"at most {MAX_PAGES} event pages")
    fresh, usage, models, problems = 0, 0, set(), []
    for page_path in args.events:
        page = json.loads(bounded_read(page_path, MAX_PAGE, "session.events page"))
        for view in page.get("events", []):
            body = view["record"]["body"]
            if view["recorded_at_ms"] < args.after_ms or ref(body["provenance"]["parser"]) != worker:
                continue
            fresh += 1
            kind = body["kind"]
            if kind.get("kind") == "gap":
                problems.append("fresh observations include a source gap")
            if kind.get("kind") != "usage":
                continue
            usage += 1
            u = kind["usage"]
            if u["call"].get("model"):
                models.add(u["call"]["model"])
            else:
                problems.append(f"event {view['record']['event_id']} has no model")
            if u["basis"]["kind"] != WIRE_BASIS.get(cap["counter_basis"]):
                problems.append(f"event {view['record']['event_id']} basis {u['basis']['kind']}, "
                                f"qualified {cap['counter_basis']}")
            for name, counter in u["counters"].items():
                if counter.get("kind") == "unknown" and not counter.get("reason"):
                    problems.append(f"event {view['record']['event_id']} {name} unknown without a reason")
            mark = view.get("accounting", {}).get("kind")
            if mark not in ("contribution_recorded", "not_charged"):
                problems.append(f"event {view['record']['event_id']} accounting {mark}")
    if fresh == 0:
        problems.append(f"no event recorded at or after {args.after_ms} under {worker[0]} {worker[2][:16]}")
    if usage == 0:
        problems.append("no accepted usage event: model attribution and counters are unproven")
    report = {"harness": args.harness, "parser": as_ref(worker), "fresh_events": fresh, "usage_events": usage,
              "models": sorted(models), "problems": problems,
              "verdict": "verified" if not problems else "not verified; roll back the catalog change"}
    print(json.dumps(report, indent=2))
    return 0 if not problems else 1


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--manifest", type=Path, default=DEFAULT_MANIFEST,
                        help="worker release manifest; its archive sits next to it (default: the pinned candidate)")
    parser.add_argument("--config", type=Path, help="the server's config.toml")
    sub = parser.add_subparsers(dest="command", required=True)
    c = sub.add_parser("check")
    c.add_argument("--harness", action="append", choices=tuple(CHECK_PROVIDERS))
    c.add_argument("--catalog", type=Path, help="effective observation_catalog JSON instead of --config")
    a = sub.add_parser("authorize")
    a.add_argument("--qualification", type=Path, required=True)
    v = sub.add_parser("verify-fresh")
    v.add_argument("--harness", choices=HARNESSES, required=True)
    v.add_argument("--after-ms", type=int, required=True, help="when the changed catalog took effect")
    v.add_argument("--events", type=Path, action="append", required=True, help="a session.events page (JSON)")
    args = parser.parse_args(argv)
    if bool(args.config) == bool(getattr(args, "catalog", None)):
        parser.error("supply --config or use check --catalog")
    run = {"check": check, "authorize": authorize, "verify-fresh": verify_fresh}[args.command]
    try:
        return run(args)
    except Refused as error:
        print(f"check-observation-parsers: refused: {error}", file=sys.stderr)
        return 1
    except (OSError, KeyError, TypeError, ValueError, tarfile.TarError, tomllib.TOMLDecodeError) as error:
        print(f"check-observation-parsers: {type(error).__name__}: {error}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
