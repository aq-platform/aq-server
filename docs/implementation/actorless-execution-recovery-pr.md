PR description: Preserve retry authorization through execution recovery

A recovery attempt whose required check fails can be held as
`actorless_lineage`, requiring another supervisor retry even when its lineage
already has retry authorization. Follow the predecessor's durable
`profiled_replacement_releases` receipt as well as a `rework_required`
settlement when checking that authorization. The release must belong to the
same task and precede the successor's offer expiry. It carries authorization
from earlier in the chain; it does not grant new authorization or reset budgets.

Follow-up to [#661](https://github.com/aq-platform/aq-server/pull/661)
(84aaace4, task e151). That fix covered recovery after delivery or settlement
returned a result. Its tests explicitly seeded `rework_required` settlement
rows. Execution recovery can instead release a stopped, retained, quiescent
predecessor through B4 without such a settlement row. The guard then stopped
at that edge and treated the recovery as actorless. #661's stated lineage
authorization intent should cover this case; its recovery-edge detection and
fixtures did not.

Regression coverage models an owner-authorized retry, a failed execution with
only a replacement release, and a recovery whose required `tests (shard 3/6)`
check fails. It asserts automatic `work.return`, `rework_required`, and no
delivery wait requiring another owner retry. A companion test preserves the
hold for execution recovery without any owner action. The existing #661
settlement-recovery tests remain in the same module.

The sandbox has no Git history, so the original #661 diff could not be read;
the explanation above comes from the retained guard, its task-e151 comments
and regression fixtures. Database-backed test execution requires PostgreSQL.
