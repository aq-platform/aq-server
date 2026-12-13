# Deliver through a landing playbook

When a task has a result, read it, publish its branch and build the environments
it changes. Wait up to thirty minutes for the build. Ask the landing playbook
to open the pull request, wait for checks and squash merge the published head.

When landing reports merged, admit the built environments and complete the
task. When the build changed no environments, use the same landing playbook
and complete without admission. Wait up to five minutes for admission; if it
fails, notify the supervisor and complete anyway.

When the build or landing checks fail, send the task back to its agent to
start from current main, while its returns remain below the limit in the
facts. Include the failed build step for a build failure. Otherwise hold it
and notify the supervisor. When landing requests a hold, or a build does not
answer in time, hold the task for policy. If landing fails or is cancelled,
finish with failure.

When a project's base environment changes, rebuild its environments and admit
the builds. Notify the supervisor if rebuilding or admission fails, keeping
the environments the project already has.
