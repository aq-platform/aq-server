//! The committed L9b examples (`tests/contracts/lfs-checkpoint-exchange.json`)
//! against the server's own types, header rules and reply checks.
use super::*;

fn doc() -> Value {
    serde_json::from_str(include_str!(
        "../../../../../../../tests/contracts/lfs-checkpoint-exchange.json"
    ))
    .unwrap()
}

fn id(doc: &Value, name: &str) -> String {
    doc["identities"][name].as_str().unwrap().to_owned()
}

fn uuid(doc: &Value, name: &str) -> Uuid {
    id(doc, name).parse().unwrap()
}

fn example<'a>(doc: &'a Value, side: &str, name: &str) -> &'a Value {
    doc[side]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["name"] == name)
        .unwrap_or_else(|| panic!("{side} example {name}"))
}

fn fixture() -> (Value, Authority, Import) {
    let doc = doc();
    let authority = Authority {
        repo: Repository {
            id: uuid(&doc, "repository_id"),
            generation: 1,
        },
        checkpoint: lfs::Checkpoint {
            attempt_id: uuid(&doc, "attempt"),
            operation_id: uuid(&doc, "checkpoint_operation_id"),
            task_ref: id(&doc, "task_ref"),
            base: id(&doc, "base"),
            head: id(&doc, "head"),
        },
        primary: true,
    };
    let import = Import {
        operation: uuid(&doc, "import_operation_id"),
        node: uuid(&doc, "node_id"),
        generation: 1,
        base: id(&doc, "base"),
        head: id(&doc, "head"),
        task_ref: id(&doc, "task_ref"),
        // A primary import names the attempt's try ref when try refs exist
        // (`environment_try`, enabled by `project_environments`).
        try_ref: try_ref(&authority),
        transfer: uuid(&doc, "transfer_id"),
        artifact: uuid(&doc, "artifact_handle"),
        size: doc["bundle"]["size"].as_u64().unwrap(),
        sha256: doc["bundle"]["sha256"].as_str().unwrap().into(),
        state: "staged".into(),
        missing: Vec::new(),
    };
    (doc, authority, import)
}

fn query<T: serde::de::DeserializeOwned>(path: &str) -> T {
    let uri: axum::http::Uri = path.parse().unwrap();
    Query::<T>::try_from_uri(&uri).unwrap().0
}

fn bytes(value: &Value) -> Vec<u8> {
    serde_json::to_vec(value).unwrap()
}

