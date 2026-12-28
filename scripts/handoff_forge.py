#!/usr/bin/env python3
"""Disposable fake GitHub ("forge") for the two-worker recovery test (Git workspaces X7d).

The production publication path pushes the result to `refs/heads/aq/<task>` on
`https://github.com/<owner>/<name>.git` through central aq-git, then opens,
reads and merges a pull request through the GitHub REST and GraphQL APIs. This
process stands in for github.com inside one disposable stack and nowhere else:

- git smart HTTP over TLS (`--git-listen`, the stack gives this container the
  network alias `github.com` and central aq-git trusts the run's own test CA).
  Every request needs Basic credentials whose password is an installation token
  this forge issued; `git http-backend` serves the bare repositories.
- the REST and GraphQL API on plain HTTP (`--api-listen`), at an Enterprise
  style base (`http://<host>/api/v3`, GraphQL at `/api/graphql`) that the server
  accepts as `delivery.github.api_base`. Only the endpoints the publication path
  calls are implemented; anything else answers 404 and is recorded, so a run
  that needs more names it.
- a control API (`--control-listen`, the driver only) that seeds repositories,
  reads branches and events, and sets the git transport mode:
    online       serve git normally
    offline      pushes are unavailable: receive-pack refuses task ref updates
                 so the client can prove that nothing landed
    lost_reply   a push (POST git-receive-pack) runs to completion, so the ref
                 update lands, then the connection is closed before any reply:
                 the pusher sees a transport failure
  `once: true` returns to `online` after the first push the mode affected.

The modes are properties of this disposable upstream, observed by the product
only through its ordinary Git transport. Nothing here touches the server.
"""
import argparse
import base64
from datetime import datetime, timedelta, timezone
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import re
import secrets
import socket
import ssl
import subprocess
import sys
import tempfile
import threading
from urllib.parse import parse_qs, unquote, urlsplit

MODES = ("online", "offline", "lost_reply")
NAME = re.compile(r"^[A-Za-z0-9_.-]{1,100}$")
SHA = re.compile(r"^[0-9a-f]{40}$")
IDENTITY = {"GIT_AUTHOR_NAME": "AQ Forge Fixture", "GIT_AUTHOR_EMAIL": "forge@invalid",
            "GIT_COMMITTER_NAME": "AQ Forge Fixture", "GIT_COMMITTER_EMAIL": "forge@invalid"}
TOKEN_TTL = timedelta(hours=1)
# GitHub permissions a central Git grant may hold (aq-delivery central_git.rs).
GRANT_PERMISSIONS = {"contents": "write", "workflows": "write"}


def utc(offset=timedelta()):
    return (datetime.now(timezone.utc) + offset).replace(microsecond=0).isoformat().replace("+00:00", "Z")


