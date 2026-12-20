# Supervisor profile, context warmth and renewal: offline evidence review

Reviewed: 2026-12-13. Assignment: `cf497dc3-9aa0-48e5-a769-22cd4ec78ab1`,
content revision 34. Project: aq-server. Parent investigation:
[`supervisor-latency.md`](supervisor-latency.md).

## Finding and scope

**Available matched requests: 0 for supervisor-medium and 0 for the
lower-reasoning candidate. No profile recommendation is justified.** Neither
candidate reaches the sufficiency threshold of 10 matched requests, and no
recorded reply-quality scores establish that lower reasoning preserves quality.
Zero available observations does not mean zero latency or equal performance.

This completes the authorized offline review, rather than the earlier live
benchmark plan. The owner approved this scope in comment
`4f4cf52d-e9ed-40b1-9ec0-8468656de6d8` at 2026-12-13 04:46:15.052 UTC;
system comment `a58839aa-a85b-5021-82d2-131e955e6d6e` confirms the override
at 04:46:30.172 UTC. The abbreviated mail reference `1f2a18bb` is cited by
that owner comment; its body was not separately retrieved. Earlier reports
calling the task blocked used superseded live-benchmark criteria.

Only existing task comments, retained reports, repository documents, source
and a retained knowledge telemetry summary were reviewed. No benchmark messages
were launched, new session telemetry collected, live profiles read, or
production Settings changed. Task and
knowledge reads below retrieve existing evidence; they are not model requests.
No implementation or follow-up task creation is part of this review.

## Evidence inventory and provenance

All times are UTC. Dates on documents describe their stated evidence window,
not a provider measurement window. No raw supervisor benchmark log with paired
request/reply rows was available in the reviewed material.

| Source | Time range / identity | Available evidence and limits |
| --- | --- | --- |
| Parent [latency investigation](supervisor-latency.md) | Dated 2026-12-05; task `3a0f6c29-c4d1-4e58-b7a4-6f9e1d8c2b31` | Reports 0 real owner-message/reply samples; source observations and a collection specification, not benchmark results. |
| Retained predecessor draft of this document | Dated 2026-12-08, re-checks through 2026-12-13 before result at 04:18:15.099 | Reports 0 matched requests per candidate. Contains protocol, access checks, notes and renewal proposals; no per-request rows or quality scores. |
| Complete task comment thread | 2026-12-08 07:29:02.762 through 2026-12-13 04:46:30.172; 21 entries, 8 agent result reports, `next_cursor: null` | All eight reports state no runs. Repeated retries/access checks are not additional samples. |
| Earliest result comment `7de681b0-c116-53a9-b209-59624e2e6e2b` | 2026-12-08 07:29:02.762; attempt `9441123a-b13e-5a18-a2be-dea0953e6487` | Zero runs; proposes 8 KiB notes and renewal deferral. Initial claim that no harness was installed is corrected by the retained draft's December 9 check; neither establishes model access. |
| Latest result comment `865930d2-227f-5e4d-bc4f-dac838fa6f31` | 2026-12-13 04:18:15.099; attempt `819e64a0-3123-5158-9549-9b789131554e` | Zero matched requests; explicitly corrects credential versus context renewal. No timings or scored replies. |
| Owner custody comment `af15acea-7498-41aa-8f5c-9161b7c39370` and supplied retained patch | 2026-12-13 04:19:43.372; result `40b06b62-b7eb-418e-8a00-3ac03dfdee50`, revision `d9128f2dc50edbc81ad6ffa7eb77971d0891429f61172a1093f6bd5343b368ed` | Identifies retained source; patch verified as described below. This is report provenance, not runtime telemetry. |
| Authorized knowledge search `supervisor benchmark` | Existing records returned on 2026-12-13; 3 hits, no next page | This assignment plus server-overload and build-cache tasks. Neither other task supplies paired supervisor inference requests or candidate quality scores; their operational timings are excluded. |
| Retained telemetry knowledge `2d6c08ce-4f7b-4a02-b92e-4d3ed5471304`, revision 1 | Epoch window 2026-12-12 03:15:07.728 to 2026-12-13 06:01:41.472; see timestamp discrepancy below | 982 summarized turns; 120 excerpt rows, 40 per conversation. Candidate/profile and quality labels absent; usable descriptive evidence, zero matched profile requests. |
| [Live qualification checklist](../implementation/long-running-supervisors-qualification.md) | Undated deployment qualification checklist | Outcome cells and deployment evidence links are blank. Planned lifecycle checks do not establish observed warm/resume/fresh samples. |
| [Supervisor operations](../operations/supervisors.md) and source below | Supplied tree, integrated main identified by runner as `8998bb3fba33f79f0e800c908bb964c6e95af9dc` | Define telemetry fields and lifecycle semantics. Presence of code is not historical measurement or proof of deployment. |

