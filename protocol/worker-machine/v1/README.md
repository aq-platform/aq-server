# worker-machine/v1

The machine load report a worker posts to aq-server (spec 0007 section 6).
`schema.json` is generated from `aq_swarm::machine::MachineReport` by the test
`worker_machine_schema_matches_protocol` in `aq-swarm` when `AQ_WRITE_PROTOCOL=1`
is set. `check.py` validates the fixtures and a few invalid cases.

## Route

`POST /v1/worker/machine` on the worker listener, with the node bearer
credential (`Authorization: Bearer aqn_...`) and a JSON `MachineReport` body.
Success is `200 {"recorded": true}`. An invalid report gets `400`; an unknown
or revoked credential gets the same errors as the heartbeat. An older server
answers 404, and the worker keeps its interval.

The worker posts every 15 s.

## Fields

- `schema_version`: 1.
- `machine.key`: 1-63 characters of `[a-z0-9-]`, not starting with `-`. Nodes
  that report the same key form one machine. Absent: the node is its own machine.
- `machine.label`: display name, 1-64 characters, no control characters.
- `machine.kind`: `local` or `cloud`.
- `observed_at_ms`: worker clock, milliseconds since the Unix epoch. The server
  uses its own receive time for freshness.
- `source`: `linux` (the machine's own load) or `windows_host` (the Windows
  host's load, read on a WSL2 worker).
- `host_probe`: `not_applicable`, `fresh`, `stale` or `missing`.
- `logical_cpus`: 1-4096.
- `memory_total_bytes`, `memory_used_bytes`: bytes, used at most total.
- `cpu_busy_bps`: CPU busy in basis points, 0-10000.
- `disk_total_bytes`, `disk_free_bytes`: both present or both absent, free at
  most total.
- `disk_capacity`: optional; the node's free bytes, its launch floor and reclaim
  margin, and its use by category. An unknown measurement is `null`, not zero.
  The server keeps it on the stored report and does not use it yet.
- `sandbox_admission`: present only while the machine cannot admit a sandbox and
  rechecks automatically. `code` is 1-64 characters of `[a-z0-9_]`
  (`sandbox_disk_headroom_unavailable`, `sandbox_daemon_unavailable`,
  `sandbox_headroom_unreported`, `native_journal_disk_headroom_unavailable`, ...);
  `since_ms` is when the current code started, on the worker clock, at most
  `observed_at_ms`; `available_bytes` and `required_bytes` (both or neither) give a
  disk shortfall. Any slot's deferral is the machine's: its slots share one disk and
  daemon.

## Server use

A fresh report's `sandbox_admission` makes every node of the machine (the nodes
sharing its machine key) ineligible with `sandbox_admission_deferred` in the
capacity and swarm reads, with no idle slots. Deferred for longer than the
Settings value `node-limits` `admission_deferral_attention_ms`
(`observed_at_ms - since_ms`), it is an overview attention item.

A report is fresh when received within 60 s. A sample is stored only when the
node's newest sample is at least 5 s older; the latest report is updated subject
to the slot-snapshot ordering fence below. The 15-minute average is the mean
of the samples received in the last 900 000 ms. Memory is stored as basis
points of used over total.

The worker pins this directory by digest.

Multi-agent nodes (spec 0015) retain this report unchanged: one machine report
and inventory stream per node/boot, shared by its slots. A machine can contain
several enrolled nodes. The node's authoritative slot count arrives in a schema-2
`/v1/worker/control` response as `slots`; schema 1 has no new fields. Native poll
selects its one-based slot with `aq-node-slot`; registration advertises awareness
with `aq-node-slots`. Manual session replies pin the server's logical allocation
in `session.spec.node_slot`. Machine CPU/RAM facts never release an occupied slot.

## Optional node slot availability

`slot_availability` is an optional complete journal snapshot with `node_id`,
`boot_id`, `observed_at_ms` (equal to the enclosing report time), and
`unavailable`: an array of `{slot, code, since_ms}`. Slots are one-based,
1–1024; at most 1024 entries. Codes use 1–64 lowercase letters, digits or
underscores, for example `local_recovery`; `since_ms` is at most the report
observation time. Duplicate slot identities count once. An empty array is an
explicit all-clear. Omission means unknown worker-source coverage, not all-clear.

The authenticated node must match `node_id` and `boot_id` must match its current
execution registration. A mismatched report is rejected. Within one boot an
older or equal observation cannot replace or refresh a newer snapshot. A new
boot can start with an earlier clock. Slot reports never propagate through a
machine key: two enrolled nodes on one machine retain independent availability.

The server uses receive time for a 60-second freshness window. Expired reports
and reports from a superseded boot do not block slots. Fresh unavailable slot
identities are unioned with execution and manual-session claims; legacy or
unbound claims block the whole node. Free siblings remain offerable. Reports
never release server claims. Dashboard capacity and swarm expose the union,
worker-source state, receive age, and the original reasons/since-times under
`slots.availability`. Without fresh coverage the fleet idle total is unknown,
while node counters retain the known server-claim view. The automatic supervisor
digest refreshes the same slot observations every sweep; no owner refresh is
required. The producer should replace this snapshot on each normal machine
report and send a newer empty snapshot when recovery clears.