class Forge:
    """State shared by the three listeners. One lock orders every mutation."""

    def __init__(self, root, *, git_host="github.com", api_base="http://forge:8080/api/v3", login="aq-fixture"):
        self.root = Path(root)
        self.repos = self.root / "repos"
        self.repos.mkdir(parents=True, exist_ok=True)
        self.git_host = git_host
        self.api_base = api_base.rstrip("/")
        self.login = login
        self.lock = threading.RLock()
        self.mode = "online"
        self.once = False
        self.tokens = {}
        self.ids = {}
        self.pulls = {}
        self.events = []
        self.installation_id = 4242

    # Repositories ---------------------------------------------------------

    def path(self, owner, name):
        if not (NAME.match(owner) and NAME.match(name)) or name.endswith(".git") or ".." in owner + name:
            raise KeyError(f"{owner}/{name}")
        return self.repos / owner / (name + ".git")

    def git(self, owner, name, *args, input=None, env=None, check=True):
        result = subprocess.run(["git", "--git-dir", str(self.path(owner, name)), *args], input=input,
                                capture_output=True, text=True, env={**os.environ, **IDENTITY, **(env or {})})
        if check and result.returncode:
            raise RuntimeError(f"git {' '.join(args[:2])}: {result.stderr.strip()[:400]}")
        return result.stdout.strip()

    def repo_id(self, owner, name):
        with self.lock:
            return self.ids.setdefault(f"{owner}/{name}".lower(), 100000 + len(self.ids) + 1)

    def exists(self, owner, name):
        try:
            return self.path(owner, name).is_dir()
        except KeyError:
            return False

    def seed(self, owner, name, files, message, branch="main"):
        """Replace `branch` with one commit whose tree is exactly `files`, on top of the current head."""
        with self.lock:
            path = self.path(owner, name)
            if not path.is_dir():
                path.parent.mkdir(parents=True, exist_ok=True)
                subprocess.run(["git", "init", "-q", "--bare", "--initial-branch=main", str(path)], check=True)
            self.repo_id(owner, name)
            with tempfile.TemporaryDirectory() as work:
                index = {"GIT_INDEX_FILE": str(Path(work) / "index")}
                for file, text in sorted(files.items()):
                    blob = self.git(owner, name, "hash-object", "-w", "--stdin", input=text)
                    self.git(owner, name, "update-index", "--add", "--cacheinfo", f"100644,{blob},{file}", env=index)
                tree = self.git(owner, name, "write-tree", env=index)
            parent = self.ref(owner, name, "refs/heads/" + branch)
            commit = self.git(owner, name, "commit-tree", tree, *(["-p", parent] if parent else []), "-m", message)
            self.git(owner, name, "update-ref", "refs/heads/" + branch, commit, *( [parent] if parent else []))
            self.event("seeded", repository=f"{owner}/{name}", branch=branch, commit=commit)
            return commit

    def ref(self, owner, name, ref):
        out = self.git(owner, name, "rev-parse", "--verify", "--quiet", ref + "^{commit}", check=False)
        return out if SHA.match(out) else None

    def refs(self, owner, name, prefix):
        out = self.git(owner, name, "for-each-ref", "--format=%(refname) %(objectname) %(objecttype)", prefix)
        return [line.split() for line in out.splitlines() if line]

    def file(self, owner, name, rev, path):
        result = subprocess.run(["git", "--git-dir", str(self.path(owner, name)), "show", f"{rev}:{path}"],
                                capture_output=True, text=True)
        return result.stdout if result.returncode == 0 else None

    # Tokens and events ------------------------------------------------------

    def issue(self, repositories, permissions):
        token = "fixture-" + secrets.token_hex(20)
        expires = utc(TOKEN_TTL)
        with self.lock:
            self.tokens[token] = {"repositories": repositories, "expires_at": expires}
        self.event("token_issued", repositories=repositories, permissions=permissions)
        return token, expires

    def authorized(self, header, owner, name):
        if not header or not header.startswith("Basic "):
            return False
        try:
            _, _, password = base64.b64decode(header[6:]).decode().partition(":")
        except (ValueError, UnicodeDecodeError):
            return False
        grant = self.tokens.get(password)
        return bool(grant) and any(r.lower() in (name.lower(), f"{owner}/{name}".lower()) for r in grant["repositories"])

    def event(self, kind, **fields):
        with self.lock:
            self.events.append({"at": utc(), "event": kind, **fields})
            del self.events[:-2000]

    def set_mode(self, mode, once=False):
        if mode not in MODES:
            raise ValueError(f"unknown mode {mode!r}")
        with self.lock:
            self.mode, self.once = mode, bool(once) and mode != "online"
        self.event("mode", mode=mode, once=self.once)

    def take_mode(self, kind):
        """The mode for one git request of `kind` (`fetch`, `push_advertisement` or `push`). `offline`
        rejects the ref update; `lost_reply` affects only a push. A `once` mode is spent by the first
        push-related request it affects."""
        with self.lock:
            mode = self.mode
            if kind != "push":
                return "online"
            if self.once and kind != "fetch" and mode != "online":
                self.mode, self.once = "online", False
            return mode

    # Pull requests ----------------------------------------------------------

    def pull_json(self, owner, name, pull):
        head = self.ref(owner, name, "refs/heads/" + pull["head"]) or pull["head_sha"]
        if pull["state"] == "open":
            pull["head_sha"] = head
        base = self.ref(owner, name, "refs/heads/" + pull["base"])
        full = f"{owner}/{name}"
        repo = {"full_name": full, "private": True, "id": self.repo_id(owner, name)}
        merged = pull.get("merge_commit_sha") is not None
        state = "unknown"
        mergeable = None
        if pull["state"] == "open" and base:
            mergeable = self.mergeable(owner, name, base, pull["head_sha"])
            state = "clean" if mergeable else "dirty"
        return {"number": pull["number"], "id": pull["number"] + 7000, "node_id": f"PR_fixture{pull['number']}",
                "html_url": f"https://{self.git_host}/{full}/pull/{pull['number']}", "state": pull["state"],
                "title": pull["title"], "body": pull.get("body"), "draft": False, "merged": merged,
                "merged_at": pull.get("merged_at"), "merge_commit_sha": pull.get("merge_commit_sha"),
                "mergeable": mergeable, "mergeable_state": state,
                "head": {"ref": pull["head"], "sha": pull["head_sha"], "label": f"{owner}:{pull['head']}", "repo": repo},
                "base": {"ref": pull["base"], "sha": base or "", "label": f"{owner}:{pull['base']}", "repo": repo},
                "user": {"login": self.login}}

    def mergeable(self, owner, name, base, head):
        result = subprocess.run(["git", "--git-dir", str(self.path(owner, name)), "merge-tree", "--write-tree",
                                 base, head], capture_output=True, text=True)
        return result.returncode == 0

    def merge(self, owner, name, pull, sha):
        """GitHub's `merge` method: a two-parent merge commit on the base branch."""
        with self.lock:
            head = self.ref(owner, name, "refs/heads/" + pull["head"])
            if pull["state"] != "open":
                return 405, {"message": "Pull Request is not mergeable"}
            if sha and sha != head:
                return 409, {"message": "Head branch was modified. Review and try the merge again."}
            base_ref = "refs/heads/" + pull["base"]
            base = self.ref(owner, name, base_ref)
            result = subprocess.run(["git", "--git-dir", str(self.path(owner, name)), "merge-tree", "--write-tree",
                                     base, head], capture_output=True, text=True)
            if result.returncode:
                return 405, {"message": "Pull Request is not mergeable"}
            tree = result.stdout.split()[0]
            commit = self.git(owner, name, "commit-tree", tree, "-p", base, "-p", head, "-m",
                              f"Merge pull request #{pull['number']} from {owner}/{pull['head']}\n\n{pull['title']}")
            self.git(owner, name, "update-ref", base_ref, commit, base)
            pull.update(state="closed", merge_commit_sha=commit, merged_at=utc(), head_sha=head)
            self.event("merged", repository=f"{owner}/{name}", number=pull["number"], head=head, commit=commit)
            return 200, {"sha": commit, "merged": True, "message": "Pull Request successfully merged"}


