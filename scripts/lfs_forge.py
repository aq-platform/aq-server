#!/usr/bin/env python3
"""A disposable GitHub for the LFS publication scenario. Never a production tool.

One process serves one private repository:

* `https://github.com/<owner>/<name>.git`: smart HTTP through the official
  `git http-backend`, and the Git LFS batch API with signed object URLs. Every
  request needs the fixture's credential.
* `http://…:<api port>`: the REST and GraphQL subset AQ delivery reads and
  writes. Pull requests are computed from the bare repository on each request;
  a merge is a real two-parent merge commit made by Git.
* `http://…:<control port>`: the driver's faults and sanitized event log.

Main only moves through the merge endpoint or the driver: a push to it is
refused by the repository's own hook, as branch protection would. A merge needs
the exact head and the required check green on that head.
"""
import argparse
import base64
import hashlib
import hmac
import http.server
import json
import os
from pathlib import Path
import re
import secrets
import ssl
import subprocess
import threading
import time
from datetime import datetime, timedelta, timezone
from urllib.parse import parse_qs, unquote, urlsplit

OID = re.compile(r"[0-9a-f]{64}")
SHA = re.compile(r"[0-9a-f]{40}")
CHECK = "lfs-fixture"
ACTIONS_APP = 15368
MAX_BODY = 64 * 1024 * 1024
FAULTS = ("available", "upload-denied", "upload-interrupt", "missing", "corrupt", "push-reply-lost")
HOOK = """#!/bin/sh
# Protected main: only the merge endpoint (which bypasses receive-pack) moves it.
while read -r old new ref; do
    if [ "$ref" = refs/heads/main ]; then echo 'GH006: Protected branch update failed' >&2; exit 1; fi
done
"""


class Refused(Exception):
    def __init__(self, status, message):
        super().__init__(message)
        self.status, self.message = status, message


