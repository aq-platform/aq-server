# AQ host catalog 2.11.0

The delivery lineage of catalog 2.10.0 with the commands and events of a
research loop (epic research-loops): a playbook policy runs an unattended
research loop, one run per round, and every stage of a round is a batch of
tasks the host creates in one operation.

## Added

- `research.batch.start` 1.0.0, asynchronous like `pull_request.await_checks`,
  capability `research.batch.start`. Input `{loop, batch, stage, run, score?,
  items_from?, max_items?, base_task?, deadline_ms}`; `run` and `score` are
  task templates `{title, body, acceptance_criteria, role?, labels?}`, and
  `max_items` is required with `items_from` (items past it are dropped). It
  answers `accepted {handle}` or at once `refused {reason}` (`loop_stopped`,
  `batch_open`, `invalid_spec`, `items_unreadable`). The handle stands for
  the whole batch; a join on it completes once with `finished` (every task
  terminal) or `timed_out` (the deadline closed the batch), both with
  `{batch, tasks, dropped, finished, failed, cancelled, unscored, top: [{task,
  score}], round, best_score, best_task, rounds_since_improvement}`.
- `research.round.start` 1.0.0: `{loop}` answers `started {round}` and sends
  `aq.research.round_started`, or `refused {reason: loop_stopped}`.
- `research.loop.stop` 1.0.0: `{loop, reason}` answers `stopped {}`.
- `research.policy.revise` 1.0.0: `{loop, review_task}` answers
  `completed {submitted}`.
- The event `aq.research.round_started` 1.0.0, `{project, loop, round,
  best_score, best_task, rounds_since_improvement}`: the only trigger of a
  research policy; one run is one round.
- The event `aq.research.batch_completed` 1.0.0, the completion event of
  `research.batch.start` (an asynchronous contract needs one whose payload
  its completion fits; `aq.delivery.completed` cannot carry `finished` or
  `timed_out` and stays unchanged). It is not a trigger.

Playbook schemas have no floats, so `score` and `best_score` are integers in
millionths: score × 1 000 000, rounded. The host refuses a score whose scaled
value does not fit a signed 64-bit integer and keeps the score itself as a
float. A policy compares the integers with `lt`.

Every contract of 2.10.0, and every event, is byte-identical.

## Files

`registry.json`, `manifest.json`, `fixtures.json` and `notes.json` follow the
shape of catalog 2.10.0's (the compatibility section lists the added commands
and events). The pin beside this directory records their digests.
