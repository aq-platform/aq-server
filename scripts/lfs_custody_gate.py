#!/usr/bin/env python3
"""Disposable HTTP boundary coordinator. Never loaded by aq-server or aq-git.

The proxy forwards real requests. A controller can hold one request before it
is forwarded, or one response after the peer produced it, then kill a real
service and discard the held reply. Control is only for isolated CI fixtures.
No headers or arbitrary bodies are retained in the event log.
"""
import argparse
import http.client
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import re
import socket
import socketserver
import threading
from urllib.parse import urlsplit

LIMIT = 64 * 1024 * 1024
HOP = {"connection", "keep-alive", "proxy-connection", "transfer-encoding", "content-length",
       "te", "trailer", "upgrade"}


class UnixConnection(http.client.HTTPConnection):
    def connect(self):
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.settimeout(self.timeout)
        self.sock.connect(self.host)


class Coordinator:
    def __init__(self):
        self.lock = threading.Lock()
        self.rule = None
        self.events = []
        # Method, path without query, status; never headers or bodies. Every request of
        # the run is kept: the publication scenario counts object transfers from it.
        self.requests = []
        self.release = threading.Event()
        self.aborted = False

    def arm(self, rule):
        if (set(rule) != {"suffix", "point", "accepted_only"}
                or rule["point"] not in ("request", "response")
                or not isinstance(rule["suffix"], str) or not rule["suffix"].startswith("/")
                or type(rule["accepted_only"]) is not bool):
            raise ValueError("invalid boundary rule")
        with self.lock:
            if self.rule is not None:
                raise ValueError("a boundary is already armed")
            self.rule = rule.copy()
            self.release.clear()
            self.aborted = False

    def boundary(self, point, method, path, headers, status=None, body=b""):
        path = urlsplit(path).path
        with self.lock:
            rule = self.rule
            if not rule or rule["point"] != point or not path.endswith(rule["suffix"]):
                return True
            if rule["accepted_only"]:
                try:
                    value = json.loads(body)
                except (ValueError, UnicodeError):
                    return True
                # aq-git returns an import receipt, the worker API an empty
                # missing list after it committed that receipt to PostgreSQL.
                accepted = (status == 200 and isinstance(value, dict)
                            and (value.get("missing") == []
                                 or (value.get("ok") is True and isinstance(value.get("result"), dict)
                                     and value["result"].get("retention_state") == "active")))
                if not accepted:
                    return True
            if any(event["event"] == "reached" for event in self.events):
                return True
            identity = {key: headers[key] for key in (
                "aq-operation", "aq-attempt", "aq-repository", "aq-binding-generation", "aq-base", "aq-task-ref")
                        if headers.get(key) is not None}
            self.events.append({"event": "reached", "point": point, "method": method,
                                "path": path, "status": status, "identity": identity})
        # A bounded safety guard is a failure, never the test coordination.
        if not self.release.wait(300):
            raise RuntimeError("controller never released the reached boundary")
        with self.lock:
            return not self.aborted

    def finish(self, abort):
        with self.lock:
            self.aborted = abort
            self.release.set()

    def record_push(self, path, request, status, response):
        """Retain only the exact task-ref update and Git's report-status answer."""
        if not urlsplit(path).path.endswith("/git-receive-pack"):
            return
        try:
            length = int(request[:4], 16)
            old, new, reference = request[4:length].split(b"\0", 1)[0].decode().strip().split(" ")
        except (ValueError, UnicodeError):
            return
        if (not re.fullmatch(r"[0-9a-f]{40}", old) or not re.fullmatch(r"[0-9a-f]{40}", new)
                or not re.fullmatch(r"refs/heads/aq/[0-9a-f-]{36}", reference)):
            return
        accepted = (status == 200 and b"unpack ok\n" in response
                    and ("ok " + reference + "\n").encode() in response)
        with self.lock:
            self.events.append({"event": "task_ref_push", "old": old, "new": new,
                                "reference": reference, "accepted": accepted})

    def outcome(self, method, path, status):
        path = urlsplit(path).path
        if not path.endswith("/profiled/poll"):
            with self.lock:
                self.requests.append({"method": method, "path": path, "status": status})

    def snapshot(self):
        with self.lock:
            return {"armed": self.rule, "events": list(self.events), "requests": list(self.requests)}


