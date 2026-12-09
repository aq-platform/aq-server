"""Choose server CI suites from the entire proposed Git diff."""
import os
import re
import subprocess
from pathlib import Path

DOMAINS = {"it_access", "it_dashboard", "it_native", "it_phase", "it_playbook",
           "it_profiled", "it_schema", "it_server"}

# Runtime prompts are embedded in Rust. The host integration tests exercise
# their delivery using this fake CLI; image and updater inputs live elsewhere.
SUPERVISOR_INBOX_PATHS = {
    "crates/aq-supervisor-control/src/read/inbox.rs",
    "crates/aq-supervisor-host/src/session/deliver.rs",
    "crates/aq-supervisor-host/src/session/goal.rs",
    "crates/aq-supervisor-host/src/session/global_role.txt",
    "crates/aq-supervisor-host/src/session/project_role.txt",
    "crates/aq-supervisor-host/tests/fixtures/fake-cli.sh",
}


def classify(paths):
    domains = set()
    rust_suite = False
    if not paths:
        return "full", []
    for path in paths:
        if path.startswith("docs/operations/") and path.endswith(".md"):
            continue
        match = re.fullmatch(r"crates/aq-server/tests/(it_[a-z]+)/.+\.rs", path)
        if match and match[1] in DOMAINS:
            domains.add(match[1])
            continue
        if re.fullmatch(r"crates/aq-playbook-domain/src/delivery_(runs|store)\.rs", path):
            rust_suite = True
            continue
        if re.fullmatch(r"crates/aq-stall-ladder/src/followthrough(?:/[^/]+)*\.rs", path):
            rust_suite = True
            continue
        if path in SUPERVISOR_INBOX_PATHS or re.fullmatch(r"docs/implementation/supervisor-[^/]+\.md", path):
            rust_suite = True
            continue
        if path.startswith(("crates/aq-supervisor-host/tests/", "crates/aq-delivery/src/", "crates/aq-human-work/src/",
                            "crates/aq-server/src/task_workspace_delivery/")) and path.endswith(".rs"):
            rust_suite = True
            continue
        return "full", []
    if rust_suite:
        return "rust", []
    return ("domains", sorted(domains)) if domains else ("docs", [])


def main():
    scope, domains = "full", []
    event = os.environ["GITHUB_EVENT_NAME"]
    if event in ("merge_group", "pull_request"):
        base = os.environ["BASE_SHA"]
        # A queued entry's base can itself include earlier entries.
        branch = os.environ["BASE_BRANCH"].removeprefix("refs/heads/")
        base = subprocess.check_output(
            ["git", "merge-base", base, "refs/remotes/origin/" + branch], text=True
        ).strip()
        raw = subprocess.check_output(["git", "diff", "--no-renames", "--name-only", "-z", base, "HEAD"])
        paths = [os.fsdecode(p) for p in raw.split(b"\0") if p]
        scope, domains = classify(paths)
        # Removing a binary or module can require validating its consumers.
        if any(not Path(p).is_file() for p in paths):
            scope, domains = "full", []
    print(f"CI selection for {event}: {scope} {' '.join(domains)}")
    with open(os.environ["GITHUB_OUTPUT"], "a") as output:
        print(f"scope={scope}", f"domains={' '.join(domains)}", sep="\n", file=output)


if __name__ == "__main__":
    main()