class Forge:
    def __init__(self, root, git, owner, name, token, host="github.com"):
        self.root, self.git = Path(root), git
        self.full_name, self.token, self.host = f"{owner}/{name}", token, host
        self.repo = self.root / owner / f"{name}.git"
        self.assets = self.root / "assets"
        self.assets.mkdir(parents=True, exist_ok=True)
        self.signing = secrets.token_bytes(32)
        self.lock = threading.RLock()
        self.pulls, self.events, self.checks = {}, [], {}
        self.mode = "available"
        if not self.repo.exists():
            self.run("init", "--quiet", "--bare", "--initial-branch=main", str(self.repo), cwd=self.root)
            for key, value in (("http.receivepack", "true"), ("core.logAllRefUpdates", "true"),
                               ("user.name", "LFS Forge Fixture"), ("user.email", "forge@invalid")):
                self.run("config", key, value)
            hook = self.repo / "hooks/pre-receive"
            hook.write_text(HOOK)
            hook.chmod(0o755)

    # Git ------------------------------------------------------------------

    def run(self, *args, check=True, cwd=None, **kwargs):
        done = subprocess.run([self.git, *args], cwd=cwd or self.repo, text=True, capture_output=True, timeout=60,
                              env={"PATH": os.defpath, "HOME": "/nonexistent", "GIT_CONFIG_NOSYSTEM": "1",
                                   "GIT_CONFIG_GLOBAL": os.devnull}, **kwargs)
        if check and done.returncode:
            raise Refused(500, f"git {args[0]} failed")
        return done

    def tip(self, branch):
        found = self.run("rev-parse", "--verify", "--quiet", f"refs/heads/{branch}^{{commit}}", check=False)
        return found.stdout.strip() if found.returncode == 0 else None

    def event(self, kind, **fields):
        with self.lock:
            self.events.append({"event": kind, **fields})

    # Pull requests ----------------------------------------------------------

    def merge_tree(self, base, head):
        """The merged tree, or None on a conflict."""
        done = self.run("merge-tree", "--write-tree", base, head, check=False)
        if done.returncode not in (0, 1):
            raise Refused(500, "git merge-tree failed")
        return done.stdout.split("\n", 1)[0] if done.returncode == 0 else None

    def pull(self, number):
        with self.lock:
            pull = self.pulls.get(number)
            if pull is None:
                raise Refused(404, "Not Found")
            if pull["state"] == "open":
                # A merged or closed pull request keeps the revisions it ended with.
                pull["head_sha"] = self.tip(pull["head"]) or pull["head_sha"]
                pull["base_sha"] = self.tip(pull["base"])
            mergeable = pull["state"] == "open" and self.merge_tree(pull["base_sha"], pull["head_sha"]) is not None
            blocked = mergeable and self.conclusion(pull["head_sha"]) != "success"
            repo = {"full_name": self.full_name, "private": True}
            return {
                "number": number, "node_id": f"PR_{number}", "title": pull["title"], "body": pull["body"],
                "html_url": f"https://{self.host}/{self.full_name}/pull/{number}", "draft": False,
                "state": pull["state"], "merged": pull["merge_sha"] is not None, "merged_at": pull["merged_at"],
                "merge_commit_sha": pull["merge_sha"], "mergeable": mergeable,
                "mergeable_state": "dirty" if not mergeable else "blocked" if blocked else "clean",
                "user": {"id": 1, "login": "aq[bot]"},
                "head": {"ref": pull["head"], "sha": pull["head_sha"], "repo": repo},
                "base": {"ref": pull["base"], "sha": pull["base_sha"], "repo": repo},
            }

    def open_pull(self, body):
        with self.lock:
            head, base = body["head"], body["base"]
            if not self.tip(head) or not self.tip(base):
                raise Refused(422, "Validation Failed: the branch does not exist")
            if any(p["state"] == "open" and (p["head"], p["base"]) == (head, base) for p in self.pulls.values()):
                raise Refused(422, "Validation Failed: a pull request already exists")
            number = len(self.pulls) + 1
            self.pulls[number] = {"head": head, "base": base, "title": body["title"], "body": body.get("body"),
                                  "state": "open", "merge_sha": None, "merged_at": None,
                                  "head_sha": self.tip(head), "base_sha": self.tip(base)}
            self.event("pull_request_opened", number=number, head=self.tip(head))
            return self.pull(number)

    def merge(self, number, body):
        with self.lock:
            pull = self.pull(number)
            head, base = pull["head"]["sha"], pull["base"]["sha"]
            if pull["state"] != "open":
                raise Refused(405, "Pull Request is not mergeable")
            if body.get("sha") != head:
                raise Refused(409, "Head branch was modified. Review and try the merge again.")
            if body.get("merge_method") != "merge":
                raise Refused(405, "Only merge commits are allowed")
            tree = self.merge_tree(base, head)
            if tree is None:
                raise Refused(405, "Pull Request is not mergeable")
            if self.conclusion(head) != "success":
                raise Refused(405, f'Required status check "{CHECK}" is expected.')
            commit = self.run("commit-tree", tree, "-p", base, "-p", head, "-m",
                              f"Merge pull request #{number}").stdout.strip()
            self.run("update-ref", "refs/heads/main", commit, base)
            self.pulls[number].update(state="closed", merge_sha=commit, merged_at=stamp())
            self.event("pull_request_merged", number=number, head=head, base=base, merge=commit)
            return {"merged": True, "sha": commit, "message": "Pull Request successfully merged"}

    def conclusion(self, sha):
        return self.checks.get(sha)

    # REST and GraphQL ---------------------------------------------------------

    def rest(self, method, path, query, body):
        if method == "POST" and re.fullmatch(r"/app/installations/\d+/access_tokens", path):
            return 201, {"token": self.token, "expires_at": stamp(hours=1)}
        if method == "POST" and path == "/graphql":
            return 200, {"data": self.graphql(body)}
        prefix = f"/repos/{self.full_name}"
        if path.lower() != prefix.lower() and not path.lower().startswith(prefix.lower() + "/"):
            raise Refused(404, "Not Found")
        rest = path[len(prefix):]
        for verb, pattern, handler in ROUTES:
            found = re.fullmatch(pattern, rest)
            if verb == method and found:
                return handler(self, query, body, *map(unquote, found.groups()))
        raise Refused(404, "Not Found")

    def list_pulls(self, query, _body):
        state, head, base = query.get("state", "open"), query.get("head"), query.get("base")
        found = [self.pull(n) for n in list(self.pulls)]
        return 200, page([p for p in found if (state == "all" or p["state"] == state)
                          and (not head or head.split(":", 1)[-1] == p["head"]["ref"])
                          and (not base or base == p["base"]["ref"])], query)

    def branch(self, _query, _body, name):
        tip = self.tip(name)
        if tip is None:
            raise Refused(404, "Branch not found")
        contexts = [CHECK] if name == "main" else []
        return 200, {"name": name, "protected": bool(contexts), "commit": {"sha": tip},
                     "protection": {"enabled": bool(contexts), "required_status_checks": {
                         "enforcement_level": "everyone" if contexts else "off", "contexts": contexts,
                         "checks": [{"context": c, "app_id": ACTIONS_APP} for c in contexts]}}}

    def rules(self, query, _body, name):
        rules = [{"type": "pull_request"}, {"type": "required_status_checks", "parameters": {
            "required_status_checks": [{"context": CHECK, "integration_id": ACTIONS_APP}]}}]
        return 200, page(rules if name == "main" else [], query)

    def check_runs(self, query, _body, sha):
        conclusion = self.conclusion(sha)
        runs = [{"id": int(sha[:8], 16), "name": CHECK, "head_sha": sha, "app": {"id": ACTIONS_APP},
                 "status": "completed" if conclusion else "in_progress", "conclusion": conclusion,
                 "html_url": f"https://{self.host}/{self.full_name}/runs/1"}]
        return 200, {"total_count": 1, "check_runs": page(runs, query)}

    def runs(self, query, _body):
        """The required check's workflow run on one head."""
        sha = query.get("head_sha", "")
        found = [{"id": int(sha[:8], 16), "head_sha": sha, "status": "completed", "conclusion": self.conclusion(sha)}
                 ] if self.conclusion(sha) else []
        return 200, {"total_count": len(found), "workflow_runs": page(found, query)}

    def rerun(self, _query, _body, number):
        # The rerun fails again: only the driver decides a head's result.
        self.event("checks_rerun", run=int(number))
        return 201, {}

    def matching_refs(self, _query, _body, name):
        out = self.run("for-each-ref", "--format=%(refname) %(objectname)", f"refs/heads/{name}*").stdout
        return 200, [{"ref": ref, "object": {"type": "commit", "sha": sha}}
                     for ref, sha in (line.split() for line in out.splitlines())]

    def delete_ref(self, _query, _body, name):
        tip = self.tip(name)
        if name == "main" or tip is None:
            raise Refused(422, "Reference does not exist")
        self.run("update-ref", "-d", f"refs/heads/{name}", tip)
        self.event("branch_deleted", branch=name, head=tip)
        return 204, None

    def compare(self, _query, _body, base, head):
        found = self.run("merge-base", base, head, check=False)
        if found.returncode:
            raise Refused(404, "Not Found")
        ahead, behind = (int(self.run("rev-list", "--count", f"{a}..{b}").stdout) for a, b in ((base, head), (head, base)))
        status = "identical" if not ahead and not behind else "ahead" if not behind else "behind" if not ahead else "diverged"
        return 200, {"status": status, "ahead_by": ahead, "behind_by": behind, "commits": [], "files": [],
                     "merge_base_commit": {"sha": found.stdout.strip()}}

    def contents(self, query, _body, path=""):
        revision = query.get("ref", "main")
        found = self.run("ls-tree", "--name-only", f"{revision}:{path}", check=False)
        if found.returncode:
            raise Refused(404, "Not Found")
        return 200, [{"name": name, "path": f"{path}/{name}".lstrip("/")} for name in found.stdout.splitlines()]

    def commit(self, _query, _body, sha):
        found = self.run("rev-list", "--parents", "-n", "1", sha, check=False)
        if found.returncode:
            raise Refused(404, "Not Found")
        return 200, {"sha": sha, "parents": [{"sha": parent} for parent in found.stdout.split()[1:]]}

    def commit_pulls(self, query, _body, sha):
        return 200, page([p for p in map(self.pull, list(self.pulls)) if sha in (p["head"]["sha"], p["merge_commit_sha"])],
                         query)

    def graphql(self, body):
        """Only the pull request look of the merge path; every other query is refused."""
        query, variables = body["query"], body["variables"]
        if "mutation" in query or "pullRequest(number:$number)" not in query:
            raise Refused(400, "the LFS forge fixture does not implement this query")
        pull = self.pull(variables["number"])
        return {"repository": {"pullRequest": {
            "id": pull["node_id"], "merged": pull["merged"], "isDraft": False, "isMergeQueueEnabled": False,
            "state": "MERGED" if pull["merged"] else pull["state"].upper(), "headRefOid": pull["head"]["sha"],
            "baseRefName": pull["base"]["ref"], "baseRefOid": pull["base"]["sha"], "mergeQueueEntry": None,
            "timelineItems": {"nodes": []}, "baseRef": {
                "name": pull["base"]["ref"], "prefix": "refs/heads/", "target": {"oid": self.tip(pull["base"]["ref"])},
                "repository": {"nameWithOwner": self.full_name}}}}}

    # Git LFS ------------------------------------------------------------------

    def signature(self, operation, oid, expiry):
        return hmac.new(self.signing, f"{operation}:{oid}:{expiry}".encode(), hashlib.sha256).hexdigest()

    def action(self, operation, oid):
        expiry = int(time.time()) + 300
        return {"href": f"https://{self.host}/objects/{oid}?op={operation}&expires={expiry}"
                        f"&signature={self.signature(operation, oid, expiry)}"}

    def signed(self, operation, oid, query):
        expiry = query.get("expires", "0")
        return (query.get("op") == operation and expiry.isdigit() and int(expiry) > time.time()
                and hmac.compare_digest(query.get("signature", ""), self.signature(operation, oid, expiry)))

    def batch(self, body):
        operation, objects = body.get("operation"), []
        for item in body.get("objects", []):
            oid, size = item.get("oid"), item.get("size")
            if operation not in ("download", "upload") or not OID.fullmatch(str(oid)) or not isinstance(size, int):
                raise Refused(422, "invalid Git LFS request")
            path, entry = self.assets / oid, {"oid": oid, "size": size, "authenticated": True}
            present = path.is_file() and path.stat().st_size == size
            if operation == "download" and (not present or self.mode == "missing"):
                entry["error"] = {"code": 404, "message": "object does not exist"}
            elif operation == "download" or not present:
                entry["actions"] = {operation: self.action(operation, oid)}
            self.event("lfs_batch", operation=operation, oid=oid, present=present)
            objects.append(entry)
        return {"transfer": "basic", "objects": objects}

    # Driver control -------------------------------------------------------------

    def control(self, path, body):
        with self.lock:
            if path == "/mode":
                if body["mode"] not in FAULTS:
                    raise Refused(400, "unknown fault")
                self.mode = body["mode"]
            elif path == "/check":
                if not SHA.fullmatch(body["sha"]) or body["conclusion"] not in ("success", "failure"):
                    raise Refused(400, "invalid check")
                self.checks[body["sha"]] = body["conclusion"]
            elif path == "/main":
                self.advance(body["path"], base64.b64decode(body["content"], validate=True), body["message"])
            elif path != "/":
                raise Refused(404, "Not Found")
            return {"mode": self.mode, "main": self.tip("main"), "pulls": [self.pull(n) for n in list(self.pulls)],
                    "events": self.events,
                    "assets": {p.name: p.stat().st_size for p in self.assets.iterdir() if OID.fullmatch(p.name)}}

    def advance(self, path, content, message):
        """Another contributor's commit on main. A Git LFS path stores its pointer, and its object."""
        old = self.tip("main")
        if self.run("check-attr", "--source", old, "filter", "--", path).stdout.strip().endswith(": lfs") if old else False:
            digest = hashlib.sha256(content).hexdigest()
            (self.assets / digest).write_bytes(content)
            content = f"version https://git-lfs.github.com/spec/v1\noid sha256:{digest}\nsize {len(content)}\n".encode()
        blob = subprocess.run([self.git, "hash-object", "-w", "--stdin"], cwd=self.repo, input=content,
                              capture_output=True, check=True, timeout=60).stdout.decode().strip()
        index = self.root / f".index-{secrets.token_hex(4)}"
        env = {"PATH": os.defpath, "GIT_INDEX_FILE": str(index), "GIT_DIR": str(self.repo)}
        try:
            for args in ([["read-tree", old]] if old else []) + [["update-index", "--add", "--cacheinfo", f"100644,{blob},{path}"]]:
                subprocess.run([self.git, *args], env=env, check=True, capture_output=True, timeout=60)
            tree = subprocess.run([self.git, "write-tree"], env=env, check=True, capture_output=True, text=True,
                                  timeout=60).stdout.strip()
        finally:
            index.unlink(missing_ok=True)
        commit = self.run("commit-tree", tree, *(["-p", old] if old else []), "-m", message).stdout.strip()
        self.run("update-ref", "refs/heads/main", commit, *([old] if old else []))
        self.event("main_advanced", path=path, head=commit)


