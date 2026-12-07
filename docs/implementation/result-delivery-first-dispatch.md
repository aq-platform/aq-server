# Result delivery before the first dispatch

A result-ready outbox receipt identifies the admitted runs through
`engine_receipt.runs`. The engine records `admitted_at_ms` and the
`admitted`, `branch`, `intent` and `dispatch` receipts. Join the runs and
receipts across `aq_playbooks.inspection_rows` and `aq_playbooks.run_history`
in one read, so runs still in progress and runs already archived are visible
at the same cutoff.

Fan-out places a newly admitted run on the ready queue. The engine takes the
oldest ready token within a scope and rotates the scope cursor between
scopes. A pure decision can requeue the run behind other ready work. The
driver also has to finish delivering the current outbox page and run its
pre-tick maintenance before it starts the tick. Runs waiting for a timer or
an effect completion reach the ready queue on a wake. A gap between two
receipt timestamps alone cannot distinguish these states.

Routing-wave task `575dd575` introduced configurable quantum bounds, a short
pause when a busy tick hits its bound, and same-tick dispatch. Its 70-run
host test exercised command deadlines. This investigation used the existing
automatic loop and the normal server quantum with a mixed workload on
protected PostgreSQL.

After each bounded-drive transition, the host calls `dispatch_next` to deliver
any newly prepared command before starting the next transition. On the
protected snapshot writer, an empty call loads and commits the namespace once
for cancellation preparation and again for dispatch preparation. A pure step
therefore advances three namespace revisions. The bounded fix checks the
existing dispatch and cancellation indexes under the same owner and ends
the follow-up loop if both queues are empty. When work exists, the engine
still selects and authorizes the effect, verifies its deadline and records
its dispatch. The revision-count regression exercises a one-transition
tick with both queues empty.

## Disposable comparison

Run both revisions with the benchmark fixture and a local PostgreSQL test
database in `DATABASE_URL`.

```sh
export CARGO_TARGET_DIR=/tmp/aq-target
cargo test -p aq-server --locked --test it_playbook mixed_automatic_driver_first_dispatch -- --ignored --nocapture --test-threads=1
```

The workload offers six result-ready runs and six routing runs in each of
two projects served by one Host10 owner. Both artifacts take a pure scope
decision before invoking `work.read`. The fixture drives real outbox fan-out,
protected engine commits, the routing adapter, and the publication dispatch
fence. It supplies fixture peers for Graph, the result source and Git. The
first-intent backlog is the count of admitted runs without an intent in this
fixture, since neither pre-intent path has a wait or deferred wake. Latencies
use the engine receipt times. The benchmark reports nearest-rank percentiles
for observed intervals and counts censored intervals separately. Each project
contributes alternating routing requests and results. The start conditions use
the default driver limits and a one-second idle interval. The fixture sets a
600-second delivery decision repeat to keep the synthetic pending results
from returning as a second wave during the 360-second observation cap.

## Measured results

Both variants passed on PostgreSQL 15.18 with the Rust test profile. The
baseline window was 12:40:03.790–12:44:15.642 UTC on December 6, 2026. The
candidate window was 12:51:18.248–12:54:04.270 UTC. Each had a peak pre-intent
runnable backlog of 24, with six runs per cohort and zero censored intervals
at the endpoints below. The four cohorts shared a single driver. The window
through recorded routing and fenced publication fell from 251.851 to
166.021 seconds. The namespace advanced 528 revisions in the baseline window
and 342 in the candidate window, a 35% reduction.

Each cell shows baseline median/p90 → candidate median/p90, in milliseconds.

| Cohort | Admission to intent | Intent to dispatch | Admission to dispatch | Admission to recorded route |
| --- | ---: | ---: | ---: | ---: |
| Delivery, home project | 62,877/74,748 → 35,570/40,622 | 414/500 → 359/457 | 63,291/75,227 → 35,929/41,052 | — |
| Delivery, other project | 64,554/76,746 → 36,192/41,306 | 414/445 → 402/503 | 64,967/77,191 → 36,600/41,809 | — |
| Routing, home project | 41,544/52,206 → 27,858/32,423 | 343/376 → 313/320 | 41,891/52,549 → 28,177/32,712 | 136,581/152,170 → 79,646/89,106 |
| Routing, other project | 43,704/53,823 → 28,623/33,016 | 345/390 → 320/356 | 44,011/54,213 → 28,946/33,313 | 138,879/155,737 → 81,294/90,525 |

The first home delivery run in the baseline was admitted at 12:40:09.927,
took the scope decision at 12:40:28.167, created its intent at 12:41:06.118
and recorded dispatch at 12:41:06.490. The corresponding first candidate
run recorded those four events at 12:51:25.722, 12:51:39.867, 12:51:59.269
and 12:51:59.574 UTC. There was no wait or deferred wake before either first
intent. The time between admission and intent includes ready-queue turns
and the processing of the quanta that provide those turns.

Each variant recorded one first `work.read` dispatch per run, 12 distinct
route writes and one protected publication dispatch per result. Neither
variant recorded a command deadline expiry or operation rejection in the
sample. Routing time improved in both projects. Other-project delivery p90
intent-to-dispatch rose from 445 to 503 ms, while its p90
admission-to-dispatch fell from 77.2 to 41.8 seconds.

## Production evidence boundary

The assignment reports 82 result-ready announcements from 09:00 through
11:40 UTC on December 6 and 74 archived dispatches at the 12:14 UTC cutoff.
The eight runs without archived dispatches could have been live at the
cutoff. The scoped workspace provides source and task records. The
production receipt tables and deployed delivery artifact were unavailable.
The disposable comparison measures a cause of delay in the shared driver.
Attribution of the production interval remains open.
