# Result delivery before the first dispatch

A result-ready outbox receipt identifies the admitted runs through
`playbook_outbox.engine_receipt.runs`. `Driver::deliver` fans out the accepted
event and calls `record_delivery_runs` with the owner's `EventStatus` run IDs.
The engine records `admitted_at_ms` and the `admitted`, `branch`, `intent` and
`dispatch` receipts. Join the runs and receipts across
`aq_playbooks.inspection_rows` and `aq_playbooks.run_history` in one read, so
runs still in progress and runs already archived are visible at the same
cutoff.

Fan-out places a newly admitted run on the ready queue. The engine takes the
oldest ready token within a scope and rotates the scope cursor between
scopes. A pure decision can requeue the run behind other ready work. The
driver also has to finish delivering the current outbox page and run its
pre-tick maintenance before it starts the tick. An armed timer or an accepted
effect holds the run off the ready queue. A due timer or a recorded completion
wakes it when the next drive turn processes the due work. Receipt gaps can
include both the time before the wake is due and the time spent runnable
afterward. The two pre-intent steps in the comparison have neither kind of
wait. Their elapsed time includes waiting for ready-queue turns, the work
done during other turns and the cost of intervening commits.

Routing-wave task `575dd575` introduced configurable quantum bounds, a short
pause when a busy tick hits its bound, and same-tick dispatch. Its 70-run
host test exercised command deadlines. The automatic loop still uses a 10 ms
pause after a bounded tick reports more work and the configured drive interval
after a quiet tick. These policies are common to both variants. This
investigation isolated work performed inside the bounded tick under mixed load
on protected PostgreSQL.

Before the fix, the host called `dispatch_next` after each bounded-drive
transition to deliver any newly prepared command. On the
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
database in `DATABASE_URL`. For an isolated baseline on the retained tree,
temporarily remove the two-queue early exit in `tick` in
`crates/aq-playbook-host/src/operations.rs`. Keep the fixture, driver settings
and storage configuration identical and restore the guard for the candidate.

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
for observed intervals and counts censored intervals separately. The seeded
rows interleave the two projects. The quantum collects routing requests before
announcing results in both variants. The start conditions use the default
driver limits. A tick stops starting transitions when it reaches 256 turns or
has used its 15-second budget. The loop uses a one-second idle interval. The
fixture sets a 600-second delivery decision repeat to keep the synthetic
pending results from returning as a second wave during the 360-second
observation period.

The benchmark reports branch-to-intent and admission-to-branch separately.
It resolves routing runs to their seeded project using the accepted event's
fan-out destinations, which also covers routing runs censored before their
first `work.read`. Runs for both projects use the same engine scope in this
fixture, so the comparison exercises contention within one ready queue.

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

## Sandbox reproduction on December 7

The updated fixture passed once per variant on PostgreSQL 15.20. The
baseline disabled only the empty-queue guard. The candidate kept the guard
from `53ec7bdc`. Both used a fresh fixture database on the same disposable
loopback server. A PostgreSQL startup shim handled the sandbox's UID 0
mapping to an unprivileged host user.

| Variant | Observation window (UTC) | Elapsed | Admitted | Peak runnable before intent | Censored at first dispatch | Namespace revisions |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| Baseline | 10:07:00.578–10:11:46.092 | 285.513 s | 24 | 24 | 0 | 528 |
| Candidate | 10:02:18.777–10:05:25.518 | 186.740 s | 24 | 24 | 0 | 348 |

Each cell shows baseline median/p90 → candidate median/p90, in milliseconds.
Each cohort had six observations at each endpoint and zero censored intervals.

| Cohort | Admission to branch | Branch to intent | Admission to intent | Intent to dispatch | Admission to dispatch | Admission to recorded route |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Delivery, home project | 20,079/21,112 → 12,430/15,847 | 44,326/57,824 → 30,504/41,074 | 64,405/78,936 → 44,209/50,970 | 459/580 → 476/536 | 64,888/79,516 → 44,675/51,506 | — |
| Delivery, other project | 20,133/21,176 → 11,814/15,278 | 46,415/60,493 → 32,109/43,891 | 66,548/81,669 → 45,229/53,196 | 495/569 → 513/575 | 67,043/82,238 → 45,665/53,771 | — |
| Routing, home project | 17,037/18,951 → 18,047/19,497 | 25,611/33,959 → 13,433/21,579 | 42,648/52,910 → 32,023/38,201 | 326/370 → 357/385 | 42,974/53,280 → 32,408/38,585 | 157,792/179,434 → 94,700/104,478 |
| Routing, other project | 17,359/19,208 → 17,694/19,345 | 26,790/35,308 → 15,431/22,814 | 44,149/54,516 → 33,763/39,033 | 354/390 → 406/515 | 44,531/54,870 → 34,126/39,487 | 160,871/183,671 → 96,017/106,042 |

The first home delivery run had these receipt timestamps in UTC.

| Variant | Admission | Branch | First intent | First dispatch |
| --- | --- | --- | --- | --- |
| Baseline | 10:07:07.981 | 10:07:27.392 | 10:08:04.213 | 10:08:04.607 |
| Candidate | 10:02:27.579 | 10:02:43.426 | 10:03:07.515 | 10:03:07.948 |

The guard removed 180 namespace revisions in the observed wave. Delivery
admission-to-intent fell by about 20 seconds at the median in each project.
Routing reached its first branch slightly later and its recorded route about
63–65 seconds earlier at the median. Median intent-to-dispatch rose by
17–52 ms across the four cohorts. Both waves recorded one first read dispatch
per run, 12 distinct routes and 12 fenced publications, with no command
deadline expiry or rejection.

The host assertion `bounded_drive_does_not_commit_empty_dispatches_after_a_pure_step`
failed with the guard disabled. Starting from revision 4, the single pure
transition ended at revision 7 and the assertion expected revision 5. With
the guard restored, `cargo test -p aq-playbook-host --locked --test registered`
passed all seven tests, including the one-transition assertion, replay,
same-tick handoff and the 70-run deadline test.

## Production evidence boundary

The assignment reports 82 result-ready announcements from 09:00 through
11:40 UTC on December 6 and 74 archived dispatches at the 12:14 UTC cutoff.
Those 74 had median admission-to-intent of 716 seconds, median
intent-to-dispatch of 4 seconds and p90 admission-to-dispatch of 1,392 seconds.
The eight runs without archived dispatches could have been live at the cutoff.
A separate task-thread snapshot at 12:30:36 UTC on release
`a024b5a2e069` joined live and archived receipts. It recorded 19 announcements,
14 branches and 7 first intents and dispatches. The seven complete runs had
median admission-to-branch of 616.0 seconds, branch-to-intent of 503.6
seconds and intent-to-dispatch of 4.4 seconds. Twelve announcements were
still censored at first dispatch. The fresh run beginning `5ad60576` was
admitted at 11:52:19 UTC and branched at 12:04:47 UTC, an interval of 748
seconds. The production receipt tables and deployed delivery artifact were
unavailable from the sandbox. The disposable comparison measures a cause of
delay in the shared driver. Attribution of the production interval remains
open.
