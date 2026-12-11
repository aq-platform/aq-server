# Land a published pull request

For a task and the expected published head, open its pull request and wait up
to two minutes for it to open. If opening is refused or does not finish in
time, finish with failure.

Wait up to thirty minutes for checks, allowing one extra minute for the
answer. If checks fail, report that checks failed. If they conflict, the
pull request closes, or checks do not answer in time, report that it should
be held.

If checks pass, merge by squashing, requiring the expected published head.
Wait up to five minutes for the merge. Report merged when it succeeds and
held when it cannot merge or does not answer. Unexpected immediate answers
and command errors finish with failure. Leave admission, completion, returns
and notifications to the caller.