# REST and GraphQL -----------------------------------------------------------

REPO = re.compile(r"^/repos/([^/]+)/([^/]+)(/.*)?$")


def api(forge, method, path, query, body):
    """(status, json) for one API request. `path` is below the API base."""
    found = re.fullmatch(r"/app/installations/(\d+)/access_tokens", path)
    if found and method == "POST":
        names = list(body.get("repositories") or [])
        ids = list(body.get("repository_ids") or [])
        known = {v: k for k, v in forge.ids.items()}
        names += [known[i] for i in ids if i in known]
        if ids and len(names) != len(ids):
            return 422, {"message": "There is at least one repository that does not exist"}
        permissions = dict(body.get("permissions") or {"contents": "write", "metadata": "read"})
        if ids:
            permissions = {k: v for k, v in permissions.items() if GRANT_PERMISSIONS.get(k) == v}
        token, expires = forge.issue(names, permissions)
        repos = [{"id": forge.repo_id(*n.split("/", 1)), "full_name": n} for n in names if "/" in n]
        return 201, {"token": token, "expires_at": expires, "permissions": permissions, "repositories": repos,
                     "repository_selection": "selected"}
    if path == "/app/installations" and method == "GET":
        return 200, [{"id": forge.installation_id, "account": {"login": forge.login}}]
    if path == "/app" and method == "GET":
        return 200, {"id": 1, "slug": "aq-fixture"}
    found = REPO.match(path)
    if not found:
        return None
    owner, name, rest = found[1], found[2], found[3] or ""
    if not forge.exists(owner, name):
        return 404, {"message": "Not Found"}
    full = f"{owner}/{name}"
    if rest == "" and method == "GET":
        return 200, {"id": forge.repo_id(owner, name), "node_id": "R_fixture", "name": name, "full_name": full,
                     "owner": {"login": owner}, "private": True, "visibility": "private", "archived": False,
                     "disabled": False, "default_branch": "main", "allow_merge_commit": True,
                     "html_url": f"https://{forge.git_host}/{full}", "clone_url": f"https://{forge.git_host}/{full}.git"}
    if rest.startswith("/rules/branches/") and method == "GET":
        return 200, []
    found = re.fullmatch(r"/branches/(.+)", rest)
    if found and method == "GET":
        branch = unquote(found[1])
        sha = forge.ref(owner, name, "refs/heads/" + branch)
        if not sha:
            return 404, {"message": "Branch not found"}
        off = {"enforcement_level": "off", "contexts": [], "checks": []}
        return 200, {"name": branch, "commit": {"sha": sha}, "protected": False,
                     "protection": {"enabled": False, "required_status_checks": off}}
    found = re.fullmatch(r"/git/matching-refs/(.+)", rest)
    if found and method == "GET":
        prefix = "refs/" + unquote(found[1])
        return 200, [{"ref": ref, "node_id": "REF_fixture", "object": {"type": kind, "sha": sha}}
                     for ref, sha, kind in forge.refs(owner, name, "refs/")
                     if ref.startswith(prefix)]
    found = re.fullmatch(r"/git/ref/(.+)", rest)
    if found and method == "GET":
        ref = "refs/" + unquote(found[1])
        sha = forge.ref(owner, name, ref)
        return (200, {"ref": ref, "object": {"type": "commit", "sha": sha}}) if sha else (404, {"message": "Not Found"})
    found = re.fullmatch(r"/compare/([^.]+)\.\.\.(.+)", rest)
    if found and method == "GET":
        return compare(forge, owner, name, unquote(found[1]), unquote(found[2]), query)
    found = re.fullmatch(r"/commits/([^/]+)/(check-runs|status|statuses|check-suites)", rest)
    if found and method == "GET":
        sha = forge.ref(owner, name, unquote(found[1]))
        if not sha:
            return 422, {"message": "No commit found"}
        if found[2] == "check-runs":
            return 200, {"total_count": 0, "check_runs": []}
        if found[2] == "check-suites":
            return 200, {"total_count": 0, "check_suites": []}
        if found[2] == "statuses":
            return 200, []
        return 200, {"state": "pending", "sha": sha, "total_count": 0, "statuses": []}
    found = re.fullmatch(r"/commits/([^/]+)", rest)
    if found and method == "GET":
        sha = forge.ref(owner, name, unquote(found[1]))
        if not sha:
            return 422, {"message": "No commit found"}
        parents = forge.git(owner, name, "rev-list", "--parents", "-n", "1", sha).split()[1:]
        return 200, {"sha": sha, "parents": [{"sha": p} for p in parents]}
    found = re.fullmatch(r"/contents(?:/(.*))?", rest)
    if found and method == "GET":
        return contents(forge, owner, name, unquote(found[1] or ""), (query.get("ref") or ["main"])[0])
    if rest == "/actions/runs" and method == "GET":
        return 200, {"total_count": 0, "workflow_runs": []}
    if rest == "/pulls" and method == "GET":
        state = (query.get("state") or ["open"])[0]
        head = (query.get("head") or [None])[0]
        base = (query.get("base") or [None])[0]
        page = int((query.get("page") or ["1"])[0])
        per_page = int((query.get("per_page") or ["30"])[0])
        with forge.lock:
            pulls = [p for p in forge.pulls.get(full.lower(), {}).values()
                     if (state == "all" or p["state"] == state)
                     and (head is None or head == f"{owner}:{p['head']}") and (base is None or base == p["base"])]
            pulls.sort(key=lambda p: -p["number"])
            window = pulls[(page - 1) * per_page: page * per_page]
            return 200, [forge.pull_json(owner, name, p) for p in window]
    if rest == "/pulls" and method == "POST":
        head, base = str(body.get("head", "")), str(body.get("base", ""))
        head = head.split(":", 1)[1] if ":" in head else head
        with forge.lock:
            pulls = forge.pulls.setdefault(full.lower(), {})
            if not forge.ref(owner, name, "refs/heads/" + head) or not forge.ref(owner, name, "refs/heads/" + base):
                return 422, {"message": "Validation Failed", "errors": [{"code": "invalid", "field": "head"}]}
            if any(p["state"] == "open" and p["head"] == head and p["base"] == base for p in pulls.values()):
                return 422, {"message": "Validation Failed",
                             "errors": [{"code": "custom", "message": f"A pull request already exists for {owner}:{head}."}]}
            number = 1 + max([0, *[int(n) for n in pulls]], default=0)
            pull = {"number": number, "title": str(body.get("title", "")), "body": body.get("body"), "head": head,
                    "base": base, "state": "open", "head_sha": forge.ref(owner, name, "refs/heads/" + head)}
            pulls[number] = pull
            forge.event("pull_opened", repository=full, number=number, head=head, head_sha=pull["head_sha"])
            return 201, forge.pull_json(owner, name, pull)
    found = re.fullmatch(r"/pulls/(\d+)(/merge|/commits|/files|/reviews)?", rest)
    if found:
        with forge.lock:
            pull = forge.pulls.get(full.lower(), {}).get(int(found[1]))
            if pull is None:
                return 404, {"message": "Not Found"}
            if found[2] is None and method == "GET":
                return 200, forge.pull_json(owner, name, pull)
            if found[2] is None and method == "PATCH":
                for key in ("title", "body", "state"):
                    if key in body and (key != "state" or body[key] in ("open", "closed")):
                        pull[key] = body[key]
                return 200, forge.pull_json(owner, name, pull)
            if found[2] == "/merge" and method == "PUT":
                return forge.merge(owner, name, pull, body.get("sha"))
            if found[2] == "/merge" and method == "GET":
                return (204, None) if pull.get("merge_commit_sha") else (404, {"message": "Not Found"})
            if found[2] in ("/files", "/reviews") and method == "GET":
                return 200, []
            if found[2] == "/commits" and method == "GET":
                base = forge.ref(owner, name, "refs/heads/" + pull["base"])
                listed = forge.git(owner, name, "rev-list", "--reverse", f"{base}..{pull['head_sha']}").split()
                return 200, [{"sha": sha} for sha in listed]
    found = re.fullmatch(r"/issues/(\d+)/comments", rest)
    if found and method == "POST":
        forge.event("comment", repository=full, number=int(found[1]))
        return 201, {"id": secrets.randbelow(1 << 30), "body": body.get("body")}
    if found and method == "GET":
        return 200, []
    return None


