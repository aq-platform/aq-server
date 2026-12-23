#!/usr/bin/env python3
"""Keep a private build log and put a bounded, redacted failure tail on stderr.

Install separately from the server image. The child must print `stage: NAME`
and `command: ARGV` before each nested build step (including redirected ones).
"""

import argparse
from collections import deque
import os
from pathlib import Path
import re
import shlex
import subprocess
import sys
from uuid import UUID


SECRET_NAME = re.compile(r"token|secret|passw(?:or)?d|api[_-]?key|access_key|private_key|credential|database_url", re.I)
ANSI = re.compile(r"\x1b\[[0-?]*[ -/]*[@-~]")
MAX_LINE = 65536
TAIL_BYTES = 8192


class Diagnostics:
    def __init__(self, environ, stage, command):
        self.secrets = sorted((v for k, v in environ.items() if v and SECRET_NAME.search(k)), key=len, reverse=True)
        self.home = environ.get("HOME", "").rstrip("/")
        self.in_key = False
        self.lines = deque(maxlen=40)
        self.stage = self.redact(stage)
        self.command = self.redact(shlex.join(command))

    def redact(self, text):
        text = ANSI.sub("", text)
        text = "".join(c for c in text if c in "\n\t" or (c.isprintable()))
        for value in self.secrets:
            text = text.replace(value, "[redacted]")
        if self.home:
            text = re.sub(re.escape(self.home) + r"(?:/[^\s\"'<>]*)?", "[home-path]", text)
        text = re.sub(r"(://[^/\s:@]+:)[^@\s]+@", r"\1[redacted]@", text)
        text = re.sub(r"(?i)\bBearer\s+\S+", "Bearer [redacted]", text)
        text = re.sub(r"\b(?:sk-|gh[pousr]_|github_pat_|glpat-|xox|aqa_|aqsv1_|aq[npe]_)[\w.-]+", "[redacted]", text)
        text = re.sub(r"\beyJ[\w-]*\.[\w-]+\.[\w-]+", "[redacted]", text)
        # Quoted assignments may contain spaces. Redact before bounding output.
        assignment = r"([\w.-]+)(\s*[=:]\s*)(\"[^\"]*\"|'[^']*'|[^\s,;]+)"
        return re.sub(assignment, lambda m: m[1] + m[2] + "[redacted]" if SECRET_NAME.search(m[1]) else m[0], text)

    def add(self, line):
        if self.in_key or ("-----BEGIN" in line and "PRIVATE KEY" in line):
            if not self.in_key:
                self.lines.append("[redacted private key]")
            self.in_key = "-----END" not in line
            return
        line = self.redact(line).strip()
        if not line:
            return
        if line.startswith("stage:"):
            self.stage = line.removeprefix("stage:").strip()
            # A new stage invalidates the previous stage's nested command.
            self.command = "(not reported by adapter)"
        elif line.startswith("command:"):
            self.command = line.removeprefix("command:").strip()
        self.lines.append(line)

    def failure(self, code):
        # Put context last: the AQ daemon keeps the suffix of stderr, and its
        # receipt has a smaller, 2048-byte budget. Preserve the cause there.
        context = f"stage: {self.stage[:256]}\ncommand: {self.command[:512]}\nexit code: {code}"
        tail = "\n".join(self.lines) or "(child wrote no output)"
        room = TAIL_BYTES - len(context.encode()) - 100
        while len(tail.encode()) > room and "\n" in tail:
            tail = tail.split("\n", 1)[1]
        tail = tail.encode()[-room:].decode("utf-8", errors="ignore")
        return f"Build failed; last relevant output (up to 40 lines):\n{tail}\n{context}\n"


def run(log_file, stage, command):
    diagnostics = Diagnostics(os.environ, stage, command)
    child = None
    try:
        # Logs can contain secrets. Never inherit a permissive umask or the
        # permissions of an existing log. Parent directory is operator-owned.
        fd = os.open(log_file, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
        with os.fdopen(fd, "wb") as log:
            os.fchmod(log.fileno(), 0o600)
            child = subprocess.Popen(command, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
            with child.stdout:
                oversized = False
                while chunk := child.stdout.readline(MAX_LINE + 1):
                    log.write(chunk)
                    if oversized or len(chunk) > MAX_LINE:
                        # Do not redact partial credentials or leak their suffix.
                        if not oversized:
                            diagnostics.add("[oversized output line omitted; see private log]")
                        oversized = not chunk.endswith(b"\n")
                        continue
                    diagnostics.add(chunk.decode("utf-8", errors="replace"))
            code = child.wait()
    except OSError as error:
        if child is not None:
            if child.poll() is None:
                child.kill()
            child.wait()
        diagnostics.add(f"wrapper error: {error}")
        code = 1
    if code:
        sys.stderr.write(diagnostics.failure(code))
    return code if code >= 0 else 128 - code


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    logs = parser.add_mutually_exclusive_group(required=True)
    logs.add_argument("--log-file", type=Path)
    logs.add_argument("--log-dir", type=Path, help="operation logs root; requires AQ_HOST_OPERATION_ID")
    parser.add_argument("--stage", default="release build")
    parser.add_argument("command", nargs=argparse.REMAINDER)
    args = parser.parse_args()
    command = args.command
    if command[:1] == ["--"]:
        command = command[1:]
    if not command:
        parser.error("a build command is required after --")
    log_file = args.log_file
    if args.log_dir:
        try:
            operation = str(UUID(os.environ.get("AQ_HOST_OPERATION_ID", "")))
        except ValueError:
            parser.error("--log-dir requires a UUID in AQ_HOST_OPERATION_ID")
        log_file = args.log_dir / operation / "release-build.log"
        try:
            log_file.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
        except OSError as error:
            diagnostics = Diagnostics(os.environ, args.stage, command)
            diagnostics.add(f"wrapper error: {error}")
            sys.stderr.write(diagnostics.failure(1))
            return 1
    return run(log_file, args.stage, command)


if __name__ == "__main__":
    sys.exit(main())
