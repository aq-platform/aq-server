use super::*;

fn task(id: &str, project: u128, title: &str) -> Task {
    Task {
        task_id: id.parse().unwrap(),
        project_id: Uuid::from_u128(project),
        title: title.into(),
    }
}
fn catalog() -> Vec<Task> {
    vec![
        task("12345678-1234-4000-8000-000000000001", 1, "First ticket"),
        task("87654321-1234-4000-8000-000000000002", 2, "Other project"),
    ]
}

#[test]
fn full_ids_prefixes_and_explicit_forms_show_titles() {
    let tasks = catalog();
    for text in [
        tasks[0].task_id.to_string(),
        "12345678".into(),
        "123456781234".into(),
        "12345678-1234".into(),
        "task:12345678".into(),
        "aq:12345678".into(),
        "#12345678".into(),
        format!("task:{}/12345678", tasks[0].project_id),
    ] {
        let body = format!("😀 Review ({text}), please.");
        let refs = resolve(&body, &tasks);
        assert_eq!(refs.len(), 1, "{body}");
        assert_eq!(refs[0].title, "First ticket");
        assert_eq!(refs[0].start, 11);
        assert_eq!(refs[0].end, 11 + text.len());
        assert_eq!(refs[0].task_id, tasks[0].task_id);
    }
    for reference in [
        tasks[0].task_id.to_string(),
        "task:12345678".into(),
        "#12345678".into(),
    ] {
        let refs = resolve(&format!("{reference}: next step"), &tasks);
        assert_eq!(refs.len(), 1);
        assert_eq!(
            refs[0].end,
            reference.len(),
            "punctuation stays outside the link"
        );
    }
}

#[test]
fn ambiguous_unknown_and_embedded_tokens_stay_text() {
    let mut tasks = catalog();
    tasks.push(task("12345678-5678-4000-8000-000000000003", 2, "Collision"));
    for text in [
        "12345678",
        "#12345678",
        "deadbeef",
        "1234567",
        "x12345678",
        "12345678_extra",
        "javascript:12345678",
        "https://example.test/12345678",
        "12345678-1234-4000-8000-000000000099",
        "é12345678",
    ] {
        assert!(resolve(text, &tasks).is_empty(), "{text}");
    }
    assert_eq!(resolve(&tasks[0].task_id.to_string(), &tasks).len(), 1);
    let qualified = format!("task:{}/12345678", tasks[0].project_id);
    assert_eq!(resolve(&qualified, &tasks)[0].task_id, tasks[0].task_id);
}

#[test]
fn cross_project_targets_use_the_actual_project_and_reject_mismatches() {
    let tasks = catalog();
    let refs = resolve("task:87654321", &tasks);
    assert_eq!(refs[0].project_id, tasks[1].project_id);
    assert_eq!(refs[0].title, "Other project");
    let wrong = format!("task:{}/87654321", tasks[0].project_id);
    assert!(resolve(&wrong, &tasks).is_empty());
    let right = format!("task:{}/87654321", tasks[1].project_id);
    assert_eq!(resolve(&right, &tasks)[0].task_id, tasks[1].task_id);
}

#[test]
fn message_and_title_are_never_interpreted_as_html_or_urls() {
    let mut tasks = catalog();
    tasks[0].title = "<img src=x onerror=alert(1)>".into();
    let body = "<script>alert(1)</script> [12345678](javascript:alert(1)) & #87654321";
    let refs = resolve(body, &tasks);
    assert_eq!(refs.len(), 2);
    let wire = serde_json::to_value(&refs).unwrap();
    assert_eq!(wire[0]["title"], tasks[0].title);
    assert!(wire[0].get("href").is_none());
    assert!(wire[0].get("html").is_none());
    assert_eq!(&body[refs[0].start..refs[0].end], "12345678");
}

#[test]
fn uppercase_references_and_bounded_enrichment() {
    let tasks = vec![task(
        "abcdefab-1234-4000-8000-000000000001",
        1,
        &"☃".repeat(300),
    )];
    let body = "TASK:ABCDEFAB ABCDEFAB";
    // Explicit forms use lowercase keywords; UUIDs/prefixes are case insensitive.
    let refs = resolve(body, &tasks);
    assert_eq!(refs.len(), 1);
    assert_eq!(refs[0].start, 14);
    assert_eq!(refs[0].title.chars().count(), 256);
    assert_eq!(resolve(&"abcdefab ".repeat(100), &tasks).len(), 64);
}