Custody: the supplied retry input names source base
`24b055a38d5facace7cfc6fcd49b22bf37cee030` and retained head
`eae5cca1ef7895f5f9774197c2f42065c798cbbb`. Decoding its binary Git patch
produced 13,011 bytes with SHA-256
`49aa1465672eddbcfeeb67c0aea49a404f2544e28e7ad7c9924d7728350362bc`,
matching the supplied digest. Before editing, its added document matched the
workspace file byte for byte, so no patch reapplication was necessary. Git
metadata is absent; the commit objects themselves were not independently read.
This review replaces the draft's live execution instructions while retaining its
findings and proposals with the corrections below.

Evidence retrieval used `aq comment list --limit 100 --json` (complete thread)
and `aq knowledge search 'supervisor benchmark' --limit 10 --json` (complete
search within the authorized projection). Additional searches
`aq knowledge search 'supervisor latency' --limit 10 --json` returned 7 hits
with no next page, including the retained telemetry record;
`aq knowledge search 'supervisor profile' --limit 10 --json` and its cursor
pages returned 32 hits across 4 pages, exhausted. These are existing knowledge
and task records, not live profile reads. An initial knowledge search with
`--limit 100` returned `invalid_arguments`; the retry with 10 succeeded. Search
coverage is limited to these terms and authorized custody, not all fleet logs.
No new access checks or telemetry/profile queries were performed.
The excluded knowledge hits were overload task
`5b0e2c71-3f4a-4d8e-9a61-7c2f0d8e4b13` (December 10–11 service incidents)
and build-cache task `637251f3-c839-5340-8c26-3ee3bec042f6` (release
preparation timings). Neither identifies A/B inference turns.

## Candidate comparison and missing observations

A denotes the selected `supervisor-medium` profile named by the assignment.
B denotes the lower-reasoning option in the retained protocol: same harness,
model and instructions, reasoning one supported step lower (intended `low`
versus `medium`). These are candidate definitions, not verified runtime
configurations. Neither resolved profile revision nor model/harness identity is
recorded with any benchmark request in the available evidence.

| Candidate | Candidate-labelled request rows | Matched requests | Owner acceptance to first durable post | Tool count | Cache read/write tokens | Reply quality |
| --- | --- | --- | --- | --- | --- | --- |
| A: supervisor-medium | 0 | 0 / 10 required | Unknown; no p50/p95 | Unknown | Unknown | Unscored |
| B: lower reasoning | 0 | 0 / 10 required | Unknown; no p50/p95 | Unknown | Unknown | Unscored |

There are no comparable recorded A/B requests for which numerical latency, tool
count, cache usage or quality can be compared. Both available counts are zero;
there is no observed unequal candidate sample to adjust or reweight. The
unavailable fleet population could be unequal and cannot be inferred from
these reports. Eight attempts and 21 comments must not be treated as eight or
21 benchmark requests. The supplied telemetry dependency
`923feb59-8721-407b-ab42-ddf9bf093476` mentions an owner-side set of 81
messages, but that set is not included here as joined,
profile-labelled request/reply records; it contributes zero matched samples.

| Startup class | Meaning supported by source | A / B classified requests | Context-size evidence |
| --- | --- | --- | --- |
| Warm | Existing CLI is alive and idle; delivery uses that process | 0 / 0 | No candidate-labelled context; unlabelled turns below |
| Resumed | `RestartMode::Resume` reloads the existing CLI conversation | 0 / 0 | No candidate-labelled context; unlabelled turns below |
| Fresh | `RestartMode::Fresh` starts a new conversation; renewal startup asks for notes, digest and inbox | 0 / 0 | No candidate-labelled context; unlabelled turns below |

For a matched profile comparison, missing fields include request/post identity
and acceptance/post timestamps, resolved candidate revision, scored replies and
notes bytes. The retained telemetry summary supplies turn timestamps, tool
counts/durations, token/cache totals and context maxima for unlabelled turns;
it does not supply their native spans or reliable warm/resume/fresh membership
for every turn. Thus owner-to-post latency and model time cannot be partitioned.
Source thresholds and example fixtures cannot fill the missing fields. The old
suggested
context bins (`<30k`, `30k–100k`, `100k–150k`) cannot be populated by candidate
and are not measured candidate context distributions.

