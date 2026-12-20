# Host migration runbook: removing ms1 from the live host

**Status (2026-12-16): draft for owner review. Not executed.** Nothing in this
document has been run on any host. It changes no host, takes no downtime and
runs no production command until the owner approves it at the
[approval checkpoint](#approval-checkpoint) and names a quiet window. Task
8d38f70a; the naming decision is the owner's comment of 2026-12-11 on task
5d99967c, summarised in [deployment-name-audit.md](deployment-name-audit.md).

## Completed and pending

| Item | State |
| --- | --- |
| Owner naming decision: drop `ms1` with no replacement; kept versions drop `prev` and end in `YYYYMMDD` (2026-12-11) | Done |
| Repository rename with configurable old host names (5d99967c, #710) | Done, merged |
| Release receipts also published under the legacy names `ms1-release-<sha>-<attempt>` / `ms1-release.json`, and `scripts/ms1-release.py` kept as a wrapper (b7d2e4a1, #719) | Done, merged. Must stay until this migration has run (M8 switches the host away from them) |
| This runbook | Written, awaiting owner review |
| Owner approval of this runbook and of the filled name map | **Pending** |
| Operator preflight P0 to P9 | **Pending** |
| Migration M0 to M9 | **Pending** |
| Release of the pre-migration backup, then cleanup M10 | **Pending** (owner) |
| Removal of the legacy release names and of the old-name compatibility code | **Pending** follow-up, after M9 |
| Tickets for aq-worker, aq-dashboard, aq-git, aq-graph | Not filed when [deployment-name-audit.md](deployment-name-audit.md#other-repositories) was written; check before the window |

## Rules

- Every step is read-only until the owner approves. After approval, run one
  step at a time and stop at the first check that fails. Roll back the current
  phase only, or several phases in reverse order (M8 → M3). Never skip ahead.
- Run only in the owner's window. At the start there must be no open deploy,
  no running attempt, no running manual session, no supervisor mid-turn and no
  running internal-work run.
- Old resources are never changed in place. Volumes are copied, containers are
  recreated, units are written under the new name, and the data directory is
  moved (a rename, undone by moving it back). The old volumes stay untouched
  until the owner releases the backup.
- Host files are rewritten only with `names.py` (P0), from the approved name
  map, so every change shows up as a diff. Never run a generic
  `sed s/aq-ms1/aq/`. Stored identities such as `aq-ms1-docker-local-claude`,
  `aq.ms1-host/aq-session-host` and
  `aq.scoped-material-presence-qualification/ms1` are admitted definitions in
  the database. They keep their names (see [what stays](#what-keeps-ms1-after-the-migration)).
- Never print a login file, a token, a database password or
  `/proc/*/environ`. `$BK` holds database dumps and container settings, so it
  is mode 0700 and is never copied off the host.
- Docker Desktop sometimes returns empty output from `docker exec`. Repeat a
  read. Never repeat a write because its output was empty: check its effect
  with a read.
- Nothing is pushed or merged by this runbook.

## Name map

The owner's rule: remove the token `ms1` and the separator next to it. Do not
add a new milestone name. A kept previous version drops `prev` and ends in its
date (`YYYYMMDD`). Applied to the host:

| Kind | Old | New | Action |
| --- | --- | --- | --- |
| Compose project | `aq-ms1` | `aq` | recreate (Compose cannot rename a project) |
| Compose containers | `aq-ms1-<service>-1` (server, postgres, aq-git, aq-graph and the init services) | `aq-<service>-1` | recreate by Compose |
| Compose volumes | `aq-ms1_<key>`: `aq_postgres`, `aq_source`, `aq_git_run`, `aq_runtime` (`compose.yaml`), `dev_vault`, `dev_auth`, `dev_source`, `dev_git_run`, `dev_postgres_socket` (`compose.dev.yaml`) and any overlay volume | `aq_<key>` | copy (Docker cannot rename a volume) |
| Compose networks | `aq-ms1_edge`, `aq-ms1_database` | `aq_edge`, `aq_database` | recreate by Compose |
| Supervisor controllers | `aq-ms1-supervisor-<conversation>` | `aq-supervisor-<conversation>` | recreate by the fleet manager |
| Supervisor volumes | `aq-ms1-supervisor-<conversation>-state`, `-homes`, `-workspace` | `aq-supervisor-<conversation>-…` | copy |
| Internal-work host | `aq-ms1-internal-work` and its volumes | `aq-internal-work`, … | recreate, copy |
| Kept previous versions | e.g. `aq-ms1-internal-work-prev` | e.g. `aq-internal-work-20261117` (its creation date) | rename or retire (D2) |
| Data directory | `~/.local/share/aq-ms1` | `~/.local/share/aq` | move |
| Worker profile | `~/.config/agent-q/service/ms1`, `aq-node@ms1.service` and `aq-node@ms1.service.d/` | `…/service/aq`, `aq-node@aq.service` and `aq-node@aq.service.d/` | move (D1) |
| Terminal service | `aq-ms1-terminal.service` | `aq-terminal.service` | rename unit |
| Server deploy | `aq-ms1-deploy.service`/`.timer`, `~/.config/agent-q/ms1-deploy.toml`, `deploy/bin/ms1-deploy.py` | `aq-deploy.*`, `~/.config/agent-q/deploy.toml`, `deploy/bin/deploy.py` | rename unit, rewrite, reinstall |
| Worker deploy | `aq-ms1-worker-deploy.service`/`.timer` | `aq-worker-deploy.*` | rename unit. The script `ms1-worker-deploy.py` and its config stay (see below) |
| Provider usage | `aq-ms1-provider-usage.timer` and its service | `aq-provider-usage.*` | rename unit |
| Release adapter | `deploy/host-control/ms1-release.py`, image tags `aq-ms1-supervisor-base:sha-*` | `deploy/host-control/release-pair.py`, `aq-supervisor-base:sha-*` | reinstall, adapter edit (D7) |

The default names of this repository already are the new names
(`scripts/demo.sh`, `scripts/deploy.py`, `scripts/profiled.py`,
`docs/development.md`, `docs/operations/automated-deploy.md`), so after the
migration the documented commands work without the old-host settings in
[deployment-name-audit.md](deployment-name-audit.md#existing-host-configuration).

The exact rows for this host are generated in P2 into `$BK/name-map.tsv` and
approved by the owner with this runbook. Everything with `ms1` in its name
needs a row, and the map is what `names.py` applies.

## What keeps ms1 after the migration

These are the expected exceptions for criterion 2. Any other remaining use is a
failure of M9.

| What | Why |
| --- | --- |
| Stored identities: environment `aq-ms1-docker-local-claude`, helper `aq.ms1-host/*`, inventory `aq.scoped-material-presence-qualification/ms1` and other `aq.ms1-*` or `…/ms1` definition ids in the database and admitted configs | Admitted, content-addressed definitions. Renaming them is a re-admission, not a host rename. The server keeps accepting the old environment identity (`crates/aq-profiles`). Not a container, volume, unit or path |
| `deploy/bin/ms1-worker-deploy.py`, `~/.config/agent-q/ms1-worker-deploy.toml`, `aq-worker ms1-definitions` | Public interfaces of the separately versioned aq-worker. They stay until its `drop-ms1` ticket is delivered |
| The old `aq-ms1*` volumes, stopped `aq-ms1*` containers and `aq-ms1_*` networks | Pre-migration backup and rollback. Kept until the owner releases them, then removed in M10 |
| Historical files inside the moved data directory (rollout directories, earlier backups, evidence) | Dated records, as in the repository |
| `ms1-release-*` artifacts on GitHub | Published until the follow-up removes them |

## Decisions for the owner

Answer these with the approval:

- **D1. Worker profile.** Recommended: move `aq-node@ms1` in place to
  `aq-node@aq`. That keeps the enrolled node identity. The other way is phase C of
  [automated-deploy.md](automated-deploy.md#phase-c-move-the-desktop-profiles-to-hosted-installs):
  a new hosted install `aq-node@desktop` with new node IDs, and the old machine
  revoked. If phase C has already run, there is no `aq-node@ms1` and D1 does
  not apply.
- **D2. Kept previous versions** that P1 finds (`*-prev`, dated retained
  containers). Either rename them to the dated name and keep them stopped, or
  retire them: archive their settings and remove them in M10.
- **D3. Retired stacks and leftovers** that P1 finds, such as data
  directories, containers or volumes of earlier qualification stacks
  (`aq-ms1d`, `aq-ms1-inc3`, `aq-ms1p6` appear in the repository history).
  Either archive and remove them in M10, or keep them as listed exceptions.
- **D4. Preserved sandboxes.** Release each with
  `aq-worker release-native-sandbox` (that records destroy evidence), or keep
  it as a listed exception until its attempt is reviewed.
- **D5. Window.** Date and time, and the downtime estimated in P7.
- **D6. Backup retention.** `$BK` and the old volumes stay until the owner
  releases them in writing. This runbook never deletes them on its own.
- **D7. Release adapter.** Switch the host adapter to `release-pair.py` and
  the `release*` names in M8, so the follow-up can stop publishing
  `ms1-release*`.

## Preflight (before approval)

Preflight changes nothing that runs. It writes only under `$BK`, plus one
scratch volume in P7 that it removes again.

### P0. Shell setup

First shell only. `D` is fixed for the whole migration:

```bash
D=$(date -u +%Y%m%d); BK=$HOME/.local/share/aq-host-rename-$D
install -d -m 0700 "$BK" "$BK/tools" "$BK/before" "$BK/after" "$BK/volumes" "$BK/dumps" "$BK/config-before" "$BK/retired"
printf 'D=%s\nBK=%s\n' "$D" "$BK" > "$BK/tools/env.sh"
cat >> "$BK/tools/env.sh" <<'EOF'
OLD=aq-ms1 NEW=aq
OLD_HOME=$HOME/.local/share/aq-ms1 NEW_HOME=$HOME/.local/share/aq
OLD_CFG=$HOME/.config/agent-q/ms1-deploy.toml NEW_CFG=$HOME/.config/agent-q/deploy.toml
API=http://127.0.0.1:28080
O="--local --origin $API"
MAP=$BK/name-map.tsv
umask 077
# Postgres image the live stack already runs: the helper image for every copy (no pull).
PG_IMG=$(cat "$BK/before/pg-image" 2>/dev/null)
aqc() { python3 -I "$BK/tools/aqc.py" "$@"; }            # aqc CONFIG PROJECT compose-args...
names() { python3 -I "$BK/tools/names.py" "$MAP" "$@"; }
toml() { python3 -I -c 'import functools, sys, tomllib; print(functools.reduce(lambda v, k: v[k], sys.argv[2:], tomllib.load(open(sys.argv[1], "rb"))))' "$@"; }
pgx() { local c=$1; shift; docker exec -i "$c" sh -c 'export PGPASSWORD="$(cat /run/secrets/postgres_password)"; exec "$@"' sh "$@"; }
counts() { pgx "$1" psql -h 127.0.0.1 -U agent_q -d "$2" -X -At -v ON_ERROR_STOP=1 < "$BK/tools/counts.sql"; }
vmanifest() {  # VOLUME: one digest over names, types, owners, modes, sizes, link targets and contents
  docker run --rm --network none --user 0:0 -v "$1":/v:ro --entrypoint sh "$PG_IMG" -ec '
    cd /v
    { find . -type d -printf "%P\td\t%U:%G\t%m\n"
      find . ! -type d ! -type s -printf "%P\t%y\t%U:%G\t%m\t%s\t%l\n"
      find . -type f -print0 | xargs -0r sha256sum; } | LC_ALL=C sort | sha256sum | cut -d" " -f1'
}
vcopy() {  # SRC DST: create DST with SRC's labels (Compose project renamed), copy, compare
  local src=$1 dst=$2 labels=() l
  docker volume inspect "$src" >/dev/null || return 1
  if ! docker volume inspect "$dst" >/dev/null 2>&1; then
    while IFS= read -r l; do [ -n "$l" ] && labels+=(--label "$l"); done < <(
      docker volume inspect "$src" --format '{{range $k, $v := .Labels}}{{$k}}={{$v}}{{"\n"}}{{end}}' |
        sed "s/^com.docker.compose.project=$OLD\$/com.docker.compose.project=$NEW/")
    docker volume create "${labels[@]}" "$dst" >/dev/null
  fi
  docker run --rm --network none --user 0:0 -v "$src":/from:ro -v "$dst":/to --entrypoint sh "$PG_IMG" -ec \
    'test -z "$(ls -A /to)" || { echo "target volume is not empty" >&2; exit 1; }
     cd /from && tar -cf - --numeric-owner . | tar -xpf - --numeric-owner -C /to'
  if [ "$(vmanifest "$src")" = "$(vmanifest "$dst")" ]; then echo "$src -> $dst identical" | tee -a "$BK/copies.log"
  else echo "$src -> $dst DIFFERS"; return 1; fi
}
varchive() {  # VOLUME: tar archive, its sha256 and its manifest under $BK/volumes
  docker run --rm --network none --user 0:0 -v "$1":/v:ro --entrypoint tar "$PG_IMG" -C /v --numeric-owner -cf - . > "$BK/volumes/$1.tar"
  sha256sum "$BK/volumes/$1.tar" > "$BK/volumes/$1.tar.sha256"
  vmanifest "$1" > "$BK/volumes/$1.manifest"
}
vrestorecheck() {  # VOLUME: restore its archive into a scratch volume and compare with the manifest
  local scratch=restore-check-$D-$(printf %s "$1" | sha256sum | cut -c1-12)
  docker volume create "$scratch" >/dev/null
  docker run --rm -i --network none --user 0:0 -v "$scratch":/to --entrypoint tar "$PG_IMG" -C /to --numeric-owner -xpf - < "$BK/volumes/$1.tar"
  if [ "$(vmanifest "$scratch")" = "$(cat "$BK/volumes/$1.manifest")" ]; then echo "$1 archive restores identically" | tee -a "$BK/restore-checks.log"
  else echo "$1 ARCHIVE DIFFERS"; fi
  docker volume rm "$scratch" >/dev/null
}
EOF
. "$BK/tools/env.sh"
docker inspect "$OLD-postgres-1" --format '{{.Config.Image}}' > "$BK/before/pg-image"; . "$BK/tools/env.sh"
```

Every later shell: `. ~/.local/share/aq-host-rename-<D>/tools/env.sh`.
`tar` reports `socket ignored` for runtime volumes. The sockets are recreated
at start and the manifest skips them.

`$BK/tools/aqc.py` runs Compose exactly as `scripts/deploy.py` does for a
config: project name, project directory, files, env files plus
`<state_dir>/release.env`, with `AQ_*`/`COMPOSE_*` removed from the
environment:

```bash
cat > "$BK/tools/aqc.py" <<'EOF'
import os, sys, tomllib
cfg, project, args = sys.argv[1], sys.argv[2], sys.argv[3:]
raw = tomllib.load(open(cfg, "rb")); c = raw["compose"]
argv = ["docker", "compose", "--project-name", project, "--project-directory", c["project_dir"]]
for f in c["files"]:
    argv += ["-f", f]
for e in [*c.get("env_files", []), os.path.join(raw["deploy"]["state_dir"], "release.env")]:
    argv += ["--env-file", e]
env = {k: v for k, v in os.environ.items() if not k.startswith(("AQ_", "COMPOSE_"))}
os.execvpe(argv[0], argv + args, env)
EOF
cat > "$BK/tools/counts.sql" <<'EOF'
SELECT format('SELECT %L || '' '' || count(*) FROM %I.%I', n.nspname || '.' || c.relname, n.nspname, c.relname)
FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
WHERE c.relkind IN ('r', 'p') AND n.nspname <> 'information_schema' AND n.nspname NOT LIKE 'pg\_%'
ORDER BY 1
\gexec
EOF
```

`$BK/tools/names.py` applies the approved map exactly. It handles only rows
whose action is `copy`, `recreate`, `rename`, `move` or `rewrite`, longest name
first, and never inside a longer name. It refuses a row whose old name is
bare `ms1`. It keeps owner and mode, saves every file it changes under
`$BK/config-before/<absolute path>`, and prints a redacted diff:

```bash
cat > "$BK/tools/names.py" <<'EOF'
"""names.py MAP rewrite BACKUP_DIR FILE... | compare SAVED_INSPECT.json CONTAINER | map TEXT"""
import difflib, json, os, re, shutil, subprocess, sys
from pathlib import Path

APPLIED, NAME = {"copy", "recreate", "rename", "move", "rewrite"}, "A-Za-z0-9_.-"
SECRET = re.compile(r"(?i)(://[^:/@\s]+:)[^@\s]+@|((?:password|passwd|secret|token|key)[\"']?\s*[:=]\s*[\"']?)[^\"'\s,}]+")

def redact(s):
    return SECRET.sub(lambda m: m.group(1) + "***@" if m.group(1) else m.group(2) + "***", s)

def load(path):
    pairs = []
    for line in Path(path).read_text().splitlines():
        if not line.strip() or line.startswith("#"):
            continue
        kind, old, new, action = line.split("\t")[:4]
        if action == "TODO":
            sys.exit(f"unresolved map row: {old}")
        if action in APPLIED and old != new:
            if "ms1" not in old.lower() or old.lower() == "ms1":
                sys.exit(f"map rows name a whole old name, not bare ms1: {old!r}")
            pairs.append((kind, old, new))
    return sorted(pairs, key=lambda p: -len(p[1]))

def substitute(pairs, text):
    for kind, old, new in pairs:
        tail = "" if kind.endswith("-prefix") else f"(?![{NAME}])"
        text = re.sub(f"(?<![{NAME}]){re.escape(old)}{tail}", lambda _m, new=new: new, text)
    return text

def rewrite(pairs, backup, files):
    for name in files:
        path = Path(name)
        before = path.read_text()
        after = substitute(pairs, before)
        if after == before:
            print(f"unchanged: {path}")
            continue
        saved = Path(backup) / str(path.resolve()).lstrip("/")
        saved.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(path, saved)
        info, tmp = path.stat(), path.with_name(path.name + ".rename-tmp")
        tmp.write_text(after)
        os.chown(tmp, info.st_uid, info.st_gid)
        os.chmod(tmp, info.st_mode & 0o7777)
        os.replace(tmp, path)
        for line in difflib.unified_diff(before.splitlines(True), after.splitlines(True), str(saved), str(path)):
            sys.stdout.write(redact(line))
        for n, line in enumerate(after.splitlines(), 1):
            if re.search("ms1", line, re.I):
                print(f"{path}:{n}: still names ms1: {redact(line.strip())[:160]}")

def view(record):
    out = {}
    for path in (("Image",), ("Config", "Image"), ("Config", "Cmd"), ("Config", "Entrypoint"), ("Config", "User"),
                 ("Config", "WorkingDir"), ("Config", "Labels"), ("HostConfig", "Binds"), ("HostConfig", "Tmpfs"),
                 ("HostConfig", "ReadonlyRootfs"), ("HostConfig", "CapAdd"), ("HostConfig", "CapDrop"),
                 ("HostConfig", "SecurityOpt"), ("HostConfig", "Init"), ("HostConfig", "PidMode"),
                 ("HostConfig", "NanoCpus"), ("HostConfig", "Memory"), ("HostConfig", "MemorySwap"),
                 ("HostConfig", "PidsLimit"), ("HostConfig", "RestartPolicy"), ("HostConfig", "PortBindings"),
                 ("HostConfig", "LogConfig"), ("HostConfig", "Ulimits"), ("HostConfig", "NetworkMode")):
        value = record
        for key in path:
            value = (value or {}).get(key)
        out[".".join(path)] = value
    out["Mounts"] = sorted([m["Type"], m.get("Name") or m.get("Source"), m["Destination"], m["RW"]] for m in record["Mounts"])
    out["Networks"] = sorted(record["NetworkSettings"]["Networks"] or {})
    out["Env"] = dict(e.split("=", 1) for e in record["Config"]["Env"] or [])
    return out

def compare(pairs, saved, container):
    old = json.loads(substitute(pairs, json.dumps(view(json.loads(Path(saved).read_text())[0]))))
    new = view(json.loads(subprocess.run(["docker", "inspect", container], check=True, capture_output=True, text=True).stdout)[0])
    diffs = 0
    for key in sorted(set(old) | set(new)):
        if key == "Env":
            for var in sorted(set(old[key]) | set(new[key])):
                if old[key].get(var) != new[key].get(var):
                    print(f"Env {var} differs"); diffs += 1
        elif old.get(key) != new.get(key):
            print(f"{key}: {redact(json.dumps(old.get(key)))} -> {redact(json.dumps(new.get(key)))}"); diffs += 1
    print("identical after mapping" if not diffs else f"{diffs} difference(s)")
    return 1 if diffs else 0

pairs, command = load(sys.argv[1]), sys.argv[2]
if command == "rewrite":
    rewrite(pairs, sys.argv[3], sys.argv[4:])
elif command == "compare":
    sys.exit(compare(pairs, sys.argv[3], sys.argv[4]))
elif command == "map":
    print(substitute(pairs, sys.argv[3]))
EOF
```

For root-owned files, run `sudo python3 -I "$BK/tools/names.py" "$MAP" rewrite "$BK/config-before" FILE…`.

### P1. Inventory

Write down everything with `ms1` in its name, plus what it depends on:

```bash
B=$BK/before
docker ps -a --format '{{.Names}}' | grep -i ms1 | sort > $B/containers.txt
docker volume ls -q | grep -i ms1 | sort > $B/volumes.txt
docker network ls --format '{{.Name}}' | grep -i ms1 | sort > $B/networks.txt
docker image ls --format '{{.Repository}}:{{.Tag}}' | grep -i ms1 | sort > $B/images.txt
install -d -m 0700 $B/inspect
while read -r c; do docker inspect "$c" > "$B/inspect/$c.json"; done < $B/containers.txt
docker ps -a --format '{{.Names}}\t{{.Status}}\t{{.Label "com.docker.compose.project"}}\t{{.Label "io.agent-q.supervisor.scope"}}' | sort > $B/containers-all.tsv
for n in $(cat $B/networks.txt); do docker network inspect "$n" --format '{{range .Containers}}{{.Name}}{{"\n"}}{{end}}' | sed "s/^/$n\t/"; done > $B/network-members.tsv
{ systemctl --user list-unit-files --all --no-legend; systemctl --user list-units --all --no-legend; } | grep -i ms1 | awk '{print $1}' | sort -u > $B/units.txt
sudo systemctl list-unit-files --all --no-legend | grep -i ms1 > $B/system-units.txt
systemctl --user list-timers --all --no-legend > $B/timers.txt
find ~/.config ~/.local/share ~/.local/bin ~/.cache -maxdepth 3 -iname '*ms1*' 2>/dev/null | sort > $B/paths.txt
crontab -l 2>/dev/null | grep -i ms1 > $B/crontab.txt
grep -il ms1 ~/.bashrc ~/.profile ~/.bash_profile 2>/dev/null > $B/shell-rc.txt
docker system df -v > $B/docker-df.txt
```

On the Windows side of the desktop (PowerShell):
`Get-ScheduledTask | ? TaskName -match 'ms1'`, `Get-Service | ? Name -match 'ms1'`,
and `wsl.exe -l -v`.

Check: every file exists. Counts as in the task (2026-12-11: about 95 containers,
66 volumes, 21 user units) or explained by the classification in P2.

### P2. Classify and fill the name map

Draft the map from the derivation rule, then resolve every `TODO` by hand:

```bash
derive() { printf '%s\n' "$1" | sed -E 's/^aq-ms1([-_])/aq\1/; s/^aq-ms1$/aq/; s/@ms1(\.service)?$/@aq\1/'; }
{
  printf '# kind\told\tnew\taction\tnote\n'
  printf 'project\taq-ms1\taq\trewrite\tCompose project name (project_name, COMPOSE_PROJECT_NAME, labels)\n'
  printf 'path\t.local/share/aq-ms1\t.local/share/aq\tmove\tdata directory\n'
  printf 'path\tagent-q/service/ms1\tagent-q/service/aq\tmove\tworker profile (D1)\n'
  printf 'file\tagent-q/ms1-deploy.toml\tagent-q/deploy.toml\trewrite\tdeploy.py config\n'
  printf 'file\tdeploy/bin/ms1-deploy.py\tdeploy/bin/deploy.py\trewrite\tdeploy.py reinstalled from main\n'
  printf 'container-prefix\taq-ms1-supervisor-\taq-supervisor-\trecreate\tfleet manager prefix and volumes\n'
  while read -r x; do printf 'container\t%s\t%s\tTODO\t\n' "$x" "$(derive "$x")"; done < $BK/before/containers.txt
  while read -r x; do printf 'volume\t%s\t%s\tTODO\t\n' "$x" "$(derive "$x")"; done < $BK/before/volumes.txt
  while read -r x; do printf 'network\t%s\t%s\tTODO\t\n' "$x" "$(derive "$x")"; done < $BK/before/networks.txt
  while read -r x; do printf 'unit\t%s\t%s\tTODO\t\n' "$x" "$(derive "$x")"; done < $BK/before/units.txt
  while read -r x; do printf 'path\t%s\t\tTODO\t\n' "$x"; done < $BK/before/paths.txt
} > "$MAP"
```

Use these actions:

- `copy` for a volume.
- `recreate` for a Compose container or network, a supervisor controller, or a
  standalone container whose settings name an old volume, path or network.
- `rename` for a standalone container that names nothing old (`docker rename`),
  and for every unit.
- `move` for a path.
- `rewrite` for a name that appears only inside configuration.
- `retire` (D2, D3) for something that has no successor.
- `keep` for a [listed exception](#what-keeps-ms1-after-the-migration), with its reason.

Classify the containers by their labels in `containers-all.tsv`: Compose project
`aq-ms1`, supervisor scope label, internal work, template registry, worker
install gateway, tunnel, docker-local sandboxes (D4), kept versions (D2) and
other stacks (D3). Path rows give the full new path, or `retire`/`keep`.
A container that some old network lists in `network-members.tsv` but that is
not itself renamed still needs a `rewrite` row for that network.

Check, which must print nothing:

```bash
awk -F'\t' '!/^#/ && ($4 == "TODO" || ($4 != "keep" && $4 != "retire" && tolower($3) ~ /ms1/))' "$MAP"
cut -f3 "$MAP" | grep -v '^$' | sort | uniq -d                   # two old names, one new name
```

### P3. Collisions

No new name may exist yet:

```bash
awk -F'\t' '$1=="container" && $4!="keep" && $4!="retire" {print $3}' "$MAP" | while read -r n; do docker inspect "$n" >/dev/null 2>&1 && echo "exists: $n"; done
awk -F'\t' '$1=="volume" && $4=="copy" {print $3}' "$MAP" | while read -r n; do docker volume inspect "$n" >/dev/null 2>&1 && echo "exists: $n"; done
for p in "$NEW_HOME" "$NEW_CFG" ~/.config/agent-q/service/aq ~/.config/systemd/user/aq-node@aq.service.d; do test -e "$p" && echo "exists: $p"; done
awk -F'\t' '$1=="unit" && $4=="rename" {print $3}' "$MAP" | while read -r u; do systemctl --user cat "$u" >/dev/null 2>&1 && echo "exists: $u"; done
docker ps -a --filter label=com.docker.compose.project=$NEW --format '{{.Names}}'
```

Check: no output. A collision stops the preflight; the owner decides.

### P4. References

Find every live file that names an old resource. Each one gets rewritten in
the phase whose service reads it:

```bash
grep -rIl -i ms1 ~/.config/systemd/user ~/.config/agent-q 2>/dev/null | sort > $BK/before/refs-config.txt
sudo grep -rIl -i ms1 "$OLD_HOME" 2>/dev/null | sort > $BK/before/refs-data-all.txt
grep -il ms1 $BK/before/inspect/*.json | sort > $BK/before/refs-containers.txt
```

`refs-data-all.txt` includes historical records. Put the live entries (the
files P5 names), as absolute old paths, one per line, into
`$BK/before/refs-m3.txt`, `refs-m5.txt`, `refs-m6.txt`, `refs-m7.txt` and
`refs-m8.txt`, by the phase that rewrites them. Put all of them into
`refs-live.txt` too. A container in `refs-containers.txt` cannot be
`rename`d: it is recreated.

### P5. What the repository cannot tell

Look up each of these on the host and write the answer into
`$BK/before/host-facts.md`. Each one is used by a later phase:

1. The live Compose project: `project_dir`, `files`, `env_files` and
   `state_dir` from `$OLD_CFG`. Also: any `COMPOSE_PROFILES`, and whether the
   project directory (a worktree) has `ms1` in its path. If it does, add a
   `path` row and move it with `git worktree move` in M3.
2. The env files and overlay files that name old paths or the old project
   (`AQ_VAULT_DIR`, `AQ_SECRETS_DIR`, `AQ_DASHBOARD_BUNDLE`, overlay `image:`
   pins, volumes with an explicit `name:`, external networks).
3. The supervisor fleet manager. Find its unit (user or system), the script
   path it runs, the manager JSON (`prefix`, `network`, `egress_network`,
   `postgres_container`, `claude_subscription_dir`, `github_profiles_dir`) and
   `recovery` (`state_file`, `server_container`). Also check the owner and mode
   of each of them.
4. The internal-work host: the command that created it, its volumes,
   networks, bind mounts (config directory, native files, login directories),
   restart policy, and any kept previous version. The 2026-11-13 rollout
   created it by hand and connected it with
   `docker network connect aq-ms1_edge aq-ms1-internal-work`.
   Its RUNBOOK.md lives under the data directory.
5. Other standalone containers: the template registry (`127.0.0.1:5138`),
   the worker install gateway, the tunnel. For each, record how it was created,
   its mounts and ports, and which hostnames its configuration uses
   (for example, whether an ingress points at `aq-ms1-server-1`).
6. Worker `aq-node@ms1`: the template unit, the instance drop-ins, the config
   file passed to `aq-worker`, the paths in `service.toml` and `native.json`,
   the sandbox prefix or socket names, the node IDs and the machine key
   (`aq $O --json worker list`). Also `aq-ms1-terminal.service`.
7. The release adapter under `deploy/host-control`. Find what it calls
   (`ms1-release.py`), which artifact and receipt names it reads, and which
   image tags it builds.
8. The worker deploy script and its config: does `ms1-worker-deploy.py`
   accept `--config`? Also its `gateway`, `manifest` and `state_dir` paths.
9. Other units and timers in `units.txt`, and what each one runs.

### P6. Gates

Run these now, and again in M0 on the day of the window. All must hold:

```bash
python3 -I "$OLD_HOME/deploy/bin/ms1-deploy.py" --config "$OLD_CFG" status   # in_flight null, needs_operator false
python3 -I "$OLD_HOME/deploy/bin/ms1-worker-deploy.py" status                # nothing in flight, no held machine
aq $O --json swarm                                                           # running agents 0 (at the window)
aq $O --json session manual list                                             # no running session (at the window)
docker ps -a --format '{{.Names}}' | grep -E -- '-(upgrade|recovery)-backup$'  # no output
```

Also check:

- The manager's `preflight` command
  (`supervisor-service-manager.py <manager JSON> preflight`) prints
  `Supervisor release preflight passed`.
- Its recovery `state_file` (set `STATE_FILE` to that path) has no unfinished
  operation and a promotion:

  ```bash
  sudo python3 -I -c 'import json,sys; s=json.load(open(sys.argv[1])); print([k for k,o in s["operations"].items() if o["stage"]!="verified"], s.get("blocked"), s["promotion"] is not None)' "$STATE_FILE"
  ```

  It must print `[] None True`.
- No attempt on the desktop or the laptop is held, preserved or waiting for a
  release (D4). A lost-attempt release proves its stop with the worker's
  systemd unit name (`StopProof::CgroupTeardown.unit`), so nothing may still
  wait for one under `aq-node@ms1.service` when that unit is renamed.
- No `server-image.yml` run is in progress
  (`gh run list -R aq-platform/aq-server -w server-image.yml -L 3`).

### P7. Size, disk and timing

- From `docker-df.txt`, add up the sizes of all `copy` volumes. Docker
  Desktop's disk needs room for that total again (the copies), plus the largest
  volume once more (the restore checks).
- The disk holding `$BK` needs room for that total (the archives) plus the
  database dumps. Check with `df -h ~` and
  `docker run --rm -v aq-ms1_aq_postgres:/v --entrypoint df "$PG_IMG" -h /v`.
- Time the tools: `vcopy` the largest non-database volume into a scratch
  volume named `timing-check-$D` while the stack runs, then remove the scratch
  volume. A hot copy can differ and is used only for timing. Then time
  `time pgx $OLD-postgres-1 pg_dump -h 127.0.0.1 -U agent_q -d agent_q -Fc > /dev/null`.

Downtime estimate:

- Server down (M1 to M4): about the dump time twice (dump, then restore
  test), plus the time to archive and copy every `copy` volume, plus 15
  minutes.
- Agent work paused (M0 to M9): the server downtime plus the time for M5 to
  M9, with 60 minutes as a planning figure.

Write both numbers into `host-facts.md`.

### P8. The Windows laptop

The laptop (`desktop-7lvb545`) runs a hosted worker install. It reaches the
server through the HTTPS install origin, which this migration does not
change. Inventory it the same way as P1:

- In PowerShell: `Get-ScheduledTask`, `Get-Service` and the
  `%LOCALAPPDATA%`/`%APPDATA%` directories filtered on `ms1`, and
  `wsl.exe -l -v`.
- In its Linux environment: the user units, `~/.config/agent-q/service/*`,
  `~/.local/share/*ms1*`, and `docker ps -a`/`podman ps -a` filtered on `ms1`.

Expected: nothing named `ms1`. Phase B installed it as a hosted profile. If
something is found, it gets a map row. A hosted profile can only be renamed by
a new hosted install with a new enrollment
([automated-deploy.md phase C](automated-deploy.md#phase-c-move-the-desktop-profiles-to-hosted-installs)),
so it is either an owner decision for a separate step or a listed exception.
Record its node IDs and revision.

### P9. Continuity baseline

Recorded at the window, immediately before M1:

```bash
aq $O --json worker list > $BK/before/workers.json
aq $O --json swarm > $BK/before/swarm.json
aq $O --json supervisor list > $BK/before/supervisors.json
aq $O --json session manual list > $BK/before/manual-sessions.json
docker exec $OLD-server-1 aq-server readiness > $BK/before/readiness.txt
```

## Approval checkpoint

The operator gives the owner:

1. This runbook at its merged commit.
2. `sha256sum $BK/name-map.tsv`.
3. `host-facts.md` with the P2 to P8 results.
4. Answers to D1 to D7.
5. The window and the P7 estimate.

The owner approves in a comment on task 8d38f70a that names the runbook
commit and the map's sha256. Nothing below runs before that comment exists.
Any later change to the map, or a failed gate on the day, needs a new approval.

## Migration (only after approval, in the window)

Each phase has a check and its own rollback. "Roll back to Mn" means: run the
rollbacks of every completed phase after Mn, newest first. Before M9 commits,
every rollback is lossless: the old volumes were never written.

### M0. Freeze

1. Save which timers are enabled, then stop the automation:

   ```bash
   for t in $(grep -E '\.timer$' $BK/before/units.txt); do printf '%s\t%s\n' "$t" "$(systemctl --user is-enabled "$t")"; done > $BK/before/timers-enabled.txt
   systemctl --user disable --now $(grep -E '\.timer$' $BK/before/units.txt)
   ```

   Then confirm no deploy service is active
   (`systemctl --user is-active aq-ms1-deploy.service aq-ms1-worker-deploy.service`)
   and rerun the P6 gates.
2. Read `server.owner_availability` and its generation from
   `aq $O --json swarm` (as `deploy.py` does), then turn availability off:

   ```bash
   aq $O swarm availability set --available false --expected-generation <g> --operation-id $(uuidgen) --reason "host rename"
   ```

3. Drain every machine. For each machine in `workers.json` (desktop profiles and
   the laptop) that is taking work, run
   `aq $O worker drain --machine <m> --expected-generation <control.generation>`
   and record it in `$BK/before/drained.txt`.
4. Wait until `aq $O --json swarm` shows 0 running agents, no manual session runs, no
   supervisor is mid-turn and no internal-work run is running. Then take the
   P9 baseline.

Check: the conditions in step 4. Rollback: turn availability on,
`aq $O worker start` each machine in `drained.txt`, and
`systemctl --user enable --now` the timers marked `enabled` in
`timers-enabled.txt`.

### M1. Stop everything that writes

1. Supervisors. Save the enabled conversations from `supervisors.json` to
   `$BK/before/supervisors-enabled.txt`. Stop each one from the dashboard
   (Stop requests a confirmed native stop), then stop the manager's unit. For
   every controller, run `docker update --restart=no`, then
   `docker kill --signal SIGTERM`, and wait until
   `docker inspect -f '{{.State.Status}} {{.State.ExitCode}}'` is `exited 0`.
   A controller that does not exit cleanly stops the migration: inspect it,
   never force it.
2. Internal work, then the other standalone containers with a `recreate` or
   `rename` row:
   `docker update --restart=no <c> && docker stop <c>`.
3. `systemctl --user stop aq-ms1-terminal.service aq-node@ms1.service`, and any
   other service rows from P5.
4. The stack, keeping PostgreSQL running:

   ```bash
   aqc "$OLD_CFG" $OLD stop $(aqc "$OLD_CFG" $OLD config --services | grep -vx postgres)
   pgx $OLD-postgres-1 psql -h 127.0.0.1 -U agent_q -d postgres -XAt -c "SELECT count(*) FROM pg_stat_activity WHERE backend_type = 'client backend' AND pid <> pg_backend_pid()"
   ```

Check: the count is `0`. Every container in `containers.txt` except
`$OLD-postgres-1` is stopped, and every unit from step 3 is inactive.

Rollback: start the stack (`aqc "$OLD_CFG" $OLD up -d --no-build --pull never`).
For the standalone containers and controllers, run `docker update --restart`
with the policy saved in their `inspect/*.json`, then start them. Start the
units and the manager, restart the stopped supervisors from the dashboard, then
roll back M0.

### M2. Backup, and verify it before anything changes

```bash
pgx $OLD-postgres-1 psql -h 127.0.0.1 -U agent_q -d postgres -XAt -c "SELECT datname FROM pg_database WHERE NOT datistemplate AND datname <> 'postgres' ORDER BY 1" > $BK/dumps/databases.txt
pgx $OLD-postgres-1 pg_dumpall -h 127.0.0.1 -U agent_q --globals-only > $BK/dumps/globals.sql
while read -r db; do
  pgx $OLD-postgres-1 pg_dump -h 127.0.0.1 -U agent_q -d "$db" -Fc < /dev/null > "$BK/dumps/$db.dump"   # exec -i must not eat the list
  counts $OLD-postgres-1 "$db" > "$BK/dumps/$db.counts"
done < $BK/dumps/databases.txt
sha256sum $BK/dumps/* > $BK/dumps.sha256
aqc "$OLD_CFG" $OLD stop postgres && docker update --restart=no $(cat $BK/before/containers.txt)
```

Restore test of the dumps, in a throwaway PostgreSQL with no network. Its name
must not start with `aq`:

```bash
docker run -d --name restore-check-$D --network none -e POSTGRES_HOST_AUTH_METHOD=trust "$PG_IMG"
until docker exec restore-check-$D pg_isready -U postgres -h 127.0.0.1; do sleep 2; done
docker exec -i restore-check-$D psql -U postgres -X -q < $BK/dumps/globals.sql   # "role … already exists" for postgres is expected
while read -r db; do
  docker exec -i restore-check-$D pg_restore -U postgres --create -d postgres --exit-on-error < "$BK/dumps/$db.dump"
  docker exec -i restore-check-$D psql -U postgres -d "$db" -X -At -v ON_ERROR_STOP=1 < $BK/tools/counts.sql | diff - "$BK/dumps/$db.counts" && echo "$db restores with identical row counts"
done < $BK/dumps/databases.txt
docker rm -f restore-check-$D
```

Archive every `copy` volume cold. The old volumes stay as they are and are
the first copy of the backup:

```bash
awk -F'\t' '$1=="volume" && $4=="copy" {print $2}' "$MAP" | while read -r v; do varchive "$v"; tar -tf "$BK/volumes/$v.tar" > /dev/null && echo "$v archive lists"; done
tar -C ~ -cf $BK/config-before/home-config.tar .config/systemd/user .config/agent-q
sudo tar -C / -cf $BK/config-before/live-files.tar $(sed 's#^/##' $BK/before/refs-live.txt)
```

Check: every database prints `restores with identical row counts`; every volume
prints `archive lists`; `sha256sum -c $BK/dumps.sha256` passes. Run
`vrestorecheck` for every archive before M9 commits. It may run alongside M4 to
M8, and every volume must print `archive restores identically`.

Rollback: none needed, the backup only adds files. The stack is stopped; to
abort here, roll back M1.

### M3. Data directory and deploy configuration

```bash
mv "$OLD_HOME" "$NEW_HOME"
cp -p "$OLD_CFG" "$NEW_CFG"
names rewrite "$BK/config-before" "$NEW_CFG" $(names map "$(cat $BK/before/refs-m3.txt)")   # env files and overlays (P5.2), at their new paths
mv "$OLD_CFG" "$BK/retired/"
```

`refs-m3.txt` holds the P5.2 files; `names map` turns their old paths into the
new ones. If the project
directory has a `path` row (P5.1), run `git worktree move <old> <new>` and
include the new path in the rewrite.

Install `deploy.py` from main as in
[automated-deploy.md A4](automated-deploy.md#phase-a-server), into
`$NEW_HOME/deploy/bin/`. Then move `ms1-deploy.py` to `$BK/retired/`.

Check:

- The diff shows only mapped names.
- `toml "$NEW_CFG" compose project_name` prints `aq`.
- `toml "$NEW_CFG" deploy state_dir` and the `files` and `env_files` lie
  under `$NEW_HOME` or the project directory.
- `grep -il ms1 "$NEW_CFG" $(names map "$(cat $BK/before/refs-m3.txt)")` prints
  only files whose remaining lines are listed exceptions.
- `aqc "$NEW_CFG" $NEW config --quiet` exits 0.

Rollback:

1. Move `ms1-deploy.py` back from `$BK/retired/`.
2. Restore the rewritten files from `$BK/config-before`, with `cp -p`.
3. `mv "$BK/retired/ms1-deploy.toml" "$OLD_CFG"`, then `rm "$NEW_CFG"`.
4. Move the worktree back, if it was moved.
5. `mv "$NEW_HOME" "$OLD_HOME"`.

### M4. Core stack under the project `aq`

```bash
docker volume ls -q --filter label=com.docker.compose.project=$OLD | while read -r v; do
  vcopy "$v" "$(names map "$v")" || break
done
aqc "$NEW_CFG" $NEW up -d --no-build --pull never postgres
until docker exec $NEW-postgres-1 pg_isready -h 127.0.0.1 -U agent_q -d agent_q; do sleep 2; done
while read -r db; do counts $NEW-postgres-1 "$db" | diff - "$BK/dumps/$db.counts" && echo "$db identical"; done < $BK/dumps/databases.txt
aqc "$NEW_CFG" $NEW up -d --no-build --pull never
docker exec $NEW-server-1 aq-server readiness
docker exec $NEW-server-1 aq-server dependency-readiness --vault /vault
python3 -I "$NEW_HOME/deploy/bin/deploy.py" --config "$NEW_CFG" status
```

The row counts are compared before the server starts, because the server
writes on startup.

Check:

- Every volume prints `identical` and every database prints `identical`.
- Readiness names the revision in `before/readiness.txt` with `database: ok`,
  and dependency readiness reports `ready`.
- `docker ps -a --filter label=com.docker.compose.project=$NEW --format '{{.Label "com.docker.compose.service"}} {{.Image}}'`
  lists the same services and images as the old project.
- `docker network ls` shows `aq_edge` and `aq_database`.
- `status` adopts the running server: `current.revision` is the live
  revision, `in_flight` and `needs_operator` are null.
- The dashboard loads on `$API`.

Availability stays off and the machines stay drained.

Rollback: `aqc "$NEW_CFG" $NEW down` (never `-v`), then roll back M3. Start
the old stack with `aqc "$OLD_CFG" $OLD up -d --no-build --pull never`. The new
`aq_*` volumes are kept for inspection. A retry needs them empty: remove them
with `docker volume rm` before the next `vcopy`, never after M9.

### M5. Internal work and other standalone containers

For each container row, as approved in P2:

- `rename`: `docker rename <old> <new>`, then restore its restart policy and
  start it if it was running.
- `recreate`:
  1. `vcopy` its volumes.
  2. `names rewrite` its configuration files (P5.4 and P5.5).
  3. Print the mapped create command with `names map "<recorded command>"`,
     review it, run it, and start the container.
  4. Connect the networks it had, using the mapped names.
  5. Run `names compare $BK/before/inspect/<old>.json <new>`.

The internal-work host is `aq-internal-work`. Its `homes` and `scratch` volumes
keep root ownership and modes 0711/0755 through the copy (the manifest
compares owners and modes). Its `/config/internal.json` and login files stay
root-owned 0600: `mv` and `names.py` keep owner and mode.

Check:

- `compare` prints `identical after mapping` for each container. The only
  allowed differences are names that the map changes.
- `docker logs aq-internal-work` shows no `claim failed` or `run failed`.
- The registry answers on its old port with the same digests.
- The gateway serves `install/<sha256>`.
- The tunnel reaches the dashboard through the HTTPS origin.

Rollback: `docker rm -f` the new containers (their volumes are kept), and
`docker rename` back the renamed ones. The old containers start again only
after M4 and M3 are rolled back, because they use the old network and paths.

### M6. Supervisor fleet

1. Rewrite the manager JSON and its unit (P5.3) with `names` (the
   `sudo` form if it is root-owned). That covers `prefix` `aq-supervisor-`,
   `network`, `egress_network` if it is old, `postgres_container`
   `aq-postgres-1`, and `recovery.server_container` `aq-server-1`. It also
   covers the canonical new paths of `claude_subscription_dir`,
   `github_profiles_dir` and `state_file`. The manager refuses
   non-canonical paths, so no symlink to the old directory may be used.
2. For each `aq-ms1-supervisor-<conversation>` controller in `containers.txt`,
   `vcopy` its `-state`, `-homes` and `-workspace` volumes to the
   `aq-supervisor-<conversation>-…` names. The scope label on `-state` is
   copied with it.
3. Write the manager's unit under its new name (rename row): copy the old
   file, `names rewrite` the copy, run `systemctl --user daemon-reload`
   (`sudo systemctl` for a system unit), and move the old file to
   `$BK/retired/`.
4. `supervisor-service-manager.py <manager JSON> preflight` must print
   `Supervisor release preflight passed`.
5. Start the manager unit. Restart one conversation from
   `supervisors-enabled.txt` from the dashboard. The manager creates
   `aq-supervisor-<conversation>` on the copied volumes
   (`docker volume create` reuses an existing volume) and logs
   `Created supervisor: <conversation>`.
6. `names compare $BK/before/inspect/aq-ms1-supervisor-<c>.json aq-supervisor-<c>`
   prints `identical after mapping`. Then restart the remaining conversations.

The supervisor's identity does not change. Its scope is the conversation UUID
(label `io.agent-q.supervisor.scope`). It leases its login from the server and
keeps its native harness sessions in `-homes` and its controller state in
`-state`. Only the container and volume names change.

Check:

- One running `aq-supervisor-<c>` per enabled conversation, and no new
  `aq-ms1-supervisor-*` container.
- The recovery journal is still `[] None True`.
- The manager logs no recovery incident.

If the manager reports an incident or does not create a controller, stop:
stop that conversation and inspect.

Rollback:

1. Stop the conversations from the dashboard and stop the new manager unit.
2. For each new controller, run `docker update --restart=no`, then SIGTERM,
   then `docker rm` it. The new volumes are kept.
3. Restore the manager JSON from `$BK/config-before`, delete the new unit
   file, move the old unit back from `$BK/retired/`, and run `daemon-reload`.

Supervisors then stay stopped. Running them again on the old names needs M5 to
M3 rolled back too, then `docker update --restart` with the saved policy,
`docker start` of the old controllers, and the old manager unit started.

### M7. Desktop worker and terminal

1. `mv ~/.config/agent-q/service/ms1 ~/.config/agent-q/service/aq` and
   `mv ~/.config/systemd/user/aq-node@ms1.service.d ~/.config/systemd/user/aq-node@aq.service.d`.
2. `names rewrite` the profile's configuration files and drop-ins (P5.6). Also
   write `aq-terminal.service` from `aq-ms1-terminal.service` (copy, then
   rewrite) and move the old file to `$BK/retired/`.
3. Run the worker's own configuration check with the config file the unit
   passes: `<runtime>/aq-worker --config <file> check-native`.
4. Switch the units:

   ```bash
   systemctl --user daemon-reload
   systemctl --user disable aq-node@ms1
   systemctl --user enable --now aq-node@aq aq-terminal
   ```

Check: `aq $O --json worker list` shows the same node IDs as `workers.json`,
online, with the same revision and a fresh inventory. The machine is still
drained.

If D1 chose phase C instead, follow it here and record the new node IDs.

Rollback:

1. `systemctl --user disable --now aq-node@aq aq-terminal`.
2. Move both directories back and restore the rewritten files from
   `$BK/config-before`.
3. Move `aq-ms1-terminal.service` back from `$BK/retired/`.
4. `systemctl --user daemon-reload`, then `enable --now aq-node@ms1` (and the
   old terminal service, if it was enabled).

### M8. Automation units and the release adapter

1. For each remaining unit row (`aq-ms1-deploy.*`, `aq-ms1-worker-deploy.*`,
   `aq-ms1-provider-usage.*` and the others from P5.9), copy the unit to its
   new name and `names rewrite` it. `aq-deploy.service` runs
   `%h/.local/share/aq/deploy/bin/deploy.py apply`, whose default config is
   `deploy.toml`. `aq-worker-deploy.service` keeps calling
   `ms1-worker-deploy.py` (a listed exception), at the new path. Rewrite the
   paths in its config.
2. Move the old unit files to `$BK/retired/`, run
   `systemctl --user daemon-reload`, and enable `--now` the new names of the
   timers marked `enabled` in `timers-enabled.txt`
   (`names map "$(awk '$2=="enabled"{print $1}' $BK/before/timers-enabled.txt)"`).
3. D7. Install `scripts/release-pair.py` from main beside the adapter
   (`deploy/host-control/release-pair.py`). Edit the adapter to call it and to
   read `release-<sha>-<attempt>` / `release.json`, with image tags
   `aq-supervisor-base:sha-*`. Save the adapter to `$BK/config-before` first
   and review the diff. `ms1-release.py` stays until the follow-up.

Check:

- `systemctl --user list-timers` shows the new timers, and none named `ms1`.
- After the first tick, `journalctl --user -u aq-deploy -n 20` says
  `server already runs <revision>`.
- `ms1-worker-deploy.py status` lists the laptop with its receiver.
- The adapter's next preparation reads the `release-*` receipt. If it fails,
  the legacy receipt is still published.

Rollback: disable the new timers, move the new unit files out, move the old ones
back from `$BK/retired/`, `daemon-reload`, enable the old timers, and restore
the adapter from `$BK/config-before`.

### M9. Commit and verify

1. Turn availability on, with its current generation. Run `aq $O worker start`
   for each machine in `drained.txt`, using its new name if D1 changed it.
2. From an aq-server checkout, run
   `python3 scripts/e2e-queued-task.py --machine <m>` for the desktop and for the
   laptop. Each exits 0 with a conclusion.
3. Supervisors: in one restarted conversation, send a message. It answers
   with the context it had before the migration (same conversation ID, earlier
   turns visible). Every conversation in `supervisors-enabled.txt` is
   running again.
4. Internal work: the runs list (`/api/internal-work/`) shows runs claimed
   after M5, and none with `runner did not report`.
5. Tasks that were open before M0 are still open with the same state. Their
   next attempt is offered. Manual sessions start on the desktop.
6. Every `vrestorecheck` from M2 has passed.
7. Run the after-inventory:

   ```bash
   docker ps --format '{{.Names}}' | grep -i ms1 > $BK/after/running-containers.txt
   docker ps -a --format '{{.Names}}' | grep -i ms1 > $BK/after/containers.txt
   docker volume ls -q | grep -i ms1 > $BK/after/volumes.txt
   { systemctl --user list-units --all --no-legend; systemctl --user list-unit-files --no-legend; sudo systemctl list-units --all --no-legend; } | grep -i ms1 > $BK/after/units.txt
   find ~/.config ~/.local/share ~/.local/bin -maxdepth 3 -iname '*ms1*' 2>/dev/null > $BK/after/paths.txt
   ```

   Check: `running-containers.txt` and `units.txt` are empty. The other files
   name only [listed exceptions](#what-keeps-ms1-after-the-migration):
   the retained old containers and volumes, the worker deploy files and the
   historical files. Write each remaining entry with its reason into
   `$BK/after/exceptions.tsv`.

Then post the commit point on task 8d38f70a: the time, the e2e results, the
exceptions file and the `$BK` path.

After the commit, the new volumes hold newer data than the backup, so a
rollback is no longer lossless. Prefer fixing forward. A reverse rename is a
new owner-approved run of this runbook with the old and new names swapped. It
first archives and removes the retained old volumes, because their names
would be the targets. Restoring the pre-migration backup instead loses every
change since M1, and only the owner can choose that.

### M10. Cleanup (only after the owner releases the backup in writing)

1. Remove the stopped old containers and the old networks, then the old
   volumes:

   ```bash
   awk -F'\t' '$1=="container" && ($4=="recreate" || $4=="retire") {print $2}' "$MAP" | xargs -r docker rm
   awk -F'\t' '$1=="network" && ($4=="recreate" || $4=="retire") {print $2}' "$MAP" | xargs -r docker network rm
   awk -F'\t' '$1=="volume" && ($4=="copy" || $4=="retire") {print $2}' "$MAP" | xargs -r docker volume rm
   ```

2. Remove the `retire` paths and the old image tags (`docker image rm <tag>`;
   images in use keep their content), then `$BK`.

Check: the P1 inventory now lists only `keep` rows.

## Retained-backup rule

The pre-migration backup consists of the database dumps, the volume archives,
the configuration archives in `$BK`, and the untouched old volumes. Nothing in
this runbook or in `deploy.py` prunes it: `$BK` is outside
`deploy/backups`. It stays until the owner releases it in a task comment.
M10 runs only after that comment.

## Post-approval checklist (operator phase; all pending)

The original rollout criteria of task 8d38f70a:

- [ ] 1. A runbook covering names, order, backup, downtime and rollback is
  approved by the owner. Evidence: the approval comment naming this runbook's
  commit and the name map's sha256.
- [ ] 2. After the migration, no running container, volume, systemd unit or data
  path on the desktop host has `ms1` in its name, or each exception is listed
  with the reason. Evidence: M9 step 7 and `$BK/after/exceptions.tsv`.
- [ ] 3. Server, workers, supervisors, internal work and the dashboard are
  healthy afterwards, and a task completes end to end. Evidence: M4, M5, M6
  and M7 checks, and M9 steps 2 to 5.
- [ ] 4. The pre-migration backup is kept until the owner releases it.
  Evidence: [retained-backup rule](#retained-backup-rule); M10 not run before
  the release comment.

## Follow-ups after M9

- Stop publishing `ms1-release-*` / `ms1-release.json` and remove
  `scripts/ms1-release.py` (b7d2e4a1 deferred this until this migration).
- Remove the old-name compatibility once no host configuration uses it:
  - the `aq-ms1-supervisor-` prefix accepted by
    `scripts/supervisor-service-manager.py`;
  - the old-host settings in
    [deployment-name-audit.md](deployment-name-audit.md#existing-host-configuration).

  The stored identity alias in `crates/aq-profiles` stays as long as stored
  profiles use it.
- aq-worker: rename `ms1-worker-deploy.py`, its config and
  `ms1-definitions` in its own `drop-ms1` ticket. Then rename the installed
  script and config here.
