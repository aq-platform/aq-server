#!/usr/bin/env python3
"""Tests of the disposable fake forge (scripts/handoff_forge.py) with real git over TLS.

Each test runs the forge's three listeners in this process on loopback ports,
with a CA generated for the run, and drives git smart HTTP and the REST,
GraphQL and control APIs the way central aq-git, the server and the
two-worker recovery driver use them.
"""
import base64
import json
from pathlib import Path
import shutil
import ssl
import subprocess
import sys
import tempfile
import unittest
from types import SimpleNamespace
import urllib.error
import urllib.request

sys.path.insert(0, str(Path(__file__).resolve().parent))
import handoff_forge as forge_module  # noqa: E402
import handoff_publication as hp  # noqa: E402

OWNER, NAME = "aq-fixture", "handoff"


@unittest.skipUnless(shutil.which("git") and shutil.which("openssl"), "needs git and openssl")
class ForgeTest(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(self.enterContext(tempfile.TemporaryDirectory()))
        certs = forge_module.make_certificates(self.tmp / "certs")
        self.ca = certs["ca"]
        self.forge = forge_module.Forge(self.tmp / "state", api_base="http://127.0.0.1/api/v3", login=OWNER)
        context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        context.load_cert_chain(certs["cert"], certs["key"])
        self.servers = [forge_module.serve(self.forge, forge_module.GitHandler, "127.0.0.1:0", context),
                        forge_module.serve(self.forge, forge_module.ApiHandler, "127.0.0.1:0"),
                        forge_module.serve(self.forge, forge_module.ControlHandler, "127.0.0.1:0")]
        for server in self.servers:
            self.addCleanup(server.server_close)
            self.addCleanup(server.shutdown)
        git, api, control = (s.server_address[1] for s in self.servers)
        self.remote = f"https://localhost:{git}/{OWNER}/{NAME}.git"
        self.api = f"http://127.0.0.1:{api}/api/v3"
        self.graphql = f"http://127.0.0.1:{api}/api/graphql"
        self.control = f"http://127.0.0.1:{control}"
        self.base = self.call(self.control + "/seed", {"owner": OWNER, "name": NAME,
                                                       "files": {"README.md": "base\n"}, "message": "Base"})["commit"]

    def call(self, url, body=None, method=None, expect=200):
        data = None if body is None else json.dumps(body).encode()
        request = urllib.request.Request(url, data=data, method=method or ("POST" if data else "GET"),
                                         headers={"Content-Type": "application/json"})
        try:
            with urllib.request.urlopen(request, timeout=30) as response:
                status, raw = response.status, response.read()
        except urllib.error.HTTPError as error:
            status, raw = error.code, error.read()
        self.assertEqual(status, expect, raw[:300])
        return json.loads(raw) if raw else None

    def grant(self):
        repo_id = self.call(f"{self.api}/repos/{OWNER}/{NAME}")["id"]
        answer = self.call(f"{self.api}/app/installations/4242/access_tokens",
                           {"repository_ids": [repo_id], "permissions": {"contents": "write", "workflows": "write"}},
                           expect=201)
        self.assertEqual(answer["repositories"], [{"id": repo_id, "full_name": f"{OWNER}/{NAME}"}])
        self.assertEqual(answer["permissions"], {"contents": "write", "workflows": "write"})
        return answer["token"]

    def git(self, *args, cwd=None, token=None, check=True):
        header = []
        if token:
            basic = base64.b64encode(f"x-access-token:{token}".encode()).decode()
            header = ["-c", f"http.extraHeader=Authorization: Basic {basic}"]
        result = subprocess.run(["git", "-c", f"http.sslCAInfo={self.ca}", "-c", "credential.helper=",
                                 "-c", "user.name=t", "-c", "user.email=t@invalid", *header, *args],
                                cwd=cwd, capture_output=True, text=True,
                                env={"PATH": "/usr/bin:/bin:/usr/local/bin", "GIT_TERMINAL_PROMPT": "0",
                                     "HOME": str(self.tmp)})
        if check:
            self.assertEqual(result.returncode, 0, result.stderr)
        return result

    def clone_and_commit(self, token, files):
        work = Path(tempfile.mkdtemp(dir=self.tmp))
        self.git("clone", "-q", self.remote, str(work / "w"), token=token)
        for name, text in files.items():
            (work / "w" / name).write_text(text)
        self.git("add", "-A", cwd=work / "w")
        self.git("commit", "-q", "-m", "Result", cwd=work / "w")
        return work / "w", self.git("rev-parse", "HEAD", cwd=work / "w").stdout.strip()

    def refs(self):
        return self.call(f"{self.control}/repos/{OWNER}/{NAME}/refs")

    def test_git_requires_an_issued_token(self):
        result = self.git("ls-remote", self.remote, check=False)
        self.assertNotEqual(result.returncode, 0)
        result = self.git("ls-remote", self.remote, token="not-issued", check=False)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(self.base, self.git("ls-remote", self.remote, token=self.grant()).stdout)

    def test_publish_open_merge_and_delete(self):
        token = self.grant()
        work, head = self.clone_and_commit(token, {"result.txt": "done\n"})
        self.git("push", "-q", "origin", "HEAD:refs/heads/aq/task", cwd=work, token=token)
        matching = self.call(f"{self.api}/repos/{OWNER}/{NAME}/git/matching-refs/heads/aq/task")
        self.assertEqual(matching, [{"ref": "refs/heads/aq/task", "node_id": "REF_fixture",
                                     "object": {"type": "commit", "sha": head}}])
        compare = self.call(f"{self.api}/repos/{OWNER}/{NAME}/compare/{self.base}...{head}?per_page=100&page=1")
        self.assertEqual((compare["ahead_by"], compare["behind_by"], compare["merge_base_commit"]["sha"]),
                         (1, 0, self.base))
        self.assertEqual(compare["commits"], [{"sha": head, "parents": [{"sha": self.base}]}])
        listed = f"{self.api}/repos/{OWNER}/{NAME}/pulls?state=all&head={OWNER}:aq/task&base=main"
        self.assertEqual(self.call(listed), [])
        pull = self.call(f"{self.api}/repos/{OWNER}/{NAME}/pulls",
                         {"title": "Task", "head": "aq/task", "base": "main", "body": "b"}, expect=201)
        self.assertEqual((pull["state"], pull["head"]["sha"], pull["base"]["sha"], pull["mergeable_state"]),
                         ("open", head, self.base, "clean"))
        self.call(f"{self.api}/repos/{OWNER}/{NAME}/pulls", {"title": "Again", "head": "aq/task", "base": "main"},
                  expect=422)
        self.assertEqual([p["number"] for p in self.call(listed)], [pull["number"]])
        look = self.call(self.graphql, {"query": "query{repository{pullRequest{id}}}",
                                        "variables": {"owner": OWNER, "name": NAME, "number": pull["number"]}})
        node = look["data"]["repository"]["pullRequest"]
        self.assertEqual((node["state"], node["headRefOid"], node["isMergeQueueEnabled"], node["mergeQueueEntry"]),
                         ("OPEN", head, False, None))
        self.assertEqual(self.call(f"{self.api}/repos/{OWNER}/{NAME}/commits/{head}/check-runs"),
                         {"total_count": 0, "check_runs": []})
        self.assertEqual(self.call(f"{self.api}/repos/{OWNER}/{NAME}/contents/crates/aq-server/migrations?ref={head}",
                                   expect=404)["message"], "Not Found")
        self.assertEqual([e["name"] for e in self.call(f"{self.api}/repos/{OWNER}/{NAME}/contents?ref={head}")],
                         ["README.md", "result.txt"])
        url = f"{self.api}/repos/{OWNER}/{NAME}/pulls/{pull['number']}/merge"
        self.call(url, {"merge_method": "merge", "sha": "0" * 40}, method="PUT", expect=409)
        merged = self.call(url, {"merge_method": "merge", "sha": head}, method="PUT")
        self.assertTrue(merged["merged"])
        main = self.refs()["refs/heads/main"]
        self.assertEqual(main, merged["sha"])
        parents = self.forge.git(OWNER, NAME, "rev-list", "--parents", "-n", "1", main).split()[1:]
        self.assertEqual(parents, [self.base, head])
        after = self.call(f"{self.api}/repos/{OWNER}/{NAME}/pulls/{pull['number']}")
        self.assertEqual((after["state"], after["merged"], after["merge_commit_sha"]), ("closed", True, main))
        self.git("push", "-q", self.remote, f"--force-with-lease=refs/heads/aq/task:{head}", ":refs/heads/aq/task",
                 cwd=work, token=token)
        self.assertNotIn("refs/heads/aq/task", self.refs())

    def test_offline_upstream_lands_nothing_until_restored(self):
        token = self.grant()
        work, head = self.clone_and_commit(token, {"result.txt": "done\n"})
        self.call(self.control + "/mode", {"mode": "offline"})
        # Delivery must be able to read the existing refs before attempting its push.
        self.git("fetch", "-q", "origin", cwd=work, token=token)
        result = self.git("push", "-q", "origin", "HEAD:refs/heads/aq/task", cwd=work, token=token, check=False)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("remote rejected", str(result.stderr))
        self.assertNotIn("refs/heads/aq/task", self.refs())
        self.assertEqual(self.call(f"{self.api}/repos/{OWNER}/{NAME}/git/matching-refs/heads/aq/task"), [])
        self.call(self.control + "/mode", {"mode": "online"})
        self.git("push", "-q", "origin", "HEAD:refs/heads/aq/task", cwd=work, token=token)
        self.assertEqual(self.refs()["refs/heads/aq/task"], head)

    def test_offline_once_drops_one_push(self):
        token = self.grant()
        work, head = self.clone_and_commit(token, {"result.txt": "done\n"})
        self.call(self.control + "/mode", {"mode": "offline", "once": True})
        self.assertNotEqual(self.git("push", "-q", "origin", "HEAD:refs/heads/aq/task", cwd=work, token=token,
                                     check=False).returncode, 0)
        self.assertEqual(self.call(self.control + "/")["mode"], "online")
        self.git("push", "-q", "origin", "HEAD:refs/heads/aq/task", cwd=work, token=token)
        self.assertEqual(self.refs()["refs/heads/aq/task"], head)

    def test_lost_reply_lands_the_push_and_fails_the_client(self):
        token = self.grant()
        work, head = self.clone_and_commit(token, {"result.txt": "done\n"})
        self.call(self.control + "/mode", {"mode": "lost_reply", "once": True})
        # A fetch in lost_reply mode is served: only the push loses its reply.
        self.git("fetch", "-q", "origin", cwd=work, token=token)
        result = self.git("push", "-q", "origin", "HEAD:refs/heads/aq/task", cwd=work, token=token, check=False)
        self.assertNotEqual(result.returncode, 0, "the pusher must see a failure")
        self.assertEqual(self.refs()["refs/heads/aq/task"], head, "the push landed")
        self.assertEqual(self.call(self.control + "/")["mode"], "online", "once returns to online")
        events = self.call(self.control + "/events")["events"]
        pushes = [e for e in events if e["event"] == "push"]
        self.assertEqual([p["mode"] for p in pushes], ["lost_reply"])
        self.assertEqual(pushes[0]["refs"]["refs/heads/aq/task"], head)

    def test_unknown_endpoint_is_recorded(self):
        self.call(f"{self.api}/repos/{OWNER}/{NAME}/hooks", expect=404)
        events = self.call(self.control + "/events")["events"]
        self.assertTrue(any(e["event"] == "api" and e["path"].endswith("/hooks") and not e["handled"] for e in events))

    def test_installation_token_by_repository_name(self):
        answer = self.call(f"{self.api}/app/installations/4242/access_tokens", {"repositories": [NAME]}, expect=201)
        self.assertTrue(answer["token"] and answer["expires_at"].endswith("Z"))
        self.assertIn(self.base, self.git("ls-remote", self.remote, token=answer["token"]).stdout)
        self.call(f"{self.api}/app/installations/4242/access_tokens", {"repository_ids": [999]}, expect=422)


class PublicationConfigTest(unittest.TestCase):
    """The stack wiring scripts/handoff_publication.py generates for the fake forge."""

    def test_vault_tables_parse_on_the_dev_template(self):
        import tomllib
        template = (Path(__file__).resolve().parents[1] / "vault.example/config.toml").read_text()
        publication = hp.Publication(backend=None)
        text = publication.vault(template)
        self.assertEqual(publication.vault(text), text, "appended once")
        config = tomllib.loads(text)
        self.assertEqual(config["onboarding"]["github_api_url"], config["delivery"]["github"]["api_base"])
        self.assertEqual(config["onboarding"]["github_app_token_dir"], hp.GRANTS)
        self.assertNotIn("credential_profiles", config["onboarding"], "aq-github-app must not be shadowed")
        self.assertEqual(config["delivery"]["git_http_socket"], "/run/aq-git/git-http.sock")
        self.assertEqual(config["delivery"]["github"]["installations"],
                         [{"owner": hp.FORGE_OWNER, "installation_id": hp.FORGE_INSTALLATION}])
        self.assertNotIn("project_allowlist", config["delivery"], "the dashboard registration enrolls the project")

    def test_forge_tables_survive_vault_regeneration(self):
        """Every prepare() regenerates the vault, then the backend appends the forge's tables; the
        settlement copy (config.toml plus [playbooks]) must keep config.toml as its prefix."""
        import os
        import tomllib
        from unittest.mock import patch
        import handoff_stack as stack
        with tempfile.TemporaryDirectory() as directory, patch.dict(os.environ, {
                "AQ_DEV_STATE_DIR": f"{directory}/state", "AQ_SECRETS_DIR": f"{directory}/secrets"}):
            backend = stack.ImageBackend({}, publication=True)
            backend.base = backend.work = Path(directory)
            os.environ["AQ_DEV_REPLACE_OPERATOR_SECTION"] = backend.stack_env()["AQ_DEV_REPLACE_OPERATOR_SECTION"]
            vault = Path(backend.dev.prepare()["AQ_VAULT_DIR"])
            config = (vault / "config.toml").read_text()
            (vault / "playbooks.toml").write_text(config + "\n[playbooks]\nenabled = true\n")
            for _ in range(3):
                backend.dev.prepare()
            config, playbooks = ((vault / n).read_text() for n in ("config.toml", "playbooks.toml"))
            self.assertTrue(playbooks.startswith(config))
            self.assertEqual((config.count("[delivery.github]"), playbooks.count("[delivery.github]")), (1, 1))
            self.assertIn("playbooks", tomllib.loads(playbooks))
            self.assertEqual(tomllib.loads(config)["delivery"]["github"]["api_base"], hp.FORGE_API)

    def test_publication_checkout_is_private_to_the_worker_and_survives_restart(self):
        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp)
            node = SimpleNamespace(config_dir=home, home=home)
            path = home / "native.json"
            path.write_text(json.dumps({"executor": {"settings": {"host": {"docker_local": {}}}}}))
            hp.enable_checkout(node, Path("/runtime"))
            first = json.loads(path.read_text())
            self.assertEqual(first["node_git"]["repositories"], str(home / "repositories"))
            self.assertEqual(first["node_git"]["git"], "/runtime/git-runtime/bin/git")
            self.assertTrue(Path(first["git_root"]).is_dir())
            mapping = first["executor"]["settings"]["host"]["docker_local"]["workspace_bind_paths"]
            self.assertEqual(mapping, {"worker_root": tmp, "daemon_root": tmp})
            hp.enable_checkout(node, Path("/runtime"))
            self.assertEqual(json.loads(path.read_text()), first)

    def test_publication_selects_host_catalogue_instead_of_inspection(self):
        config = '[playbooks]\nprofile = "human_review_v2"\n[[playbooks.deployments]]\nbinding = "inspect"\n'
        updated = hp.delivery_catalogue(config)
        self.assertIn('profile = "host_v10"', updated)
        self.assertIn('installation_routing = true', updated)
        self.assertNotIn('binding = "inspect"', updated)
        with self.assertRaises(hp.hs.ScenarioError):
            hp.delivery_catalogue(updated)

    def test_credential_map_names_the_app_profile(self):
        self.assertEqual(json.loads(hp.credential_profiles()),
                         {"aq-github-app": {"kind": "github_app", "token_dir": hp.GRANTS}})

    def test_overlay_aliases_github_and_shares_the_grants(self):
        text = hp.overlay("server:candidate", Path("/w/forge"), Path("/src/scripts/handoff_forge.py"))
        self.assertIn("healthcheck:\n      test: [CMD, python3, -c,", text)
        self.assertIn("http://127.0.0.1:8099/", text)
        self.assertIn("aliases: [github.com]", text)
        self.assertIn(f"/w/forge/ca-bundle.crt:{hp.CA_BUNDLE}:ro", text)
        self.assertIn(f"forge_grants:{hp.GRANTS}:ro", text)
        self.assertIn(f"forge_grants:{hp.GRANTS}\n", text)
        self.assertIn(f"/w/forge/app.pem:{hp.APP_KEY}:ro", text)
        self.assertIn("--api-base http://forge:8080/api/v3", text)

    def test_derived_ids_are_version_4(self):
        operation = "6b1f6f0e-5d0c-4c1e-9a43-7d2f0b1c8a11"
        ids = {hp.derived(operation, purpose) for purpose in ("project", "repository", "workspace")}
        self.assertEqual(len(ids), 3)
        for value in ids:
            self.assertEqual(value[14], "4")
            self.assertIn(value[19], "89ab")
        self.assertEqual(hp.derived(operation, "project"), hp.derived(operation, "project"))

    @unittest.skipUnless(shutil.which("openssl"), "needs openssl")
    def test_prepared_files(self):
        with tempfile.TemporaryDirectory() as directory:
            system = Path(directory) / "system.crt"
            system.write_text("-----BEGIN CERTIFICATE-----\nsystem\n-----END CERTIFICATE-----")
            hp.prepare_files(Path(directory) / "forge", system_bundle=system)
            bundle = (Path(directory) / "forge/ca-bundle.crt").read_text()
            self.assertTrue(bundle.startswith(system.read_text() + "\n"))
            self.assertTrue(bundle.endswith((Path(directory) / "forge/certs/ca.pem").read_text()))
            self.assertIn("PRIVATE KEY", (Path(directory) / "forge/app.pem").read_text())
            self.assertFalse((Path(directory) / "forge/certs/ca.key").exists(), "the CA key is not kept")

    def test_landed_pushes_and_operations(self):
        ref = "refs/heads/aq/t"
        events = [{"event": "push", "repository": f"{hp.FORGE_OWNER}/r", "mode": "lost_reply", "refs": {ref: "a" * 40}},
                  {"event": "push", "repository": f"{hp.FORGE_OWNER}/r", "mode": "online", "refs": {ref: "a" * 40}},
                  {"event": "push", "repository": f"{hp.FORGE_OWNER}/other", "mode": "online", "refs": {ref: "b" * 40}}]
        self.assertEqual([p["mode"] for p in hp.landed_pushes(events, "r", ref)], ["lost_reply"])
        operation = "6b1f6f0e-5d0c-4c1e-9a43-7d2f0b1c8a11"
        self.assertEqual(hp.publication_operations({"operations": [{"publication_operation_id": operation},
                                                                   {"operation_id": operation}]}), [operation])


if __name__ == "__main__":
    unittest.main()
