//! Published results, review evidence and task feedback.
use super::*;

pub(super) const COMMANDS: &[CommandSpec] = &[
    agent(mutation("result.present", op::TASK_READ, TargetRule::AttemptTask,
        "Hand in a result presentation or structured dependency findings for this attempt"),
        Route::post("/v1/agent/results/present", Body::Versioned,
        Params::Inline(r#"{"type":"object","additionalProperties":false,"required":["headline","summary"],"properties":{"attempt_id":{"type":"string","format":"uuid"},"headline":{"type":"string"},"summary":{"type":"string"},"demo_url":{"type":["string","null"]},"files":{"type":"array","items":{"type":"object","additionalProperties":false,"required":["requirement_id","filename","data_base64"],"properties":{"requirement_id":{"type":"string"},"filename":{"type":"string"},"data_base64":{"type":"string"}}}},"dependency_findings":{"type":"array","items":{"$ref":"protocol/agent-results/v1/dependency-finding.schema.json"}}}}"#))),
    agent(mutation("task.dependency.report", op::TASK_READ, TargetRule::AttemptTask,
        "Report what your task consumes from a blocker or a way to start from main"),
        Route::post("/v1/agent/tasks/dependencies/report", Body::Versioned,
        Params::Inline(r#"{"type":"object","additionalProperties":false,"required":["findings"],"properties":{"findings":{"type":"array","minItems":1,"items":{"$ref":"protocol/agent-results/v1/dependency-finding.schema.json"}}}}"#))),
    agent(mutation("result.integration.submit", op::TASK_READ, TargetRule::AttemptTask,
        "Record this retained integration attempt's own CI receipt: the commands it ran and their exit codes on the exact head it hands in, at its current assignment generation; settlement applies it to that result only, all exits must be zero before ordinary publication; grants no human phase approval"),
        post_route("/v1/agent/results/integration/check", &[],
        r#"{"type":"object","additionalProperties":false,"required":["assignment_generation","head","commands"],"properties":{"operation_id":{"type":"string","format":"uuid","description":"Omitted: AQ chooses one; a replay of the same head and commands answers the recorded receipt"},"assignment_generation":{"type":"integer","minimum":1,"description":"This attempt's assignment generation (whoami's session_generation)"},"head":{"type":"string","pattern":"^[0-9a-f]{40}$","description":"The exact commit this attempt hands in"},"commands":{"type":"array","minItems":1,"maxItems":32,"items":{"type":"object","additionalProperties":false,"required":["command","exit_code"],"properties":{"command":{"type":"string","minLength":1,"maxLength":2048},"exit_code":{"type":"integer","minimum":-2147483648,"maximum":2147483647}}}}}}"#)),
    owner_write(
        "result.integration.check",
        "result.integration.check",
        "Attest executed applicable CI commands on an exact retained local integration head; all exits must be zero before ordinary publication; grants no human phase approval",
        post_route(
            "/api/projects/{project_id}/results/{report_id}/revisions/{revision}/integration/check",
            &[],
            r#"{"type":"object","additionalProperties":false,"required":["project_id","report_id","revision","operation_id","head","commands"],"properties":{"project_id":{"type":"string","format":"uuid"},"report_id":{"type":"string","format":"uuid"},"revision":{"type":"string","pattern":"^[0-9a-f]{64}$"},"operation_id":{"type":"string","format":"uuid"},"head":{"type":"string","pattern":"^[0-9a-f]{40}$"},"commands":{"type":"array","minItems":1,"maxItems":32,"items":{"type":"object","additionalProperties":false,"required":["command","exit_code"],"properties":{"command":{"type":"string","minLength":1,"maxLength":2048},"exit_code":{"type":"integer","minimum":-2147483648,"maximum":2147483647}}}}}}"#,
        ),
    ),
    owner_write(
        "result.delivery.ancestry",
        "result.delivery.ancestry",
        "Attest CI on the exact latest synced main SHA for a retained result. AQ verifies ancestry and usually checks that the change survived later edits. A Git-granted result held for pull_request_head_changed can settle on exact ancestry and passing CI after later edits.",
        post_route(
            "/api/projects/{project_id}/results/{report_id}/revisions/{revision}/delivery/ancestry",
            &[],
            r#"{"type":"object","additionalProperties":false,"required":["project_id","report_id","revision","operation_id","attempt_id","assignment_generation","original_head","published_head","commands"],"properties":{"project_id":{"type":"string","format":"uuid"},"report_id":{"type":"string","format":"uuid"},"revision":{"type":"string","pattern":"^[0-9a-f]{64}$"},"operation_id":{"type":"string","format":"uuid"},"attempt_id":{"type":"string","format":"uuid"},"assignment_generation":{"type":"integer","minimum":1,"description":"The attempt's assignment generation, as attempt.show and task.work's execution show it"},"original_head":{"type":"string","pattern":"^[0-9a-f]{40}$"},"published_head":{"type":"string","pattern":"^[0-9a-f]{40}$"},"commands":{"type":"array","minItems":1,"maxItems":32,"items":{"type":"object","additionalProperties":false,"required":["command","exit_code"],"properties":{"command":{"type":"string","minLength":1,"maxLength":2048},"exit_code":{"type":"integer","minimum":-2147483648,"maximum":2147483647}}}}}}"#,
        ),
    ),
    owner_write(
        "result.delivery.merged",
        "result.delivery.merged",
        "Record a Git-granted retained result's external merge into the protected base. AQ verifies the task branch's merge or a named pull request from another branch that carried the exact retained commit into synced main. Replay this command to settle a policy-held workspace result through Home target acceptance after passing CI. When the survival proof refuses an updated task branch only for later edits overlapping the result's own hunks, replay with review: a survives verdict and evidence per listed path on the latest synced main.",
        post_route(
            "/api/projects/{project_id}/results/{report_id}/revisions/{revision}/delivery/merged",
            &[],
            r#"{"type":"object","additionalProperties":false,"required":["project_id","report_id","revision","repository_id","operation_id","attempt_id","assignment_generation"],"properties":{"project_id":{"type":"string","format":"uuid"},"report_id":{"type":"string","format":"uuid"},"revision":{"type":"string","pattern":"^[0-9a-f]{64}$"},"repository_id":{"type":"string","format":"uuid"},"operation_id":{"type":"string","format":"uuid"},"attempt_id":{"type":"string","format":"uuid"},"assignment_generation":{"type":"integer","minimum":1,"description":"The attempt's assignment generation, as attempt.show and task.work's execution show it"},"pull_request":{"type":"integer","minimum":1,"maximum":1000000000,"description":"The merged pull request you saw; omitted: the one AQ finds for the task branch"},"review":{"type":"object","additionalProperties":false,"required":["synced_main","paths"],"description":"Only after a delivery_unverifiable refusal that lists overlapping_paths: your review, on the latest synced main, of each path whose later edits overlap the result's own hunks; AQ settles the merge only for exactly those paths and records your identity, the head and each path's evidence","properties":{"synced_main":{"type":"string","pattern":"^[0-9a-f]{40}$","description":"The latest synced main commit you reviewed the paths on"},"paths":{"type":"object","minProperties":1,"maxProperties":32,"description":"Keyed by each exact path listed under overlapping_paths","additionalProperties":{"type":"object","additionalProperties":false,"required":["verdict","evidence"],"properties":{"verdict":{"type":"string","enum":["survives"],"description":"The result's change on this path survives on synced main"},"evidence":{"type":"string","minLength":1,"maxLength":2048,"description":"What you read on synced main and the merged pull request's link"}}}}}}}}"#,
        ),
    ),
    read(
        "result.delivery.correction.show",
        op::RESULT_READ,
        TargetRule::Own,
        "Read the exact amended and correction patches, pinned criteria and review digest, or the recorded review and native settlement status; without a merged task-branch pull request, the exact retained commit's integration through another merged pull request (route alternate_branch: original and later-edit patches, each later edit of a changed file listed for review)",
    )
    .with_owner(Some(Route::get(
        "/api/projects/{project_id}/results/{report_id}/revisions/{revision}/delivery/correction",
        &[],
    ))),
    owner_write(
        "result.delivery.correction.accept",
        "result.delivery.correction.accept",
        "Accept the exact reviewed correction on protected main, or the exact retained commit's verified integration through another pull request's branch, with evidence for every pinned criterion (and for each later edit the review lists) and passing CI; settle through the normal guarded Graph path",
        post_route(
            "/api/projects/{project_id}/results/{report_id}/revisions/{revision}/delivery/correction",
            &[],
            r#"{"type":"object","additionalProperties":false,"required":["project_id","report_id","revision","repository_id","operation_id","review_digest","acceptance","commands"],"properties":{"project_id":{"type":"string","format":"uuid"},"report_id":{"type":"string","format":"uuid"},"revision":{"type":"string","pattern":"^[0-9a-f]{64}$"},"repository_id":{"type":"string","format":"uuid"},"operation_id":{"type":"string","format":"uuid"},"review_digest":{"type":"string","pattern":"^[0-9a-f]{64}$"},"acceptance":{"type":"object","minProperties":1,"maxProperties":32,"additionalProperties":{"type":"string","minLength":1,"maxLength":2048}},"commands":{"type":"array","minItems":1,"maxItems":32,"items":{"type":"object","additionalProperties":false,"required":["command","exit_code"],"properties":{"command":{"type":"string","minLength":1,"maxLength":2048},"exit_code":{"type":"integer","const":0}}}},"later_edits":{"type":"object","minProperties":1,"maxProperties":64,"additionalProperties":{"type":"string","minLength":1,"maxLength":2048},"description":"Evidence keyed by each path the review lists under later_edits; omit when it lists none"}}}"#,
        ),
    ),
    read(
        "result.delivery.overlap.show",
        op::RESULT_READ,
        TargetRule::Own,
        "Read the original retained patch, later patch, exact overlapping paths, pinned criteria and current main CI for a fast-forward review, or its recorded settlement",
    )
    .with_owner(Some(Route::get(
        "/api/projects/{project_id}/results/{report_id}/revisions/{revision}/delivery/overlap",
        &[],
    ))),
    owner_write(
        "result.delivery.overlap.accept",
        "result.delivery.overlap.accept",
        "Record fulfillment evidence for every pinned criterion and overlapping path on exact fast-forward main with passing behavior tests and trusted main CI",
        post_route(
            "/api/projects/{project_id}/results/{report_id}/revisions/{revision}/delivery/overlap",
            &[],
            r#"{"type":"object","additionalProperties":false,"required":["project_id","report_id","revision","repository_id","operation_id","review_digest","acceptance","commands","reviewed_paths"],"properties":{"project_id":{"type":"string","format":"uuid"},"report_id":{"type":"string","format":"uuid"},"revision":{"type":"string","pattern":"^[0-9a-f]{64}$"},"repository_id":{"type":"string","format":"uuid"},"operation_id":{"type":"string","format":"uuid"},"review_digest":{"type":"string","pattern":"^[0-9a-f]{64}$"},"acceptance":{"type":"object","minProperties":1,"maxProperties":32,"additionalProperties":{"type":"string","minLength":1,"maxLength":2048}},"commands":{"type":"array","minItems":1,"maxItems":32,"items":{"type":"object","additionalProperties":false,"required":["command","exit_code"],"properties":{"command":{"type":"string","minLength":1,"maxLength":2048},"exit_code":{"type":"integer","const":0}}}},"reviewed_paths":{"type":"object","minProperties":1,"maxProperties":32,"additionalProperties":{"type":"string","minLength":1,"maxLength":2048}}}}"#,
        ),
    ),
    read(
        "result.delivery.independent.show",
        op::RESULT_READ,
        TargetRule::Own,
        "Read what an independent delivery decision must name for a stopped attempt that still holds its task (exact attempt and generation, current task version, latest synced main, pinned criteria, no_change evidence for a complete unchanged workspace, whether its effects are reconciled; when the task's content changed since the attempt was pinned, acceptance_basis re-pins it at the current task version with its current criteria), or the recorded decision and its native settlement",
    )
    .with_owner(Some(Route::get(
        "/api/projects/{project_id}/results/{report_id}/revisions/{revision}/delivery/independent",
        &[],
    ))),
    owner_write(
        "result.delivery.independent.accept",
        "result.delivery.independent.accept",
        "Accept a successful unchanged workspace result with no_change=true and delivered_base=delivered_head=published_head, or decide that independently delivered work on the latest synced protected main fulfills the task a stopped attempt still holds, whatever that attempt's outcome: AQ checks the claim and generation, gates, ancestry and survival of the delivered change, reconciles the attempt's effects, then records the attempt's disposition with the task's guarded Graph completion; the original report and source are kept and no replacement starts",
        post_route(
            "/api/projects/{project_id}/results/{report_id}/revisions/{revision}/delivery/independent",
            &[],
            r#"{"type":"object","additionalProperties":false,"required":["project_id","report_id","revision","repository_id","operation_id","attempt_id","assignment_generation","task_version","published_head","delivered_base","delivered_head","commands","acceptance","reason"],"properties":{"project_id":{"type":"string","format":"uuid"},"report_id":{"type":"string","format":"uuid"},"revision":{"type":"string","pattern":"^[0-9a-f]{64}$"},"repository_id":{"type":"string","format":"uuid"},"operation_id":{"type":"string","format":"uuid","description":"Your ID for this decision; repeat the same request to replay it"},"attempt_id":{"type":"string","format":"uuid","description":"The stopped attempt that holds the task"},"assignment_generation":{"type":"integer","minimum":1,"description":"The attempt's assignment generation, as result.delivery.independent.show and attempt.show read it"},"task_version":{"type":"integer","minimum":1,"description":"The current task version the acceptance was judged at"},"published_head":{"type":"string","pattern":"^[0-9a-f]{40}$","description":"The latest synced protected main commit"},"no_change":{"type":"boolean","description":"Accept the successful no-change workspace result reported by independent.show; delivered_base and delivered_head must both equal published_head"},"delivered_base":{"type":"string","pattern":"^[0-9a-f]{40}$","description":"The change base, a strict ancestor of delivered_head, or published_head when no_change is true"},"delivered_head":{"type":"string","pattern":"^[0-9a-f]{40}$","description":"The commit that carries the delivered change, in published_head's history, or published_head when no_change is true"},"commands":{"type":"array","minItems":1,"maxItems":32,"items":{"type":"object","additionalProperties":false,"required":["command","exit_code"],"properties":{"command":{"type":"string","minLength":1,"maxLength":2048},"exit_code":{"type":"integer","const":0}}},"description":"CI commands run on exactly published_head"},"acceptance":{"type":"object","minProperties":1,"maxProperties":32,"additionalProperties":{"type":"string","minLength":1,"maxLength":2048},"description":"Evidence keyed by each pinned acceptance criterion ID"},"reviewed_paths":{"type":"object","maxProperties":32,"additionalProperties":{"type":"string","minLength":1,"maxLength":2048},"description":"Evidence that later text edits preserve the criteria, keyed by each exact overlapping path reported by this command"},"reason":{"type":"string","minLength":1,"maxLength":2048,"description":"Why the delivered work fulfills the task, recorded with your identity"},"repin_reason":{"type":"string","minLength":1,"maxLength":2048,"description":"Required exactly when result.delivery.independent.show reports acceptance_basis (the task's content changed since the attempt was pinned): why the delivered work fulfills the task's current criteria, recorded with the re-pin at the current task version"}}}"#,
        ),
    ),
    read(
        "result.publication.show",
        op::RESULT_READ,
        TargetRule::Own,
        "Publication operations, host refusals and waiting delivery events for an exact retained result",
    )
    .with_owner(Some(Route::get(
        "/api/projects/{project_id}/results/{report_id}/revisions/{revision}/publication",
        &[],
    ))),
    owner_write(
        "result.publication.reconcile",
        "result.publication.reconcile",
        "Recover a receipt for an exact retained result by observation, or by resuming the current dispatch's own pre-dispatch aq-git intent; never sends a new publication, forces, releases or accepts",
        post_route(
            "/api/projects/{project_id}/results/{report_id}/revisions/{revision}/publication/reconcile",
            &[],
            r#"{"type":"object","additionalProperties":false,"required":["project_id","report_id","revision","repository_id","operation_id","publication_operation_id"],"properties":{"project_id":{"type":"string","format":"uuid"},"report_id":{"type":"string","format":"uuid"},"revision":{"type":"string","pattern":"^[0-9a-f]{64}$"},"repository_id":{"type":"string","format":"uuid"},"operation_id":{"type":"string","format":"uuid"},"publication_operation_id":{"type":"string","format":"uuid"}}}"#,
        ),
    ),
    owner_write(
        "result.publication.redispatch",
        "result.publication.redispatch",
        "Queue first publication of an exact retained result or authorize one more push under its recorded lease and lift its publication hold; never forces",
        post_route(
            "/api/projects/{project_id}/results/{report_id}/revisions/{revision}/publication/redispatch",
            &[],
            r#"{"type":"object","additionalProperties":false,"required":["project_id","report_id","revision","repository_id","operation_id"],"properties":{"project_id":{"type":"string","format":"uuid"},"report_id":{"type":"string","format":"uuid"},"revision":{"type":"string","pattern":"^[0-9a-f]{64}$"},"repository_id":{"type":"string","format":"uuid"},"operation_id":{"type":"string","format":"uuid"}}}"#,
        ),
    ),
    owner_write(
        "result.publication.re_lease",
        "result.publication.re_lease",
        "Owner, global supervisor or project supervisor: for an exact retained result held on publish_conflict, read the forge task branch head, verify in central aq-git that the retained head descends from it, record that head as the new lease and publish the exact commit as a fast-forward of it; refuses with a typed reason naming both commits otherwise; never forces",
        post_route(
            "/api/projects/{project_id}/results/{report_id}/revisions/{revision}/publication/re-lease",
            &[],
            r#"{"type":"object","additionalProperties":false,"required":["project_id","report_id","revision","repository_id","operation_id"],"properties":{"project_id":{"type":"string","format":"uuid"},"report_id":{"type":"string","format":"uuid"},"revision":{"type":"string","pattern":"^[0-9a-f]{64}$"},"repository_id":{"type":"string","format":"uuid"},"operation_id":{"type":"string","format":"uuid"}}}"#,
        ),
    ),
    owner_write(
        "result.pull_request.open",
        "result.pull_request.open",
        "Owner, global supervisor or project supervisor: open a fresh PR for an exact published retained result whose recorded PR finished at another head; scoped to the named project, clears only pull_request_closed",
        post_route(
            "/api/projects/{project_id}/results/{report_id}/revisions/{revision}/publication/open-pull-request",
            &[],
            r#"{"type":"object","additionalProperties":false,"required":["project_id","report_id","revision","repository_id","operation_id"],"properties":{"project_id":{"type":"string","format":"uuid"},"report_id":{"type":"string","format":"uuid"},"revision":{"type":"string","pattern":"^[0-9a-f]{64}$"},"repository_id":{"type":"string","format":"uuid"},"operation_id":{"type":"string","format":"uuid"}}}"#,
        ),
    ),
    owner(
        "result.list",
        op::RESULT_READ,
        "Results",
        "/api/human/results",
    ),
    read(
        "result.show",
        op::RESULT_READ,
        TargetRule::Own,
        "One result revision",
    )
    .with_owner(Some(Route::get(
        "/api/human/results/{id}/revisions/{revision}",
        &[("id", "result_id")],
    ))),
    read(
        "result.media.list",
        op::RESULT_READ,
        TargetRule::Own,
        "Media attached to a result revision",
    )
    .with_owner(Some(Route::get(
        "/api/human/results/{report}/revisions/{revision}/media",
        &[("report", "result_id")],
    ))),
    owner(
        "result.feed",
        op::RESULT_READ,
        "The results feed",
        "/api/v1/results",
    ),
    read(
        "result.detail",
        op::RESULT_READ,
        TargetRule::Own,
        "One result in the feed",
    )
    .with_owner(Some(Route::get(
        "/api/v1/results/{id}/revisions/{revision}",
        &[("id", "result_id")],
    ))),
    read(
        "result.comments",
        op::RESULT_READ,
        TargetRule::Own,
        "A result's comment threads",
    )
    .with_owner(Some(Route::get(
        "/api/v1/results/{id}/revisions/{revision}/comments",
        &[("id", "result_id")],
    ))),
    // A reviewing agent's project-scoped read of retained results: it needs
    // `result.read@project:self` (not the owner's session) and answers from
    // the same validated owner reads as `result.list` and `result.show`,
    // beside where the retained work (the exact diff) is kept.
    agent(
        read(
            "result.review.list",
            op::RESULT_READ,
            P,
            "Retained results of the attempt's project; a report that cannot be read is listed as unavailable and the page says it is incomplete",
        ),
        Route::post(
            "/v1/agent/results/list",
            Body::Versioned,
            Params::Inline(
                r#"{"type":"object","additionalProperties":false,"properties":{"project_id":{"type":"string","format":"uuid","description":"Omitted: the attempt's project; another is refused"},"after":{"type":"string","format":"uuid","description":"The last report of the previous page"},"limit":{"type":"integer","minimum":1,"maximum":25}}}"#,
            ),
        ),
    ),
    agent(
        read(
            "result.review.show",
            op::RESULT_READ,
            P,
            "One retained result revision of the attempt's project, with where its work is retained (ref, base, head, provenance digest) and how to read the exact diff",
        ),
        Route::post(
            "/v1/agent/results/show",
            Body::Versioned,
            Params::Inline(
                r#"{"type":"object","additionalProperties":false,"required":["report_id","revision"],"properties":{"project_id":{"type":"string","format":"uuid","description":"Omitted: the attempt's project; another is refused"},"report_id":{"type":"string","format":"uuid"},"revision":{"type":"string","pattern":"^[0-9a-f]{64}$","description":"The exact report digest"}}}"#,
            ),
        ),
    ),
    agent(
        read(
            "result.review.patch",
            op::RESULT_READ,
            P,
            "The exact retained patch of one result revision of the attempt's project (base to head as recorded by AQ), with size and sha256 verified against aq-git's diff.patch answer; reports why no bytes are served when the work is missing, too large or aq-git lacks diff.patch",
        ),
        Route::post(
            "/v1/agent/results/patch",
            Body::Versioned,
            Params::Inline(
                r#"{"type":"object","additionalProperties":false,"required":["report_id","revision"],"properties":{"project_id":{"type":"string","format":"uuid","description":"Omitted: the attempt's project; another is refused"},"report_id":{"type":"string","format":"uuid"},"revision":{"type":"string","pattern":"^[0-9a-f]{64}$","description":"The exact report digest"},"max_bytes":{"type":"integer","minimum":1,"maximum":4194304,"description":"The most raw patch bytes to accept; default and maximum 4194304"}}}"#,
            ),
        ),
    ),
    read(
        "feedback.task.show",
        op::RESULT_READ,
        TargetRule::Own,
        "A feedback task draft",
    )
    .with_owner(Some(Route::get(
        "/api/v1/feedback-tasks/{id}",
        &[("id", "draft_id")],
    ))),
];
