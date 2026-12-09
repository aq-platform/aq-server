# Merge-queue CI reuse qualification

Keep all required checks running. Start a read-only shadow evaluation for identical-SHA evidence on protected `main` pushes. If the evaluation validates the input and execution evidence, the first enforcement candidate is nine Rust jobs on the push. Keep cross-SHA documentation reuse disabled, including for `skills/aq-tasks/SKILL.md`. The current queue selector already handles narrowly scoped operations docs.

The ten Dec 7 successful main pushes repeated **1,357.05 runner-minutes** of CI (22.62 runner-hours), following **1,380.88 runner-minutes** on the corresponding merge groups. The nine candidate jobs account for **666.13 gross runner-minutes** on those pushes. At an assumed one runner-minute per lookup and verification, the estimate is **656.13 net runner-minutes** (10.94 runner-hours). The modeled median improvement to CI wall time is **6.22 minutes**. Actual savings were **zero** because all required checks ran as configured.

## Timing sample

The Dec 7 window covers every successful `ci.yml` push to `main` from 08:17:59 to 19:53:31 UTC. The same window also had 12 cancelled pushes, excluded from the successful-run timing cohort. The wider public listing through 23:59:59 UTC on Dec 8 had 29 successes, 38 cancellations, zero failures and one unfinished run at capture. The Dec 8 rows add two targeted examples for the queue rebuild and the later full gate. All timing reflects one repository at its observed load. [Main push listing](https://api.github.com/repos/aq-platform/aq-server/actions/workflows/ci.yml/runs?event=push&branch=main&created=2026-12-07T08%3A17%3A00Z..2026-12-08T23%3A59%3A59Z&per_page=100)

For each run the table shows **first-job wait / median job wait / summed execution / wall**, in minutes. First-job wait is run creation to first runner start. Job wait is the job's own creation to its start, excluding the time before its dependencies make it eligible. Execution is the sum of job start-to-completion intervals. Wall is run creation to last job completion, regardless of which job finished last. GitHub can delay creating jobs for a push, which appears in first-job wait. Actions timestamps do not measure PR enqueue-to-merge latency. The full commit, repository, workflow and first attempt in each pair are bound by the API metadata.

| SHA prefix | Merge-group run | Queue timing | Main push run | Push timing |
| --- | ---: | --- | ---: | --- |
| `8c08f6c57` | 47887586281 | 15.45 / 42.74 / 134.43 / 97.67 | 47904809823 | 0.92 / 1.00 / 139.78 / 30.27 |
| `a28e09ee0` | 47868582957 | 7.80 / 23.92 / 161.78 / 61.82 | 47881219606 | 0.75 / 26.66 / 132.92 / 76.18 |
| `6e05f56a0` | 47823721846 | 0.30 / 9.58 / 138.28 / 32.57 | 47829531855 | 53.27 / 37.00 / 138.43 / 136.85 |
| `96ed034f0` | 47817803048 | 1.25 / 6.47 / 130.95 / 48.93 | 47826220027 | 7.68 / 12.82 / 143.73 / 63.40 |
| `316b557f8` | 47813045105 | 0.03 / 0.03 / 135.05 / 23.48 | 47816902847 | 4.57 / 13.36 / 129.07 / 58.02 |
| `9ef4e87da` | 47797151212 | 1.53 / 2.49 / 139.37 / 30.70 | 47802407822 | 16.25 / 0.03 / 140.12 / 54.90 |
| `af10ab5c2` | 47794761152 | 0.03 / 0.03 / 140.28 / 32.53 | 47800353494 | 1.02 / 1.77 / 136.68 / 28.68 |
| `19c0de1fc` | 47789549686 | 0.03 / 0.03 / 125.58 / 23.97 | 47793686290 | 7.37 / 1.67 / 132.07 / 34.35 |
| `e5db5922b` | 47785723738 | 0.03 / 0.03 / 133.77 / 26.88 | 47790280374 | 0.03 / 0.29 / 136.58 / 27.28 |
| `5335ed2f4` | 47774968328 | 0.03 / 0.03 / 141.38 / 28.13 | 47779073482 | 0.03 / 0.03 / 127.67 / 18.42 |
| Dec 7 median | | **0.17 / 1.26 / 136.67 / 31.62** | | **2.79 / 1.72 / 136.63 / 44.62** |
| `d7f67cc01` | 48007957060 | 1.17 / 28.53 / 137.30 / 74.92 | 48019003049 | 6.20 / 27.92 / 146.28 / 92.07 |
| `35fa1348a` | 48157034744 | 2.23 / 22.46 / 135.15 / 58.25 | 48168195583 | 35.03 / 4.48 / 144.87 / 73.27 |

The wall estimate holds the observed availability and completion of retained jobs fixed, puts a one-minute verifier after the preflight, and repositions the aggregate using its observed job wait and execution. It includes any retained job that finishes after the aggregate. Dec 7 results range from **0.08 minutes slower to 23.37 minutes faster**, with no claim about how freed runners would affect scheduling across concurrent runs. On `35fa1348a0642fd8d89cd36cfcc66312e8c352b2`, the model removes 73.85 gross runner-minutes (72.85 net), taking push CI from 73.27 to 66.95 wall minutes. The corresponding successful protected `server-image.yml` push, 48168195625, consumed 19.00 runner-minutes and took 34.87 wall minutes in parallel. Under fixed timing, the two-workflow deployment prerequisite would be met 6.32 minutes earlier. Actual deployment time also depends on the host. [Live queue](https://github.com/aq-platform/aq-server/actions/runs/48157034744) · [Live CI push](https://github.com/aq-platform/aq-server/actions/runs/48168195583) · [Live image push](https://github.com/aq-platform/aq-server/actions/runs/48168195625)

## Eligibility by job

“Candidate” means eligible for shadow evaluation on the **same full SHA**, subject to affirmative runtime and inventory evidence. Push and queue definitions matched within each of the 12 successful pairs, and the historical attempts showed all 18 jobs executed. All historical cases lack the complete runtime-input attestation needed for enforcement. Cross-SHA reuse has **zero qualified runner-minutes** for the job inventory below.

| Required `ci.yml` job | Dec 7 median queue / push run-min | Dec 7 push runner-min | Same-SHA decision and evidence |
| --- | ---: | ---: | --- |
| no SQLite in Cargo.lock | 0.15 / 0.17 | 1.90 | Run on target. Combined selection, catalog and lockfile guard. |
| scoped agent contract conformance | 0.26 / 0.24 | 2.48 | Run on target. Cheap and uses an independently provisioned Python environment. |
| fmt and clippy | 8.98 / 8.32 | 81.30 | Run on target. `build-budget.py` reads mutable `origin/main`; queue selection can also narrow lint. |
| tests (build archive) | 7.83 / 7.81 | 75.75 | Candidate together with all shards. Require full workspace inventory, archive identity and actual build. |
| tests (shard 1/6) | 4.72 / 5.26 | 51.58 | Candidate. Require executed `hash:1/6` on that archive and fixture set. |
| tests (shard 2/6) | 4.87 / 4.48 | 47.72 | Candidate. Require executed `hash:2/6` on that archive and fixture set. |
| tests (shard 3/6) | 5.47 / 5.36 | 55.33 | Candidate. Require executed `hash:3/6` on that archive and fixture set. |
| tests (shard 4/6) | 5.06 / 4.45 | 47.60 | Candidate. Require executed `hash:4/6` on that archive and fixture set. |
| tests (shard 5/6) | 4.68 / 4.05 | 45.83 | Candidate. Require executed `hash:5/6` on that archive and fixture set. |
| tests (shard 6/6) | 5.25 / 4.76 | 50.80 | Candidate. Require executed `hash:6/6` on that archive and fixture set. |
| tests (feature-on runs) | 22.71 / 27.04 | 255.45 | Candidate. Require execution of every declared full-scope feature command and its filters. |
| tests (doctests) | 3.72 / 3.58 | 36.07 | Candidate. Require the locked workspace doctest command and its environment. |
| aq-updater static build (musl) | 1.46 / 1.39 | 13.97 | Run on target. Validates static outputs with changing OS package/tool inputs. |
| smoke (built images) | 13.22 / 11.78 | 120.30 | Run on target. Fresh image and sandbox daemon plus compatibility evidence. |
| real daemon and standalone synthetic worker | 13.07 / 12.14 | 121.20 | Run on target. Exercises real daemon and built worker against runner state. |
| distributed recovery failure matrix | 14.69 / 13.68 | 132.45 | Run on target. Built images and distributed runtime observations. |
| update lifecycle suite | 22.28 / 21.68 | 216.78 | Run on target. Docker, registry and updater lifecycle evidence. |
| tests | 0.05 / 0.05 | 0.53 | Run on target. Verify all expected local jobs and any explicitly accepted evidence. |

The current public rules for `main` name all 18 contexts, each bound to integration 15368, and use a HEADGREEN merge queue with up to eight build entries. The current `ci.yml` derives queue scope from the candidate checkout and protected branch history. A `push` or `workflow_dispatch` selects full. A pull request has a distinct lint step and fast gate. The merge queue can skip jobs, choose test binaries, use two partitions, or run four fewer image/lifecycle jobs. `tests` can report success legitimately under those selections. Same job names or a successful aggregate alone do not establish full execution. [Main branch rules](https://api.github.com/repos/aq-platform/aq-server/rules/branches/main) · [Workflow](../../.github/workflows/ci.yml) · [Suite selector](../../scripts/ci-scope.py)

The committed Rust toolchain, lockfile, vendored artifacts, SQL migrations, actions' pinned revisions, test profiles and scripts are source-bound. Material runtime inputs include the hosted image behind `ubuntu-latest`, the PostgreSQL image behind `postgres:17-bookworm`, runner OS packages, external package/index responses, environment, cache and fixture provenance. Refs, checkout context, cache restore namespaces and concurrency also differ between queue and push. Audit any script or test that reads Git history, Actions event data or remote services. For the nine candidate jobs, pin what can be pinned and record image/service digests, resolved toolchain and test-tool identity, fixture and archive digests, exact commands and scope. Demonstrate equivalence for remaining event differences or run the affected coverage in full. The current jobs API can show names, conclusions, timestamps and steps. It does not prove that every wrapper invoked its full command set or record all resolved runtime inputs.

The protected push still produces fresh `ci.yml` results. Release qualification checks the configured repository, `main`, exact SHA, `push` and successful `ci.yml` and `server-image.yml` runs. Keep `server-image.yml`'s protected-ref rule, exact revision builds, image exercises, signing and SHA-bound image receipt. Host deployment still verifies the release receipt, digests, labels and host/runtime convergence. Tagged `release.yml` and promotion retain their distinct signing, checks and artifact requirements. [Release check reader](../../crates/aq-delivery/src/github/release_checks.rs) · [Image workflow](../../.github/workflows/server-image.yml) · [Receipt verifier](../../scripts/ms1-release.py) · [Host deploy](../../scripts/ms1-deploy.py) · [Tagged release](../../.github/workflows/release.yml)

## Historical replay and documentation

| Case | Recorded outcome | Replay decision |
| --- | --- | --- |
| Twelve full successful pairs above | 18/18 jobs executed in each queue and push run. The completed successful source existed before the target push in every pair. | All 12 structurally match. Missing runtime input evidence keeps full coverage. |
| `4611ad2fee9bb5cec2729532299005548430a52f` → `9b92eae51d955aaa38625b50087c182e959d5d0c` | Queue runs 47949279419 and 47949281703 both executed 18 green jobs, totaling 131.33 and 134.55 runner-minutes. The corresponding pushes 47959062063 and 47959342575 were cancelled and had zero job records. | Cross-SHA rule refuses transfer. Separately the matching sources would be structurally visible to each push, but the push records are censored observations. They provide no counterfactual pass or recipient execution savings. |
| Duplicate migration in rebuilt #537 and #539 candidates | 47946372659 is #537 at `088d2ac45a0b433ae878e56920523a971102ec80`. 47946372688 is #539 at `04d042b53916d2361a59c57cf8acfb86ff254dec`. Both failed the migration lint step plus archive/image suites. | Require the new SHA and combined checkout. The later green groups above have the same tip PR heads but different predecessor trees. Matching by PR number or tip would wrongly accept both failures if it reused those later greens. The local catalog fails on both exact candidate trees because two files are numbered 0237. |
| Independent queue rebuild, #548 | 47998648737 at `46af26b1243f52bdd207b3cf41d18c55326cd3eb` was cancelled after five shard execution steps failed. 48007957060 at `d7f67cc01e793d9489c4d7211d823372cc4df38f` passed after the predecessor changed. The second merge parent, the PR head, is identical. Push 48019003049 also passed. | Reject the old run and qualify only structurally from the new exact-SHA run. Matching the workflow file and PR head would conflate different test results on different combined trees. |
| Other historical failure | 48168662295 at `09251fddb29023b15b6875a427d03ec54f301e7d` failed the shard 1 execution step and aggregate despite building its archive, passing lint and passing preflight. | Full fallback. A preflight or successful archive alone would miss this failure. |
| Operations docs tip in a mixed group | On #581's `97958ca47ea51bee6ce53c1ec1fcec58ec780215`, the first-parent diff is one operations Markdown file. Against the last observed main push before candidate creation (`603d90ce2590c9081e88119f1fbd5f51438fbf4a`), the cumulative 37-file diff includes Rust and workflow changes. 48100258929 ran all 18 jobs and passed. | Full. The tip-only selector reports docs for the first-parent diff. The cumulative changes require full coverage. |
| Workflow and dependency change | Git diff from `8c08f6c57` to `35fa1348a` names both `.github/workflows/ci.yml` and `Cargo.lock`. The scope gate, archive steps and aggregate evolved under the same numeric workflow ID. | Full across revisions. The current selector returns full for workflow or lock changes, including when mixed with docs. Injecting the old workflow blob into an otherwise identical replay pair also refuses reuse. |
| Missing or incomplete evidence | Injected missing run and job, wrong repository/SHA/workflow blob, wrong attempt, cancelled or stale source, skipped shard, and a green shard whose test step was skipped. | The offline replay refuses every case. An API outage, incomplete pagination or unavailable runtime snapshot has the same full fallback in the proposed gate. |

The two migration failures count as one distinct cause. The #548 test failure and the later shard failure exercise failure signals outside the duplicate-catalog case. The failure-filtered queue listing returned 83 runs across Dec 7–8. These targeted fixtures are not an exhaustive cause audit or a representative denominator for a miss-rate estimate. There were **zero conflicting outcomes among the 12 completed successful pairs** used for structural matching. This selected cohort cannot estimate the production false-match rate. The cancelled pushes yield no pass/fail comparison. [Failed queue listing](https://api.github.com/repos/aq-platform/aq-server/actions/workflows/ci.yml/runs?event=merge_group&status=failure&created=2026-12-07..2026-12-08&per_page=100) · [#548 first candidate](https://github.com/aq-platform/aq-server/actions/runs/47998648737) · [#548 rebuilt candidate](https://github.com/aq-platform/aq-server/actions/runs/48007957060) · [Other shard failure](https://github.com/aq-platform/aq-server/actions/runs/48168662295)

For the skill-only diff, the historical CI and release definitions plus referenced scripts show no job explicitly installing, reading or publishing `skills/aq-tasks/SKILL.md`. Checkout includes it, and some Docker builds send a repository context that includes it. The image recipes copy explicit inputs from manifests, `crates`, `vendor`, `protocol` and named scripts and artifacts. The nextest archive contains binaries, the musl check builds executables, and the CI smoke artifacts contain evidence or logs. The explicit tagged release assets are manifests, checksums and binaries. The source archive includes the skill, and `scripts/install-aq-skills.py` reads it into the selected harness skills directory. Running the installer from the two historical trees produces different installed bytes (SHA-256 prefixes `460984e73abd` and `1af34fec8b1be`), matching each checkout. A rule that treats all Markdown as inert would miss this distribution surface even though both CI runs were green. For an additional cross-SHA allowlist, require audited job input closures plus exclusion of packaging, renderers, installation and generated inputs. The pinned skill is outside such an allowlist. [Installer](../../scripts/install-aq-skills.py) · [Server image recipe](../../Dockerfile) · [Worker image recipe](../../Dockerfile.worker) · [Supervisor image recipe](../../Dockerfile.supervisor-host)

The nine Rust jobs used 61.88 runner-minutes on queue run 47949281703. Treating those minutes as an upper bound would require already proving each job's inputs identical across the skill edit. The proposed policy qualifies zero of those minutes and predicts zero savings for that edit. A genuinely eligible operations-docs-only candidate already runs the preflight, scoped agent contract and aggregate under today's queue selector. Its main push still defaults to full coverage.

The duplicate migration occupied **10.90 runner-minutes** across seven expensive jobs per failed candidate (archive, feature-on, doctests and four image/lifecycle jobs). Blocking all those starts at the catalog would have avoided at most that observed execution. The skipped shards had no runner time. Current CI already runs `migration_catalog.py` in the gate before admitting these jobs. In passing runs 48100258929, 48157034744 and 48168195583 the preflight took 14, 13 and 15 seconds on-runner, with 7.58, 2.23 and 1.00 minutes of its own scheduling wait. The seven dependent jobs were created within one second of preflight completion. From workflow creation the gate was complete after 7.83, 2.45 and 35.28 minutes respectively, with the last push also waiting before job creation. Those intervals are the observed cost of getting through the barrier. Historical records supply no paired estimate of the change in overall queue wall time under different scheduling. Keep the current gate and measure its wait/completion, downstream starts, and total wall in shadow mode.

## Fallback and rollout

- Evaluate only from the actual protected `refs/heads/main` push. Read GitHub Actions with a scoped read-only identity. Verify repository and head-repository IDs, official workflow ID and path, source workflow blob and committed dependency closure, source event and main merge-queue provenance, exact SHA and run and attempt IDs. Require one unambiguous completed successful source per decision, available before the decision and inside a bounded freshness window. Six hours was a replay assumption. A source re-run with ambiguous lineage or incomplete execution evidence triggers fallback. Reject PR runs, manually dispatched runs, other repos, reused check names and producer-supplied success strings.
- Validate the complete attempt-scoped job inventory and execution proof from the official run. Require full scope, full-archive digest, all six distinct nonempty partitions with matching archive/inventory and coverage totals, all full feature commands, and doctests. Bind the runtime-input evidence to that same run, attempt and SHA. Stay within read-only Actions and a trusted verifier definition. Preserve check names and run the aggregate on the push. In shadow, its existing logic stays in charge. Any eventual enforcement change must make the aggregate verify a receipt explicitly.
- On missing, stale, partial, skipped, unsuccessful, mismatched or ambiguous evidence, API or parser failure, or an inconclusive input comparison, run the full current protected-push workflow. Reuse the archive and shard jobs only as an all-or-nothing execution result. Keep local preflight, all retained jobs and all release/host checks. Provide an immediate force-full switch. Fallback must happen before scheduling the eligible jobs so a failed lookup cannot strand required checks.
- Observe at least 100 consecutive protected pushes in shadow with all current jobs and results intact, including cancelled pushes in the denominator and failure fixtures among comparisons. Record rejection reasons, source/target run IDs, evidence and actual outcomes, verification cost, per-job runner-minutes, wall time and image/deploy readiness. Require zero unexplained would-reuse disagreements, successful full fallback drills, and a measured positive net-work and wall-time benefit before opting in to the nine-job pilot. Any unexplained disagreement returns the gate to shadow. Retain the current documentation selector and defer any cross-SHA rollout.

## Reproducing the evidence

The companion offline Python script checks historical structural matches against real conclusions, measures the recorded jobs by timestamp, estimates the fixed-scheduling counterfactual, and injects rejection cases. Save the metadata to a temporary directory with the commands below. [Replay script](merge-queue-ci-replay.py)

```sh
git clone --filter=blob:none --no-checkout --single-branch --branch main https://github.com/aq-platform/aq-server /tmp/aq-ci-history
mkdir -p /tmp/aq-ci-evidence
cd /tmp/aq-ci-evidence
api=https://api.github.com/repos/aq-platform/aq-server
curl -fsSL "$api/actions/workflows/ci.yml/runs?event=push&branch=main&created=2026-12-07T08%3A17%3A00Z..2026-12-08T23%3A59%3A59Z&per_page=100" -o pushes.json
curl -fsSL "$api/actions/workflows/ci.yml/runs?event=merge_group&status=success&created=2026-12-07&per_page=100" -o queue7.json
curl -fsSL "$api/actions/workflows/ci.yml/runs?event=merge_group&status=failure&created=2026-12-07..2026-12-08&per_page=100" -o failures.json
curl -fsSL "$api/actions/workflows/ci.yml/runs?head_sha=97958ca47ea51bee6ce53c1ec1fcec58ec780215&per_page=100" -o docs.json
curl -fsSL "$api/actions/workflows/server-image.yml/runs?event=push&branch=main&head_sha=35fa1348a0642fd8d89cd36cfcc66312e8c352b2&per_page=100" -o image35fa.json
curl -fsSL "$api/rules/branches/main?per_page=100" -o main-rules.json
for id in 47998648737 48007957060 48157034744; do
    curl -fsSL "$api/actions/runs/$id" -o "$id.json"
done
for id in 47887586281 47904809823 47868582957 47881219606 47823721846 47829531855 \
          47817803048 47826220027 47813045105 47816902847 47797151212 47802407822 \
          47794761152 47800353494 47789549686 47793686290 47785723738 47790280374 \
          47774968328 47779073482 48007957060 48019003049 48157034744 48168195583 \
          47949279419 47949281703 47959062063 47959342575 47946372659 47946372688 \
          47998648737 48100258929 48168662295 48168195625; do
    curl -fsSL "$api/actions/runs/$id/attempts/1/jobs?per_page=100" -o "$id-jobs.json"
done
```

From the workspace run `python3 docs/research/merge-queue-ci-replay.py /tmp/aq-ci-evidence /tmp/aq-ci-history`. The already captured job records are all from attempt 1. API retention or a later rerun can change what can be retrieved. Use the full SHA from the run and `git -C /tmp/aq-ci-history diff --name-status <base> <head>` for predecessor and workflow/dependency comparisons. For the failed and rebuilt #537/#539 runs, use `git -C /tmp/aq-ci-history archive <sha> scripts/migration_catalog.py scripts/install-aq-skills.py crates/aq-server/migrations skills | tar -x -C <temporary-directory>`, then run that revision's catalog and installer. The pinned checkout's `python3 scripts/test-ci-scope.py` exercises docs and mixed classification, changed/deleted inputs and a real temporary Git predecessor case.