def compare(forge, owner, name, base, head, query):
    a, b = forge.ref(owner, name, base), forge.ref(owner, name, head)
    if not a or not b:
        return 404, {"message": "Not Found"}
    merge_base = forge.git(owner, name, "merge-base", a, b, check=False)
    ahead = forge.git(owner, name, "rev-list", "--reverse", "--topo-order", f"{a}..{b}").split()
    behind = forge.git(owner, name, "rev-list", "--count", f"{b}..{a}")
    page = int((query.get("page") or ["1"])[0])
    per_page = int((query.get("per_page") or ["250"])[0])
    window = ahead[(page - 1) * per_page: page * per_page]
    commits = []
    for sha in window:
        parents = forge.git(owner, name, "rev-list", "--parents", "-n", "1", sha).split()[1:]
        commits.append({"sha": sha, "parents": [{"sha": p} for p in parents]})
    status = "identical" if a == b else "ahead" if int(behind) == 0 else "behind" if not ahead else "diverged"
    return 200, {"status": status, "ahead_by": len(ahead), "behind_by": int(behind), "total_commits": len(ahead),
                 "merge_base_commit": {"sha": merge_base}, "base_commit": {"sha": a}, "commits": commits, "files": []}


def contents(forge, owner, name, path, ref):
    sha = forge.ref(owner, name, ref)
    if not sha:
        return 404, {"message": "No commit found for the ref " + ref}
    spec = f"{sha}:{path}" if path else f"{sha}^{{tree}}"
    kind = forge.git(owner, name, "cat-file", "-t", spec, check=False)
    if kind == "tree":
        out = forge.git(owner, name, "ls-tree", spec)
        listed = []
        for line in out.splitlines():
            meta, entry = line.split("\t", 1)
            _, kind, oid = meta.split()
            full = f"{path}/{entry}" if path else entry
            listed.append({"name": entry, "path": full, "sha": oid, "type": "dir" if kind == "tree" else "file"})
        return 200, listed
    if kind == "blob":
        text = forge.file(owner, name, sha, path) or ""
        return 200, {"type": "file", "name": path.rsplit("/", 1)[-1], "path": path, "encoding": "base64",
                     "content": base64.b64encode(text.encode()).decode(), "sha": forge.git(owner, name, "rev-parse", spec)}
    return 404, {"message": "Not Found"}


