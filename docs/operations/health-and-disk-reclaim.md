# Standing health check and disk reclaim

Self-repair plan tasks R25 and R34. Several states went unnoticed for days in
December 2026 because nothing looked for them. The standing health check
looks for them on every supervisor digest. At its disk threshold AQ can also
delete what is safe and report what is left; that half is off by default.

## The health check

One read: `platform.diagnostics` (global supervisor and owner) returns the
findings as `health`. The same findings are in every supervisor digest under
"Standing health checks": the global digest holds the checks about AQ itself,
a project's digest holds the ones about its own work. Each finding names the
command that clears it.

| Finding | Meaning | Setting (0 = off) | Cleared by |
| --- | --- | --- | --- |
| build behind main | The server or a worker runs a commit that its repository's main has left | `health_build_behind_ms` (1 day) | `server.release_checks` then `server.deploy`; `worker.rollout.start` |
| slot held | A worker reports a slot as unavailable for this long | `health_slot_held_ms` (1 hour) | `worker.hold_diagnosis.request`, then `worker.slot.release` |
| unpushed work not retained | A run with an agent turn was settled with its unpushed work given up | `health_lost_work_ms` (1 day, the window read) | Must stay at zero: read `attempt.activity` and `task.work`, file one fix task |
| run ended with no result report | A started run with a turn stopped without a result report and was not cancelled | `health_lost_work_ms` | The same |
| disk space low | The server's host or a worker machine has less free space | `health_disk_free_bytes` (64 GiB) | The reclaim below; `host.exec` for more |
| disk space low (`central home`) | The host home disk has less free space | `health_home_disk_free_bytes` (64 GiB) | Periodic pre-deploy retention below; `host.exec` for more |
| question pending on a closed task | A pending question whose task AQ completed after it was asked | none | `question.answer` |

A playbook whose saved text is newer than its active run is the digest finding
"Playbook edits not in force" and is not repeated here.

The Settings are in the `supervisor` group
(`global.supervisor_limits.<name>`). `health_disk_free_bytes` is deliberately
far above the node limit `sandbox_headroom_bytes` (32 GiB), under which no
agent starts.

Known limits:

- The server's build is read from its newest succeeded `server.deploy`. A
  server started another way is not seen.
- The session host, the Git service and host control do not report their
  build to the server, so they are not checked.
- "Closed" means AQ confirmed the task's completion. A task closed in Graph by
  hand is not seen.

## Disk reclaim on the server's host

Off by default: `reclaim_interval_ms` is 0 and AQ orders nothing. Before
switching it on, read the first known limit below: the disk that causes an
order has to be the disk the reclaim can free.

With `reclaim_interval_ms` above 0 (for example 600000, 10 minutes), the
server compares its own disk sample with `health_disk_free_bytes` every 5 s.
Under it, and at most once per interval, it writes an order into the
host-control spool: `<spool>/requests/<operation_id>.reclaim`. `aq-host-control`
carries it out and answers in `<spool>/receipts/<operation_id>.reclaim`. The
server stores the order and the answer in `disk_reclaims` (the newest 1000),
and the "disk space low" finding prints what the last reclaim freed and what
it left, with the reason.

The policy is in the order, so it is a Setting, not a host file:

| Setting | Default | Meaning |
| --- | --- | --- |
| `reclaim_dumps_kept` | 3 | Generic database dumps kept per dump directory; 0 keeps all |
| `reclaim_predeploy_dumps_kept` | 5 | Release-script dumps kept periodically; current and previous deploy backups are also protected |
| `reclaim_old_ms` | 1 day | A build folder goes when nothing in it was written for this long, and images older than this go; 0 keeps all |

What the host may touch is in the host file, because only the host knows its
paths:

```toml
[reclaim]
# A path on the filesystem to free.
volume = "/srv/aq"
# Directories whose children are worktrees.
worktree_roots = ["/srv/aq/worktrees"]
# Directories of pre-deploy database dumps (`*.dump`, up to two levels down).
dump_dirs = ["/srv/aq/deploy-backups"]
# Prints one absolute path per line that running containers use. Required
# with worktree_roots: a container that runs a binary out of a build folder
# is not visible to the host any other way.
live_paths = ["/usr/local/bin/aq-host-live-paths"]
# Optional: removes old images; {old_hours} is reclaim_old_ms in hours.
images = ["docker", "image", "prune", "--all", "--force", "--filter", "until={old_hours}h"]
```

`volume` must be on the filesystem the server's own sample measures (the one
holding its data directory). Without `[reclaim]` the host answers
`not_configured` and deletes nothing. The spool keeps only the newest answer:
the host deletes the earlier ones when it answers the next order.

Known limits:

- The order is caused by the server's own sample alone, and the host does not
  compare its `volume` with the Setting. Where the server's data directory is
  a container volume on another disk than the worktrees and dumps (Docker
  Desktop keeps volumes and images on its own disk), a low container disk
  orders a reclaim of worktrees and dumps that cannot free it, and a low
  worktree disk needs the separate host home-disk sample. On such a host
  only `images` frees the Docker disk.
- The `images` example removes every image no container uses, tagged ones
  too, once it is older than `reclaim_old_ms`. That includes a previous
  release kept for a rollback and a locally built image nothing runs at the
  moment. Drop `--all` to remove only untagged images.
- Generic dumps are kept by file time across a whole dump directory, its
  subdirectories included. Release-script `agent_q-before-*.dump` files are
  excluded and handled by [protected periodic retention](host-control.md#home-disk-and-pre-deploy-dump-retention)
  using `reclaim_predeploy_dumps_kept` (default 5), including above disk thresholds.

A worktree's `target` folder is deleted only when all of these hold:

- it carries cargo's `CACHEDIR.TAG`;
- no running process has its working directory or executable in the worktree;
- no path from `live_paths` is inside the worktree or contains it;
- nothing in the folder was written within `reclaim_old_ms`.

If `live_paths` fails, every build folder is kept and the answer says so. The
worktree's sources are never touched.

`live_paths` for Docker can be a script that prints
`com.docker.compose.project.working_dir` and each bind mount source of
`docker ps -q`.

## Disk reclaim on a worker machine

A worker deletes its own confirmed-kept slot data, build caches and dangling
images at its launch limit. Stopped sandbox containers are the larger part
(138 of them held 288 GB on 2026-12-24), and only the server knows whether an
attempt still holds its task. The server answers that:

```
POST /v1/worker/storage/reclaimable        (node credential)
{"attempts": ["<attempt id>", ...]}        at most 1024

{"reclaim_below_bytes": 68719476736, "released": ["<attempt id>", ...]}
```

`released` lists the asked attempts of this machine's nodes that no longer hold
their task. An attempt the server does not know is not listed. It says only
that the task has moved on. It does not say the attempt's work is kept: on
2026-12-25 three attempts whose slot the worker held as
`result_source_retention_failed` no longer held their task. The worker must
keep the sandbox of a slot it still holds and of a source it still owes.
`reclaim_below_bytes` is `health_disk_free_bytes`. The worker's half (asking
for the attempts of its stopped containers and removing the released ones when
free space is under `reclaim_below_bytes`) is not built yet.
