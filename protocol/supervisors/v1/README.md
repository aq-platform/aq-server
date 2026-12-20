# Supervisor observability (P11)

`GET /api/supervisors`, with persistent sessions, retains its existing
response envelope and adds the following fields to each supervisor row.
`list.example.json` is the dashboard contract fixture, checked against the
server by `it_dashboard::supervisor_turns::stream::list_matches_the_dashboard_contract`.

| Field | Type | Meaning |
| --- | --- | --- |
| `phase` | string | Session phase, `unavailable` for stale or absent heartbeat, `stopped` for a disabled supervisor without a live session, or `degraded` while the controller is alive (fresh heartbeat) but its steps fail. A successful step returns it to the session phase. |
| `last_error` | string or null | While `degraded`: the failing controller stage, how many steps failed in a row and since when (fixed text, never settings values or native output). Null otherwise. |
| `running_since_ms` | integer or null | Retained session start time while its recorded phase is running. |
| `restarts` | integer | Session restart count; zero before first start. |
| `unread_count` | integer | Inbox messages not acknowledged as read, including delivered messages. |
| `open_findings` | integer | Number of findings in the latest digest; zero without a digest. |
| `last_command` | object or null | Newest `supervisor_actions` audit row, ordered by time then audit ID; null before the first command. The example shows its command, decision and time; production includes the remaining audit columns. |

Owner terminal viewing reuses the manual terminal protocol:

1. POST `/api/supervisors/{id}/terminal/connect` with `client_id` and optionally
   `expected_generation` to acquire/renew a viewer lease.
2. Open `/api/supervisors/{id}/terminal/live?client_id=...&generation=...&read_only=true`
   as a websocket with the configured browser Origin. Frames follow the live
   terminal stream contract `protocol/terminal-stream/v1/README.md` (version 1):
   the pane's exact geometry comes in the `ready` frame, which is re-sent when
   the pane size changes, and a watch-start `snapshot` follows it. Binary frames
   carry terminal bytes. `repaint` is supported.
3. Input, escape and resizing are refused, including for the owner (Q7).
   Closing a viewer never stops the supervisor.

The controller connects on the machine listener at
`/v1/supervisor/{id}/terminal-stream` using its current session credential.
It may produce frames only for its own conversation. Supervisor credentials,
including the global owner bridge, cannot act as terminal viewers.

`supervisor.global_unavailable` uses the existing notification episode and
Discord delivery pipeline. An enabled global supervisor with a missing/stale
heartbeat, stopped session or crashloop opens an episode on each enabled
project's existing owner notification scope. Recovery or intentional disable
resolves it; repeated observations do not send duplicate notifications.