def graphql(forge, body):
    variables = body.get("variables") or {}
    query = str(body.get("query", ""))
    owner, name, number = variables.get("owner"), variables.get("name"), variables.get("number")
    if "pullRequest" not in query or not forge.exists(str(owner), str(name)):
        return None
    with forge.lock:
        pull = forge.pulls.get(f"{owner}/{name}".lower(), {}).get(int(number or 0))
        if pull is None:
            return 200, {"data": {"repository": {"pullRequest": None}}}
        wire = forge.pull_json(owner, name, pull)
    state = "MERGED" if wire["merged"] else wire["state"].upper()
    base = wire["base"]["sha"]
    node = {"id": wire["node_id"], "state": state, "merged": wire["merged"], "isDraft": False,
            "headRefOid": wire["head"]["sha"], "baseRefName": pull["base"], "baseRefOid": base,
            "baseRef": {"name": pull["base"], "prefix": "refs/heads/",
                        "repository": {"nameWithOwner": f"{owner}/{name}"}, "target": {"oid": base}},
            "isMergeQueueEnabled": False, "mergeQueueEntry": None, "timelineItems": {"nodes": []}}
    return 200, {"data": {"repository": {"pullRequest": node}}}


# HTTP -------------------------------------------------------------------------

def read_body(handler):
    if handler.headers.get("Transfer-Encoding", "").lower() == "chunked":
        chunks = []
        while True:
            size = int(handler.rfile.readline().split(b";")[0].strip() or b"0", 16)
            if size == 0:
                while handler.rfile.readline() not in (b"\r\n", b"\n", b""):
                    pass
                return b"".join(chunks)
            chunks.append(handler.rfile.read(size))
            handler.rfile.readline()
    return handler.rfile.read(int(handler.headers.get("Content-Length") or 0))


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.0"
    forge = None

    def log_message(self, format, *args):
        pass

    def reply(self, status, payload=None, headers=()):
        data = b"" if payload is None else json.dumps(payload).encode()
        self.send_response(status)
        for key, value in headers:
            self.send_header(key, value)
        if payload is not None:
            self.send_header("Content-Type", "application/json; charset=utf-8")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        self.handle_any("GET")

    def do_POST(self):
        self.handle_any("POST")

    def do_PUT(self):
        self.handle_any("PUT")

    def do_PATCH(self):
        self.handle_any("PATCH")

    def do_DELETE(self):
        self.handle_any("DELETE")