A useful historical comparison would require matching request/state, candidate
revision, startup class and context size; shared replies and missing events
would need annotation. Latency means owner acceptance to first durable
`supervisor.post`; tool count covers native calls before that post. Cache hits
must come from recorded usage, never process liveness. Correctness, exactly-once
actions/receipt discipline, escalation and concise usefulness are the retained
quality rubric. None was scored here. Ten matched requests per candidate is a
minimum coverage gate, not sufficient evidence by itself without quality and
comparable lifecycle/context coverage. **Withhold any profile recommendation**;
this finding neither endorses A nor establishes a performance advantage for B.

## Existing unlabelled telemetry: descriptive results only

Knowledge `2d6c08ce-4f7b-4a02-b92e-4d3ed5471304` describes paging
supervisor telemetry by conversation and grouping by `turn_id`. This review
reads that already-recorded summary, without executing its telemetry queries.
The record is unverified and gives no resolved profile, reasoning setting,
request content or quality score. Its stated UTC conversions (~06:22 to ~09:08)
disagree with its Unix milliseconds. Converting the recorded epochs gives
**2026-12-12 03:15:07.728 through 2026-12-13 06:01:41.472 UTC**; this review
uses those epochs and cannot determine why the prose times differ. They do not
overlap the requested seven-day owner sample window ending December 8 07:15.
The retained record therefore cannot be joined to the cited 81 owner messages.

The following are copied aggregate results for all 982 reported started turns,
not recalculated from the partial excerpt. Global has 484 turns, aq-server 370
and aq-worker 128; unequal workloads prevent interpreting these as A/B arms.
There are 1,096 finish events versus 982 starts, so completeness is not assured.
The original 982-row file is referenced as `/workspace/tel/rows.ndjson` on the
supervisor host; it was not accessed here. All numbers remain attributed to
this existing summary, not independently verified native logs.

| Conversation (short ID) | Turns | Median turn ms | Median delivery-to-start ms | Tools / summed tool ms | Cache read / write tokens | Maximum context tokens |
| --- | --- | --- | --- | --- | --- | --- |
| Global `ea5785f9` | 484 | 9,525 | 134 | 985 / 632,305 | 173,004,510 / 2,281,266 | 156,791 |
| aq-server `0890c907` | 370 | 15,061 | 146 | 1,424 / 1,009,805 | 211,218,017 / 2,218,593 | 164,571 |
| aq-worker `fa8ec013` | 128 | 21,812 | 200 | 829 / 653,408 | 111,262,985 / 3,020,722 | 171,696 |

Tool time is the summary's sum of paired tool spans and may overlap; it cannot
be subtracted from turn duration as exclusive time. Cache counts sum model
spans, including repeated prompt reads; they are not unique context sizes or
cache-hit rates. Turn duration is `finish - start`, not owner acceptance to
first post, and delivery-to-start omits earlier delivery/queue time. No reply
quality is recorded for any of these turns.

The 120 excerpt rows cover December 12 03:15:16.010–08:15:20.052 UTC, using
minimum start and maximum finish. Each conversation contributes 40 rows. Nine
are explicitly `launch:fresh` (three per conversation), one aq-worker row is
`restar:crash>launch:renewal`, and 110 have no launch marker (`-`). Absence of a
marker alone does not establish warm context. The narrative separately cites a
global resume turn `2db7fb64`, without its metrics in the excerpt; no resumed
latency comparison is possible. Context maxima in excerpt rows span 40,256–
143,626 for aq-server, 35,481–85,254 for global, and 34,450–158,608 for
aq-worker; notes byte sizes are absent.

Four global excerpt rows have wake cause exactly `owner_mail`. Their recorded
turn metrics illustrate the available fields, but the requests are not matched
to B, and no owner acceptance or first-post timestamp is supplied:

| Turn (short ID) | Turn ms | Ready-to-start ms | Tools | Summed tool ms | Cache read / write tokens | Maximum context tokens | Quality |
| --- | --- | --- | --- | --- | --- | --- | --- |
| `4fe659b2` | 12,909 | 352 | 3 | 3,038 | 181,495 / 1,878 | 46,624 | Unscored |
| `584f0102` | 11,639 | 172 | 2 | 2,780 | 323,865 / 2,480 | 82,304 | Unscored |
| `1e1e8f23` | 19,310 | 163 | 4 | 895 | 518,971 / 6,929 | 67,950 | Unscored |
| `9b198591` | 19,556 | 170 | 2 | 249 | 414,718 / 10,268 | 73,381 | Unscored |