#[test]
fn checkpoint_exchange_examples_are_the_server_shapes() {
    let (doc, authority, import) = fixture();
    let attempt = authority.checkpoint.attempt_id;
    let repository = authority.repo.id;
    // Staging: the query is the server's, the reply echoes it.
    let stage = example(&doc, "worker", "stage");
    let path = stage["request"]["path"].as_str().unwrap();
    let request: Stage = query(path);
    assert_eq!(
        (request.operation_id, request.transfer_id),
        (authority.checkpoint.operation_id, import.transfer)
    );
    assert_eq!(
        (&request.base, &request.head, request.binding_generation),
        (&import.base, &import.head, 1)
    );
    assert_eq!(
        (request.size, &request.sha256),
        (import.size, &import.sha256)
    );
    assert_eq!(staged_reply(&request), stage["response"]["body"]);
    assert_eq!(
        example(&doc, "worker", "stage_replay")["response"],
        stage["response"]
    );
    // The bundle header the worker creates is the one the server accepts.
    let header = doc["bundle"]["header"].as_str().unwrap();
    let prerequisites = parse_header(header.trim_end_matches('\n'), &import).unwrap();
    assert_eq!(prerequisites, vec![import.base.clone()]);
    // The manifest is derived from trusted state only.
    let key = (attempt, authority.checkpoint.operation_id, repository);
    let identity = doc["manifest"]["body"]["repository_identity"]
        .as_str()
        .unwrap();
    let written = manifest(key, &import, identity, prerequisites).unwrap();
    let written: Value = serde_json::from_slice(&written).unwrap();
    assert_eq!(written, doc["manifest"]["body"]);
    // Missing-object exchange and upload use the existing range shapes.
    for name in ["missing", "complete", "complete_replay"] {
        let body = &example(&doc, "worker", name)["request"]["body"];
        let range: Range = serde_json::from_value(body.clone()).unwrap();
        valid_range(&range).unwrap();
        assert_eq!(range.operation_id, authority.checkpoint.operation_id);
    }
    let upload = example(&doc, "worker", "upload");
    let write: Write = query(upload["request"]["path"].as_str().unwrap());
    let object: lfs::ObjectId = serde_json::from_value(upload["response"]["body"].clone()).unwrap();
    assert_eq!(write.size, object.size);
    assert_eq!(
        doc["fixture"]["objects"]["intermediate"]["sha256"],
        object.sha256
    );
    // aq-git's answers, as the server judges them.
    let pending = example(&doc, "aq_git", "candidate_pending");
    match interpret(
        &authority,
        &import,
        (409, true, &bytes(&pending["response"]["body"])),
    ) {
        Ok(Candidate::Missing(missing)) => assert_eq!(missing, vec![object.clone()]),
        _ => panic!("pending candidate"),
    }
    let missing = &example(&doc, "worker", "missing")["response"]["body"]["missing"];
    assert_eq!(missing, &json!([object]));
    let accepted = example(&doc, "aq_git", "candidate_accepted");
    assert!(matches!(
        interpret(
            &authority,
            &import,
            (200, true, &bytes(&accepted["response"]["body"]))
        ),
        Ok(Candidate::Accepted(_))
    ));
    let verified = &example(&doc, "aq_git", "object")["response"]["body"];
    assert!(confirms(verified, (attempt, repository), &import, &object));
    // Every aq-git request carries the import's scope.
    let scope = import.scope(attempt);
    for name in ["candidate_pending", "object", "candidate_accepted", "push"] {
        let headers = &example(&doc, "aq_git", name)["request"]["headers"];
        assert_eq!(headers["aq-operation"], json!(scope.operation));
        assert_eq!(headers["aq-attempt"], json!(scope.attempt));
        assert_eq!(headers["aq-binding-generation"], "1");
        assert_eq!(headers["aq-base"], json!(scope.base));
        assert_eq!(headers["aq-task-ref"], json!(scope.task_ref));
        assert_eq!(headers["aq-repository"], json!(repository));
    }
    let candidate = &example(&doc, "aq_git", "candidate_pending")["request"]["body"];
    assert_eq!(
        candidate,
        &json!({"artifact_handle":import.artifact,"source":registered::oid(&import.head)})
    );
    // A sibling result names the shared checkpoint operation beside workspaces.
    let sibling = &example(&doc, "worker", "sibling_result")["request"]["body"];
    assert_eq!(
        sibling["checkpoint_operation_id"],
        json!(authority.checkpoint.operation_id)
    );
    let staged: Stage = query(
        example(&doc, "worker", "sibling_result")["staged"]["path"]
            .as_str()
            .unwrap(),
    );
    assert_eq!(staged.operation_id, authority.checkpoint.operation_id);
    assert_ne!(staged.transfer_id, import.transfer);
}

