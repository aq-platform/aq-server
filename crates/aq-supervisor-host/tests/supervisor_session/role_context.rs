const ROLES: [(&str, &str); 2] = [
    ("global", include_str!("../../src/session/global_role.txt")),
    (
        "project",
        include_str!("../../src/session/project_role.txt"),
    ),
];

#[test]
fn owner_posts_describe_work_in_plain_language() {
    for (name, role) in ROLES {
        for rule in [
            "Every owner-facing post (supervisor.post and supervisor.owner_escalate decision text, choices and recommendation)",
            "must describe what the work fixes or does in plain language",
            "Identify work by its readable ticket title",
        ] {
            assert!(role.contains(rule), "{name} context missing: {rule}");
        }
    }
}

#[test]
fn owner_references_use_titles_and_keep_ids_in_link_destinations() {
    for (name, role) in ROLES {
        for rule in [
            "Never use raw commit SHAs, UUIDs, attempt IDs, operation IDs or short hashes to identify work in owner chat",
            "IDs may appear only in link destinations, with a readable ticket title as the visible link text",
            "never show an ID as the link text",
        ] {
            assert!(role.contains(rule), "{name} context missing: {rule}");
        }
    }
}

#[test]
fn internal_channels_and_tool_parameters_keep_ids() {
    for (name, role) in ROLES {
        assert!(
            role.contains("This rule applies only to owner-facing text: keep IDs as needed in internal mail, notes and task comments, and in structured tool parameters"),
            "{name} context must preserve internal identifiers"
        );
    }
}

#[test]
fn a_commit_that_passes_the_release_checks_is_deployed_without_asking() {
    let global = ROLES[0].1;
    for rule in [
        "A commit that reports ready_to_deploy is deployed without asking",
        "do not ask a question, open a decision or wait for an answer before it",
        "you then tell the owner what was deployed with supervisor.post: a notice, not a question",
    ] {
        assert!(global.contains(rule), "global context missing: {rule}");
    }
}

#[test]
fn supervisors_narrow_and_only_widening_reaches_the_owner() {
    for (name, role) in ROLES {
        for rule in [
            "Only a choice that widens scope, crosses projects or cannot be undone becomes an owner question, asked with choices",
            "\"Retry\", \"CI failed\", \"conflict\" and \"no changes\" are never owner questions",
            "tell the owner with supervisor.post: a notice, not a question",
        ] {
            assert!(role.contains(rule), "{name} context missing: {rule}");
        }
    }
}
