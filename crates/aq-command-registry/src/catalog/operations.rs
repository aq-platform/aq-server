//! Owner administration commands.
use super::*;

/// `pull_request.close` and `pull_request.dequeue` params. The route names no
/// project in its path, so the owner bridge refuses a project supervisor.
const PULL_REQUEST_INTERVENTION: &str = r#"{"type":"object","additionalProperties":false,"required":["operation_id","project_id","number","reason"],"properties":{"operation_id":{"type":"string","format":"uuid","description":"Your ID for this intervention; repeat it to retry safely"},"project_id":{"type":"string","format":"uuid","description":"The project whose onboarded repository holds the pull request"},"number":{"type":"integer","minimum":1,"maximum":1000000000,"description":"The pull request number"},"reason":{"type":"string","minLength":1,"maxLength":2048,"description":"Why; recorded in the audit log"}}}"#;

pub(super) const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        supervisor: Some(Route::post(
            "/api/v1/commands/host.exec",
            Body::Local,
            Params::Inline(
                r#"{"type":"object","additionalProperties":false,"required":["operation_id","reason","command"],"properties":{"operation_id":{"type":"string","format":"uuid"},"reason":{"type":"string","minLength":1,"maxLength":1024},"command":{"type":"string","minLength":1,"maxLength":8192},"cwd":{"type":"string","maxLength":4096,"description":"Absolute host working directory, or omit for the execution user's home"}}}"#,
            ),
        )),
        ..mutation(
            "host.exec",
            "host.exec",
            TargetRule::Own,
            "Run a bounded shell command on the AQ host as the dedicated host user. Global supervisor only, off until the owner enables host_exec_enabled in Settings. Supply a reason and operation_id. Repeat the same request to recover its result.",
        )
    },
    owner_write(
        "observation.transport.recover",
        "observation.transport.admin",
        "Record the lost observation sequence range and advance a node's server cursor to its worker's acknowledged cursor. Owner only. Repeat the same operation_id and evidence to retrieve the original receipt.",
        post_route(
            "/api/observations/transport/recover",
            &[],
            r#"{"type":"object","additionalProperties":false,"required":["operation_id","reason","gap"],"properties":{"operation_id":{"type":"string","format":"uuid"},"reason":{"type":"string","minLength":1,"maxLength":2048},"gap":{"type":"object","additionalProperties":false,"required":["node_id","owner_id","store_id","admitted_boot_id","server_owner_revision","worker_owner_revision","server_through","worker_acknowledged_through"],"properties":{"node_id":{"type":"string","format":"uuid"},"owner_id":{"type":"string","format":"uuid"},"store_id":{"type":"string","format":"uuid"},"admitted_boot_id":{"type":"string","format":"uuid"},"server_owner_revision":{"type":"integer","minimum":2},"worker_owner_revision":{"type":"integer","minimum":2},"server_through":{"type":"integer","minimum":0},"worker_acknowledged_through":{"type":"integer","minimum":0},"retained":{"type":["object","null"],"additionalProperties":false,"required":["first","last"],"properties":{"first":{"type":"integer","minimum":1},"last":{"type":"integer","minimum":1}}}}}}}"#,
        ),
    ),
    owner_write("observation.parser.upload", "intelligence.admin", "Stage bounded archive or transcript chunks for parser qualification; actor-bound and retryable by upload_id and byte_offset; returns next_offset", post_route("/api/intelligence/parsers/upload", &[], r#"{"type":"object","additionalProperties":false,"required":["upload_id","kind","byte_offset","data_base64"],"properties":{"upload_id":{"type":"string","format":"uuid"},"kind":{"enum":["archive","transcript"]},"byte_offset":{"type":"integer","minimum":0},"data_base64":{"type":"string","maxLength":32768,"description":"At most 24576 decoded bytes; retry identical bytes at the same offset"}}}"#)),

    read("observation.parser.check", "intelligence.admin", TargetRule::Own, "Report parser drift per harness for every enrolled worker revision against the effective catalog; unknown releases require registration").with_owner(Some(post_route("/api/intelligence/parsers/check", &[], r#"{"type":"object","additionalProperties":false,"properties":{},"required":[]}"#))),
    owner_write("observation.parser.release", "intelligence.admin", "Register digest-verified worker source archive evidence; computes parsers and checks capability artifact, retaining references only", post_route("/api/intelligence/parsers/release", &[], r#"{"type":"object","additionalProperties":false,"properties":{"worker_version":{"type":"string","maxLength":64},"manifest":{"type":"object","required":["source_revision","archive_sha256"],"properties":{"source_revision":{"type":"string","pattern":"^[0-9a-f]{40}$"},"archive_sha256":{"type":"string","pattern":"^[0-9a-f]{64}$"}}},"archive_base64":{"type":"string","description":"Base64 of the immutable gzip source archive; digest checked against manifest"},"reason":{"type":"string","minLength":1,"maxLength":2048},"upload_id":{"type":"string","format":"uuid"}},"required":["worker_version","manifest","reason"],"oneOf":[{"required":["archive_base64"]},{"required":["upload_id"]}]}"#)),
    owner_write("observation.parser.authorize", "intelligence.admin", "Qualify and authorize a release parser for new attempts without restart; owner or global supervisor; retry the same operation_id", post_route("/api/intelligence/parsers/authorize", &[], r#"{"type":"object","additionalProperties":false,"properties":{"operation_id":{"type":"string","format":"uuid"},"qualification":{"type":"object","description":"Schema 1 qualification record, as check-observation-parsers.py authorize accepts"},"transcript":{"type":"string","description":"Actual CLI transcript JSONL bytes; digest and CLI metadata verified; transcript body is not retained in authorization history"},"reason":{"type":"string","minLength":1,"maxLength":2048},"transcript_upload_id":{"type":"string","format":"uuid"}},"required":["operation_id","qualification","reason"],"oneOf":[{"required":["transcript"]},{"required":["transcript_upload_id"]}]}"#)),
    owner_write("observation.parser.rollback", "intelligence.admin", "Roll back a stored parser authorization for new attempts; existing generations keep their frozen authority; retry the same operation_id", post_route("/api/intelligence/parsers/rollback", &[], r#"{"type":"object","additionalProperties":false,"properties":{"operation_id":{"type":"string","format":"uuid"},"change_id":{"type":"string","format":"uuid"},"reason":{"type":"string","minLength":1,"maxLength":2048}},"required":["operation_id","change_id","reason"]}"#)),
    read("observation.parser.verify_fresh", "intelligence.admin", TargetRule::Own, "Verify fresh session.events usage, model attribution, counter basis, unknown reasons and accounting marks under an authorized parser").with_owner(Some(post_route("/api/intelligence/parsers/verify-fresh", &[], r#"{"type":"object","additionalProperties":false,"properties":{"attempt_id":{"type":"string","format":"uuid"},"worker_source_revision":{"type":"string","pattern":"^[0-9a-f]{40}$"},"harness":{"enum":["codex","claude"]},"after_ms":{"type":"integer","minimum":0}},"required":["attempt_id","worker_source_revision","harness","after_ms"]}"#))),

    owner_write(
        "source.exports.orphans",
        "source.admin",
        "Reconcile aged orphaned and settled source exports and delete released aq-git bundles. Defaults to dry run. Set dry_run=false to apply. Each pass handles up to 64 releases and 64 pending deletions",
        post_route(
            "/api/source-exports/orphans",
            &[],
            r#"{"type":"object","additionalProperties":false,"properties":{"dry_run":{"type":"boolean","default":true}}}"#,
        ),
    ),
    owner_write(
        "provider.credential.reload",
        "intelligence.admin",
        "Re-read one subscription login (Codex auth.json or Claude token) from its configured source file, validate it with a read-only provider probe, and store it as the newest version without a server restart; clears needs_reload. Retry with the same operation_id. Returns status and version only, never the login (owner or global supervisor)",
        post_route(
            "/api/provider-credentials/reload",
            &[],
            r#"{"type":"object","additionalProperties":false,"required":["operation_id","credential","revision"],"properties":{"operation_id":{"type":"string","format":"uuid","description":"Your ID for this reload; repeat it to retry safely"},"credential":{"type":"string","minLength":3,"maxLength":1100,"pattern":"@","description":"The credential profile as id@version (see the intelligence settings)"},"revision":{"type":"integer","minimum":1,"description":"The configured credential's registry revision"}}}"#,
        ),
    ),
    owner_write(
        "provider.credential.report_rejection",
        "intelligence.admin",
        "Report that the provider refused a stored subscription login (refresh_token_reused or invalid_grant): the credential is marked needs_reload, shown in provider.accounts and the digest, and not selected until provider.credential.reload stores a newer login. Nothing is retried (owner or global supervisor)",
        post_route(
            "/api/provider-credentials/rejected",
            &[],
            r#"{"type":"object","additionalProperties":false,"required":["credential","revision","provider_message"],"properties":{"credential":{"type":"string","minLength":3,"maxLength":1100,"pattern":"@","description":"The credential profile as id@version"},"revision":{"type":"integer","minimum":1},"provider_message":{"type":"string","minLength":1,"maxLength":4096,"description":"The provider's answer or the CLI's error line; only refresh_token_reused and invalid_grant are accepted, and the text is not stored"},"version":{"type":"integer","minimum":0,"description":"The stored version the refusal was seen on; omitted: the newest"}}}"#,
        ),
    ),
    owner_write(
        "worker.capabilities.refresh",
        "worker.control",
        "Get a fresh capability inventory from one online worker node on its current boot, without stopping, draining or handing off its running attempts. Refuses with node_offline, boot_mismatch (boot_id names another boot), observation_quota_full or node_not_registered, then waits up to wait_ms for the node's next inventory commit and answers the newer inventory_revision, or no_new_inventory. Give a reason for the audit receipt (worker.capabilities.refresh.show). Retry with the same operation_id (owner or global supervisor)",
        post_route(
            "/api/worker-nodes/capabilities/refresh",
            &[],
            r#"{"type":"object","additionalProperties":false,"required":["operation_id","node_id","reason"],"properties":{"operation_id":{"type":"string","format":"uuid","description":"Your ID for this refresh; repeat it to retry safely and read the original receipt"},"node_id":{"type":"string","format":"uuid","description":"The worker node (worker.list)"},"boot_id":{"type":"string","format":"uuid","description":"The boot you expect the node to be on; omit for its current boot"},"reason":{"type":"string","minLength":1,"maxLength":2048,"description":"Why; recorded in the audit receipt"},"wait_ms":{"type":"integer","minimum":0,"maximum":35000,"description":"How long to wait for the node's next inventory commit (default 35000)"}}}"#,
        ),
    ),
    read("worker.capabilities.refresh.show", "worker.control", TargetRule::Own, "The audit receipt of one worker.capabilities.refresh by its operation_id: who asked, the node and boot, the reason, the outcome and the inventory revisions (owner or global supervisor)")
        .with_owner(Some(Route::get(
            "/api/worker-nodes/capabilities/refreshes/{operation_id}",
            &[("operation_id", "operation_id")],
        ))),
    owner_write(
        "pull_request.close",
        "pull_request.admin",
        "Close a pull request of the project's onboarded GitHub repository without merging it, with AQ's GitHub App; a close also takes it out of the merge queue. Give a reason: it is kept in the audit log and the receipt. An AQ publication the pull request backs is settled: its running pull request waits complete on the delivery driver's next pass and the playbook holds the result. Retry with the same operation_id (owner or global supervisor)",
        post_route("/api/pull-requests/close", &[], PULL_REQUEST_INTERVENTION),
    ),
    owner_write(
        "pull_request.dequeue",
        "pull_request.admin",
        "Take a pull request of the project's onboarded GitHub repository out of the merge queue with AQ's GitHub App. The pull request stays open. Give a reason to keep in the audit log and the receipt. Running AQ check and merge waits end on the delivery driver's next pass and the playbook holds the result. Retry with the same operation_id (owner or global supervisor)",
        post_route("/api/pull-requests/dequeue", &[], PULL_REQUEST_INTERVENTION),
    ),
    owner_write(
        "pull_request.enqueue",
        "pull_request.admin",
        "Put an open pull request of the project's onboarded GitHub repository into the merge queue with AQ's GitHub App. Give the full expected head SHA and a reason for the audit log. Refuses a changed head. Retry with the same operation_id (owner or global supervisor)",
        post_route(
            "/api/pull-requests/enqueue",
            &[],
            r#"{"type":"object","additionalProperties":false,"required":["operation_id","project_id","number","reason","expected_head_sha"],"properties":{"operation_id":{"type":"string","format":"uuid","description":"Your ID for this intervention; repeat it to retry safely"},"project_id":{"type":"string","format":"uuid","description":"The project whose onboarded repository holds the pull request"},"number":{"type":"integer","minimum":1,"maximum":1000000000,"description":"The pull request number"},"reason":{"type":"string","minLength":1,"maxLength":2048,"description":"Why; recorded in the audit log"},"expected_head_sha":{"type":"string","pattern":"^([0-9a-f]{40}|[0-9a-f]{64})$","description":"The full head commit to enqueue"}}}"#,
        ),
    ),
    owner_write(
        "task.delivery.hold",
        "project.admin",
        "Hold a task before delivery. Publish mode retains the result without publishing it. Queue mode permits a reviewable pull request and requires separate approval before enqueue. Set partial_result_id to the exact current result when the hold is for unfinished work. Name what the hold waits for in until (a merge, a deploy or a task) whenever it waits for one: AQ then withdraws the hold by itself when that has happened.",
        post_route(
            "/api/projects/{project_id}/tasks/{task_id}/delivery-holds",
            &[],
            r#"{"type":"object","additionalProperties":false,"required":["project_id","task_id","operation_id","mode","reason","release_condition"],"properties":{"project_id":{"type":"string","format":"uuid"},"task_id":{"type":"string","format":"uuid"},"operation_id":{"type":"string","format":"uuid"},"mode":{"enum":["publish","queue"]},"reason":{"type":"string","minLength":1,"maxLength":2048},"release_condition":{"type":"string","minLength":1,"maxLength":512},"partial_result_id":{"type":"string","format":"uuid","description":"Exact current result held because its work is incomplete; raises the next automatic route by one level."},"until":{"type":"object","additionalProperties":false,"required":["on"],"description":"The merge, deploy or task the hold waits for; AQ withdraws the hold when it has happened. Name exactly one of task_id, pull_request and commit","properties":{"on":{"enum":["merge","deploy","task"]},"project_id":{"type":"string","format":"uuid","description":"The project of the task or pull request; default: this task's project"},"task_id":{"type":"string","format":"uuid"},"pull_request":{"type":"integer","minimum":1,"maximum":1000000000},"commit":{"type":"string","pattern":"^[0-9a-f]{40}$"}}}}}"#,
        ),
    ),
    owner_write(
        "task.delivery.release",
        "project.admin",
        "Attest that a delivery hold's named condition was met for the exact current result and published pull request head. Give evidence and retry with the same operation ID. A hold's retained result, whose attempt task.retry released (task.delivery.show retained_result), is approved by giving the task claim back to that attempt first (custody_reclaimed). Refused with delivery_result_superseded once a newer attempt started, delivery_result_successor_offered while another attempt holds the task, delivery_result_not_held when the hold does not name it or was withdrawn, and delivery_result_already_settled after task.delivery.settle.",
        post_route(
            "/api/projects/{project_id}/tasks/{task_id}/delivery-holds/release",
            &[],
            r#"{"type":"object","additionalProperties":false,"required":["project_id","task_id","operation_id","hold_id","result_id","evidence"],"properties":{"project_id":{"type":"string","format":"uuid"},"task_id":{"type":"string","format":"uuid"},"operation_id":{"type":"string","format":"uuid"},"hold_id":{"type":"string","format":"uuid"},"result_id":{"type":"string","format":"uuid"},"pull_request":{"type":"integer","minimum":1,"maximum":1000000000},"published_head":{"type":"string","pattern":"^[0-9a-f]{40}([0-9a-f]{24})?$"},"evidence":{"type":"string","minLength":1,"maxLength":2048}}}"#,
        ),
    ),
    owner_write(
        "task.delivery.settle",
        "project.admin",
        "Settle a delivery hold's retained result as not deliverable: the result whose attempt no longer holds the task (task.delivery.show retained_result, for example after task.retry). Keeps its branch, pull request and retained source. Give evidence and retry with the same operation ID. Before a newer attempt starts, task.delivery.release can deliver it instead. Refuses the current result (delivery_result_current), any other result (delivery_result_not_retained), a merged one (delivery_result_delivered) and a second settlement (delivery_result_already_settled).",
        post_route(
            "/api/projects/{project_id}/tasks/{task_id}/delivery-holds/settle",
            &[],
            r#"{"type":"object","additionalProperties":false,"required":["project_id","task_id","operation_id","hold_id","result_id","evidence"],"properties":{"project_id":{"type":"string","format":"uuid"},"task_id":{"type":"string","format":"uuid"},"operation_id":{"type":"string","format":"uuid"},"hold_id":{"type":"string","format":"uuid"},"result_id":{"type":"string","format":"uuid"},"evidence":{"type":"string","minLength":1,"maxLength":2048}}}"#,
        ),
    ),
    owner_write(
        "task.delivery.withdraw",
        "project.admin",
        "Permanently withdraw a delivery hold with an audited reason. Only the hold owner or global supervisor may withdraw it. Retry with the same operation ID.",
        post_route(
            "/api/projects/{project_id}/tasks/{task_id}/delivery-holds/withdraw",
            &[],
            r#"{"type":"object","additionalProperties":false,"required":["project_id","task_id","operation_id","hold_id","reason"],"properties":{"project_id":{"type":"string","format":"uuid"},"task_id":{"type":"string","format":"uuid"},"operation_id":{"type":"string","format":"uuid"},"hold_id":{"type":"string","format":"uuid"},"reason":{"type":"string","minLength":1,"maxLength":2048}}}"#,
        ),
    ),
    read("task.delivery.show", "project.admin", T, "Inspect a task's delivery holds and exact current approval. retained_result names a result the holds may name whose attempt no longer holds the task, and its settlement")
        .with_owner(Some(Route::get(
            "/api/projects/{project_id}/tasks/{task_id}/delivery-holds",
            &[("project_id", "project_id"), ("task_id", "task_id")],
        ))),
    owner_write(
        "project.set",
        "project.admin",
        "Create a project at expected_revision 0; use settings.set project.<id>.binding for edits",
        post_route(
            "/api/projects/{id}",
            &[("id", "project_id")],
            r#"{"type":"object","additionalProperties":false,"required":["project_id","operation_id","expected_revision","binding"],"properties":{"project_id":{"type":"string","format":"uuid"},"operation_id":{"type":"string","format":"uuid","description":"Your ID for this change; repeat it to retry safely"},"expected_revision":{"type":"integer","minimum":0,"description":"Must be 0 to create; use settings.set project.<id>.binding for edits"},"binding":{"type":"object","description":"The whole binding, as project.show returns it; its project_id must be this project"}}}"#,
        ),
    ),
    owner_write(
        "project.disable",
        "project.admin",
        "Disable a project so no new work starts in it",
        post_route(
            "/api/projects/{id}/disable",
            &[("id", "project_id")],
            r#"{"type":"object","additionalProperties":false,"required":["project_id","operation_id","expected_revision"],"properties":{"project_id":{"type":"string","format":"uuid"},"operation_id":{"type":"string","format":"uuid","description":"Your ID for this change; repeat it to retry safely"},"expected_revision":{"type":"integer","minimum":1}}}"#,
        ),
    ),
    owner_write(
        "project.delete",
        "project.admin",
        "Delete a disabled project (owner or global supervisor): it leaves project.list, task.overview and the dashboard, and its project supervisor stops. Refused with typed blockers (project_enabled, live_attempts, held_attempts, pending_deliveries, open_operations) until none is left. Its task, result and audit history and its revisions stay readable by ID; the GitHub repository is never deleted. Retry with the same operation_id",
        post_route(
            "/api/projects/{id}/delete",
            &[("id", "project_id")],
            r#"{"type":"object","additionalProperties":false,"required":["project_id","operation_id","expected_revision","reason"],"properties":{"project_id":{"type":"string","format":"uuid"},"operation_id":{"type":"string","format":"uuid","description":"Your ID for this change; repeat it to retry safely"},"expected_revision":{"type":"integer","minimum":1,"description":"The project's current revision (project.show)"},"reason":{"type":"string","minLength":1,"maxLength":4096,"description":"Why the project is deleted; recorded with who deleted it and when"}}}"#,
        ),
    ),
    owner_write(
        "project.pause",
        "project.admin",
        "Pause a project: it admits no new attempt and runs no delivery merge until it is resumed; running attempts continue",
        post_route(
            "/api/projects/{id}/pause",
            &[("id", "project_id")],
            r#"{"type":"object","additionalProperties":false,"required":["project_id","operation_id","reason"],"properties":{"project_id":{"type":"string","format":"uuid"},"operation_id":{"type":"string","format":"uuid","description":"Your ID for this change; repeat it to retry safely"},"reason":{"type":"string","minLength":1,"maxLength":4096,"description":"Why the project is paused; the owner and the digest show it"}}}"#,
        ),
    ),
    read("project.binding.refs.show", "project.admin", TargetRule::Project("project_id"), "Read the authoritative Home aq-git allowed_refs and allowed_targets")
        .with_owner(Some(Route::get("/api/projects/{id}/binding/refs", &[("id", "project_id")]))),
    owner_write(
        "project.binding.refs.add",
        "project.admin",
        "Add an exact Home source branch approval (owner or global supervisor). Preserves allowed_targets. Retry with the same operation_id; expected_revision is from project.show",
        post_route(
            "/api/projects/{id}/binding/refs/add",
            &[("id", "project_id")],
            r#"{"type":"object","additionalProperties":false,"required":["project_id","operation_id","expected_revision","branch"],"properties":{"project_id":{"type":"string","format":"uuid"},"operation_id":{"type":"string","format":"uuid","description":"Your ID for this change; repeat it to retry safely"},"expected_revision":{"type":"integer","minimum":1,"description":"The project's current revision (project.show)"},"branch":{"type":"string","minLength":1,"maxLength":255,"description":"The branch name, such as main or release/v1.4.0, without refs/heads/"}}}"#,
        ),
    ),
    owner_write(
        "project.binding.refs.remove",
        "project.admin",
        "Remove an exact Home source branch approval (owner or global supervisor). Preserves allowed_targets. Retry with the same operation_id; expected_revision is from project.show",
        post_route(
            "/api/projects/{id}/binding/refs/remove",
            &[("id", "project_id")],
            r#"{"type":"object","additionalProperties":false,"required":["project_id","operation_id","expected_revision","branch"],"properties":{"project_id":{"type":"string","format":"uuid"},"operation_id":{"type":"string","format":"uuid","description":"Your ID for this change; repeat it to retry safely"},"expected_revision":{"type":"integer","minimum":1,"description":"The project's current revision (project.show)"},"branch":{"type":"string","minLength":1,"maxLength":255,"description":"The branch name, such as main or release/v1.4.0, without refs/heads/"}}}"#,
        ),
    ),
    owner_write(
        "project.branch.change",
        "project.admin",
        "Move a project to another branch of its repository (owner only): new tasks start from and publish to it; the project ID, task history, knowledge, supervisor conversation and results stay. Pause the project first. Refused with typed blockers (project_not_paused, live_attempts, pending_deliveries) until it is paused and quiet, and with branch_not_found when the remote has no such branch. Work from before the change never delivers to the new branch. Retry with the same operation_id",
        post_route(
            "/api/projects/{id}/branch",
            &[("id", "project_id")],
            r#"{"type":"object","additionalProperties":false,"required":["project_id","operation_id","expected_revision","branch"],"properties":{"project_id":{"type":"string","format":"uuid"},"operation_id":{"type":"string","format":"uuid","description":"Your ID for this change; repeat it to retry safely"},"expected_revision":{"type":"integer","minimum":1,"description":"The project's current revision (project.show)"},"branch":{"type":"string","minLength":1,"maxLength":255,"description":"The branch name, such as main or release/v1.4.0, without refs/heads/"}}}"#,
        ),
    ),
    owner_write(
        "project.resume",
        "project.admin",
        "Resume a paused project: new attempts and delivery merges run again",
        post_route(
            "/api/projects/{id}/resume",
            &[("id", "project_id")],
            r#"{"type":"object","additionalProperties":false,"required":["project_id","operation_id"],"properties":{"project_id":{"type":"string","format":"uuid"},"operation_id":{"type":"string","format":"uuid","description":"Your ID for this change; repeat it to retry safely"}}}"#,
        ),
    ),
    owner_write(
        "project.onboard",
        "project.admin",
        "Onboard a GitHub repository as a project (resumes when repeated with the same operation ID)",
        post_route(
            "/api/repositories/onboard",
            &[],
            r#"{"type":"object","additionalProperties":false,"required":["operation_id","project_id","repository_id","github","transport","publication","template"],"properties":{"operation_id":{"type":"string","format":"uuid","description":"Your ID for this change; repeat it to retry safely"},"project_id":{"type":"string","format":"uuid"},"repository_id":{"type":"string","format":"uuid"},"github":{"type":"object","additionalProperties":false,"required":["owner","name"],"properties":{"owner":{"type":"string","minLength":1,"maxLength":100},"name":{"type":"string","minLength":1,"maxLength":100}}},"transport":{"enum":["ssh","https"]},"credential_profile":{"type":"string","description":"A configured credential profile of the transport's kind"},"default_branch":{"type":"string"},"publication":{"type":"object","additionalProperties":false,"required":["mode"],"properties":{"mode":{"enum":["pull_request","fast_forward"]},"wait_for_checks":{"type":"object","additionalProperties":false,"required":["timeout_secs"],"properties":{"timeout_secs":{"type":"integer","minimum":0}}}}},"template":{"type":"object","description":"The project binding without its project, repository and publication fields"}}}"#,
        ),
    ),
    owner_write(
        "project.create",
        "project.admin",
        "Create a project together with a new GitHub repository (created private by default and seeded with a README on the default branch, or an existing empty one adopted), then bind it as project.onboard does; resumes when repeated with the same operation ID. Never deletes or overwrites a repository",
        post_route(
            "/api/repositories/create",
            &[],
            r#"{"type":"object","additionalProperties":false,"required":["operation_id","name","github","transport","publication","template"],"properties":{"operation_id":{"type":"string","format":"uuid","description":"Your ID for this change; repeat it to retry safely. The project and repository IDs follow from it"},"name":{"type":"string","minLength":1,"description":"The project's name"},"github":{"type":"object","additionalProperties":false,"required":["owner","name"],"description":"The repository to create; an existing empty one of the same visibility is adopted, a non-empty one is refused","properties":{"owner":{"type":"string","minLength":1,"maxLength":100},"name":{"type":"string","minLength":1,"maxLength":100}}},"private":{"type":"boolean","default":true},"default_branch":{"type":"string","default":"main"},"transport":{"enum":["ssh","https"]},"credential_profile":{"type":"string","description":"A configured credential profile of the transport's kind; it creates the repository too when it is a token profile"},"creation_credential_profile":{"type":"string","description":"A configured token profile that creates the repository; needed when credential_profile is not a token profile"},"publication":{"type":"object","additionalProperties":false,"required":["mode"],"properties":{"mode":{"enum":["pull_request","fast_forward"]},"wait_for_checks":{"type":"object","additionalProperties":false,"required":["timeout_secs"],"properties":{"timeout_secs":{"type":"integer","minimum":0}}}}},"template":{"type":"object","description":"The project binding without its project, repository, name and publication fields"}}}"#,
        ),
    ),
    owner_write(
        "attempt.cancel",
        "attempt.control",
        "Ask a running attempt to stop",
        post_route(
            "/api/execution/attempts/{id}/cancel",
            &[("id", "attempt_id")],
            r#"{"type":"object","additionalProperties":false,"required":["attempt_id","operation_id","reason"],"properties":{"attempt_id":{"type":"string","format":"uuid"},"operation_id":{"type":"string","format":"uuid","description":"Your ID for this change; repeat it to retry safely"},"reason":{"type":"string","minLength":1,"maxLength":4096}}}"#,
        ),
    ),
    owner_write(
        "attempt.abandon",
        "attempt.control",
        "Abandon a stopped, unsettled attempt and release its hold on the task (cannot be undone)",
        post_route(
            "/api/execution/attempts/{id}/disposition",
            &[("id", "attempt_id")],
            r#"{"type":"object","additionalProperties":false,"required":["attempt_id","operation_id","reason"],"properties":{"attempt_id":{"type":"string","format":"uuid"},"operation_id":{"type":"string","format":"uuid","description":"Your ID for this change; repeat it to retry safely"},"reason":{"type":"string","minLength":1,"maxLength":4096}}}"#,
        ),
    ),
    owner_write(
        "attempt.dispose_source_loss",
        "attempt.control",
        "Dispose a stopped attempt only after fresh enrolled-worker custody proves local source absent, aq-git and transfers contain no recoverable source, and effects reconcile; recover material first. Retry the same operation_id",
        post_route(
            "/api/execution/attempts/{id}/source-loss-disposition",
            &[("id", "attempt_id")],
            r#"{"type":"object","additionalProperties":false,"required":["attempt_id","operation_id","reason","custody_operation_id"],"properties":{"attempt_id":{"type":"string","format":"uuid"},"operation_id":{"type":"string","format":"uuid","description":"Your ID for this change; repeat it to retry safely"},"custody_operation_id":{"type":"string","format":"uuid","description":"Fresh node-authenticated source-custody operation for this exact stopped launch"},"reason":{"type":"string","minLength":1,"maxLength":4096}}}"#,
        ),
    ),
    owner_write(
        "attempt.settle_external",
        "attempt.settle_external",
        "Settle a finished retained attempt from an exact verified PR merge, completing its task even when published or held by delivery policy. For indeterminate or unpublished results intact on the latest synced main, release the claim for task.complete. Human review and owner checkpoints keep their holds",
        post_route(
            "/api/execution/attempts/{id}/external-settlement",
            &[("id", "attempt_id")],
            r#"{"type":"object","additionalProperties":false,"required":["attempt_id","operation_id","published_head","reason"],"properties":{"attempt_id":{"type":"string","format":"uuid"},"operation_id":{"type":"string","format":"uuid"},"published_head":{"type":"string","pattern":"^[0-9a-f]{40}$"},"reason":{"type":"string","minLength":1,"maxLength":4096}}}"#,
        ),
    ),
    owner_write(
        "attempt.settle_closed_launch",
        "attempt.control",
        "Settle a launch closed before the agent started whose host evidence shows it is over but not that the harness never ran; refused unless its grant expired, its node restarted, it has no history or effects and its task ref is still at the lease. Recorded with your reason; the task gets an ordinary replacement attempt",
        post_route(
            "/api/execution/projects/{project}/attempts/{id}/closed-launch-settlement",
            &[("project", "project_id"), ("id", "attempt_id")],
            r#"{"type":"object","additionalProperties":false,"required":["project_id","attempt_id","operation_id","reason"],"properties":{"project_id":{"type":"string","format":"uuid","description":"The attempt's project"},"attempt_id":{"type":"string","format":"uuid"},"operation_id":{"type":"string","format":"uuid","description":"Your ID for this change; repeat it to retry safely"},"reason":{"type":"string","minLength":1,"maxLength":4096,"description":"Why the launch is over, recorded with your identity"}}}"#,
        ),
    ),
    owner_write(
        "server.restart",
        "server.admin",
        "Restart the AQ server through the host (global supervisor and owner). Off until the owner turns it on in Settings (supervisor.server_restart_enabled). Running attempts keep running and their workers reconnect; the server reloads what it reads at startup, such as provider credentials. Refused while another restart or deploy is in progress and during the cool-down; answers 202 with the operation, and server.status then shows the new boot",
        post_route(
            "/api/server/restart",
            &[],
            r#"{"type":"object","additionalProperties":false,"required":["operation_id","reason"],"properties":{"operation_id":{"type":"string","format":"uuid","description":"Your ID for this change; repeat it to retry safely"},"reason":{"type":"string","minLength":1,"maxLength":1024,"description":"Why; recorded in the audit log and told to the owner"}}}"#,
        ),
    ),
    owner_write(
        "server.deploy",
        "server.admin",
        "Deploy a commit of main through the host (global supervisor and owner). Off until the owner turns it on in Settings (supervisor.server_deploy_enabled). The commit must be an ancestor of origin/main. A host configured for published images deploys the exact release image with database backup, readiness verification and automatic rollback. server.status shows the deployed commit",
        post_route(
            "/api/server/deploy",
            &[],
            r#"{"type":"object","additionalProperties":false,"required":["operation_id","commit","reason"],"properties":{"operation_id":{"type":"string","format":"uuid","description":"Your ID for this change; repeat it to retry safely"},"commit":{"type":"string","pattern":"^[0-9a-f]{40}$","description":"A full commit id on main"},"reason":{"type":"string","minLength":1,"maxLength":1024,"description":"Why; recorded in the audit log and told to the owner"}}}"#,
        ),
    ),
    owner_write(
        "worker.rollout.start",
        "server.admin",
        "Start a worker revision rollout through the host (global supervisor and owner). The named canary node must start and record a successful result with that exact revision before the rollout advances to the other hosted machines. Failed verification restores the preceding revision automatically. Read the retained proof and per-machine outcomes with worker.rollout.show",
        post_route(
            "/api/worker-rollouts",
            &[],
            r#"{"type":"object","additionalProperties":false,"required":["operation_id","canary_node_id","revision","reason"],"properties":{"operation_id":{"type":"string","format":"uuid"},"canary_node_id":{"type":"string","format":"uuid"},"revision":{"type":"string","pattern":"^[0-9a-f]{40}$"},"reason":{"type":"string","minLength":1,"maxLength":1024}}}"#,
        ),
    ),
    read(
        "worker.rollout.show",
        "server.admin",
        TargetRule::Own,
        "Read a worker rollout's retained state, canary attempt and result proof, and per-machine updates and rollbacks (global supervisor and owner)",
    )
    .with_owner(Some(Route::get(
        "/api/worker-rollouts/{operation}",
        &[("operation", "operation_id")],
    ))),
    owner_write(
        "notification.retry",
        "notification.admin",
        "Retry a notification delivery whose outcome is unknown, accepting a possible duplicate",
        post_route(
            "/api/notifications/retry",
            &[],
            r#"{"type":"object","additionalProperties":false,"required":["operation_id","delivery_id","expected_revision","accept_duplicate_risk"],"properties":{"operation_id":{"type":"string","format":"uuid","description":"Your ID for this change; repeat it to retry safely"},"delivery_id":{"type":"string","format":"uuid"},"expected_revision":{"type":"integer","minimum":0},"accept_duplicate_risk":{"const":true}}}"#,
        ),
    ),
    owner_write(
        "session.manual.start",
        "worker.admin",
        "Start a session by hand on a worker for a project",
        post_route(
            "/api/manual-agents/workers/{node}/projects/{project}",
            &[("node", "node_id"), ("project", "project_id")],
            r#"{"type":"object","additionalProperties":false,"required":["node_id","project_id","operation_id"],"properties":{"node_id":{"type":"string","format":"uuid"},"project_id":{"type":"string","format":"uuid"},"operation_id":{"type":"string","format":"uuid","description":"Becomes the session's ID; repeat it to retry safely"},"intelligence_profile":{"type":"object","additionalProperties":false,"required":["profile_id","candidate_id"],"description":"A level and one of its candidates","properties":{"profile_id":{"type":"string","description":"The level document's id"},"candidate_id":{"type":"string","description":"provider:model:reasoning, as the list shows it"}}}}}"#,
        ),
    ),
    owner_write(
        "session.manual.stop",
        "worker.admin",
        "Stop a session started by hand, keeping its workspace",
        post_route(
            "/api/manual-agents/{id}/stop",
            &[("id", "session_id")],
            r#"{"type":"object","additionalProperties":false,"required":["session_id","operation_id"],"properties":{"session_id":{"type":"string","format":"uuid"},"operation_id":{"type":"string","format":"uuid","description":"Your ID for this change; repeat it to retry safely"}}}"#,
        ),
    ),
    owner_write(
        "wait.suspend",
        "attempt.control",
        "Suspend the attempt behind a wait (repeating returns the same directive)",
        post_route(
            "/api/waits/{wait_id}/suspend",
            &[],
            r#"{"type":"object","additionalProperties":false,"required":["wait_id"],"properties":{"wait_id":{"type":"string","format":"uuid"}}}"#,
        ),
    ),
    owner_write(
        "sandbox.release",
        "attempt.control",
        "Release the protected disk of a suspended attempt",
        post_route(
            "/api/hibernation/{continuation_id}/disk-release",
            &[],
            r#"{"type":"object","additionalProperties":false,"required":["continuation_id"],"properties":{"continuation_id":{"type":"string","format":"uuid"}}}"#,
        ),
    ),
    owner_write(
        "operation.recover",
        "operation.recover",
        "Retry the dispatch of a task create whose outcome was uncertain",
        post_route(
            "/api/human/operations/{operation}/recover",
            &[],
            r#"{"type":"object","additionalProperties":false,"required":["operation"],"properties":{"operation":{"type":"string","format":"uuid","description":"The operation ID of the original create"}}}"#,
        ),
    ),
    owner_write(
        "operation.acknowledge",
        "operation.acknowledge",
        "Acknowledge an operation whose outcome stays unknown after looking it up: it leaves Needs your attention, and its disposition stays unknown with who acknowledged it and when",
        post_route(
            "/api/v1/operations/{id}/acknowledge",
            &[("id", "operation")],
            r#"{"type":"object","additionalProperties":false,"required":["operation"],"properties":{"operation":{"type":"string","format":"uuid","description":"The operation ID, as operation.show shows it"}}}"#,
        ),
    ),
    owner_write(
        "worker.slot.release",
        "worker.admin",
        "Order a worker to free one slot it reports held: the slot's state is archived, not recovered, and the slot takes work again (owner or global supervisor)",
        post_route(
            "/api/worker-diagnostics/{node}",
            &[("node", "node_id")],
            r#"{"type":"object","additionalProperties":false,"required":["node_id","operation_id","kind","slot"],"properties":{"node_id":{"type":"string","format":"uuid","description":"The worker node, as worker.list shows it"},"operation_id":{"type":"string","format":"uuid","description":"Your ID for this change; repeat it to retry safely"},"kind":{"const":"slot_release_v1"},"slot":{"type":"integer","minimum":1,"maximum":1024,"description":"The held slot's number on that node"}}}"#,
        ),
    ),
    owner(
        "worker.check.list",
        "worker.admin",
        "Owner worker checks queued or running on each node (sandbox startup, receiver update, service restart, slot release): operation_id, kind, requested_by, node_id, boot_id, slot, state, age_ms, the last progress, when it expires (expires_at_ms, expiry_due) and whether it is progressing, plus the latest expiry and cancel receipts. One active check blocks the node's next check, worker.slot.release included; a check with no progress for no_progress_ms, or whose boot is gone, expires by itself (owner or global supervisor)",
        "/api/worker-checks",
    ),
    owner_write(
        "worker.check.cancel",
        "worker.admin",
        "Cancel one owner worker check that blocks its node (worker.check.list), by its operation_id, with a reason kept in the receipt. Refuses a check that is progressing (claimed and its receiver still polling) or that already finished. Repeating it answers the same receipt (owner or global supervisor)",
        post_route(
            "/api/worker-checks/{check}/cancel",
            &[("check", "operation_id")],
            r#"{"type":"object","additionalProperties":false,"required":["operation_id","reason"],"properties":{"operation_id":{"type":"string","format":"uuid","description":"The check's operation ID, as worker.check.list shows it"},"reason":{"type":"string","minLength":1,"maxLength":2048,"description":"Why; recorded in the cancel receipt"}}}"#,
        ),
    ),
    owner_write(
        "worker.slot.recover",
        "worker.admin",
        "Queue recovery of a retained reconciliation archive when its original slot is idle",
        post_route(
            "/api/worker-diagnostics/{node}",
            &[( "node", "node_id")],
            r#"{"type":"object","additionalProperties":false,"required":["node_id","operation_id","kind","slot","archive_id"],"properties":{"node_id":{"type":"string","format":"uuid"},"operation_id":{"type":"string","format":"uuid"},"kind":{"const":"slot_recover_archive_v1"},"slot":{"type":"integer","minimum":1,"maximum":1024},"archive_id":{"type":"string","format":"uuid"}}}"#,
        ),
    ),
    owner_write(
        "worker.enroll",
        "worker.admin",
        "Create a one-time enrollment code for a new worker (each call makes a new code)",
        post_route(
            "/api/enrollments",
            &[],
            r#"{"type":"object","additionalProperties":false,"required":[],"properties":{}}"#,
        ),
    ),
];

pub(super) fn held_slot_diagnostics() -> [CommandSpec; 2] {
    let mut request = mutation(
        "worker.hold_diagnosis.request",
        "graph.read",
        TargetRule::Own,
        "Request a fresh journal diagnosis for an enrolled worker's held slot. The slot must match an attempt in the supervisor’s scope. Repeat the same operation ID to retry",
    );
    request.supervisor = Some(post_route(
        "/v1/supervisor/held-slot-diagnostics",
        &[],
        r#"{"type":"object","additionalProperties":false,"required":["operation_id","target"],"properties":{"operation_id":{"type":"string","format":"uuid"},"target":{"type":"object","additionalProperties":false,"required":["machine_id","node_id","boot_id","slot","expected_attempt_id","expected_generation"],"properties":{"machine_id":{"type":"string","pattern":"^[a-z0-9][a-z0-9-]{0,62}$"},"node_id":{"type":"string","format":"uuid"},"boot_id":{"type":"string","format":"uuid"},"slot":{"type":"integer","minimum":1,"maximum":1024},"expected_attempt_id":{"type":"string","format":"uuid"},"expected_generation":{"type":"integer","minimum":1}}}}}"#,
    ));
    let mut show = read(
        "worker.hold_diagnosis.show",
        "graph.read",
        TargetRule::Own,
        "Read a held-slot diagnosis by operation ID, including its verified evidence or the reason fresh evidence is unavailable",
    );
    show.supervisor = Some(Route::get(
        "/v1/supervisor/held-slot-diagnostics/{operation_id}",
        &[],
    ));
    [request, show]
}