The three explicitly fresh global turns `471eaa47`, `7402f4f9`, `fff215dc`
last 46,034, 19,322 and 24,684 ms with 7, 5 and 5 tools respectively. Their
context maxima are 35,481, 38,444 and 37,052 tokens. These are post-launch turn
durations, excluding the earlier launch itself, with different work and no
quality assessment; their difference from owner-wake turns is not a measured
renewal penalty. The data supports keeping lifecycle/context distinctions and
avoiding an unmeasured threshold change, not choosing a profile or notes size.

## Source support for policy proposals

These observations describe the supplied source, not measured production costs:

* [`session/mod.rs`](../../crates/aq-supervisor-host/src/session/mod.rs) handles
  context renewal inside the idle branch through `Stage::Warn`, `Wait` and
  `Due`; stopping and returning via `RestartMode::Fresh` precedes delivery.
  Pending owner mail can therefore encounter a fresh start before delivery.
  `self.renew(...)` is credential renewal and is not evidence of this context
  restart cost. The historical retry reports conflated these paths.
* [`session/launch.rs`](../../crates/aq-supervisor-host/src/session/launch.rs)
  supplies the resolved reasoning option. `start_line` in `session/mod.rs`
  requests notes, digest and inbox after renewal (initial starts request notes
  and inbox). No startup duration is established.
* [`session/context.rs`](../../crates/aq-supervisor-host/src/session/context.rs)
  reads the newest main transcript usage: Claude prompt/cache/output components
  or Codex's latest token count. That estimate is not transcript length or a
  latency measurement. The retained summary has unlabelled context maxima,
  without candidate-labelled estimates for benchmark requests.
* [`session/notes.rs`](../../crates/aq-supervisor-host/src/session/notes.rs)
  copies notes at idle within the byte limit; oversized files trigger a
  shortening request once per file version and are never silently truncated.
* [`SupervisorLimits`](../../crates/aq-role-settings/src/supervisor.rs) defaults
  to 150,000 context-renew tokens and 65,536 notes bytes. These are source
  defaults, not reads of production Settings or observed context sizes.

## Proposal: bounded notes summary

Retain the current notes copy limit and never-truncate behavior. Treat **8 KiB
as an unvalidated summary target**, not a new enforced limit or a proven optimum.
The retained draft proposed this target; historical latency data does not
establish a saving. Avoid translating bytes to a fixed token count.

A proposed budget totals 8 KiB including headings and formatting:

| Summary section | Byte budget | Retained content |
| --- | --- | --- |
| Open owner work | 2 KiB | Request IDs, status, next action and blockers |
| Pending operations | 1 KiB | Original operation IDs and uncertain receipts |
| Decisions and constraints | 2 KiB | Standing decisions and authority limits |
| Project state | 2 KiB | Short state and durable evidence references |
| Read cursors and metadata | 1 KiB | Last-read cursors and summary identity |

Rewrite rather than append at the context-renew warning. Keep durable evidence
references instead of transcripts, digests and message bodies. Preserve pending
request/operation identities and decisions before removing detail; request
manual shortening when the summary cannot fit. Source supports the need to
carry notes into fresh starts, but no measured notes-size/latency or retention
quality relation is available. Adoption and any lower hard limit require
separate evidence; no role instructions or Settings were changed here.

## Proposal: idle-only context renewal

Keep the persistent idle CLI without synthetic keep-alive prompts. A live
process avoids a process start in source semantics but does not prove cache
warmth or quantify any latency gain.

Context renewal already waits for idle. Extend the proposed policy to require
both idle and no undelivered owner or central-supervisor input; defer a due
renewal until that work has been delivered and answered and the session is idle
again. Preserve request, operation and cursor identities across the restart.
Recheck pending input immediately before stopping to avoid a stale inbox check.

Prefer renewal after completing current owner work when no input remains,
rather than requiring an arbitrary digest-length idle delay. The retained
draft's one-digest-interval suggestion has no measured support and is not
recommended as a fixed timer. Retain the current context threshold pending
separate evidence on fresh-start cost, cache loss, prefill and quality. This
proposal concerns routine context renewal, not credential refresh, failure
recovery or an operator's explicit restart request. Define any forced-renewal
exception and sustained-input behavior before implementation; no optimal upper
bound or starvation policy follows from these logs.

This policy follows the source's restart-before-delivery ordering. It does not
promise that renewal can never delay mail: a message can arrive after the final
check or during restart. No frequency or duration of this race is measured.
Both policy proposals remain unimplemented and unbenchmarked. The offline
finding is complete despite those historical evidence gaps.

## Historical verification (2026-12-13)

