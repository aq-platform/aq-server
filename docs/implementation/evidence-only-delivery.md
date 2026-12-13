# Evidence-only delivery

A retained `aq.default-completion.v1` policy can explicitly set
`"disposition":"evidence_only"`. The default, `"complete_task"`, preserves
ordinary completion. This is a policy decision bound to the assignment's
validation-policy artifact; conclusion text and review comments do not select
it. Configure that policy before dispatching evidence-only work.

After verified merged publication, settlement retains the source and report,
records terminal `evidence_only` automatic and delivery decisions, and leaves
the Graph task open. No completion operation or Graph receipt is created. The
attempt keeps its claim; this disposition grants no authority for another attempt.
Replays return the same disposition, and publication is no longer announced or
subject to delivery-hold expiry.

The existing host catalog has no evidence-only success outcome for
`work.complete`. That command refuses task completion with `stale_result`;
the separate delivery decision records that publication has settled.
Migration 0282 extends the two disposition constraints without altering
historical results. It does not repair tasks already completed by prior code.

The regression names worker task 385fa29d / PR 261 and exercises recorded-merge
settlement, direct completion replay, report replay, retained evidence and the
absence of a Graph write or completion receipt. PostgreSQL execution is covered
by the existing `it_profiled` CI binary.