#[test]
fn bundle_headers_outside_the_range_are_refused() {
    let (_, _, import) = fixture();
    let (base, head) = (&import.base, &import.head);
    let transfer = format!("refs/aq-git/transfers/{}", import.transfer);
    let good = format!("# v2 git bundle\n-{base} brand asset\n{head} {transfer}");
    assert!(parse_header(&good, &import).is_ok());
    let other = "c".repeat(40);
    let many: String = (0..65)
        .map(|i| format!("-{:040x}\n", i + 1))
        .collect::<String>();
    for (label, header) in [
        ("v3", format!("# v3 git bundle\n-{base}\n{head} {transfer}")),
        (
            "other ref",
            format!("# v2 git bundle\n-{base}\n{head} refs/heads/main"),
        ),
        (
            "other transfer",
            format!(
                "# v2 git bundle\n-{base}\n{head} refs/aq-git/transfers/{}",
                Uuid::new_v4()
            ),
        ),
        (
            "other head",
            format!("# v2 git bundle\n-{base}\n{other} {transfer}"),
        ),
        (
            "two refs",
            format!("# v2 git bundle\n-{base}\n{head} {transfer}\n{head} refs/heads/x"),
        ),
        ("no ref", format!("# v2 git bundle\n-{base}")),
        (
            "base omitted",
            format!("# v2 git bundle\n-{other}\n{head} {transfer}"),
        ),
        (
            "complete bundle",
            format!("# v2 git bundle\n{head} {transfer}"),
        ),
        (
            "duplicate",
            format!("# v2 git bundle\n-{base}\n-{base}\n{head} {transfer}"),
        ),
        (
            "short prerequisite",
            format!("# v2 git bundle\n-abc\n-{base}\n{head} {transfer}"),
        ),
        (
            "too many",
            format!("# v2 git bundle\n-{base}\n{many}{head} {transfer}"),
        ),
        (
            "malformed",
            format!("# v2 git bundle\n-{base}\n{head}{transfer}"),
        ),
    ] {
        assert!(parse_header(&header, &import).is_err(), "{label}");
    }
}

#[test]
fn candidate_replies_outside_the_import_scope_are_refused() {
    let (doc, authority, import) = fixture();
    let pending = &example(&doc, "aq_git", "candidate_pending")["response"]["body"];
    let accepted = &example(&doc, "aq_git", "candidate_accepted")["response"]["body"];
    let details = "/error/details";
    let receipt = "/result";
    let mut cases = Vec::new();
    for (base, at) in [(pending, details), (accepted, receipt)] {
        for (field, value) in [
            ("attempt_id", json!(Uuid::new_v4())),
            ("repository_id", json!(Uuid::new_v4())),
            ("binding_generation", json!(2)),
            ("operation_id", json!(Uuid::new_v4())),
            ("base", registered::oid(&"d".repeat(40))),
            ("source", registered::oid(&"e".repeat(40))),
        ] {
            let mut changed = base.clone();
            *changed.pointer_mut(at).unwrap().get_mut(field).unwrap() = value;
            cases.push((format!("{at} {field}"), changed));
        }
    }
    for (field, value) in [
        ("transfer_id", json!(Uuid::new_v4())),
        ("retention_handle", json!(Uuid::new_v4())),
    ] {
        let mut changed = accepted.clone();
        changed["result"][field] = value;
        cases.push((format!("receipt {field}"), changed));
    }
    let object = json!({"sha256":"1".repeat(64),"size":3});
    for (label, missing) in [
        ("empty", json!([])),
        ("duplicate", json!([object, object])),
        ("digest", json!([{"sha256":"xyz","size":3}])),
        (
            "unknown field",
            json!([{"sha256":"1".repeat(64),"size":3,"path":"x"}]),
        ),
    ] {
        let mut changed = pending.clone();
        changed["error"]["details"]["missing"] = missing;
        cases.push((format!("missing {label}"), changed));
    }
    let mut other_request = pending.clone();
    other_request["request_id"] = json!(Uuid::new_v4());
    cases.push(("request".into(), other_request));
    for (label, envelope) in cases {
        let status = if envelope["ok"] == true { 200 } else { 409 };
        assert!(
            interpret(&authority, &import, (status, true, &bytes(&envelope))).is_err(),
            "{label}"
        );
    }
    // Plain-text refusals become named answers; nothing is acknowledged.
    let text = |status: u16, body: &str| {
        interpret(&authority, &import, (status, false, body.as_bytes()))
            .err()
            .unwrap()
    };
    assert!(matches!(
        text(409, "aq-git: binding_conflict: Expected current binding generation\n"),
        AppError::WorkspaceSource(m) if m.contains("no longer the central binding")
    ));
    assert!(matches!(
        text(
            403,
            "aq-git: lfs_scope_denied: Artifact is outside the granted candidate range\n"
        ),
        AppError::Forbidden(_)
    ));
    assert!(matches!(
        text(409, "aq-git: prerequisite_missing: receiver lacks retained prerequisite history\n"),
        AppError::WorkspaceSource(m) if m.contains("prerequisite")
    ));
    assert!(matches!(
        text(
            409,
            "aq-git: idempotency_conflict: staged artifact changed after import intent\n"
        ),
        AppError::Conflict(_)
    ));
    assert!(matches!(
        text(500, "aq-git: invalid_artifact: bundle prerequisites/source/advertised ref differ from manifest\n"),
        AppError::WorkspaceSource(m) if m.contains("invalid_artifact")
    ));
    assert!(matches!(
        text(500, "aq-git: io_error: gone\n"),
        AppError::Maintenance(_)
    ));
    assert!(matches!(text(502, "bad gateway"), AppError::Maintenance(_)));
}

