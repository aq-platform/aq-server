# Version preparation during delivery

Use the repository's own rules for version numbers that depend on what merges
first. Developers can build with provisional values. AQ can recalculate them
on the task branch after integrating the target and resolving conflicts.
Keep release decisions such as a breaking API change in the task.

## Enable a new or existing project

1. [Enroll the project](delivery-enrollment.md) and verify that the active
   delivery playbook uses the project's version preparation setting.
   On upgrade, check any saved or custom playbook for the
   `branch.renumber_migrations` step before landing and after a conflict.
   Preserve local policy when updating it.
2. Review and merge a standalone `.aq/prepare-versions.py` on the trusted
   default branch first. Projects using the existing
   `scripts/renumber-migrations.py` and `scripts/migration_catalog.py` pair
   can keep using those tools.
3. Add a required check such as `version-order` on PRs and merge groups.
   Include its exact name in `project.<id>.delivery.required_checks` alongside
   existing checks. Replace `<id>` with the project UUID.
4. Set `project.<id>.delivery.renumber_migrations` to `true` in Settings for
   this trusted project. It defaults to `false`. Verify the first delivery
   checks the updated branch and completes the original task.

The host runs the **default branch's** Python file with `python3 -I`.
The script runs with host access despite Python isolation mode. Treat the merged PR tree as untrusted data.
Use the standard library, validate paths and avoid following symlinks.
Never import modules, run build steps or execute commands supplied by the PR.

The script receives `--root` (absolute path to the integrated tree) and
`--base` (target commit SHA). With `--check`, make no changes and exit 0
for current, 1 for changes needed, or greater than 1 on error. Without
`--check`, apply the changes and exit 0. AQ checks again after applying.
Handle errors explicitly because Python exceptions normally exit 1.

## Example with two independent sequences

A project keeps an append-only file per change. Adding
`schema-changes/customers.change` increments both the schema version and its
reader's expected schema. Adding `asset-changes/logo.change` increments only
the asset version. Distinct files let simultaneous changes survive a merge.
This example counts the integrated tree directly. A repository that needs
the previous version can also use the supplied base SHA.

```python
import argparse
from pathlib import Path

parser = argparse.ArgumentParser()
parser.add_argument("--root", type=Path, required=True)
parser.add_argument("--base", required=True)
parser.add_argument("--check", action="store_true")
args = parser.parse_args()

def count(folder):
    directory = args.root / folder
    if directory.is_symlink() or not directory.is_dir():
        parser.error(f"invalid change directory {directory}")
    total = 0
    for entry in directory.iterdir():
        if entry.suffix == ".change":
            if entry.is_symlink() or not entry.is_file():
                parser.error(f"invalid change {entry}")
            total += 1
    return total

try:
    schema = count("schema-changes")
    versions = {"schema.version": schema, "reader.version": schema,
                "assets.version": count("asset-changes")}
    stale = False
    for name, number in versions.items():
        path = args.root / name
        if path.is_symlink():
            parser.error(f"unsafe version file {name}")
        data = f"{number}\n".encode()
        if not path.exists() or path.read_bytes() != data:
            stale = True
            if not args.check:
                path.write_bytes(data)
    if args.check and stale:
        raise SystemExit(1)
except OSError as error:
    parser.error(str(error))
```

Keep both directories in Git, using a README for an empty sequence.
For instance, if two PRs each take the schema from 12 to 13, the combined
tree has 14 entries. The check detects both stale values without touching
the asset version.

## Required CI check

Run the same check on the PR merge commit and the merge queue's combined
commit. This GitHub Actions job reads the script from the base commit.
A failure on the combined commit can reveal a collision that neither PR
showed individually.

```yaml
on: [pull_request, merge_group]
permissions:
  contents: read
jobs:
  version-order:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@d23441a48e516b6c34aea4fa41551a30e30af803
        with:
          fetch-depth: 0
          persist-credentials: false
      - name: Validate integrated versions
        env:
          BASE: ${{ github.event.pull_request.base.sha || github.event.merge_group.base_sha }}
        run: |
          git show "$BASE:.aq/prepare-versions.py" > "$RUNNER_TEMP/prepare-versions.py"
          python3 -I "$RUNNER_TEMP/prepare-versions.py" --root "$GITHUB_WORKSPACE" --base "$BASE" --check
```