class ApiHandler(Handler):
    def handle_any(self, method):
        url = urlsplit(self.path)
        raw = read_body(self)
        try:
            body = json.loads(raw) if raw.strip() else {}
        except ValueError:
            return self.reply(400, {"message": "Problems parsing JSON"})
        path = url.path
        answer = None
        if path in ("/api/graphql", "/graphql") and method == "POST":
            answer = graphql(self.forge, body)
        elif path.startswith("/api/v3/") or path == "/api/v3":
            try:
                answer = api(self.forge, method, path[len("/api/v3"):] or "/", parse_qs(url.query), body)
            except (KeyError, ValueError, RuntimeError) as error:
                answer = 422, {"message": str(error)[:300]}
        self.forge.event("api", method=method, path=path, query=url.query,
                         status=answer[0] if answer else 404, handled=answer is not None)
        if answer is None:
            return self.reply(404, {"message": "Not Found (not implemented by the AQ fixture forge)"})
        self.reply(*answer)


class GitHandler(Handler):
    def handle_any(self, method):
        url = urlsplit(self.path)
        found = re.fullmatch(r"/([^/]+)/([^/]+?)(?:\.git)?(/info/refs|/git-upload-pack|/git-receive-pack|/HEAD)", url.path)
        push = found is not None and found[3] == "/git-receive-pack" and method == "POST"
        advertisement = "service=git-receive-pack" in url.query
        mode = self.forge.take_mode("push" if push else "push_advertisement" if advertisement else "fetch")
        self.forge.event("git", method=method, path=url.path, query=url.query, mode=mode)
        if found is None or not self.forge.exists(found[1], found[2]):
            return self.reply(404, {"message": "Repository not found."})
        owner, name, service = found[1], found[2], found[3]
        if not self.forge.authorized(self.headers.get("Authorization"), owner, name):
            return self.reply(401, {"message": "Invalid username or token."},
                              headers=[("WWW-Authenticate", 'Basic realm="GitHub"')])
        body = read_body(self)
        env = {**os.environ, "GIT_PROJECT_ROOT": str(self.forge.repos), "GIT_HTTP_EXPORT_ALL": "1",
               "PATH_INFO": f"/{owner}/{name}.git{service}", "QUERY_STRING": url.query, "REQUEST_METHOD": method,
               "CONTENT_TYPE": self.headers.get("Content-Type", ""), "CONTENT_LENGTH": str(len(body)),
               "REMOTE_USER": "x-access-token", "REMOTE_ADDR": self.client_address[0],
               "GIT_PROTOCOL": self.headers.get("Git-Protocol", ""),
               "HTTP_CONTENT_ENCODING": self.headers.get("Content-Encoding", ""),
               "GIT_CONFIG_COUNT": "1", "GIT_CONFIG_KEY_0": "http.receivepack", "GIT_CONFIG_VALUE_0": "true"}
        if mode == "offline":
            # Return a definitive remote rejection. Dropping a socket here leaves
            # the publisher unable to distinguish this case from a lost reply.
            env.update(GIT_CONFIG_COUNT="2", GIT_CONFIG_KEY_1="receive.hideRefs",
                       GIT_CONFIG_VALUE_1="refs/heads/aq/")
        result = subprocess.run(["git", "http-backend"], input=body, capture_output=True, env=env)
        if push:
            self.forge.event("push", repository=f"{owner}/{name}", exit=result.returncode, mode=mode,
                             refs={ref: sha for ref, sha, _ in self.forge.refs(owner, name, "refs/heads/")})
        if mode == "lost_reply" and push:
            return self.drop()
        head, _, payload = result.stdout.partition(b"\r\n\r\n")
        if not _:
            head, _, payload = result.stdout.partition(b"\n\n")
        status, headers = 200, []
        for line in head.decode("latin-1").splitlines():
            key, _, value = line.partition(":")
            if key.lower() == "status":
                status = int(value.split()[0])
            elif key:
                headers.append((key.strip(), value.strip()))
        self.send_response(status)
        for key, value in headers:
            self.send_header(key, value)
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    def drop(self):
        """Close the connection with no reply: what an unreachable or vanished upstream looks like."""
        self.close_connection = True
        try:
            self.connection.shutdown(socket.SHUT_RDWR)
        except OSError:
            pass
        self.wfile = open(os.devnull, "wb")