The following records the original review attempt, not checks rerun during the
December 20 handoff. Its source identities, evidence window and retrieval
counts above remain historical; the current assignment is content revision 44.

Only this Markdown document was edited. Checks use `/tmp/aq-target` and
`/tmp/aq-cargo` for Rust artifacts/downloads; helper scripts and evidence read
outputs remain under `/tmp`. They are local review aids, not delivered tests.

| Exact command | Outcome |
| --- | --- |
| `python3 /tmp/check-profile-review.py` | Passed: 9 local evidence links, whitespace/conflict checks, complete comment inventory and retained patch digest/content. |
| `python3 /tmp/analyze-retained-supervisor.py` | Passed: parsed 120 existing rows; recomputed epoch conversions, lifecycle counts, context ranges and example turn intervals reported above. |
| `cargo fmt --all --check` | Passed, exit 0. |
| `cargo clippy --workspace --all-targets --locked -- -D warnings` | Passed, exit 0; 9m 22s. |
| `python3 scripts/migration_catalog.py` | Passed, exit 0; catalog contains 279 migrations. |
| `python3 scripts/renumber-migrations.py --check` | Unavailable, exit 2: no Git metadata for `git merge-base HEAD origin/main`. No migration was changed. |
| `python3 scripts/build-budget.py` | Passed ceilings, exit 0: 74 integration binaries, 146,047 aq-server library lines, 34,384 aq-delivery lines; no origin/main comparison. |

The diff against the retained document was read using
`diff -u /tmp/profile-before.md docs/investigations/supervisor-profile-benchmark.md`
(exit 1, expected for changed content). Git fetch/merge/commit/push were not
performed: Git metadata and `/aq/main` are absent, and publication belongs to
the runner. No runtime tests or feature-specific Clippy variants are needed for
this document-only change. No live sessions, benchmark requests, worker
telemetry or production Settings were accessed for validation.

## Retained review handoff (2026-12-20)

Preserved PR #737 head `c88304dcde0f4a2d3188c28687ff8647ae6f09be`,
including the neutral deployment-checklist wording. AQ supplied prepared merge
`6845f9e202d0acfec642b247963bf001ea4f947a` with main
`cc67ab3ba2d63b7e7c215b3a03ed3bf89d4d21d2`. The read-only Git source
confirms both `head` and `main` are ancestors of `prepared`; its diff against
main adds only this document. The checkout note reports a clean merge, with no
listed conflict paths. The frozen source cannot establish a newer live tip;
any later synchronization and publication remain with AQ on the same PR.

This handoff clarifies the historical verification above without changing the
findings or collecting further evidence. All nine local evidence links still
resolve, and source review confirms the cited idle-renewal ordering and limits.

| Exact command | Current outcome |
| --- | --- |
| `python3 scripts/check-deployment-names.py` | Passed: 174 inventory files. |
| `python3 scripts/test-release-pair.py` | Passed: 12 tests. |
| `python3 scripts/test-release-images.py` | Passed: 15 tests. |
| `PYTHONDONTWRITEBYTECODE=1 PYTHONPATH=/tmp/aq-pytest python3 -m pytest -q -p no:cacheprovider scripts/test-deploy.py scripts/test-deployment-names.py` | Passed: 70 tests. Pytest was installed under `/tmp` after the initial invocation found it unavailable. |
| `CARGO_TARGET_DIR=/tmp/aq-target CARGO_HOME=/tmp/aq-cargo cargo fmt --all --check` | Passed, exit 0. The initial invocation lacked `HOME`; setting the task's Cargo cache directory resolved it. |
| `python3 scripts/migration_catalog.py` | Passed: 333 migrations. No migration was added or renumbered. |
| `GIT_DIR=/tmp/aq-review.git GIT_WORK_TREE=/aq/work PYTHONDONTWRITEBYTECODE=1 python3 scripts/renumber-migrations.py --base main --check` | Passed: zero new migrations, no renumbering needed. Uses a disposable bare clone of the frozen source with `HEAD` set to `prepared`; does not update the task branch. |
| `python3 /tmp/check-supervisor-review.py` | Passed: 8,584 supplied files checked; only this document edited, nine links resolve, merge ancestry and scope verified, no whitespace errors or conflict markers. |

Reviewed the complete document diff against supplied main and checked for
conflict markers. Rust runtime tests, Clippy and the previously failing hosted
shards were not rerun for this Markdown-only change. Their historical results
above are not current-head verification. Hosted delivery checks remain pending.
No new requests, worker telemetry, live profile reads, Settings changes or
production behavior changes were made.
