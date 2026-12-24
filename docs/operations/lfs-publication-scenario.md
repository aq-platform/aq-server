# LFS protected publication scenario

`scripts/lfs-publication-smoke.py` follows the
[custody scenario](lfs-custody-scenario.md) past the task ref. Two enrolled
workers take LFS work from protected main into sandboxes. The shipped delivery
playbook publishes it, waits for its check and merges it, and sends work back.

GitHub is `scripts/lfs_forge.py`: Git and LFS over verified TLS, the REST and
GraphQL calls delivery makes, protected main, and faults the scenario
switches on. It is reachable only inside the disposable stack. Nothing
contacts github.com, and every credential is generated for the run.

```sh
python3 scripts/test-lfs-publication.py --download-lfs   # forge, agent and driver
python3 scripts/lfs-publication-smoke.py --require-all   # needs Docker, runs in CI
```

The server image has the deployed features except `provider_records`, whose
import runs at first start, before this stack has a provider config. Playbooks
use the `host_v10` catalogue. Automatic routing is off, because choosing a
route needs a judgment model.

| L11 criterion | Proof |
| --- | --- |
| 1. Digest and length at every checkout, unchanged pointer, offline history | The case compares each sandbox report and each fresh official clone with independently computed bytes and raw pointers, including the reverted revision. Restoring both versions with the upstream gone and a clean node is the custody scenario. |
| 2. One transfer when concurrent, isolated edits, no build on a pointer | The case counts one upstream download and one worker transfer, then none for two attempts at once, and an edit in one leaves the other's asset alone. aq-worker tests `concurrent_attempts_transfer_once_and_warm_hits_reauthorize`, `real_client_cold_warm_isolated_copies_and_eviction_preserve_edits` and `successful_client_exit_with_pointer_remaining_cannot_hydrate` cover simultaneous cold attempts and the pointer refusal. |
| 3. Failures keep the work and the remote head; one publication and settlement | The case holds missing and corrupt sources before any sandbox, and denied and interrupted uploads before any branch. It loses the reply to a successful push, then asserts one push, one merge and one settlement. A denied grant is the custody scenario's authority check. |
| 4. Versions, counts, times, memory and storage; no silent skip | `evidence.json` in the `lfs-publication` artifact. Each worker's peak memory is its service process's high-water mark, and its storage includes the object cache and repositories. `--require-all` and the `tests` check refuse a skipped case. |
| 5. Returns, with and without a conflict | A failed check returns a task that then builds main's new asset on a cold worker and merges on the same pull request. The conflicting return is its own case, below. |

## The conflicting return fails today

`conflicting-lfs-return` shows that the pull request stays open and unmerged with
both assets downloadable. It then fails: a return that conflicts with main in a
repository with LFS never launches. aq-server refuses each launch with "workspace
source requirements changed by main" until the task has used its launches. What
an agent should receive for such a conflict is an open owner decision. The case
stays required, so the `LFS protected publication` and `tests` checks stay red
until that is settled. It stops as soon as the server gives up on the task.
