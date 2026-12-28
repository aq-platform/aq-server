use super::super::adapters::{FakeAssessor, assess_input, completed};
use super::*;

#[tokio::test]
async fn only_the_result_events_exact_conclusion_expands_for_judgment() {
    let judge = FakeAssessor::answering(Ok(json!({
        "labels": {"kind": "bugfix", "risk": "low"},
        "flags": {"hard": false, "narrow": true},
        "rationale": "Verified."
    })));
    let h = delivery_with_judge(false, Some(judge.clone())).await;
    let (task, pending) = h.stopped(h.scope.project_id, "success");
    let run = h.event_run(task).await;
    let pool = h.pool().await;
    let thread = aq_task_comments::Thread {
        project_id: h.scope.project_id,
        task_id: task,
    };
    // A multibyte character straddles the 4096-byte work.read boundary.
    // Another attempt on the same task posts an indistinguishable excerpt.
    let prefix = "a".repeat(4095);
    let message = format!("{prefix}✓ PostgreSQL checks passed.");
    for (attempt, text) in [
        (pending.attempt_id, message.clone()),
        (Uuid::new_v4(), format!("{prefix}✓ Unrelated evidence.")),
    ] {
        let author = aq_task_comments::Author::Agent {
            session_id: Uuid::new_v4(),
            attempt_id: attempt,
        };
        let body = format!("Final message of attempt {attempt}:\n\n```text\n{text}\n```\n");
        aq_task_comments::add(
            &pool,
            Uuid::new_v4(),
            thread,
            &author,
            &body,
            chrono::Utc::now(),
        )
        .await
        .unwrap();
    }
    let catalog: aq_playbook_host::model::Registry = serde_json::from_str(include_str!(
        "../../../../../../vendor/aq-host-catalog-2.7.0/registry.json"
    ))
    .unwrap();
    let mut read = h.intent(
        "read-evidence",
        "work.read",
        json!({"subject": {"id": task, "revision": 3}}),
    );
    read.run = run.clone();
    read.command = catalog.commands["work.read"].clone();
    let result = h.try_run(&read).await.unwrap();
    let excerpt = result.output["facts"]["conclusion"].as_str().unwrap();
    assert_eq!(excerpt, prefix);

    let other_event = format!("event-sha256:{}", "a".repeat(64));
    for (id, origin, subject, revision, text, expected) in [
        ("delivery", run.as_str(), task, 3, excerpt, message.as_str()),
        ("other-task", &run, Uuid::new_v4(), 3, excerpt, excerpt),
        ("other-version", &run, task, 4, excerpt, excerpt),
        ("shorter", &run, task, 3, &excerpt[..4094], &excerpt[..4094]),
        ("manual", "manual", task, 3, excerpt, excerpt),
        ("other-event", &other_event, task, 3, excerpt, excerpt),
    ] {
        let mut input = assess_input(subject);
        input["subject"]["revision"] = json!(revision);
        input["context"]["items"]
            .as_array_mut()
            .unwrap()
            .push(json!({"label": "Evidence", "text": text}));
        let mut expected_context = input["context"].clone();
        expected_context["items"][1]["text"] = json!(expected);
        let mut intent = h.intent(id, "judgment.assess", input);
        intent.run = origin.to_owned();
        let accepted = h.try_run(&intent).await.unwrap();
        assert_eq!(accepted.outcome, "accepted", "{id}");
        let handle = accepted.output["handle"].as_str().unwrap();
        let (status, output) = completed(&pool, handle).await;
        assert_eq!(status, "assessed", "{id}: {output}");
        assert_eq!(
            judge.requests.lock().unwrap().last().unwrap().input,
            format!("## Title\nFix billing rounding\n\n## Evidence\n{expected}\n"),
            "{id}"
        );
        assert_eq!(
            output["provenance"]["context_digest"],
            digest(&("aq.judgment.context", expected_context)).unwrap(),
            "{id}"
        );
    }
}
