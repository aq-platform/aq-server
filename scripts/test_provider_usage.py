from argparse import Namespace
import importlib.util
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

spec = importlib.util.spec_from_file_location("usage", Path(__file__).with_name("refresh-provider-usage.py"))
usage = importlib.util.module_from_spec(spec)
spec.loader.exec_module(usage)


def settings(output, account, cache=None, account_id=None):
    return Namespace(output=output, cwd="/tmp", claude_sdk="sdk", claude="claude",
                     claude_account=account, codex_account="codex", claude_cache=cache,
                     claude_account_id=account_id)


class UsageTests(unittest.TestCase):
    def example(self):
        return {"status":"SUCCESS", "num_turns":0, "usage":{}, "command":{"name":"usage", "data":{"groups":[
            {"name":"Gemini Models", "buckets":[{"window":"weekly", "remaining_fraction":0.65, "reset_time":"1970-01-03T00:00:00Z"}]},
            {"name":"Claude and GPT models", "buckets":[{"window":"5h", "remaining_fraction":1, "reset_time":"1970-01-01T00:00:00Z"}]}]}}}

    def test_antigravity_reads_only_reported_percentages(self):
        response = self.example()
        result = usage.antigravity_pools(response, 5000)
        self.assertEqual(result["pools"], {"gemini":{"weekly":{"remaining_percent":65.0,"resets_at_ms":172800000}},
                         "claude_and_gpt":{"five_hour":{"remaining_percent":100,"resets_at_ms":None}}})
        bucket = response["command"]["data"]["groups"][0]["buckets"][0]
        for value in [-1, True, "1", None, float("nan"), 1.1]:
            bucket["remaining_fraction"] = value
            with self.assertRaises(ValueError):
                usage.antigravity_pools(response, 5000)
        bucket["remaining_fraction"] = 0
        self.assertEqual(usage.antigravity_pools(response, 5000)["pools"]["gemini"]["weekly"]["remaining_percent"], 0)
        response["command"]["data"]["groups"][0]["buckets"].append(bucket)
        with self.assertRaises(ValueError):
            usage.antigravity_pools(response, 5000)

    def test_antigravity_cli_refresh_publishes_both_pools_and_windows(self):
        response = self.example()
        groups = response["command"]["data"]["groups"]
        groups[0]["buckets"].append({"window":"5h", "remaining_fraction":0,
                                      "reset_time":"1970-01-01T00:01:05Z"})
        groups[1]["buckets"].append({"window":"weekly", "remaining_fraction":0.125,
                                      "reset_time":"1970-01-03T00:00:00Z"})
        with tempfile.TemporaryDirectory() as folder:
            executable = Path(folder) / "agy"
            executable.write_text("#!/usr/bin/env python3\nimport sys\n"
                                  "assert sys.argv[1:] == ['usage', '--json']\n"
                                  "print(" + repr(json.dumps(response)) + ")\n")
            executable.chmod(0o700)
            output = Path(folder) / "usage.json"
            config = settings(output, "claude")
            config.antigravity, config.antigravity_account = str(executable), "google-account"
            with patch.object(usage, "codex", side_effect=ValueError), patch.object(usage, "claude", side_effect=ValueError), patch.object(usage.time, "time", return_value=5):
                self.assertEqual(usage.refresh(config)["google"], "refreshed")
            row, = json.loads(output.read_text())["accounts"]
            self.assertEqual((row["provider"], row["account_ref"], row["observed_at_ms"]),
                             ("google", "google-account", 5000))
            self.assertEqual(row["pools"], {
                "gemini":{"weekly":{"remaining_percent":65,"resets_at_ms":172800000},
                          "five_hour":{"remaining_percent":0,"resets_at_ms":65000}},
                "claude_and_gpt":{"weekly":{"remaining_percent":12.5,"resets_at_ms":172800000},
                                  "five_hour":{"remaining_percent":100,"resets_at_ms":None}}})
            # An unavailable CLI retains the actual observation, never a fresh zero.
            executable.unlink()
            with patch.object(usage, "codex", side_effect=ValueError), patch.object(usage, "claude", side_effect=ValueError):
                self.assertEqual(usage.refresh(config)["google"], "retained stale reading")
            self.assertEqual(json.loads(output.read_text())["accounts"], [row])

    def test_antigravity_refuses_wrong_command_or_turn(self):
        for update in [{"status":"FAILURE"}, {"num_turns":1}, {"command":{"name":"login"}}]:
            with self.assertRaises(ValueError):
                usage.antigravity_pools(dict(self.example(), **update), 5000)

    def test_antigravity_snapshot_is_opt_in_and_drops_on_account_change(self):
        with tempfile.TemporaryDirectory() as folder:
            output = Path(folder) / "usage.json"
            config = settings(output, "claude")
            self.assertEqual(len(usage.usage_sources(config)), 2)
            config.antigravity, config.antigravity_account = "/bin/agy", "test"
            row = usage.antigravity_pools(self.example(), 5000)
            with patch.object(usage, "codex", side_effect=ValueError), patch.object(usage, "claude", side_effect=ValueError), patch.object(usage,"antigravity",side_effect=[row, ValueError, usage.WrongAccount]):
                self.assertEqual(usage.refresh(config)["google"],"refreshed")
                self.assertEqual(usage.refresh(config)["google"],"retained stale reading")
                self.assertEqual(json.loads(output.read_text())["accounts"],[dict(row,provider="google",account_ref="test")])
                self.assertEqual(usage.refresh(config)["google"],"account unverified")
                self.assertEqual(json.loads(output.read_text())["accounts"],[])

    def test_antigravity_guard_checks_both_sides_of_the_cli_call(self):
        resp = type("Result", (), {"stdout":json.dumps(self.example()).encode()})
        with patch.object(usage.subprocess,"run",side_effect=[None,resp,OSError]) as run:
            with self.assertRaises(usage.WrongAccount):
                usage.antigravity("/tmp","/bin/agy","/guard")
            self.assertEqual([c.args[0] for c in run.call_args_list],[["/guard"],["/bin/agy","usage","--json"],["/guard"]])

    def test_claude_usage_windows_do_not_claim_a_reset_count(self):
        result = type("Result", (), {"stdout": json.dumps({"rate_limits_available": True, "rate_limits": {
            "seven_day": {"utilization": 70, "resets_at": "2026-12-01T00:00:00Z"},
            "cedar_ember": {"grants": [{"resets_left": 5}]}}}).encode()})()
        with patch.object(usage.subprocess, "run", return_value=result):
            windows, resets = usage.claude("/tmp", "sdk", "claude")
        self.assertEqual(windows[0]["used_percent"], 70)
        self.assertEqual(resets, usage.reset_unknown())

    def test_codex_reset_count_and_details_are_independent(self):
        norm = usage.codex_resets
        self.assertEqual(norm({}), usage.reset_unknown())
        for count in [None, -1, True, 1.5, 1000001, "0"]:
            self.assertEqual(norm({"rateLimitResetCredits": {"availableCount": count}}), usage.reset_unknown())
        self.assertEqual(norm({"rateLimitResetCredits": {"availableCount": 0, "credits": []}}),
                         {"state": "known", "available_count": 0, "grants": []})
        self.assertIsNone(norm({"rateLimitResetCredits": {"availableCount": 7, "credits": None}})["grants"])
        value = norm({"rateLimitResetCredits": {"availableCount": 7, "credits": [
            {"id": "secret", "title": "Weekly reset", "expiresAt": 1800000000, "status": "available"},
            {"title": "bad", "expiresAt": -1}, {"title": "x" * 121}, None]}})
        self.assertEqual(value["available_count"], 7)
        self.assertEqual(value["grants"], [{"label": "Weekly reset", "remaining_count": None,
            "expires_at": "2027-01-15T08:00:00.000Z", "usable_now": None, "clears": []}])
        self.assertNotIn("secret", json.dumps(value))
        self.assertIsNone(norm({"rateLimitResetCredits": {"availableCount": 7, "credits": [{}]*101}})["grants"])

    def test_reset_details_exclude_spent_or_unknown_status_without_changing_count(self):
        result = usage.codex_resets({"rateLimitResetCredits": {
            "availableCount": 3,
            "credits": [
                {"title": "Available reset", "status": "available"},
                {"title": "Already spent reset", "status": "redeemed"},
                {"title": "Unqualified reset"},
            ],
        }})
        self.assertEqual(result["available_count"], 3)
        self.assertEqual([grant["label"] for grant in result["grants"]], ["Available reset"])

    def test_labels_match_server_utf8_bounds_and_control_validation(self):
        labels = ["週" * 40, "週" * 41, "bad\x7f", "bad\u0085", "bad\ud800", "Good reset"]
        result = usage.codex_resets({"rateLimitResetCredits": {"availableCount": 8,
            "credits": [{"title": label, "status": "available"} for label in labels]}})
        self.assertEqual(result["available_count"], 8)
        self.assertEqual([row["label"] for row in result["grants"]], [labels[0], labels[-1]])

    def test_successful_omission_clears_count_and_failure_retains_it(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "usage.json"
            windows = [usage.window("primary", "Weekly", 52, None)]
            known = {"state": "known", "available_count": 2, "grants": None}
            with patch.object(usage, "claude", side_effect=ValueError()), patch.object(usage, "codex", return_value=(windows, known)), patch.object(usage.time, "time", return_value=1700000000):
                usage.refresh(settings(path, "owner"))
            with patch.object(usage, "claude", side_effect=ValueError()), patch.object(usage, "codex", side_effect=ValueError()), patch.object(usage.time, "time", return_value=1700000050):
                usage.refresh(settings(path, "owner"))
            self.assertEqual(json.loads(path.read_text())["accounts"][0]["reset_credits"]["observed_at_ms"], 1700000000000)
            with patch.object(usage, "claude", side_effect=ValueError()), patch.object(usage, "codex", return_value=(windows, usage.reset_unknown())), patch.object(usage.time, "time", return_value=1700000060):
                usage.refresh(settings(path, "owner"))
            self.assertEqual(json.loads(path.read_text())["accounts"][0]["reset_credits"],
                             {"state": "unknown", "available_count": None, "grants": None, "observed_at_ms": 1700000060000})

    def test_cache_preserves_reset_observation_independently_and_account_binding(self):
        with tempfile.TemporaryDirectory() as directory:
            path, cache = Path(directory) / "usage.json", Path(directory) / "cache.json"
            reset = {"state": "known", "available_count": 1, "grants": None, "observed_at_ms": 1600000000000}
            old = {"provider": "anthropic", "account_ref": "owner", "observed_at_ms": 1600000000000, "windows": [], "reset_credits": reset}
            path.write_text(json.dumps({"accounts": [old]}))
            cache.write_text(json.dumps({"cachedUsageUtilization": {"accountUuid": "owner-id", "fetchedAtMs": 1700000000000, "utilization": {"seven_day": {"utilization": 20}}}}))
            with patch.object(usage, "claude", side_effect=ValueError()), patch.object(usage, "codex", side_effect=ValueError()), patch.object(usage.time, "time", return_value=1800000000):
                usage.refresh(settings(path, "owner", cache, "owner-id"))
                account = json.loads(path.read_text())["accounts"][0]
                self.assertEqual(account["observed_at_ms"], 1700000000000)
                self.assertEqual(account["reset_credits"], reset)
                usage.refresh(settings(path, "different", cache, "wrong-id"))
                self.assertEqual(json.loads(path.read_text())["accounts"], [])

    def test_failure_retains_original_time_and_never_claims_zero(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "usage.json"
            with patch.object(usage, "codex", return_value=([usage.window("primary", "Weekly", 52, 1800000000)], usage.reset_unknown())), patch.object(usage, "claude", side_effect=ValueError("unavailable")), patch.object(usage.time, "time", return_value=1700000000):
                self.assertEqual(usage.refresh(settings(path, "claude")), {"anthropic": "unavailable", "openai": "refreshed"})
            original = json.loads(path.read_text())
            with patch.object(usage, "codex", side_effect=ValueError("private error")), patch.object(usage, "claude", side_effect=ValueError("private error")):
                result = usage.refresh(settings(path, "claude"))
            self.assertEqual(json.loads(path.read_text()), original)
            self.assertEqual(result["openai"], "retained stale reading")
            self.assertNotIn("private error", path.read_text())

    def test_cli_quota_cache_keeps_timestamp_and_rejects_another_account(self):
        with tempfile.TemporaryDirectory() as directory:
            cache = Path(directory) / "claude.json"
            cache.write_text(json.dumps({"cachedUsageUtilization": {"accountUuid": "owner", "fetchedAtMs": 1700000000000, "utilization": {"seven_day": {"utilization": 94, "resets_at": "2026-11-11T22:00:00Z"}}}}))
            with patch.object(usage.time, "time", return_value=1800000000):
                self.assertEqual(usage.cached_claude(cache, "owner")[0], 1700000000000)
                self.assertEqual(usage.cached_claude(cache, "owner")[1][0]["used_percent"], 94)
                self.assertIsNone(usage.cached_claude(cache, "other"))
                self.assertIsNone(usage.cached_claude(cache, None))
            output = Path(directory) / "usage.json"
            with patch.object(usage, "claude", side_effect=ValueError()), patch.object(usage, "codex", return_value=([usage.window("primary", "Weekly", 52, None)], usage.reset_unknown())):
                status = usage.refresh(settings(output, "owner-claude", cache, "owner"))
                self.assertEqual(status["anthropic"], "retained stale reading")
                self.assertEqual(json.loads(output.read_text())["accounts"][0]["observed_at_ms"], 1700000000000)

    def test_invalid_percent_and_reset_are_rejected(self):
        for percent in [-1, 101, float("nan"), float("inf"), True, None]:
            with self.assertRaises(ValueError):
                usage.window("x", "Weekly", percent, None)
        self.assertEqual(usage.window("x", "Weekly", 0, "2026-11-10T00:00:00Z")["reset_at"], 1794268800)

    def test_codex_supported_rpc_selects_codex_bucket_and_actual_window(self):
        class Client:
            def __init__(self, command, cwd): self.command = command
            def request(self, method, params):
                if method == "initialize": return {}
                self.assert_method = method
                if method != "account/rateLimits/read": raise AssertionError(method)
                return {"rateLimits": {"primary": {"usedPercent": 99}}, "rateLimitsByLimitId": {"codex": {"primary": {"usedPercent": 52, "windowDurationMins": 10080, "resetsAt": 1800000000}}}}
            def send(self, method, params): pass
            def close(self): pass
        with patch.object(usage.catalog, "Rpc", Client):
            self.assertEqual(usage.codex("/tmp"), ([{"id": "primary", "label": "Weekly", "used_percent": 52, "reset_at": 1800000000}], usage.reset_unknown(), usage.credits_unknown()))

    def test_codex_prepaid_credits_are_read_separately_and_bound_to_the_workers_account(self):
        class Client:
            def __init__(self, command, cwd): self.methods = []
            def request(self, method, params):
                self.methods.append(method)
                if method == "initialize": return {}
                if method == "account/read": return {"account": {"type": "chatgpt", "email": "Owner@example.test"}}
                if method != "account/rateLimits/read": raise AssertionError(method)
                return {"rateLimits": {"primary": {"usedPercent": 100}, "credits": {"hasCredits": True, "unlimited": False, "balance": "12.50"}},
                        "rateLimitResetCredits": {"availableCount": 1, "credits": []}}
            def send(self, method, params): pass
            def close(self): pass
        with patch.object(usage.catalog, "Rpc", Client):
            windows, resets, credits = usage.codex("/tmp", "owner@example.test")
            self.assertEqual(windows[0]["used_percent"], 100)
            self.assertEqual(resets["available_count"], 1)
            self.assertEqual(credits, {"state": "known", "has_credits": True, "unlimited": False, "balance": "12.50"})
            with self.assertRaises(ValueError):
                usage.codex("/tmp", "someone-else@example.test")
        norm = lambda block: usage.codex_credits({"credits": block}, None)
        self.assertEqual(norm({"hasCredits": False, "unlimited": False, "balance": "0"})["balance"], "0")
        self.assertEqual(norm({"hasCredits": True, "unlimited": False, "balance": None})["state"], "known")
        for bad in [None, {}, {"hasCredits": "yes", "unlimited": False}, {"hasCredits": True, "unlimited": False, "balance": "-1"},
                    {"hasCredits": True, "unlimited": False, "balance": 12.5}, {"hasCredits": True, "unlimited": False, "balance": "1e9"}]:
            self.assertEqual(norm(bad), usage.credits_unknown(), bad)
        self.assertEqual(usage.codex_credits({}, {"credits": {"hasCredits": True, "unlimited": True}})["unlimited"], True)
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "usage.json"
            known = {"state": "known", "has_credits": True, "unlimited": False, "balance": "3"}
            reading = ([usage.window("primary", "Weekly", 100, None)], usage.reset_unknown(), known)
            with patch.object(usage, "claude", side_effect=ValueError()), patch.object(usage, "codex", return_value=reading), patch.object(usage.time, "time", return_value=1700000000):
                usage.refresh(settings(path, "owner"))
            with patch.object(usage, "claude", side_effect=ValueError()), patch.object(usage, "codex", side_effect=ValueError()), patch.object(usage.time, "time", return_value=1700000050):
                usage.refresh(settings(path, "owner"))
            account = json.loads(path.read_text())["accounts"][0]
            self.assertEqual(account["prepaid_credits"], dict(known, observed_at_ms=1700000000000))
            self.assertEqual(account["reset_credits"]["state"], "unknown")


if __name__ == "__main__": unittest.main()
