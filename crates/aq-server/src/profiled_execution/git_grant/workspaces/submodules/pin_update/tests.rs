use super::*;

const FIXTURE: &str = include_str!("../../../../../../tests/contracts/submodule-pin-update.json");

fn oid(c: char) -> String {
    c.to_string().repeat(40)
}

fn links(pairs: &[(&str, String)], modules: Option<String>) -> Links {
    Links {
        gitlinks: pairs
            .iter()
            .map(|(p, o)| ((*p).to_owned(), o.clone()))
            .collect(),
        modules,
    }
}

fn payload() -> Payload {
    Payload {
        parent_repository_id: Uuid::from_u128(1),
        parent_commit: oid('a'),
        modules_blob_oid: oid('d'),
        path: "deps/shared".into(),
        old_oid: oid('1'),
        child_repository_id: Uuid::from_u128(2),
        child_binding_generation: 1,
        delivered_oid: oid('c'),
        delivery_receipt_id: Uuid::from_u128(3),
    }
}

/// The served envelope has exactly the worker's shape, the positive fixture
/// agrees with AQ's sealed authorization, and an identical-looking request
/// with an untrusted receipt does not.
#[test]
fn envelope_wire_shape_positive_and_untrusted_receipt_fixtures() {
    let fixture: Value = serde_json::from_str(FIXTURE).unwrap();
    let sealed: Sealed = serde_json::from_value(fixture["sealed"].clone()).unwrap();
    let attempt: Uuid = serde_json::from_value(fixture["attempt_id"].clone()).unwrap();
    let served = serde_json::to_value(sealed.envelope(attempt)).unwrap();
    assert_eq!(
        served, fixture["positive"],
        "served bytes equal the fixture"
    );
    let mut keys: Vec<&str> = served["payload"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "child_binding_generation",
            "child_repository_id",
            "delivered_oid",
            "delivery_receipt_id",
            "modules_blob_oid",
            "old_oid",
            "parent_commit",
            "parent_repository_id",
            "path",
        ]
    );
    let mut top: Vec<&str> = served
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    top.sort_unstable();
    assert_eq!(
        top,
        [
            "attempt_id",
            "operation",
            "operation_id",
            "parent_binding_generation",
            "payload",
            "schema_version"
        ]
    );
    assert_eq!(served["operation"], OPERATION);
    let positive: Envelope = serde_json::from_value(fixture["positive"].clone()).unwrap();
    let untrusted: Envelope = serde_json::from_value(fixture["untrusted_receipt"].clone()).unwrap();
    assert!(positive.agrees(&sealed, attempt));
    assert!(!untrusted.agrees(&sealed, attempt), "untrusted receipt");
    assert!(
        !positive.agrees(&sealed, Uuid::from_u128(9)),
        "another attempt"
    );
    // Unknown fields carry no meaning and are refused.
    let mut extra = fixture["positive"].clone();
    extra["payload"]["url"] = json!("git@example.invalid:x.git");
    assert!(serde_json::from_value::<Envelope>(extra).is_err());
    assert!(sealed.payload.validate());
    let mut same = sealed.payload.clone();
    same.delivered_oid = same.old_oid.clone();
    assert!(!same.validate(), "a transition must change the pin");
}

#[test]
fn ordinary_results_keep_their_links_and_direct_pin_edits_are_refused() {
    let start = links(&[("deps/shared", oid('1'))], Some(oid('d')));
    // Unchanged links and ordinary file edits.
    assert_eq!(judge(&start, None, &start.clone(), None), Ok(()));
    // A plain parent without any child may edit freely.
    assert_eq!(
        judge(&Links::default(), None, &links(&[], Some(oid('e'))), None),
        Ok(())
    );
    // A direct pin edit (A -> B) without authority.
    let edited = links(&[("deps/shared", oid('b'))], Some(oid('d')));
    let v = judge(&start, None, &edited, None).unwrap_err();
    assert_eq!(
        (v.path.as_str(), v.from.clone(), v.to.clone()),
        ("deps/shared", Some(oid('1')), Some(oid('b')))
    );
    assert!(v.describe(&oid('f')).contains("pushed work is kept"));
    // Adding or removing a gitlink is a pin edit too.
    assert!(judge(&start, None, &links(&[], Some(oid('d'))), None).is_err());
    let added = links(
        &[("deps/shared", oid('1')), ("deps/other", oid('2'))],
        Some(oid('d')),
    );
    assert!(judge(&start, None, &added, None).is_err());
    // Changed metadata while children exist.
    let metadata = links(&[("deps/shared", oid('1'))], Some(oid('e')));
    assert_eq!(
        judge(&start, None, &metadata, None).unwrap_err().path,
        ".gitmodules"
    );
    // Adopting protected main's own value (a merge of main) is not an edit.
    let main = links(&[("deps/shared", oid('b'))], Some(oid('e')));
    let merged = links(&[("deps/shared", oid('b'))], Some(oid('e')));
    assert_eq!(judge(&start, Some(&main), &merged, None), Ok(()));
}

