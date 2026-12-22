#!/usr/bin/env python3
"""Parser/catalog drift check against the pinned worker release and the
production example catalog: the real Codex and Claude mismatches,
the happy path after a qualified change, and incompatible inputs."""
import contextlib
import copy
import hashlib
import importlib.util
import io
import json
from pathlib import Path
import shutil
import tarfile
import tempfile
import unittest
from unittest.mock import patch

SPEC = importlib.util.spec_from_file_location("observation_parsers", Path(__file__).with_name("check-observation-parsers.py"))
CHECK = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(CHECK)

# The example catalog retains legacy pins; the selected bundle worker computes new digests.
LEGACY_CODEX = "feadbbde6a051b5f839c6592b92f3fdf04b42a609a2beb14aef2e832f5373b22"
LAPTOP_CODEX = "a6855e88540d36fff894720f6ee66abd805689fdd7b4823f5ae4d272e343e901"
RELEASE_CODEX = "09923750e9bc84e1e636a12fbfb55909041f420c9951ae12aa510d5646931240"
LEGACY_CLAUDE = "9288a6738990e4f9c64681c523adb32dc0fb8178509be0506cfb78ce9a201c11"
CLAUDE = "0d82a03be66e84635f85957aef008892a95f04fa897962c3c778fb1c917b2638"
<<<<<<< HEAD
WORKER_REVISION = "377bdb59a1b91ec88fd86b3b1d1208fbb534eae7"
=======
WORKER_REVISION = "3ebb6195dfdad3dc28ed1b837798f93e3d0ee4e8"
>>>>>>> refs/remotes/central/main
CODEX_ID, VERSION = "codex-rollout-67f0994", "0.0.1-engine"
SELECTED_CLI = "0.177.3"
UNRELATED = hashlib.sha256(b"an unrelated parser build").hexdigest()
CALL = dict(input_tokens=10, output_tokens=3, cached_input_tokens=2, cache_write_input_tokens=0,
            reasoning_output_tokens=1, total_tokens=13)


def example_catalog():
    """The operator's accounting block of vault.production.example, uncommented."""
    text = (CHECK.ROOT / "vault.production.example/config.toml").read_text()
    block = text[text.index("# [[intelligence.accounting.sources]]"):]
    return "".join(line.lstrip("#").lstrip() + "\n" for line in block.splitlines())


def parser_line(*digests):
    entries = ", ".join(
        f'{{ parser = {{ id = "{CODEX_ID}", version = "{VERSION}", digest = "{d}" }}, '
        f'category_claim = {{ id = "{CODEX_ID}", version = "{VERSION}", digest = "{d}" }}, priority = 1 }}'
        for d in digests)
    return f"parsers = [{entries}]"


class ParserDriftTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.dir = Path(temp.name)

    def config(self, catalog=None, cli=SELECTED_CLI):
        path = self.dir / "config.toml"
        harnesses = "".join(f'[[intelligence.qualified_harnesses]]\nharness = "{h}"\ncli_version = "{v}"\n'
                            for h, v in (("claude", "2.1.318"), ("codex", cli)))
        path.write_text(f"[intelligence]\nrevision = 1\n{harnesses}\n{catalog or example_catalog()}")
        return path

    def codex_catalog(self, *digests):
        # Qualified Claude fixture keeps the Codex cases focused on Codex.
        catalog = example_catalog().replace(LEGACY_CLAUDE, CLAUDE)
        legacy = parser_line(LEGACY_CODEX, LAPTOP_CODEX)
        self.assertIn(legacy, catalog)
        return catalog.replace(legacy, parser_line(*digests))

    def run_check(self, *argv, manifest=None):
        out, err = io.StringIO(), io.StringIO()
        args = ["--manifest", str(manifest or CHECK.DEFAULT_MANIFEST), *argv]
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            code = CHECK.main(args)
        return code, (json.loads(out.getvalue()) if out.getvalue() else None), err.getvalue()

    # ------------------------------------------------------------ check

    def test_runtime_catalog_checks_all_four_engine_versions_without_granting_authority(self):
        release = CHECK.release(CHECK.DEFAULT_MANIFEST)
        sources = []
        for harness, provider in CHECK.CHECK_PROVIDERS.items():
            parser = CHECK.as_ref(release["parsers"][harness]["parser"])
            if harness in ("antigravity", "opencode"):
                parser["version"] = "0.1.0"
            sources.append(dict(harness=harness, provider=provider,
                                parsers=[dict(parser=parser, category_claim=parser)]))
        path = self.dir / "observation_catalog.json"
        path.write_text(json.dumps(dict(sources=sources, warnings=[])))
        code, data, err = self.run_check("check", "--catalog", str(path))
        self.assertEqual(code, 1, err)
        for h in ("antigravity", "opencode"):
            row = data["harnesses"][h]
            self.assertEqual(row["status"], "parser_drift")
            self.assertIn("worker version 0.0.1-engine, catalog versions 0.1.0", row["drift"])
            with self.assertRaises(CHECK.Refused):
                CHECK.qualify(dict(harness=h), release, {}, self.dir)
        self.assertEqual(data["harnesses"]["opencode"]["provider"], "ollama")
        self.assertEqual(data["harnesses"]["antigravity"]["provider"], "google")
        self.assertEqual(self.run_check("check", "--catalog", str(path), "--harness", "codex")[0], 0)
        path.write_text(json.dumps(dict(observation_catalog=dict(sources=sources))))
        self.assertEqual(self.run_check("check", "--catalog", str(path))[0], 2)

    def test_laptop_worker_parser_must_be_in_the_catalog(self):
        # Use the exact reference from the historical worker without fetching its archive.
        release = CHECK.release(CHECK.DEFAULT_MANIFEST)
        release["source_revision"] = "05b2ca9af3b95f723471131e47a7b1be6e66d89f"
        release["parsers"]["codex"]["parser"] = (CODEX_ID, VERSION, LAPTOP_CODEX)
        with patch.object(CHECK, "release", return_value=release):
            for catalog, expected in ((example_catalog(), (0, "authorized")),
                                      (self.codex_catalog(LEGACY_CODEX), (1, "parser_drift"))):
                code, report, _ = self.run_check("--config", str(self.config(catalog, cli="0.166.0")),
                                                 "check", "--harness", "codex")
                self.assertEqual((code, report["harnesses"]["codex"]["status"]), expected)

    def test_real_release_against_the_live_catalog_detects_codex_and_claude_drift(self):
        code, report, err = self.run_check("--config", str(self.config()), "check")
        self.assertEqual(code, 1, err)
        self.assertEqual(report["worker_release"]["source_revision"], WORKER_REVISION)
        claude, codex = report["harnesses"]["claude"], report["harnesses"]["codex"]
        self.assertEqual(claude["status"], "parser_drift")
        self.assertEqual([p["digest"] for p in claude["catalog_parsers"]], [LEGACY_CLAUDE])
        self.assertEqual(claude["worker_parser"]["digest"], CLAUDE)
        self.assertEqual(codex["status"], "parser_drift")
        self.assertEqual(codex["worker_parser"], {"id": CODEX_ID, "version": VERSION, "digest": RELEASE_CODEX})
        self.assertEqual([p["digest"] for p in codex["catalog_parsers"]], [LEGACY_CODEX, LAPTOP_CODEX])
        self.assertIn(f"{RELEASE_CODEX[:16]} vs {LEGACY_CODEX[:16]}", codex["drift"])
        self.assertIn("reason parser", codex["consequence"])
        # The release's own capability artifact says it is not CLI-qualified.
        self.assertIn("synthetic", report["fixture_provenance"])

    def test_the_release_digest_is_computed_from_its_source_files(self):
        release = CHECK.release(CHECK.DEFAULT_MANIFEST)
        self.assertEqual(release["parsers"]["codex"]["parser"], (CODEX_ID, VERSION, RELEASE_CODEX))
        self.assertEqual(release["parsers"]["claude"]["parser"][2], CLAUDE)
        self.assertEqual(release["parsers"]["codex"]["counter_basis"], "native_message_call")

    def test_a_catalog_listing_the_release_parser_beside_the_legacy_one_passes(self):
        config = self.config(self.codex_catalog(LEGACY_CODEX, RELEASE_CODEX))
        code, report, err = self.run_check("--config", str(config), "check")
        self.assertEqual(code, 0, err)
        self.assertEqual({h["status"] for h in report["harnesses"].values()}, {"authorized"})
        self.assertEqual([p["digest"] for p in report["harnesses"]["codex"]["catalog_parsers"]],
                         [LEGACY_CODEX, RELEASE_CODEX])

    def test_unrelated_digests_wrong_claims_and_missing_sources_are_incompatible(self):
        code, report, _ = self.run_check("--config", str(self.config(self.codex_catalog(UNRELATED))), "check",
                                         "--harness", "codex")
        self.assertEqual((code, report["harnesses"]["codex"]["status"]), (1, "parser_drift"))
        claim = self.codex_catalog(RELEASE_CODEX).replace(
            f'category_claim = {{ id = "{CODEX_ID}", version = "{VERSION}", digest = "{RELEASE_CODEX}" }}',
            f'category_claim = {{ id = "{CODEX_ID}", version = "{VERSION}", digest = "{UNRELATED}" }}')
        code, report, _ = self.run_check("--config", str(self.config(claim)), "check", "--harness", "codex")
        self.assertEqual((code, report["harnesses"]["codex"]["status"]), (1, "category_claim"))
        claude_only = example_catalog()
        claude_only = claude_only[:claude_only.index('provider = "openai"')]
        code, report, _ = self.run_check("--config", str(self.config(claude_only)), "check")
        self.assertEqual((code, report["harnesses"]["codex"]["status"]), (1, "no_source"))

    def test_the_provider_and_harness_must_both_match(self):
        incorrect = example_catalog().replace('provider = "anthropic"', 'provider = "other"')
        incorrect = incorrect.replace('provider = "openai"', 'provider = "other"')
        code, report, _ = self.run_check("--config", str(self.config(incorrect)), "check")
        self.assertEqual(code, 1)
        for harness, provider in (("claude", "anthropic"), ("codex", "openai")):
            self.assertEqual(report["harnesses"][harness]["provider"], provider)
            self.assertEqual(report["harnesses"][harness]["status"], "no_source")

    def release_copy(self, edit=None, digest=None):
        """A copy of the pinned release, optionally with one engine file changed."""
        manifest = json.loads(CHECK.DEFAULT_MANIFEST.read_text())
        archive = self.dir / manifest["archive"]
        if edit is None:
            shutil.copyfile(CHECK.DEFAULT_MANIFEST.parent / manifest["archive"], archive)
        else:
            with tarfile.open(CHECK.DEFAULT_MANIFEST.parent / manifest["archive"]) as src, \
                    tarfile.open(archive, "w:gz") as dst:
                for name in ("normalize.rs", "framing.rs", "json.rs", "rows.rs", "formats/codex.rs",
                             "formats/claude.rs", "formats/gemini.rs", "formats/opencode.rs",
                             "formats/antigravity.rs"):
                    self.add(dst, f"{CHECK.ENGINE}src/{name}", src.extractfile(f"{CHECK.ENGINE}src/{name}").read())
                for name in (CHECK.ENGINE + "artifacts/capabilities.json", CHECK.HARNESS_CATALOG):
                    self.add(dst, name, src.extractfile(name).read())
                self.add(dst, *edit)
        manifest["archive_sha256"] = digest or hashlib.sha256(archive.read_bytes()).hexdigest()
        path = self.dir / "worker-candidate.json"
        path.write_text(json.dumps(manifest))
        return path

    @staticmethod
    def add(tar, name, data):
        info = tarfile.TarInfo(name)
        info.size = len(data)
        tar.addfile(info, io.BytesIO(data))

    def test_a_release_that_is_not_the_pinned_bytes_or_disagrees_with_itself_is_refused(self):
        tampered = self.release_copy(digest="0" * 64)
        code, _, err = self.run_check("--config", str(self.config()), "check", manifest=tampered)
        self.assertEqual(code, 2)
        self.assertIn("not the selected release", err)
        for parser in ("codex", "antigravity"):
            with self.subTest(parser=parser):
                drifted = self.release_copy(edit=(f"{CHECK.ENGINE}src/formats/{parser}.rs", b"// a later parser\n"))
                code, _, err = self.run_check("--config", str(self.config()), "check", manifest=drifted)
                self.assertEqual(code, 2)
                self.assertIn("inconsistent", err)
        reshaped = self.release_copy(edit=(f"{CHECK.ENGINE}src/normalize.rs", b"pub fn parser(&self) -> ArtifactRef {}\n"))
        code, _, err = self.run_check("--config", str(self.config()), "check", manifest=reshaped)
        self.assertEqual(code, 2)
        self.assertIn("derivation", err)

    # ------------------------------------------------------- authorization

    def transcript(self, cli=SELECTED_CLI, model="gpt-5.1-codex"):
        rows = [
            {"type": "session_meta", "payload": {"id": "session", "cli_version": cli}},
            {"type": "turn_context", "payload": {"model": model}},
            # One complete native call, as the pinned release's per-call Codex parser requires.
            {"type": "event_msg", "payload": {"type": "token_count", "info": {
                "total_token_usage": dict(CALL), "last_token_usage": dict(CALL),
                "last_usage_includes_reasoning": True}}},
        ]
        path = self.dir / "rollout.jsonl"
        path.write_text("".join(json.dumps(r) + "\n" for r in rows))
        return path

    def record(self, digest=RELEASE_CODEX, models=("gpt-5.1-codex",), **transcript):
        path = self.transcript(**transcript)
        record = {
            "schema_version": 1,
            "harness": "codex",
            "parser": {"id": CODEX_ID, "version": VERSION, "digest": digest},
            "worker_source_revision": WORKER_REVISION,
            "cli": {"name": "codex", "version": SELECTED_CLI},
            "transcript": {"path": path.name, "sha256": hashlib.sha256(path.read_bytes()).hexdigest()},
            "model_attribution": {"models": list(models), "verified": True},
            "counter_semantics": {"counter_basis": "native_message_call", "verified": True},
            "missing_values": {"absent_fields": "unknown_never_zero", "verified": True},
            "qualified_by": "operator",
            "qualified_at": "2026-12-06",
        }
        out = self.dir / "qualification.json"
        out.write_text(json.dumps(record))
        return out

    def test_codex_per_call_checks_every_distinct_total_against_the_native_last_call(self):
        release = CHECK.release(CHECK.DEFAULT_MANIFEST)
        release["parsers"]["codex"]["counter_basis"] = "native_message_call"
        record = json.loads(self.record().read_text())
        record["counter_semantics"]["counter_basis"] = "native_message_call"
        path = self.dir / record["transcript"]["path"]
        meta, model, _ = map(json.loads, path.read_text().splitlines())

        def verify(rows):
            data = "".join(json.dumps(row) + "\n" for row in rows).encode()
            path.write_bytes(data)
            record["transcript"]["sha256"] = CHECK.sha256(data)
            return CHECK.qualify(record, release, {"codex": {SELECTED_CLI}}, self.dir)

        def sample(n):
            return dict(input_tokens=10*n, output_tokens=3*n, cached_input_tokens=2*n,
                        cache_write_input_tokens=0, reasoning_output_tokens=n, total_tokens=13*n)

        def usage(n):
            info = dict(total_token_usage=sample(n), last_token_usage=sample(1), last_usage_includes_reasoning=True)
            return {"type": "event_msg", "payload": {"type": "token_count", "info": info}}

        duplicate = usage(1)
        duplicate["payload"]["info"]["last_token_usage"] = None
        rows = [meta, model, {"type": "event_msg", "payload": {"type": "token_count", "info": None}},
                usage(1), duplicate, usage(2)]
        self.assertEqual(verify(rows), "codex")
        self.assertEqual(CHECK.transcript_facts("codex", path.read_bytes(), "native_message_call")["message_usage"], 2)
        for case in [rows[:3], [meta, model, usage(2)], rows + [usage(1)], [meta, *rows],
                     [meta, usage(1), model], rows + [{"type": "turn_context", "payload": {"model": "other"}}]]:
            with self.assertRaises(CHECK.Refused):
                verify(case)
        for index, field, value in [
                (0, "forked_from_id", "another"),
                (3, "info.total_token_usage", None),
                (3, "info.last_token_usage", None),
                (5, "info.last_token_usage", None),
                (5, "info.last_usage_includes_reasoning", False),
                (5, "info.last_token_usage.cache_write_input_tokens", None),
                (5, "info.last_token_usage.reasoning_output_tokens", 0),
                (5, "info.total_token_usage.cached_input_tokens", 5),
                (5, "info.total_token_usage.input_tokens", 2**64),
                (5, "info.total_token_usage.total_tokens", 25),
                (5, "info.total_token_usage.cache_write_input_tokens", False)]:
            with self.subTest(index=index, field=field):
                invalid = copy.deepcopy(rows)
                obj = invalid[index]["payload"]
                *keys, name = field.split(".")
                for key in keys:
                    obj = obj[key]
                obj[name] = value
                with self.assertRaises(CHECK.Refused):
                    verify(invalid)

    def test_a_qualified_release_parser_is_added_beside_the_legacy_entry_with_a_rollback(self):
        code, change, err = self.run_check("--config", str(self.config()), "authorize",
                                           "--qualification", str(self.record()))
        self.assertEqual(code, 0, err)
        self.assertEqual(change["added_parser"]["digest"], RELEASE_CODEX)
        self.assertEqual([p["digest"] for p in change["kept_parsers"]], [LEGACY_CODEX, LAPTOP_CODEX])
        self.assertEqual(change["before"], parser_line(LEGACY_CODEX, LAPTOP_CODEX))
        self.assertEqual(change["after"], parser_line(LEGACY_CODEX, LAPTOP_CODEX, RELEASE_CODEX))
        self.assertEqual(change["rollback"], change["before"])
        self.assertEqual(change["selected_cli_version"], SELECTED_CLI)
        # The printed change makes the Codex check pass; Claude has its own drift.
        config = self.config(example_catalog().replace(change["before"], change["after"]))
        self.assertEqual(self.run_check("--config", str(config), "check", "--harness", "codex")[0], 0)

    def test_authorize_prints_a_complete_source_when_the_exact_pair_is_missing(self):
        qualifications = [self.record()]
        fixtures = CHECK.ROOT / "crates/aq-server/tests/fixtures/observations"
        transcript = fixtures / "claude-2.1.318.jsonl"
        claude = json.loads(qualifications[0].read_text())
        claude.update(
            harness="claude",
            parser={"id": "claude-v1-9a9b8e8", "version": VERSION, "digest": CLAUDE},
            cli={"name": "claude", "version": "2.1.318"},
            transcript={"path": str(transcript), "sha256": hashlib.sha256(transcript.read_bytes()).hexdigest()},
            model_attribution={"models": ["claude-sonnet-5-5"], "verified": True},
            counter_semantics={"counter_basis": "native_message_call", "verified": True},
        )
        path = self.dir / "claude-qualification.json"
        path.write_text(json.dumps(claude))
        qualifications.append(path)
        catalog = example_catalog().replace('provider = "openai"', 'provider = "other"')
        catalog = catalog.replace('provider = "anthropic"', 'provider = "other"')
        config = self.config(catalog)
        for qualification in qualifications:
            code, change, err = self.run_check("--config", str(config), "authorize",
                                               "--qualification", str(qualification))
            self.assertEqual(code, 0, err)
            self.assertEqual(change["rollback"], "")
            self.assertTrue(change["after"].startswith("[[intelligence.accounting.sources]]\n"))
            catalog += change["after"] + "\n"
            config = self.config(catalog)
        self.assertEqual(self.run_check("--config", str(config), "check")[0], 0)

    def test_authorization_is_refused_without_proof_against_the_selected_cli(self):
        cases = {
            "unrelated digest": (dict(digest=UNRELATED), SELECTED_CLI, "never authorized"),
            "legacy digest": (dict(digest=LEGACY_CODEX), SELECTED_CLI, "never authorized"),
            "other CLI wrote the transcript": (dict(cli="0.165.0"), SELECTED_CLI, "not the selected"),
            "other selected CLI": ({}, "0.167.0", "selected CLI version"),
            "unattributed model": (dict(models=("another-model",)), SELECTED_CLI, "model attribution"),
        }
        for name, (record, selected, message) in cases.items():
            with self.subTest(name):
                code, change, err = self.run_check("--config", str(self.config(cli=selected)), "authorize",
                                                   "--qualification", str(self.record(**record)))
                self.assertEqual((code, change), (1, None), err)
                self.assertIn(message, err)
        record = self.record()
        (self.dir / "rollout.jsonl").write_text("{}\n")
        code, _, err = self.run_check("--config", str(self.config()), "authorize", "--qualification", str(record))
        self.assertEqual(code, 1)
        self.assertIn("digest", err)

    # ------------------------------------------------------------ fresh run

    def page(self, *events):
        path = self.dir / f"events-{len(list(self.dir.glob('events-*')))}.json"
        path.write_text(json.dumps({"schema_version": 1, "events": list(events)}))
        return path

    @staticmethod
    def event(digest=RELEASE_CODEX, at=2_000, basis="per_call", mark="contribution_recorded", model="gpt-5.1-codex"):
        unknown = {"kind": "unknown", "reason": "not_reported"}
        usage = {"call": {"provider": "openai", "account_reference": "acct", "model": model, "native_call_id": "c"},
                 "basis": {"kind": basis, "counter_id": "total", "counter_generation": 1},
                 "counters": {"input": {"kind": "known", "value": 10}, "output": {"kind": "known", "value": 3},
                              "cache_read": {"kind": "known", "value": 2}, "cache_write": unknown,
                              "reasoning": {"kind": "known", "value": 1}}}
        return {"record": {"event_id": "e", "body": {
                    "provenance": {"parser": {"id": CODEX_ID, "version": VERSION, "digest": digest}},
                    "kind": {"kind": "usage", "usage": usage}}},
                "recorded_at_ms": at, "accounting": {"kind": mark}}

    def verify(self, *pages, catalog=None):
        config = self.config(catalog or self.codex_catalog(LEGACY_CODEX, RELEASE_CODEX))
        args = ["--config", str(config), "verify-fresh", "--harness", "codex", "--after-ms", "1000"]
        for page in pages:
            args += ["--events", str(page)]
        return self.run_check(*args)

    def test_fresh_accepted_observations_under_the_release_parser_verify_the_change(self):
        code, report, err = self.verify(self.page(self.event()))
        self.assertEqual(code, 0, err)
        self.assertEqual((report["fresh_events"], report["usage_events"], report["models"]), (1, 1, ["gpt-5.1-codex"]))

    def test_accepted_usage_does_not_hide_fresh_gaps(self):
        gap = self.event()
        gap["record"]["body"]["kind"] = {"kind": "gap", "reason": "replay_unavailable"}
        code, report, _ = self.verify(self.page(self.event()), self.page(gap))
        self.assertEqual(code, 1)
        self.assertEqual(report["problems"], ["fresh observations include a source gap"])
        gap["recorded_at_ms"] = 999
        self.assertEqual(self.verify(self.page(self.event(), gap))[0], 0)

    def test_stale_legacy_or_misattributed_observations_do_not_verify(self):
        cases = {
            "before the change": self.event(at=999),
            "legacy parser": self.event(digest=LEGACY_CODEX),
            "cumulative basis": self.event(basis="cumulative"),
            "unresolved accounting": self.event(mark="unresolved"),
            "no model": self.event(model=""),
        }
        for name, event in cases.items():
            with self.subTest(name):
                code, report, _ = self.verify(self.page(event))
                self.assertEqual(code, 1)
                self.assertTrue(report["problems"])
        code, report, err = self.verify(self.page(self.event()), catalog=example_catalog())
        self.assertEqual((code, report), (1, None))
        self.assertIn("apply the change first", err)


if __name__ == "__main__":
    unittest.main()
