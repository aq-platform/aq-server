#!/usr/bin/env python3
"""Disposable authenticated Git smart-HTTP and Git LFS remote (L11 fixture).

Official clients talk to it exactly as they talk to a hosted remote: Git
through `git http-backend`, Git LFS through the batch API and basic transfer
adapter. Every request needs a generated per-grant credential that names the
repositories it may read or write; credentials exist only in memory and in
the environment of the client they were issued to.

The remote accounts every transfer by object (`downloads`, `uploads`,
`batch` authorization requests and interrupted uploads) so the scenario can
measure one first transfer and zero warm transfers. Faults are explicit and
scoped: a denied grant, a missing or corrupt stored object, interrupted
uploads and a receive-pack whose reply is lost after the ref update.

This is a fixture: no production remote, credential or forge is involved.
"""
import argparse
import base64
from collections import Counter
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import re
import secrets
import socket
import subprocess
import sys
import threading

OID = re.compile(r"[0-9a-f]{64}")
PATH = re.compile(r"/(?P<repo>[a-z0-9][a-z0-9-]{0,62})\.git(?P<rest>/.*)?")
LFS_JSON = "application/vnd.git-lfs+json"


class Remote:
    """One loopback server holding any number of bare repositories."""

    def __init__(self, root, *, git="git"):
        self.root = Path(root)
        self.git = git
        self.lock = threading.Lock()
        self.grants = {}  # credential -> {"name", "read": set, "write": set, "revoked": bool}
        self.faults = {"missing": set(), "corrupt": set(), "interrupt_uploads": 0, "lose_push_replies": 0}
        self.counts = Counter()
        self.events = []
        self.transitions = []
        self.server = None
        self.thread = None
        self.port = 0

    # Repositories and grants -------------------------------------------

    def create(self, name):
        path = self.root / f"{name}.git"
        subprocess.run([self.git, "init", "--quiet", "--bare", "--initial-branch=main", "--object-format=sha1",
                        str(path)], check=True, env=clean_env())
        (self.root / "lfs" / name).mkdir(parents=True, exist_ok=True)
        return path

    def head(self, name, ref):
        result = subprocess.run([self.git, "--git-dir", str(self.root / f"{name}.git"), "rev-parse", "--verify",
                                 "--quiet", ref + "^{commit}"], capture_output=True, text=True, env=clean_env())
        return result.stdout.strip() or None

    def refs(self, name):
        """Every ref of one repository, read directly from the bare store."""
        result = subprocess.run([self.git, "--git-dir", str(self.root / f"{name}.git"), "for-each-ref",
                                 "--format=%(refname) %(objectname)"], capture_output=True, text=True,
                                env=clean_env(), check=True)
        return dict(line.split(" ", 1) for line in result.stdout.splitlines() if line)

    def ref_transitions(self, name, ref=None):
        """Accepted ref updates, observed around each receive-pack (not reported by the client)."""
        with self.lock:
            return [dict(item) for item in self.transitions
                    if item["repository"] == name and (ref is None or item["ref"] == ref)]

    def grant(self, name, *, read=(), write=()):
        """A generated credential for `name`, valid for the listed repositories only."""
        credential = secrets.token_urlsafe(24)
        with self.lock:
            self.grants[credential] = {"name": name, "read": set(read) | set(write), "write": set(write),
                                       "revoked": False}
        return Grant(self, name, credential)

    def revoke(self, grant):
        with self.lock:
            self.grants[grant.credential]["revoked"] = True
            self.events.append({"event": "grant_revoked", "grant": grant.name})

    def restore(self, grant):
        with self.lock:
            self.grants[grant.credential]["revoked"] = False
            self.events.append({"event": "grant_restored", "grant": grant.name})

    def object_path(self, name, oid):
        return self.root / "lfs" / name / oid[:2] / oid[2:4] / oid

    def stored(self, name, oid):
        return self.object_path(name, oid).is_file()

    def remove_object(self, name, oid):
        """Lose a stored upstream object (a missing-object fault after upload)."""
        self.object_path(name, oid).unlink()

    def fault(self, **changes):
        with self.lock:
            for key, value in changes.items():
                if key not in self.faults:
                    raise KeyError(key)
                self.faults[key] = set(value) if isinstance(self.faults[key], set) else int(value)

    def snapshot(self):
        with self.lock:
            return {"counts": {"/".join(key): value for key, value in sorted(self.counts.items())},
                    "events": list(self.events), "ref_transitions": [dict(item) for item in self.transitions]}

    def transfers(self, kind, repository, oid):
        """Completed `downloads` and `uploads` (or `interrupted_uploads`) of one object in one repository."""
        with self.lock:
            return self.counts[(kind, f"{repository}:{oid}")]

    def requests(self, kind, repository):
        """Batch authorization requests (`batch_download`, `batch_upload`) answered for one repository."""
        with self.lock:
            return self.counts[(kind, repository)]

    # Lifecycle ----------------------------------------------------------

    def start(self):
        """Listen on loopback; restarting keeps the same port, repositories and grants."""
        handler = type("Handler", (Handler,), {"remote": self})
        server = ThreadingHTTPServer(("127.0.0.1", self.port), handler)
        server.daemon_threads = True
        self.port = server.server_address[1]
        self.server = server
        self.thread = threading.Thread(target=server.serve_forever, name="lfs-delivery-remote", daemon=True)
        self.thread.start()
        with self.lock:
            self.events.append({"event": "online"})
        return self

    def stop(self):
        """Take the upstream offline: connections are refused until `start()`."""
        if self.server is None:
            return
        self.server.shutdown()
        self.server.server_close()
        self.thread.join()
        self.server = self.thread = None
        with self.lock:
            self.events.append({"event": "offline"})

    @property
    def online(self):
        return self.server is not None

    def url(self, name):
        return f"http://127.0.0.1:{self.port}/{name}.git"

    # Request authority --------------------------------------------------

    def authorize(self, header, repo, write):
        if not header or not header.startswith("Basic "):
            return None, 401
        try:
            user, _, credential = base64.b64decode(header[6:], validate=True).decode().partition(":")
        except (ValueError, UnicodeDecodeError):
            return None, 401
        with self.lock:
            grant = self.grants.get(credential)
            if grant is None or user != "fixture":
                return None, 401
            if grant["revoked"] or repo not in (grant["write"] if write else grant["read"]):
                self.counts[("denied", repo)] += 1
                self.events.append({"event": "denied", "grant": grant["name"], "repository": repo,
                                    "write": write, "revoked": grant["revoked"]})
                return grant["name"], 403
            return grant["name"], None