#[test]
fn only_the_sealed_transition_with_unchanged_metadata_moves_the_pin() {
    let p = payload();
    let start = links(
        &[("deps/shared", oid('1')), ("deps/other", oid('2'))],
        Some(oid('d')),
    );
    let applied = links(
        &[("deps/shared", oid('c')), ("deps/other", oid('2'))],
        Some(oid('d')),
    );
    assert_eq!(judge(&start, None, &applied, Some(&p)), Ok(()));
    // Never the child's advanced main B.
    let b = links(
        &[("deps/shared", oid('b')), ("deps/other", oid('2'))],
        Some(oid('d')),
    );
    assert!(
        judge(&start, None, &b, Some(&p))
            .unwrap_err()
            .why
            .contains("not the authorized transition")
    );
    // Another child's pin stays fixed.
    let other = links(
        &[("deps/shared", oid('c')), ("deps/other", oid('3'))],
        Some(oid('d')),
    );
    assert_eq!(
        judge(&start, None, &other, Some(&p)).unwrap_err().path,
        "deps/other"
    );
    // A stale start (the parent no longer records A).
    let stale = links(
        &[("deps/shared", oid('4')), ("deps/other", oid('2'))],
        Some(oid('d')),
    );
    assert!(judge(&stale, None, &applied, Some(&p)).is_err());
    // Metadata changed together with the transition.
    let metadata = links(
        &[("deps/shared", oid('c')), ("deps/other", oid('2'))],
        Some(oid('e')),
    );
    assert!(judge(&start, None, &metadata, Some(&p)).is_err());
}

fn request() -> Request {
    let p = payload();
    Request {
        parent_task_id: Uuid::from_u128(10),
        parent_project_id: Uuid::from_u128(11),
        parent_repository_id: p.parent_repository_id,
        parent_binding_generation: 1,
        path: p.path,
        old_oid: p.old_oid,
        modules_blob_oid: p.modules_blob_oid,
        declaration_sha256: "0".repeat(64),
        mapping_id: Uuid::from_u128(12),
        child_task_id: Uuid::from_u128(13),
        child_project_id: Uuid::from_u128(14),
        child_repository_id: p.child_repository_id,
        child_binding_generation: 1,
        operation_id: Uuid::from_u128(15),
        requested_at_ms: 1,
        delivered_oid: Some(p.delivered_oid),
        delivery_receipt_id: Some(p.delivery_receipt_id),
        delivery_source: Some("merge_evidence".into()),
        authorized_at_ms: Some(2),
        refusal: None,
        refused_at_ms: None,
    }
}

#[test]
fn final_candidate_rechecks_the_old_pin_on_main_and_records_exactly_c() {
    let r = request();
    let main = links(&[("deps/shared", oid('1'))], Some(oid('d')));
    let candidate = links(&[("deps/shared", oid('c'))], Some(oid('d')));
    assert_eq!(judge_final(&main, &candidate, &r), Ok(()));
    // Conflicting main movement to D.
    let moved = links(&[("deps/shared", oid('4'))], Some(oid('d')));
    let v = judge_final(&moved, &candidate, &r).unwrap_err();
    assert_eq!(v.from, Some(oid('4')));
    assert!(v.why.contains("protected main moved"));
    // Main already records C: publishing C changes nothing.
    let at_c = links(&[("deps/shared", oid('c'))], Some(oid('d')));
    assert_eq!(judge_final(&at_c, &candidate, &r), Ok(()));
    // A candidate that kept A (the transition never applied) or chose B.
    assert!(judge_final(&main, &main.clone(), &r).is_err());
    let b = links(&[("deps/shared", oid('b'))], Some(oid('d')));
    assert!(judge_final(&main, &b, &r).is_err());
    // Metadata changed on the candidate.
    let metadata = links(&[("deps/shared", oid('c'))], Some(oid('e')));
    assert!(judge_final(&main, &metadata, &r).is_err());
    // Before authorization no pin may move.
    let mut pending = r.clone();
    pending.delivered_oid = None;
    pending.delivery_receipt_id = None;
    assert!(judge_final(&main, &candidate, &pending).is_err());
    assert_eq!(judge_final(&main, &main.clone(), &pending), Ok(()));
}

#[test]
fn the_real_blocks_dependency_decides_whether_the_child_can_authorize() {
    let (parent, child) = (Uuid::from_u128(1), Uuid::from_u128(2));
    let edge = json!({"edge_type":"blocks","source":child,"target":parent,"deleted":false});
    let node = |state: &str| json!({"id":child,"kind":"task","task_state":state,"deleted":false});
    let context = |edges: Value, nodes: Value, truncated: bool| json!({"edges":edges,"nodes":nodes,"truncated":truncated});
    assert_eq!(
        blocker(
            &context(json!([edge]), json!([node("completed")]), false),
            parent,
            child
        ),
        Blocker::Completed
    );
    assert_eq!(
        blocker(
            &context(json!([edge]), json!([node("active")]), false),
            parent,
            child
        ),
        Blocker::Incomplete
    );
    assert_eq!(
        blocker(
            &context(json!([]), json!([node("completed")]), false),
            parent,
            child
        ),
        Blocker::Absent
    );
    assert_eq!(
        blocker(&context(json!([]), json!([]), true), parent, child),
        Blocker::Unknown
    );
    // A reversed or deleted edge is not the dependency.
    let reversed = json!({"edge_type":"blocks","source":parent,"target":child,"deleted":false});
    assert_eq!(
        blocker(
            &context(json!([reversed]), json!([node("completed")]), false),
            parent,
            child
        ),
        Blocker::Absent
    );
    let deleted = json!({"edge_type":"blocks","source":child,"target":parent,"deleted":true});
    assert_eq!(
        blocker(
            &context(json!([deleted]), json!([node("completed")]), false),
            parent,
            child
        ),
        Blocker::Absent
    );
}