class ControlHandler(Handler):
    def handle_any(self, method):
        url = urlsplit(self.path)
        raw = read_body(self)
        body = json.loads(raw) if raw.strip() else {}
        forge = self.forge
        try:
            if url.path == "/" and method == "GET":
                return self.reply(200, {"mode": forge.mode, "once": forge.once, "events": len(forge.events)})
            if url.path == "/events" and method == "GET":
                start = int((parse_qs(url.query).get("after") or ["0"])[0])
                return self.reply(200, {"events": forge.events[start:], "next": len(forge.events)})
            if url.path == "/mode" and method == "POST":
                forge.set_mode(body["mode"], body.get("once", False))
                return self.reply(200, {"mode": forge.mode, "once": forge.once})
            if url.path == "/seed" and method == "POST":
                commit = forge.seed(body["owner"], body["name"], body["files"], body.get("message", "Seed"),
                                    body.get("branch", "main"))
                return self.reply(200, {"commit": commit, "repository_id": forge.repo_id(body["owner"], body["name"])})
            found = re.fullmatch(r"/repos/([^/]+)/([^/]+)/(refs|file|pulls)", url.path)
            if found and method == "GET":
                owner, name = found[1], found[2]
                query = parse_qs(url.query)
                if found[3] == "refs":
                    return self.reply(200, {ref: sha for ref, sha, _ in forge.refs(owner, name, "refs/")})
                if found[3] == "file":
                    return self.reply(200, {"text": forge.file(owner, name, query["rev"][0], query["path"][0])})
                with forge.lock:
                    return self.reply(200, [forge.pull_json(owner, name, p)
                                            for p in forge.pulls.get(f"{owner}/{name}".lower(), {}).values()])
        except (KeyError, ValueError, RuntimeError) as error:
            return self.reply(400, {"message": str(error)[:400]})
        self.reply(404, {"message": "unknown control request"})


