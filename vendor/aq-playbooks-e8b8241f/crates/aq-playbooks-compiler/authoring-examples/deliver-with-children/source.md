# Deliver a task's result

When a task has a result, read it, publish its branch and build the environments
it changes. Wait up to thirty minutes for the build. Then land the published
head as described under "Landing" below.

When landing reports merged, admit the built environments and complete the
task. When the build changed no environments, land the same way and complete
without admission. Wait up to five minutes for admission; if it fails, notify
the supervisor and complete anyway.

When the build or landing checks fail, send the task back to its agent to
start from current main, while its returns remain below the limit in the
facts. Include the failed build step for a build failure. Otherwise hold it
and notify the supervisor. When landing reports a hold, or a build does not
answer in time, hold the task for policy. If landing fails or is cancelled,
finish with failure.

When a project's base environment changes, rebuild it as described under
"Rebuilding" below.

## Rebuilding

Rebuild the project's environments on the new base. Wait up to thirty
minutes for the build, allowing one extra minute for a failure to answer.
When the base changed none of them, report that nothing changed. Admit the
builds, waiting up to five minutes; report rebuilt when they are admitted.
Notify the supervisor if rebuilding or admission fails or does not answer,
keeping the environments the project already has, and report that the
supervisor was told.

## Landing

For a task and the expected published head, open its pull request and wait up
to two minutes for it to open. If opening is refused or does not finish in
time, landing fails.

Wait up to thirty minutes for checks, allowing one extra minute for the
answer. If checks fail, report that checks failed. If they conflict, the
pull request closes, or checks do not answer in time, report that it should
be held.

If checks pass, merge by squashing, requiring the expected published head.
Wait up to five minutes for the merge. Report merged when it succeeds and
held when it cannot merge or does not answer. Unexpected immediate answers
and command errors make landing fail. Landing leaves admission, completion,
returns and notifications to delivery.