ROUTES = [
    ("GET", r"", lambda f, q, b: (200, {"id": 7001, "full_name": f.full_name, "default_branch": "main", "private": True,
                                        "archived": False, "disabled": False})),
    ("GET", r"/pulls", Forge.list_pulls),
    ("POST", r"/pulls", lambda f, q, b: (201, f.open_pull(b))),
    ("GET", r"/pulls/(\d+)", lambda f, q, b, n: (200, f.pull(int(n)))),
    ("PUT", r"/pulls/(\d+)/merge", lambda f, q, b, n: (200, f.merge(int(n), b))),
    ("GET", r"/branches/(.+)", Forge.branch),
    ("GET", r"/rules/branches/(.+)", Forge.rules),
    ("GET", r"/commits/([0-9a-f]{40})/check-runs", Forge.check_runs),
    ("GET", r"/commits/([0-9a-f]{40})/status", lambda f, q, b, sha: (200, {"sha": sha, "state": "success", "statuses": []})),
    ("GET", r"/commits/([0-9a-f]{40})/pulls", Forge.commit_pulls),
    ("GET", r"/git/matching-refs/heads/(.+)", Forge.matching_refs),
    ("DELETE", r"/git/refs/heads/(.+)", Forge.delete_ref),
    ("GET", r"/git/commits/([0-9a-f]{40})", Forge.commit),
    ("GET", r"/compare/([0-9a-f]{40})\.\.\.([0-9a-f]{40})", Forge.compare),
    ("GET", r"/actions/runs", Forge.runs),
    ("POST", r"/actions/runs/(\d+)/rerun-failed-jobs", Forge.rerun),
    ("GET", r"/contents", Forge.contents),
    ("GET", r"/contents/(.+)", Forge.contents),
]