def listen(address):
    host, _, port = address.rpartition(":")
    return host or "0.0.0.0", int(port)


def serve(forge, handler, address, context=None):
    cls = type(handler.__name__, (handler,), {"forge": forge})
    server = ThreadingHTTPServer(listen(address), cls)
    server.daemon_threads = True
    if context is not None:
        server.socket = context.wrap_socket(server.socket, server_side=True)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    return server


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--root", required=True, type=Path, help="state directory (bare repositories)")
    parser.add_argument("--git-listen", default="0.0.0.0:443")
    parser.add_argument("--api-listen", default="0.0.0.0:8080")
    parser.add_argument("--control-listen", default="0.0.0.0:8099")
    parser.add_argument("--cert", required=True, type=Path)
    parser.add_argument("--key", required=True, type=Path)
    parser.add_argument("--api-base", default="http://forge:8080/api/v3")
    parser.add_argument("--git-host", default="github.com")
    parser.add_argument("--owner", default="aq-fixture")
    parser.add_argument("--ready-file", type=Path)
    args = parser.parse_args(argv)
    forge = Forge(args.root, git_host=args.git_host, api_base=args.api_base, login=args.owner)
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(args.cert, args.key)
    servers = [serve(forge, GitHandler, args.git_listen, context), serve(forge, ApiHandler, args.api_listen),
               serve(forge, ControlHandler, args.control_listen)]
    ports = [s.server_address[1] for s in servers]
    if args.ready_file:
        args.ready_file.write_text(json.dumps({"git": ports[0], "api": ports[1], "control": ports[2]}))
    print(json.dumps({"forge": "ready", "ports": ports}), flush=True)
    threading.Event().wait()


def make_certificates(directory, hosts=("github.com", "localhost", "127.0.0.1")):
    """A disposable CA and a server certificate for `hosts`, written to `directory` (openssl CLI)."""
    directory = Path(directory)
    directory.mkdir(parents=True, exist_ok=True)
    run = lambda *args: subprocess.run(["openssl", *args], check=True, capture_output=True)  # noqa: E731
    ca_key, ca, key, csr, cert = (directory / n for n in ("ca.key", "ca.pem", "server.key", "server.csr", "server.pem"))
    run("req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "2", "-subj", "/CN=AQ disposable forge CA",
        "-keyout", str(ca_key), "-out", str(ca), "-addext", "basicConstraints=critical,CA:TRUE",
        "-addext", "keyUsage=critical,keyCertSign,cRLSign")
    run("req", "-newkey", "rsa:2048", "-nodes", "-subj", f"/CN={hosts[0]}", "-keyout", str(key), "-out", str(csr))
    names = ",".join(("IP:" if re.fullmatch(r"[0-9.]+", h) else "DNS:") + h for h in hosts)
    extensions = directory / "server.ext"
    extensions.write_text(f"subjectAltName={names}\nbasicConstraints=CA:FALSE\nkeyUsage=digitalSignature,keyEncipherment\n"
                          "extendedKeyUsage=serverAuth\n")
    run("x509", "-req", "-in", str(csr), "-CA", str(ca), "-CAkey", str(ca_key), "-CAcreateserial", "-days", "2",
        "-out", str(cert), "-extfile", str(extensions))
    for path in (ca_key, key):
        path.chmod(0o600)
    ca_key.unlink()
    csr.unlink()
    return {"ca": ca, "cert": cert, "key": key}


if __name__ == "__main__":
    sys.exit(main())