class Proxy(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_):
        pass

    def body(self):
        if self.headers.get("Transfer-Encoding", "").lower() == "chunked":
            chunks, size = [], 0
            while True:
                line = self.rfile.readline(256)
                length = int(line.split(b";", 1)[0], 16)
                size += length
                if size > LIMIT:
                    raise ValueError("fixture request exceeds body limit")
                if length == 0:
                    if self.rfile.readline(3) != b"\r\n":
                        raise ValueError("fixture does not accept trailers")
                    return b"".join(chunks)
                data = self.rfile.read(length)
                if len(data) != length or self.rfile.read(2) != b"\r\n":
                    raise ValueError("incomplete chunk")
                chunks.append(data)
        length = int(self.headers.get("Content-Length", "0"))
        if not 0 <= length <= LIMIT:
            raise ValueError("fixture request exceeds body limit")
        body = self.rfile.read(length)
        if len(body) != length:
            raise ValueError("incomplete body")
        return body

    def forward(self):
        try:
            body = self.body()
            gate = self.server.coordinator
            if not gate.boundary("request", self.command, self.path, self.headers):
                self.close_connection = True
                return
            upstream = self.server.upstream
            if upstream.startswith("unix:"):
                peer = UnixConnection(upstream.removeprefix("unix:"), timeout=300)
            else:
                parsed = urlsplit(upstream)
                peer = http.client.HTTPConnection(parsed.hostname, parsed.port, timeout=300)
            try:
                headers = {key: value for key, value in self.headers.items() if key.lower() not in HOP}
                headers.update({"Content-Length": str(len(body)), "Connection": "close"})
                peer.request(self.command, self.path, body, headers)
                response = peer.getresponse()
                data = response.read(LIMIT + 1)
                if len(data) > LIMIT:
                    raise ValueError("fixture response exceeds body limit")
                gate.record_push(self.path, body, response.status, data)
                if not gate.boundary("response", self.command, self.path, self.headers, response.status, data):
                    self.close_connection = True
                    return
                gate.outcome(self.command, self.path, response.status)
                self.send_response(response.status)
                for key, value in response.getheaders():
                    if key.lower() not in HOP:
                        self.send_header(key, value)
                self.send_header("Content-Length", str(len(data)))
                self.send_header("Connection", "close")
                self.end_headers()
                self.wfile.write(data)
                self.close_connection = True
            finally:
                peer.close()
        except (OSError, ValueError, RuntimeError, http.client.HTTPException):
            self.close_connection = True
            self.server.coordinator.outcome(self.command, self.path, 502)
            # No arbitrary peer exception text (it may contain a credential).
            try:
                self.send_error(502, "disposable boundary proxy failed")
            except OSError:
                pass

    do_GET = do_POST = do_PUT = do_DELETE = forward


class Control(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_GET(self):
        data = json.dumps(self.server.coordinator.snapshot()).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_POST(self):
        size = int(self.headers.get("Content-Length", "0"))
        if not 0 < size <= 4096:
            self.send_error(400)
            return
        try:
            command = json.loads(self.rfile.read(size))
            if self.path == "/arm":
                self.server.coordinator.arm(command)
            elif self.path == "/finish" and command in ({"abort": True}, {"abort": False}):
                self.server.coordinator.finish(command["abort"])
            else:
                raise ValueError("invalid controller command")
        except (ValueError, TypeError):
            self.send_error(400)
            return
        self.do_GET()


class UnixServer(socketserver.ThreadingMixIn, socketserver.UnixStreamServer):
    daemon_threads = True


def serve(listen, upstream, control, ready=None):
    coordinator = Coordinator()
    if listen.startswith("unix:"):
        proxy = UnixServer(listen.removeprefix("unix:"), Proxy)
    else:
        host, port = listen.rsplit(":", 1)
        proxy = ThreadingHTTPServer((host, int(port)), Proxy)
    controller = ThreadingHTTPServer(control, Control)
    proxy.coordinator = controller.coordinator = coordinator
    proxy.upstream = upstream
    threading.Thread(target=proxy.serve_forever, daemon=True).start()
    if ready:
        pending = Path(str(ready) + ".tmp")
        pending.write_text(json.dumps({"proxy": proxy.server_address, "control": controller.server_address}))
        os.replace(pending, ready)
    try:
        controller.serve_forever()
    finally:
        coordinator.finish(True)
        proxy.shutdown()
        proxy.server_close()
        controller.server_close()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--listen", required=True)
    parser.add_argument("--upstream", required=True)
    parser.add_argument("--control-port", type=int, default=8099)
    parser.add_argument("--control-host", default="127.0.0.1")
    parser.add_argument("--ready-file")
    args = parser.parse_args()
    serve(args.listen, args.upstream, (args.control_host, args.control_port), args.ready_file)