def page(items, query):
    size, number = int(query.get("per_page", 30)), int(query.get("page", 1))
    return items[(number - 1) * size:number * size]


def stamp(**ahead):
    return (datetime.now(timezone.utc) + timedelta(**ahead)).strftime("%Y-%m-%dT%H:%M:%SZ")


class Handler(http.server.BaseHTTPRequestHandler):
    forge = None

    def log_message(self, *args):
        pass

    def reply(self, status, content=b"", kind="application/json", headers=()):
        self.send_response(status)
        for key, value in (("Content-Type", kind), ("Content-Length", str(len(content))), *headers):
            self.send_header(key, value)
        self.end_headers()
        self.wfile.write(content)

    def body(self):
        if self.headers.get("Transfer-Encoding", "").lower() == "chunked":
            data = bytearray()
            while size := int(self.rfile.readline(64).split(b";", 1)[0], 16):
                if len(data) + size > MAX_BODY:
                    raise Refused(413, "too large")
                data += self.rfile.read(size)
                self.rfile.read(2)
            self.rfile.readline(1024)
            return bytes(data)
        size = int(self.headers.get("Content-Length") or 0)
        if not 0 <= size <= MAX_BODY:
            raise Refused(413, "too large")
        return self.rfile.read(size)

    def drop(self):
        """Close without an answer: the client cannot know what happened."""
        self.close_connection = True
        self.connection.close()

    def handle_method(self):
        try:
            self.serve()
        except Refused as refused:
            self.reply(refused.status, json.dumps({"message": refused.message}).encode())
        except (ValueError, KeyError, TypeError):
            self.reply(400, b'{"message":"invalid request"}')

    do_GET = do_POST = do_PUT = do_DELETE = do_PATCH = handle_method


