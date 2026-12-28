"""Choose server CI suites from the entire proposed Git diff."""
import json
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


MATRICES = {"LFS checkpoint custody": ("none", "pre-acceptance", "git-accepted", "receipt-recorded"),
            "LFS custody images": ("worker", "server", "graph")}


def matrix_jobs(title):
    return {f"{title} ({value})" for value in MATRICES[title]}


# Only a run that selected every suite runs these, so their success shows it skipped none.
FULL_ONLY = {"smoke (built images)", "real daemon and standalone synthetic worker",
             "distributed recovery failure matrix", "update lifecycle suite",
             "native checkpoint test runtime", "two-worker recovery", "LFS protected publication",
             "child pin two-worker custody",
             *(name for title in MATRICES for name in matrix_jobs(title))}


def queue_left(sha, run, jobs):
    """What `run`, the merge queue's CI run on exactly `sha`, left for the push to main.

    The queue tests the commit that then becomes main. `set()`: it passed every
    suite. `FULL_ONLY`: it passed all but those, which it skipped. `None`: it
    proves neither, so the push runs everything.
    """
    if ((run["head_sha"], run["event"], run["conclusion"], run["path"].split("@", 1)[0])
            != (sha, "merge_group", "success", ".github/workflows/ci.yml")):
        return None
    result = {}
    for job in jobs:
        # GitHub lists a skipped matrix once, under its unexpanded name.
        title, unexpanded, _ = job["name"].partition(" (${{")
        names = matrix_jobs(title) if unexpanded and title in MATRICES else {job["name"]}
        result.update(dict.fromkeys(names, job["conclusion"]))
    skipped = {name for name, conclusion in result.items() if conclusion != "success"}
    if (not FULL_ONLY <= result.keys() or skipped not in (set(), FULL_ONLY)
            or any(result[name] != "skipped" for name in skipped)):
        return None
    return skipped


def queue_run_left(sha):
    """Ask GitHub. Any doubt (no token, no run, an API error) means run everything."""
    repo = os.environ.get("GITHUB_REPOSITORY")
    if not sha or not repo or not os.environ.get("GH_TOKEN"):
        return None
    try:
        def api(path):
            return json.loads(subprocess.check_output(["gh", "api", f"repos/{repo}/actions/{path}"]))
        runs = api(f"runs?head_sha={sha}&event=merge_group&status=success&per_page=20")["workflow_runs"]
        left = [queue_left(sha, run, api(f"runs/{run['id']}/jobs?per_page=100")["jobs"]) for run in runs]
        return min((jobs for jobs in left if jobs is not None), key=len, default=None)
    except (subprocess.CalledProcessError, OSError, KeyError, ValueError):
        return None


def main():
    scope, domains = "full", []
    event = os.environ["GITHUB_EVENT_NAME"]
    images = False
    left = queue_run_left(os.environ.get("GITHUB_SHA")) if event == "push" else None
    if left is not None:
        # Selects no Rust suite, as a documentation change does.
        print("The merge queue passed this commit; left for main:", sorted(left) or "nothing")
        scope, images = "docs", bool(left)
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
        print(f"scope={scope}", f"domains={' '.join(domains)}", f"images={str(images).lower()}",
              sep="\n", file=output)


if __name__ == "__main__":
    main()
