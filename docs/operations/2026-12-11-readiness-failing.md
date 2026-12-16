# December 11 readiness FAILING while health is ok

On boot 35a69f94 (6c648d12), about 16:30 to 16:50 UTC, the combined host readiness check (database and playbook driver) reported FAILING. At the same time:

- `server.status` reported health `ok`;
- the playbook driver was active with no held events;
- PostgreSQL had no lock waits;
- two sessions were `idle in transaction` (ClientRead).

Workers also got `503 deadline 15s` from `/v1/agent/workspace/targets`, and main sync deferred five projects with `source_git_operation_failed` (task d71e4a92).

## Readiness

- `server.status` reads no dependency. Its `health` is the constant `"ok"` (`crates/aq-server/src/admin_api.rs`, `status`), so it cannot disagree with PostgreSQL.
- `/readyz` and `/dependency-readyz` ran `SELECT 1` with a 2 s limit on `Store::control_view()` (`crates/aq-server/src/readiness.rs`). That is the reserved pool for worker control requests: 16 connections and a 2 s acquire (`crates/aq-server/src/store.rs`, `initialize_pools`). The ping counts its own acquire, so a control pool without a free connection made it report `database: error`. The deploy helper and host control only accept `database: ok` (`crates/aq-host-control/src/host.rs`, `probe`), and the combined check failed with it.
- The worker poll starts a background offer assembly on the same control pool (`crates/aq-server/src/profiled_execution/producer/workflow.rs`, `poll_slot` and `offers`). Each assembly that exports a source holds an owner transaction on that pool from `source_exports::orphans::own_offer` until the offer is linked or released. Up to half the control connections can be owners (`offer_export_owners`). The owner sets `idle_in_transaction_session_timeout=0` (`orphans.rs`, `own_operation` and `try_own_operation`). The session then stays `idle in transaction` (ClientRead) with no bound through the source read, the export (35 s plus a 25 s read), the source recheck (a main sync can wait up to `git_transfer_timeout_ms`, 10 minutes by default) and publication. These are the two `idle in transaction` sessions. Together with ordinary control traffic, they kept the control pool full while PostgreSQL itself answered at once.

The fix:

- Readiness pings on its own pool `aq-readiness`: 2 connections (`aq_machine_control::connections::READINESS_POOL`), 1 s acquire, 1 s statement timeout. Request and background work never use it, so load no longer reads as an unavailable database. A database that refuses sessions still fails the probe.
- The export owner's idle bound is `orphans::OWNER_IDLE` (15 minutes), no longer `0`. PostgreSQL ends a session left idle longer, and the advisory lock goes with it. Before publishing, the producer confirms the owner (`orphans::confirm_owner`). A lost owner refuses that publication, and a later poll owns the operation again. The orphan reaper still waits `source_export_orphan_age_ms` (1 hour by default) before it releases a reservation.

## Workspace targets

`task.workspace.targets` (`crates/aq-server/src/project_bindings/workspace.rs`, `targets`) checked every project binding and every access mode one after another. For each pair it selected the source (`workspace/source.rs`). For a delivery-enrolled project, that called `MainFollower::current`. That call runs `repo.retain_ref` through aq-git whenever the recorded head is older than `main_freshness_ms` (30 s). Main sync records a head every `main_sync_interval_ms` (60 s), so the record is stale for half of each interval. Each refresh may wait up to `git_transfer_timeout_ms`. A few enrolled projects with failing or slow main syncs therefore push one listing past the general lane's 15 s deadline.

Discovery now reads the latest recorded head without refreshing it (`source::Purpose::Discovery`). It checks the source once per target, not once per access mode, and checks four targets at a time. A target still unchecked after 10 s is left out with a warning. The request path is unchanged: `task.workspace.request` still refreshes and retains a current head.

## main sync `source_git_operation_failed`

This cause does not share the database or pool cause. `sync_bound` (`crates/aq-delivery/src/main_sync/follower.rs`) touches PostgreSQL only after aq-git answers. A database error maps to `source_database`, and a socket failure or timeout maps to `git_transport` (`main_sync.rs`, `source_failure`). `source_git_operation_failed` comes only from `GitReadRefused`, which means aq-git answered `repo.retain_ref` with an error that is not a retryable pending refusal. The deferral log drops aq-git's error code, so the remote cause cannot be determined from the server. Follow-up task 89864a78 records the code and finds the cause. Discovery no longer adds `repo.retain_ref` load on aq-git.

## Regression coverage

- `it_server` `readiness::readiness_survives_held_request_pools_and_fails_without_the_database` holds every general, report and control connection, with the control connections idle in transaction. It asserts that `/readyz` and `/dependency-readyz` stay ok. Then the database refuses connections and its sessions are terminated, and both report `database: error`.
- `it_profiled` `profiled_source_exports::an_idle_export_owner_is_ended_by_its_bound_and_publication_sees_the_loss` asserts the owner's bound. It also asserts that PostgreSQL ends an owner idle past its bound, that `confirm_owner` then fails and that the lock is free.
- `it_access` `agent_route_grants::workspace_targets::concurrent_discovery_stays_inside_its_deadline_while_main_sync_stalls` sends eight concurrent listings over six enrolled projects with stale main sync records, while aq-git never answers `repo.retain_ref`. Every listing must return all six targets with no `repo.retain_ref` call, and the batch must finish within 10 s.