#[test]
fn upload_confirmations_bind_the_import() {
    let (doc, authority, import) = fixture();
    let attempt = authority.checkpoint.attempt_id;
    let repository = authority.repo.id;
    let verified = &example(&doc, "aq_git", "object")["response"]["body"];
    let object: lfs::ObjectId = serde_json::from_value(json!({
        "sha256":verified["sha256"],"size":verified["size"]
    }))
    .unwrap();
    assert!(confirms(verified, (attempt, repository), &import, &object));
    for (field, value) in [
        ("attempt_id", json!(Uuid::new_v4())),
        ("repository_id", json!(Uuid::new_v4())),
        ("binding_generation", json!(2)),
        ("operation_id", json!(Uuid::new_v4())),
        ("base", registered::oid(&"d".repeat(40))),
        ("source", registered::oid(&"e".repeat(40))),
        ("sha256", json!("f".repeat(64))),
        ("size", json!(object.size + 1)),
    ] {
        let mut changed = verified.clone();
        changed[field] = value;
        assert!(
            !confirms(&changed, (attempt, repository), &import, &object),
            "{field}"
        );
    }
}

#[test]
fn an_import_keeps_its_node_range_and_refs() {
    let (_, authority, import) = fixture();
    let node = import.node;
    assert!(import.granted(&authority, node));
    assert!(!import.granted(&authority, Uuid::new_v4()));
    let mut other = authority.checkpoint.clone();
    other.head = "c".repeat(40);
    let moved = Authority {
        repo: authority.repo,
        checkpoint: other,
        primary: true,
    };
    assert!(!import.granted(&moved, node));
    let mut replay = import.clone();
    replay.operation = Uuid::new_v4();
    replay.artifact = Uuid::new_v4();
    assert!(import.same_bundle(&replay));
    for change in [
        |i: &mut Import| i.transfer = Uuid::new_v4(),
        |i: &mut Import| i.sha256 = "0".repeat(64),
        |i: &mut Import| i.size += 1,
        |i: &mut Import| i.head = "c".repeat(40),
        |i: &mut Import| i.generation = 2,
    ] {
        let mut changed = import.clone();
        change(&mut changed);
        assert!(!import.same_bundle(&changed));
    }
    for range in [
        Range {
            operation_id: Uuid::nil(),
            binding_generation: 1,
            base: import.base.clone(),
            head: import.head.clone(),
        },
        Range {
            operation_id: Uuid::new_v4(),
            binding_generation: 1,
            base: import.base.clone(),
            head: import.base.clone(),
        },
        Range {
            operation_id: Uuid::new_v4(),
            binding_generation: 1,
            base: "XYZ".into(),
            head: import.head.clone(),
        },
    ] {
        assert!(valid_range(&range).is_err());
    }
}
