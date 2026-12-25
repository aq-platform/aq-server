# Run a task's checks

A task's agent starts this playbook with its task id to run the project's
required checks on the task branch before it hands in. Read the task and its
project's facts. Stop with limit when max_check_runs is not 0 and check_runs
has reached it. Stop with unconfigured when required_checks is unset, and
with no_checks when the list is empty.

Publish the task branch's current head. When that head's checks already
failed, rerun its failed jobs once; both answers go on. Make sure a draft
pull request exists, then wait longest_check_wait_ms (the project's facts)
for the required checks. The host ends that wait itself: allow six hours for
its answer.

Answer passed; checks_failed with the failed check names and the log excerpt
read from the task's facts after the wait; conflict when the branch does not
merge with the default branch; closed when the pull request was closed;
pending when the wait or an operation did not finish; refused when the branch
could not be published or the pull request opened.