class Api(Handler):
    def serve(self):
        url, raw = urlsplit(self.path), self.body()
        credential = self.headers.get("Authorization", "")
        # The App's own signed request mints the installation token used for everything else.
        minting = url.path.startswith("/app/installations/")
        if not (credential.startswith("Bearer ") if minting else self.forge.token in credential.split()):
            raise Refused(401, "Bad credentials")
        query = {key: value[-1] for key, value in parse_qs(url.query).items()}
        status, answer = self.forge.rest(self.command, url.path.rstrip("/"), query, json.loads(raw) if raw else {})
        self.reply(status, b"" if answer is None else json.dumps(answer).encode())


class Control(Handler):
    def serve(self):
        raw = self.body()
        self.reply(200, json.dumps(self.forge.control(self.path, json.loads(raw) if raw else {})).encode())


class Web(Handler):
    def serve(self):
        forge, url = self.forge, urlsplit(self.path)
        query = {key: value[-1] for key, value in parse_qs(url.query).items()}
        if url.path.startswith("/objects/"):
            return self.object(url.path.removeprefix("/objects/"), query)
        expected = "Basic " + base64.b64encode(f"x-access-token:{forge.token}".encode()).decode()
        if not hmac.compare_digest(self.headers.get("Authorization", ""), expected):
            forge.event("git_credential_refused")
            return self.reply(401, headers=(("WWW-Authenticate", 'Basic realm="GitHub"'),))
        raw = self.body()
        prefix = f"/{forge.full_name}.git"
        if url.path == prefix + "/info/lfs/objects/batch":
            return self.reply(200, json.dumps(forge.batch(json.loads(raw))).encode(), "application/vnd.git-lfs+json")
        if not url.path.startswith(prefix + "/") or "/info/lfs/" in url.path:
            raise Refused(404, "Not Found")
        self.git(url, raw)

    def object(self, oid, query):
        forge = self.forge
        operation = {"GET": "download", "PUT": "upload"}.get(self.command)
        # The repository credential must never reach the object store.
        if self.headers.get("Authorization") or not OID.fullmatch(oid) or not forge.signed(operation, oid, query):
            forge.event("lfs_action_refused", oid=oid)
            raise Refused(403, "Forbidden")
        path = forge.assets / oid
        if operation == "download":
            if not path.is_file():
                raise Refused(404, "Not Found")
            content = path.read_bytes()
            forge.event("lfs_download", oid=oid, corrupt=forge.mode == "corrupt", client=self.client_address[0])
            return self.reply(200, bytes(len(content)) if forge.mode == "corrupt" else content, "application/octet-stream")
        if forge.mode == "upload-interrupt":
            self.rfile.read(min(4096, int(self.headers.get("Content-Length") or 0)))
            forge.event("lfs_upload_interrupted", oid=oid)
            return self.drop()
        content = self.body()
        if forge.mode == "upload-denied":
            forge.event("lfs_upload_denied", oid=oid)
            raise Refused(403, "Forbidden")
        if hashlib.sha256(content).hexdigest() != oid:
            raise Refused(422, "object bytes differ from their identity")
        partial = path.with_name(f".{oid}-{secrets.token_hex(4)}")
        partial.write_bytes(content)
        partial.replace(path)
        forge.event("lfs_upload", oid=oid, size=len(content))
        self.reply(200)

    def git(self, url, raw):
        forge = self.forge
        env = {"PATH": os.defpath, "HOME": "/nonexistent", "GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": os.devnull,
               "GIT_PROJECT_ROOT": str(forge.root), "GIT_HTTP_EXPORT_ALL": "1", "PATH_INFO": url.path,
               "QUERY_STRING": url.query, "REQUEST_METHOD": self.command, "REMOTE_USER": "fixture",
               "REMOTE_ADDR": "127.0.0.1", "CONTENT_TYPE": self.headers.get("Content-Type", ""),
               "CONTENT_LENGTH": str(len(raw)), "HTTP_CONTENT_ENCODING": self.headers.get("Content-Encoding", ""),
               "GIT_PROTOCOL": self.headers.get("Git-Protocol", "")}
        push = url.path.endswith("/git-receive-pack")
        before = self.refs() if push else None
        with forge.lock:
            done = subprocess.run([forge.git, "http-backend"], input=raw, stdout=subprocess.PIPE,
                                  stderr=subprocess.DEVNULL, env=env, timeout=300, check=True)
            changed = {ref: sha for ref, sha in self.refs().items() if before.get(ref) != sha} if push else {}
            for ref, sha in changed.items():
                forge.event("branch_pushed", ref=ref, head=sha)
            if changed and forge.mode == "push-reply-lost":
                # Applied, then silence. One push only: the retry must be able to observe it.
                forge.mode = "available"
                forge.event("push_reply_lost", refs=sorted(changed))
                return self.drop()
        head, content = done.stdout.split(b"\r\n\r\n", 1)
        fields = dict(line.decode().split(": ", 1) for line in head.split(b"\r\n"))
        status = int(fields.pop("Status", "200").split()[0])
        kind = fields.pop("Content-Type", "application/octet-stream")
        self.reply(status, content, kind, tuple(fields.items()))

    def refs(self):
        out = self.forge.run("for-each-ref", "--format=%(refname) %(objectname)").stdout
        return dict(line.split() for line in out.splitlines())


def server(kind, forge, address, tls=None):
    found = http.server.ThreadingHTTPServer(address, type(kind.__name__, (kind,), {"forge": forge}))
    found.daemon_threads = True
    if tls:
        context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        context.load_cert_chain(*tls)
        found.socket = context.wrap_socket(found.socket, server_side=True)
    threading.Thread(target=found.serve_forever, daemon=True).start()
    return found


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    for name in ("root", "git", "repository", "token-file", "certificate", "key"):
        parser.add_argument("--" + name, required=True)
    parser.add_argument("--listen", default="0.0.0.0")
    parser.add_argument("--ports", default="8443,8080,8099", help="HTTPS, API and control ports")
    args = parser.parse_args()
    owner, name = args.repository.split("/")
    forge = Forge(args.root, args.git, owner, name, Path(args.token_file).read_text().strip())
    web, api, control = map(int, args.ports.split(","))
    server(Web, forge, (args.listen, web), (args.certificate, args.key))
    server(Api, forge, (args.listen, api))
    server(Control, forge, (args.listen, control))
    threading.Event().wait()


if __name__ == "__main__":
    main()