class Grant:
    """A client's credential; it reaches Git only through its process environment."""

    def __init__(self, remote, name, credential):
        self.remote = remote
        self.name = name
        self.credential = credential

    def header(self):
        return "Authorization: Basic " + base64.b64encode(f"fixture:{self.credential}".encode()).decode()

    def __repr__(self):
        return f"Grant({self.name!r})"


def clean_env(extra=None):
    env = {"PATH": os.environ.get("PATH", os.defpath), "HOME": os.environ.get("HOME", "/nonexistent"),
           "GIT_CONFIG_GLOBAL": os.devnull, "GIT_CONFIG_NOSYSTEM": "1", "GIT_TERMINAL_PROMPT": "0"}
    env.update(extra or {})
    return env


class Handler(BaseHTTPRequestHandler):
    remote = None
    server_version = "aq-lfs-delivery-fixture/1"

    def log_message(self, *_):
        pass

    # Routing -------------------------------------------------------------

    def do_GET(self):
        self.route("GET")

    def do_POST(self):
        self.route("POST")

    def do_PUT(self):
        self.route("PUT")

    def route(self, method):
        path, _, query = self.path.partition("?")
        match = PATH.fullmatch(path)
        if not match or not (self.remote.root / f"{match['repo']}.git").is_dir():
            return self.reply(404, {"message": "no such repository"})
        repo, rest = match["repo"], match["rest"] or ""
        if rest == "/info/lfs/objects/batch" and method == "POST":
            return self.batch(repo)
        found = re.fullmatch(r"/info/lfs/objects/([0-9a-f]{64})", rest)
        if found and method in ("GET", "PUT"):
            return self.object(repo, found[1], method)
        if rest in ("/info/refs", "/git-upload-pack", "/git-receive-pack"):
            return self.smart(repo, rest, query, method)
        return self.reply(404, {"message": "no such route"})

    def require(self, repo, write):
        name, status = self.remote.authorize(self.headers.get("Authorization"), repo, write)
        if status == 401:
            self.send_response(401)
            self.send_header("WWW-Authenticate", 'Basic realm="aq-lfs-delivery-fixture"')
            self.send_header("Content-Length", "0")
            self.end_headers()
            return None
        if status == 403:
            self.reply(403, {"message": "fixture grant does not authorize this repository"})
            return None
        return name

    def body(self):
        if self.headers.get("Transfer-Encoding", "").lower() == "chunked":
            chunks = []
            while True:
                size = int(self.rfile.readline().split(b";")[0].strip(), 16)
                if size == 0:
                    self.rfile.readline()
                    return b"".join(chunks)
                chunks.append(self.rfile.read(size))
                self.rfile.readline()
        return self.rfile.read(int(self.headers.get("Content-Length") or 0))

    def reply(self, status, document, content_type=LFS_JSON):
        data = json.dumps(document).encode()
        self.send_response(status)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def abort(self):
        """Drop the connection without a reply."""
        self.close_connection = True
        try:
            self.connection.shutdown(socket.SHUT_RDWR)
        except OSError:
            pass

    def count(self, kind, key, **event):
        with self.remote.lock:
            self.remote.counts[(kind, key)] += 1
            if event:
                self.remote.events.append({"event": kind, **event})

    # Git LFS -------------------------------------------------------------

    def batch(self, repo):
        request = json.loads(self.body() or b"{}")
        operation = request.get("operation")
        if operation not in ("download", "upload"):
            return self.reply(422, {"message": "unknown operation"})
        name = self.require(repo, operation == "upload")
        if name is None:
            return
        self.count("batch_" + operation, repo, repository=repo, grant=name, operation=operation,
                   objects=len(request.get("objects", [])))
        href = f"http://127.0.0.1:{self.remote.port}/{repo}.git/info/lfs/objects/"
        objects = []
        for item in request.get("objects", []):
            oid, size = str(item.get("oid", "")), item.get("size")
            entry = {"oid": oid, "size": size}
            if not OID.fullmatch(oid) or not isinstance(size, int) or size < 0:
                entry["error"] = {"code": 422, "message": "invalid object"}
            elif operation == "download":
                stored = self.remote.object_path(repo, oid)
                if oid in self.remote.faults["missing"] or not stored.is_file():
                    entry["error"] = {"code": 404, "message": "object not found"}
                elif stored.stat().st_size != size:
                    entry["error"] = {"code": 422, "message": "object size differs"}
                else:
                    entry.update(authenticated=True, actions={"download": {"href": href + oid}})
            elif not self.remote.object_path(repo, oid).is_file():
                entry.update(authenticated=True, actions={"upload": {"href": href + oid}})
            objects.append(entry)
        self.reply(200, {"transfer": "basic", "objects": objects, "hash_algo": "sha256"})

    def object(self, repo, oid, method):
        name = self.require(repo, method == "PUT")
        if name is None:
            return
        path = self.remote.object_path(repo, oid)
        if method == "GET":
            if oid in self.remote.faults["missing"] or not path.is_file():
                return self.reply(404, {"message": "object not found"})
            data = path.read_bytes()
            if oid in self.remote.faults["corrupt"]:
                data = bytes([data[0] ^ 0xFF]) + data[1:]
            self.count("downloads", f"{repo}:{oid}", repository=repo, grant=name, oid=oid, size=len(data))
            self.send_response(200)
            self.send_header("Content-Type", "application/octet-stream")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)
            return
        size = int(self.headers.get("Content-Length") or 0)
        with self.remote.lock:
            interrupt = self.remote.faults["interrupt_uploads"] > 0
            if interrupt:
                self.remote.faults["interrupt_uploads"] -= 1
        if interrupt:
            self.rfile.read(size // 2)
            self.count("interrupted_uploads", f"{repo}:{oid}", repository=repo, grant=name, oid=oid)
            return self.abort()
        data = self.rfile.read(size)
        if hashlib.sha256(data).hexdigest() != oid or len(data) != size:
            return self.reply(422, {"message": "uploaded bytes differ from the object ID"})
        path.parent.mkdir(parents=True, exist_ok=True)
        partial = path.with_name(path.name + f".{threading.get_ident()}.partial")
        partial.write_bytes(data)
        partial.replace(path)
        self.count("uploads", f"{repo}:{oid}", repository=repo, grant=name, oid=oid, size=size)
        self.send_response(200)
        self.send_header("Content-Length", "0")
        self.end_headers()

    # Git smart HTTP ------------------------------------------------------

    def smart(self, repo, rest, query, method):
        service = rest.lstrip("/") if method == "POST" else dict(
            part.split("=", 1) for part in query.split("&") if "=" in part).get("service")
        if service not in ("git-upload-pack", "git-receive-pack"):
            return self.reply(403, {"message": "dumb HTTP is not served"})
        write = service == "git-receive-pack"
        name = self.require(repo, write)
        if name is None:
            return
        data = self.body() if method == "POST" else b""
        before = self.remote.refs(repo) if write and method == "POST" else None
        env = clean_env({
            "GIT_PROJECT_ROOT": str(self.remote.root), "GIT_HTTP_EXPORT_ALL": "1", "REMOTE_USER": name,
            "REMOTE_ADDR": "127.0.0.1", "REQUEST_METHOD": method, "PATH_INFO": f"/{repo}.git{rest}",
            "QUERY_STRING": query, "CONTENT_TYPE": self.headers.get("Content-Type", ""),
            "CONTENT_LENGTH": str(len(data)), "GIT_PROTOCOL": self.headers.get("Git-Protocol", ""),
            "HTTP_CONTENT_ENCODING": self.headers.get("Content-Encoding", "")})
        backend = Path(subprocess.check_output([self.remote.git, "--exec-path"], text=True).strip()) / "git-http-backend"
        result = subprocess.run([str(backend)], input=data, capture_output=True, env=env, timeout=120)
        if method == "POST":
            self.count("receive_packs" if write else "upload_packs", repo)
        if before is not None:
            after = self.remote.refs(repo)
            changed = {ref: [before.get(ref), after.get(ref)] for ref in sorted(set(before) | set(after))
                       if before.get(ref) != after.get(ref)}
            with self.remote.lock:
                for ref, (old, new) in changed.items():
                    self.remote.transitions.append({"repository": repo, "ref": ref, "old": old, "new": new})
                lose = bool(changed) and self.remote.faults["lose_push_replies"] > 0
                if lose:
                    self.remote.faults["lose_push_replies"] -= 1
                    self.remote.events.append({"event": "push_reply_lost", "repository": repo, "grant": name,
                                               "refs": sorted(changed)})
            if lose:
                return self.abort()
        header, _, payload = result.stdout.partition(b"\r\n\r\n")
        if not _:
            return self.reply(500, {"message": "git http-backend failed"})
        status = 200
        headers = []
        for line in header.decode("latin-1").split("\r\n"):
            key, _, value = line.partition(":")
            if key.lower() == "status":
                status = int(value.strip().split()[0])
            elif key:
                headers.append((key, value.strip()))
        self.send_response(status)
        for key, value in headers:
            self.send_header(key, value)
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)


def main(argv=None):
    """Run standalone, e.g. as a disposable CI sidecar; grants come from --grant."""
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--root", required=True, type=Path)
    parser.add_argument("--repository", action="append", default=[])
    parser.add_argument("--ready-file", required=True, type=Path,
                        help="written with the port and generated credentials; keep it private")
    args = parser.parse_args(argv)
    remote = Remote(args.root)
    for name in args.repository:
        remote.create(name)
    grant = remote.grant("sidecar", write=args.repository)
    remote.start()
    descriptor = os.open(args.ready_file, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    with os.fdopen(descriptor, "w") as ready:
        json.dump({"port": remote.port, "credential": grant.credential}, ready)
    try:
        threading.Event().wait()
    except KeyboardInterrupt:
        remote.stop()
    return 0


if __name__ == "__main__":
    sys.exit(main())
