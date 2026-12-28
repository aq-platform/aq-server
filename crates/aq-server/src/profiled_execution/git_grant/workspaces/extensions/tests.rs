use super::*;
use std::{
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

fn repo(id: u128) -> Repository {
    Repository {
        id: Uuid::from_u128(id),
        generation: 7,
    }
}
fn lfs(repository: Repository, head: &str) -> Lfs {
    Lfs {
        repository_id: repository.id,
        binding_generation: repository.generation,
        checkout_head: head.into(),
        manifest_sha256: "d".repeat(64),
        manifest_size: 1234,
    }
}
fn inspection(
    repository: Repository,
    head: &str,
    lfs: Option<Lfs>,
    submodules: Vec<Value>,
) -> Value {
    json!({"oid":{"algorithm":"sha1","hex":head},"tree":{"algorithm":"sha1","hex":"f".repeat(40)},
        "source_inventory_v1":{"repository_id":repository.id,"binding_generation":repository.generation,
        "checkout_head":head,"lfs_v1":lfs,"submodules":submodules}})
}
fn source(id: u128, repository: Repository, head: &str) -> Source {
    Source {
        home_project_id: Uuid::from_u128(1),
        task_id: Uuid::from_u128(2),
        target_project_id: Uuid::from_u128(id),
        project_revision: 3,
        repository_id: repository.id,
        binding_generation: repository.generation as i64,
        commit_oid: head.into(),
        access: "read".into(),
    }
}
fn child(repository: Repository, head: &str) -> Value {
    json!({"repository_id":repository.id,"binding_generation":repository.generation,
        "submodule_v1":{"parent_repository_id":repo(10).id,"parent_commit":"a".repeat(40),
        "modules_blob_oid":"c".repeat(40),"path":"deps/shared","gitlink_oid":head}})
}
/// Children as an owner mapping resolves them: the peer's stated child
/// repository names the mapped project here.
fn mapped(primary: &Option<Inventory>, sources: &[Source]) -> Vec<super::super::submodules::Child> {
    primary
        .iter()
        .flat_map(|i| &i.submodules)
        .map(|c| {
            let repository = c.repository_id.unwrap();
            super::super::submodules::Child {
                mapping_id: Uuid::from_u128(77),
                target_project_id: sources
                    .iter()
                    .find(|s| s.repository_id == repository)
                    .map_or(Uuid::from_u128(999), |s| s.target_project_id),
                project_revision: 3,
                repository_id: repository,
                binding_generation: c.binding_generation.unwrap() as i64,
                declaration_sha256: "0".repeat(64),
                link: c.link.clone(),
                delivered: None,
            }
        })
        .collect()
}
fn initial_plan(primary: Option<Inventory>, sources: &[Source]) -> Result<Plan, AppError> {
    let heads = sources
        .iter()
        .map(|s| (s.target_project_id, s.commit_oid.clone()))
        .collect();
    let children = mapped(&primary, sources);
    super::primary_plan(primary, &children, sources, &heads)
}
fn wire(plan: &Plan, sources: &[Source], resumed: bool) -> Value {
    let workspaces = sources
        .iter()
        .map(|s| {
            let mut w = Frozen {
                source: s.clone(),
                task_ref: task_branch(s.task_id),
                checkout_head: s.commit_oid.clone(),
                lease: (resumed && s.access == "write").then(|| s.commit_oid.clone()),
            }
            .into_wire();
            w.extensions = plan
                .siblings
                .get(&s.target_project_id)
                .cloned()
                .unwrap_or_default();
            w
        })
        .collect();
    serde_json::to_value(GrantList {
        workspaces,
        primary_lfs_v1: plan.primary_lfs_v1.clone(),
        read_only_git: true,
        services: vec![Service {
            service: "postgres".into(),
        }],
        submodule_pin_update_v1: None,
    })
    .unwrap()
}
#[test]
fn four_wire_cases_pin_omission_types_and_existing_identities_on_issue_and_resume() {
    let fixtures: Value = serde_json::from_str(include_str!("fixtures.json")).unwrap();
    let head = "b".repeat(40);
    let sources = vec![
        source(20, repo(11), &head),
        source(21, repo(12), &"e".repeat(40)),
    ];
    for (name, primary_lfs, submodule, child_lfs) in [
        ("ordinary", false, false, false),
        ("primary_lfs", true, false, false),
        ("child", false, true, false),
        ("child_lfs", false, true, true),
    ] {
        let mut sources = sources.clone();
        if child_lfs {
            sources[1].access = "write".into();
        }
        let i = inspection(
            repo(10),
            &"a".repeat(40),
            primary_lfs.then(|| lfs(repo(10), &"a".repeat(40))),
            if submodule {
                vec![child(repo(11), &head)]
            } else {
                vec![]
            },
        );
        let mut plan =
            initial_plan(inventory(&i, repo(10), &"a".repeat(40)).unwrap(), &sources).unwrap();
        add_sibling(
            &mut plan,
            &sources[0],
            &head,
            &inspection(
                repo(11),
                &head,
                child_lfs.then(|| lfs(repo(11), &head)),
                vec![],
            ),
        )
        .unwrap();
        let saved = serde_json::to_vec(&plan).unwrap();
        let restarted: Plan = serde_json::from_slice(&saved).unwrap();
        assert_eq!(plan, restarted);
        for resumed in [false, true] {
            let actual = wire(&restarted, &sources, resumed);
            assert_eq!(
                actual,
                fixtures[name][if resumed { "resume" } else { "issue" }],
                "{name} {resumed}"
            );
            assert!(serde_json::to_vec(&actual).unwrap().len() < 32768);
        }
    }
}
#[test]
fn legacy_inventory_omission_is_ordinary_and_null_is_rejected() {
    assert_eq!(
        serde_json::to_value(GrantList {
            workspaces: vec![],
            primary_lfs_v1: None,
            read_only_git: false,
            services: vec![],
            submodule_pin_update_v1: None,
        })
        .unwrap(),
        json!({"workspaces":[],"services":[]})
    );
    let mut reply = inspection(repo(10), &"a".repeat(40), None, vec![]);
    reply.as_object_mut().unwrap().remove("source_inventory_v1");
    assert!(
        inventory(&reply, repo(10), &"a".repeat(40))
            .unwrap()
            .is_none()
    );
    reply["source_inventory_v1"] = Value::Null;
    assert!(inventory(&reply, repo(10), &"a".repeat(40)).is_err());
}
#[test]
fn independent_feature_negotiation_is_atomic_and_exact_versioned() {
    for primary in [false, true] {
        for child in [false, true] {
            let mut p = Plan {
                primary_lfs_v1: primary.then(|| lfs(repo(10), &"a".repeat(40))),
                ..Default::default()
            };
            if child {
                p.siblings.insert(
                    Uuid::from_u128(20),
                    Extensions {
                        submodule_v1: Some(serde_json::from_value(child_link()).unwrap()),
                        ..Default::default()
                    },
                );
            }
            let caps = p.required();
            assert_eq!(p.has_resources(), primary || child);
            p.require(&caps).unwrap();
            if !p.has_resources() {
                p.require(&[]).unwrap();
                continue;
            }
            assert!(p.require(&[]).is_err());
            for index in 0..caps.len() {
                let mut old = caps.clone();
                old[index].version += 1;
                assert!(p.require(&old).is_err());
                old.remove(index);
                assert!(p.require(&old).is_err());
            }
            let error = p.require(&[]).unwrap_err().to_api_error();
            assert_eq!(error.error, "workspace_source_unavailable");
            assert!(error.message.contains(caps[0].id.as_str()));
        }
    }
}
fn child_link() -> Value {
    child(repo(11), &"b".repeat(40))["submodule_v1"].clone()
}
#[test]
fn substituted_revision_repository_generation_parent_and_permission_refuse() {
    let head = "a".repeat(40);
    let valid = inspection(
        repo(10),
        &head,
        Some(lfs(repo(10), &head)),
        vec![child(repo(11), &"b".repeat(40))],
    );
    for (pointer, bad) in [
        ("/source_inventory_v1/repository_id", json!(repo(99).id)),
        ("/source_inventory_v1/binding_generation", json!(8)),
        ("/source_inventory_v1/checkout_head", json!("f".repeat(40))),
        (
            "/source_inventory_v1/lfs_v1/repository_id",
            json!(repo(99).id),
        ),
        (
            "/source_inventory_v1/lfs_v1/checkout_head",
            json!("f".repeat(40)),
        ),
        (
            "/source_inventory_v1/submodules/0/submodule_v1/parent_commit",
            json!("f".repeat(40)),
        ),
        (
            "/source_inventory_v1/submodules/0/submodule_v1/parent_repository_id",
            json!(repo(99).id),
        ),
    ] {
        let mut bad_reply = valid.clone();
        *bad_reply.pointer_mut(pointer).unwrap() = bad;
        assert!(inventory(&bad_reply, repo(10), &head).is_err(), "{pointer}");
    }
    for field in ["permission", "repository", "generation", "commit"] {
        let mut s = source(20, repo(11), &"b".repeat(40));
        match field {
            "permission" => s.access = "admin".into(),
            "repository" => s.repository_id = repo(99).id,
            "generation" => s.binding_generation += 1,
            _ => s.commit_oid = "f".repeat(40),
        }
        assert!(
            initial_plan(inventory(&valid, repo(10), &head).unwrap(), &[s]).is_err(),
            "{field}"
        );
    }
    let mut unsafe_reply = valid.clone();
    unsafe_reply["source_inventory_v1"]["signed_url"] = json!("https://example.invalid/private");
    assert!(inventory(&unsafe_reply, repo(10), &head).is_err());
}
fn manifest_bytes(count: usize) -> (Lfs, Vec<u8>) {
    let head = "a".repeat(40);
    let entries: Vec<_> = (0..count).map(|i| json!({"path":format!("design/file {i}.bin"),"mode":"100644","blob_oid":"b".repeat(40),"sha256":"c".repeat(64),"size":1048576})).collect();
    let bytes = serde_json::to_vec(&json!({"repository_id":repo(10).id,"binding_generation":7,"checkout_head":head,"entries":entries})).unwrap();
    let mut l = lfs(repo(10), &head);
    l.manifest_size = bytes.len() as u64;
    l.manifest_sha256 = aq_admission::Digest::of(&bytes).as_str().into();
    (l, bytes)
}
#[test]
fn primary_alone_keeps_large_inventory_out_of_grants_and_journal_descriptors() {
    let (l, bytes) = manifest_bytes(400);
    assert!(bytes.len() > 32768);
    verify_manifest(&l, &bytes).unwrap();
    let plan = Plan {
        primary_lfs_v1: Some(l),
        ..Default::default()
    };
    assert!(plan.has_resources());
    let serialized = serde_json::to_vec(&plan).unwrap();
    assert!(serialized.len() < 1024);
    let restarted: Plan = serde_json::from_slice(&serialized).unwrap();
    assert_eq!(plan, restarted);
    assert_eq!(wire(&plan, &[], false)["workspaces"], json!([]));
    for _ in 0..2 {
        verify_manifest(restarted.primary_lfs_v1.as_ref().unwrap(), &bytes).unwrap();
    }
}
#[test]
fn truncated_stale_and_mismatched_manifests_refuse_even_with_recomputed_digest() {
    let (l, bytes) = manifest_bytes(2);
    assert!(verify_manifest(&l, &bytes[..bytes.len() - 1]).is_err());
    for (ptr, value) in [
        ("/repository_id", json!(repo(99).id)),
        ("/binding_generation", json!(8)),
        ("/checkout_head", json!("e".repeat(40))),
        ("/entries/0/mode", json!(100644)),
        ("/entries/0/path", json!("../escape")),
        ("/entries/0/sha256", json!("bad")),
        ("/entries/0/size", json!(-1)),
    ] {
        let mut m: Value = serde_json::from_slice(&bytes).unwrap();
        *m.pointer_mut(ptr).unwrap() = value;
        let bad = serde_json::to_vec(&m).unwrap();
        let mut d = l.clone();
        d.manifest_sha256 = aq_admission::Digest::of(&bad).as_str().into();
        d.manifest_size = bad.len() as u64;
        assert!(verify_manifest(&d, &bad).is_err(), "{ptr}");
    }
}
#[tokio::test]
async fn authenticated_source_transfer_verifies_all_chunks_on_repeated_fetch_and_restart() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let temp = tempfile::tempdir().unwrap();
    let socket = temp.path().join("source.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let (descriptor, bytes) = manifest_bytes(400);
    let d = descriptor.clone();
    let data = bytes.clone();
    let server = tokio::spawn(async move {
        // Initial read, renewal, and a fresh client after restart.
        let chunks = data.len().div_ceil(CHUNK as usize);
        for _ in 0..chunks * 3 {
            let (stream, _) = listener.accept().await.unwrap();
            let mut r = BufReader::new(stream);
            let mut line = String::new();
            r.read_line(&mut line).await.unwrap();
            let req: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(req["operation"], "source.lfs_manifest");
            assert_eq!(req["repository_id"], json!(d.repository_id));
            assert_eq!(req["expected_binding_generation"], 7);
            assert_eq!(
                req["params"]["descriptor"],
                serde_json::to_value(&d).unwrap()
            );
            let offset = req["params"]["offset"].as_u64().unwrap() as usize;
            let count = req["params"]["limit"].as_u64().unwrap() as usize;
            let response = json!({"protocol_version":1,"request_id":req["request_id"],"ok":true,"result":{"descriptor":d,"offset":offset,"bytes":data[offset..offset+count]}});
            let mut out = serde_json::to_vec(&response).unwrap();
            out.push(b'\n');
            r.get_mut().write_all(&out).await.unwrap();
        }
    });
    for _ in 0..3 {
        let restored: Lfs =
            serde_json::from_slice(&serde_json::to_vec(&descriptor).unwrap()).unwrap();
        assert_eq!(manifest_from(&socket, &restored).await.unwrap().0, bytes);
    }
    server.await.unwrap();
}
fn git(dir: &Path, args: &[&str], input: Option<&[u8]>) -> String {
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
        .env("GIT_COMMITTER_NAME", "Fixture")
        .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    if let Some(bytes) = input {
        child.stdin.take().unwrap().write_all(bytes).unwrap();
    }
    drop(child.stdin.take());
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().into()
}
#[test]
fn disposable_parent_uses_gitlink_a_after_child_main_advances_to_b() {
    let temp = tempfile::tempdir().unwrap();
    let parent = temp.path().join("parent");
    let child_dir = temp.path().join("child");
    std::fs::create_dir(&parent).unwrap();
    std::fs::create_dir(&child_dir).unwrap();
    for dir in [&parent, &child_dir] {
        git(dir, &["init", "-b", "main"], None);
    }
    std::fs::write(child_dir.join("file"), b"A").unwrap();
    git(&child_dir, &["add", "file"], None);
    git(&child_dir, &["commit", "-m", "A"], None);
    let a = git(&child_dir, &["rev-parse", "HEAD"], None);
    std::fs::write(
        parent.join(".gitmodules"),
        "[submodule \"shared\"]\n\tpath = deps/shared\n\turl = ../child\n",
    )
    .unwrap();
    git(&parent, &["add", ".gitmodules"], None);
    git(
        &parent,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{a},deps/shared"),
        ],
        None,
    );
    git(&parent, &["commit", "-m", "parent pins A"], None);
    std::fs::write(child_dir.join("file"), b"B different bytes").unwrap();
    git(&child_dir, &["commit", "-am", "B"], None);
    let b = git(&child_dir, &["rev-parse", "HEAD"], None);
    assert_ne!(a, b);
    assert_eq!(git(&parent, &["rev-parse", "HEAD:deps/shared"], None), a);
    assert!(git(&parent, &["ls-tree", "HEAD", "deps/shared"], None).starts_with("160000 commit"));
    let p = git(&parent, &["rev-parse", "HEAD"], None);
    let modules = git(&parent, &["rev-parse", "HEAD:.gitmodules"], None);
    let mut c = child(repo(11), &a);
    c["submodule_v1"]["parent_commit"] = json!(p);
    c["submodule_v1"]["modules_blob_oid"] = json!(modules);
    let reply = inspection(repo(10), &p, None, vec![c]);
    assert!(
        initial_plan(
            inventory(&reply, repo(10), &p).unwrap(),
            &[source(20, repo(11), &a)]
        )
        .is_ok()
    );
    assert!(
        initial_plan(
            inventory(&reply, repo(10), &p).unwrap(),
            &[source(20, repo(11), &b)]
        )
        .is_err()
    );
}
#[test]
fn disposable_lfs_pointer_length_digest_and_history_are_exact() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    git(dir, &["init", "-b", "main"], None);
    let has_lfs = Command::new("git")
        .args(["lfs", "version"])
        .output()
        .is_ok_and(|output| output.status.success());
    std::fs::create_dir(dir.join("design")).unwrap();
    std::fs::write(
        dir.join("design/.gitattributes"),
        "*.bin filter=lfs diff=lfs merge=lfs -text\n",
    )
    .unwrap();
    git(dir, &["add", "design/.gitattributes"], None);
    let mut bytes: Vec<u8> = (0..4096).flat_map(|_| 0u8..=255).collect();
    let original = bytes.clone();
    let mut heads = Vec::new();
    for revision in 0..3 {
        if revision == 1 {
            bytes.extend_from_slice(b"revision 2");
        } else if revision == 2 {
            bytes = original.clone();
        }
        std::fs::write(dir.join("design/brand logo.bin"), &bytes).unwrap();
        let output = Command::new("sha256sum")
            .arg(dir.join("design/brand logo.bin"))
            .output()
            .unwrap();
        assert!(output.status.success());
        let digest = String::from_utf8(output.stdout).unwrap()[..64].to_string();
        assert_eq!(digest, aq_admission::Digest::of(&bytes).as_str());
        let pointer = format!(
            "version https://git-lfs.github.com/spec/v1\noid sha256:{digest}\nsize {}\n",
            bytes.len()
        );
        if has_lfs {
            let cleaned = git(
                dir,
                &["lfs", "clean", "--", "design/brand logo.bin"],
                Some(&bytes),
            );
            assert_eq!(cleaned, pointer.trim_end());
        }
        let blob = git(
            dir,
            &["hash-object", "-w", "--stdin"],
            Some(pointer.as_bytes()),
        );
        git(
            dir,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("100644,{blob},design/brand logo.bin"),
            ],
            None,
        );
        git(
            dir,
            &["commit", "-m", &format!("revision {revision}")],
            None,
        );
        let head = git(dir, &["rev-parse", "HEAD"], None);
        heads.push(head.clone());
        assert_eq!(
            git(
                dir,
                &[
                    "check-attr",
                    &format!("--source={head}"),
                    "filter",
                    "--",
                    "design/brand logo.bin"
                ],
                None
            ),
            "design/brand logo.bin: filter: lfs"
        );
        assert_eq!(
            git(dir, &["show", "HEAD:design/brand logo.bin"], None),
            pointer.trim()
        );
        let m=serde_json::to_vec(&json!({"repository_id":repo(10).id,"binding_generation":7,"checkout_head":head,"entries":[{"path":"design/brand logo.bin","mode":"100644","blob_oid":blob,"sha256":digest,"size":bytes.len()}]})).unwrap();
        let mut d = lfs(repo(10), &head);
        d.manifest_size = m.len() as u64;
        d.manifest_sha256 = aq_admission::Digest::of(&m).as_str().into();
        verify_manifest(&d, &m).unwrap();
        assert_eq!(bytes.len(), 1048576 + if revision == 1 { 10 } else { 0 });
    }
    assert_ne!(heads[0], heads[2]);
    assert_eq!(
        git(
            dir,
            &["rev-parse", &format!("{}:design/brand logo.bin", heads[0])],
            None
        ),
        git(
            dir,
            &["rev-parse", &format!("{}:design/brand logo.bin", heads[2])],
            None
        )
    );
}

#[test]
fn recorded_old_client_accepts_plain_grants_and_denies_extensions() {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct LegacyList {
        workspaces: Vec<Value>,
        read_only_git: bool,
        services: Vec<Value>,
    }
    let fixtures: Value = serde_json::from_str(include_str!("fixtures.json")).unwrap();
    let plain: LegacyList = serde_json::from_value(fixtures["ordinary"]["issue"].clone()).unwrap();
    assert_eq!(plain.workspaces.len(), 2);
    assert!(plain.read_only_git);
    assert_eq!(plain.services, vec![json!({"service":"postgres"})]);
    assert!(
        serde_json::from_value::<LegacyList>(fixtures["primary_lfs"]["issue"].clone()).is_err()
    );
    // An old worker's item decoder also denies unknown extensions.
    let mut legacy = fixtures["ordinary"]["issue"]["workspaces"][0].clone();
    for field in [
        "project_id",
        "project_revision",
        "binding_generation",
        "access",
        "checkout_head",
    ] {
        legacy.as_object_mut().unwrap().remove(field);
    }
    serde_json::from_value::<GitGrant>(legacy.clone()).unwrap();
    legacy["lfs_v1"] = json!({});
    assert!(serde_json::from_value::<GitGrant>(legacy).is_err());
}

#[test]
fn registration_recognizes_only_source_advertisements_without_requiring_them_for_plain_work() {
    let mut caps = vec![aq_session_protocol::Capability {
        id: aq_session_protocol::Text::new(LFS).unwrap(),
        version: 1,
    }];
    validate_advertised(&caps).unwrap();
    require_runtime(&caps, &[]).unwrap();
    caps[0].version = 2;
    validate_advertised(&caps).unwrap();
    require_runtime(&caps, &[]).unwrap();
    let plan = Plan {
        primary_lfs_v1: Some(lfs(repo(10), &"a".repeat(40))),
        ..Default::default()
    };
    assert!(plan.require(&caps).is_err());
    caps[0].id = aq_session_protocol::Text::new("unknown_source_feature").unwrap();
    assert!(validate_advertised(&caps).is_err());
    caps[0].id = aq_session_protocol::Text::new("aq.terminal").unwrap();
    caps[0].version = 1;
    assert!(require_runtime(&caps, &[]).is_err());
}

#[test]
fn registration_accepts_the_leased_branch_advertisement() {
    let caps = [LFS, SUBMODULE, LEASED_BRANCH].map(|id| aq_session_protocol::Capability {
        id: aq_session_protocol::Text::new(id).unwrap(),
        version: 1,
    });
    validate_advertised(&caps).unwrap();
    require_runtime(&[], &caps).unwrap();
    assert!(core_capabilities(&caps).is_empty());
}

#[test]
fn another_harness_in_the_same_environment_cannot_substitute_source_support() {
    let fixture: Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/selection-v2.json"
    )))
    .unwrap();
    let held: aq_selection::InstalledHarness =
        serde_json::from_value(fixture["inputs"]["node"]["harnesses"][0].clone()).unwrap();
    let selected = aq_session_protocol::HarnessSettings {
        harness: aq_session_protocol::Text::new(&held.harness).unwrap(),
        cli_version: aq_session_protocol::Text::new(&held.cli_version).unwrap(),
        adapter: held.adapter.clone(),
        environment: held.environment.clone(),
        required_capabilities: vec![],
    };
    let plan = Plan {
        primary_lfs_v1: Some(lfs(repo(10), &"a".repeat(40))),
        ..Default::default()
    };
    let mut other = held.clone();
    other.cli_version.push_str("-other");
    other.capabilities = plan.required();
    let inventory = vec![other, held];
    assert!(
        plan.require(
            &selected_environment(&inventory, &selected)
                .unwrap()
                .capabilities
        )
        .is_err()
    );
    assert!(selected_environment(&inventory[..1], &selected).is_none());
}

#[test]
fn child_resume_requires_read_access_and_the_exact_gitlink() {
    let resumed = "e".repeat(40);
    let mut s = source(20, repo(11), &resumed);
    let reply = inspection(
        repo(10),
        &"a".repeat(40),
        None,
        vec![child(repo(11), &resumed)],
    );
    let primary = || inventory(&reply, repo(10), &"a".repeat(40)).unwrap();
    let heads = BTreeMap::from([(s.target_project_id, resumed.clone())]);
    let children = mapped(&primary(), std::slice::from_ref(&s));
    let plan = super::primary_plan(primary(), &children, std::slice::from_ref(&s), &heads).unwrap();
    assert_eq!(
        plan.siblings[&s.target_project_id]
            .submodule_v1
            .as_ref()
            .unwrap()
            .gitlink_oid,
        resumed
    );
    let other_heads = BTreeMap::from([(s.target_project_id, "b".repeat(40))]);
    assert!(
        super::primary_plan(primary(), &children, std::slice::from_ref(&s), &other_heads).is_err()
    );
    s.access = "write".into();
    assert!(super::primary_plan(primary(), &children, &[s], &heads).is_err());
}

/// A returned branch merges main. Main adding a gitlink, changing the
/// declarations or adding an LFS rule makes a plan for the lease stale;
/// anything the lease already covers does not.
#[test]
fn merge_from_main_guard_detects_new_gitlinks_declarations_and_lfs_rules() {
    let lease_head = "b".repeat(40);
    let main_head = "a".repeat(40);
    let with = |head: &str, links: Vec<Value>, lfs_on: bool, modules: Option<&str>| {
        let mut reply = inspection(repo(10), head, lfs_on.then(|| lfs(repo(10), head)), links);
        if let Some(blob) = modules {
            reply["source_inventory_v1"]["modules_v1"] = json!({"blob_oid":blob,"text":""});
        }
        inventory(&reply, repo(10), head).unwrap().unwrap()
    };
    let link = |head: &str, gitlink: &str| {
        let mut c = child(repo(11), gitlink);
        c["submodule_v1"]["parent_commit"] = json!(head);
        c
    };
    let plain_lease = with(&lease_head, vec![], false, None);
    let plain_main = with(&main_head, vec![], false, None);
    assert_eq!(
        introduced(Some(&plain_main), Some(&plain_lease)),
        Introduced::Nothing
    );
    assert_eq!(introduced(None, Some(&plain_lease)), Introduced::Nothing);
    // Main introduces a gitlink the lease lacks.
    let blob = "c".repeat(40);
    let main_link = with(
        &main_head,
        vec![link(&main_head, &"e".repeat(40))],
        false,
        Some(&blob),
    );
    assert_eq!(
        introduced(Some(&main_link), Some(&plain_lease)),
        Introduced::Requirements
    );
    // The lease already pins the same child at the same commit.
    let lease_link = with(
        &lease_head,
        vec![link(&lease_head, &"e".repeat(40))],
        false,
        Some(&blob),
    );
    assert_eq!(
        introduced(Some(&main_link), Some(&lease_link)),
        Introduced::Nothing
    );
    // Main moves the pin, or changes the declarations.
    let moved = with(
        &main_head,
        vec![link(&main_head, &"f".repeat(40))],
        false,
        Some(&blob),
    );
    assert_eq!(
        introduced(Some(&moved), Some(&lease_link)),
        Introduced::Requirements
    );
    let redeclared = with(
        &main_head,
        vec![link(&main_head, &"e".repeat(40))],
        false,
        Some(&"9".repeat(40)),
    );
    assert_eq!(
        introduced(Some(&redeclared), Some(&lease_link)),
        Introduced::Requirements
    );
    // Main introduces an LFS rule; both with LFS compare manifests.
    let main_lfs = with(&main_head, vec![], true, None);
    assert_eq!(
        introduced(Some(&main_lfs), Some(&plain_lease)),
        Introduced::Requirements
    );
    let lease_lfs = with(&lease_head, vec![], true, None);
    assert_eq!(
        introduced(Some(&main_lfs), Some(&lease_lfs)),
        Introduced::CompareLfs
    );
    assert_eq!(
        introduced(Some(&plain_main), Some(&lease_lfs)),
        Introduced::Nothing
    );
    // The guard is fence-only: never on the wire, and old fences still load.
    let plan = Plan {
        merge_v1: Some(MergeGuard {
            lease: lease_head.clone(),
            main: main_head.clone(),
        }),
        ..Default::default()
    };
    assert!(plan.has_resources());
    assert!(plan.required().is_empty());
    assert!(wire(&plan, &[], false).get("merge_v1").is_none());
    let old: Plan = serde_json::from_value(json!({})).unwrap();
    assert_eq!(old.merge_v1, None);
}

/// The committed worker contract (`tests/contracts/lfs-workspace-read.json`)
/// is what this server produces: the scoped manifest bytes, the descriptor
/// that names them and the fixture object. The real aq-git qualification
/// (`it_native` `actual_git::lfs_assets`) compares the live routes with it.
#[test]
fn lfs_workspace_read_examples_are_the_server_bytes() {
    use sha1::Digest as _;
    let doc: Value = serde_json::from_str(include_str!(
        "../../../../../tests/contracts/lfs-workspace-read.json"
    ))
    .unwrap();
    let id = &doc["identities"];
    let fixture = &doc["fixture"];
    let asset: Vec<u8> = (0..=255u8).cycle().take(256 * 4096).collect();
    let sha256 = aq_admission::Digest::of(&asset).as_str().to_owned();
    let pointer = format!(
        "version https://git-lfs.github.com/spec/v1\noid sha256:{sha256}\nsize {}\n",
        asset.len()
    );
    let mut blob = sha1::Sha1::new();
    blob.update(format!("blob {}\0", pointer.len()));
    blob.update(&pointer);
    let blob_oid = hex::encode(blob.finalize());
    assert_eq!(fixture["pointer"], pointer);
    assert_eq!(fixture["blob_oid"], blob_oid);
    assert_eq!(fixture["sha256"], sha256);
    assert_eq!(fixture["size"], asset.len());
    let manifest = Manifest {
        repository_id: serde_json::from_value(id["repository_id"].clone()).unwrap(),
        binding_generation: id["binding_generation"].as_u64().unwrap(),
        checkout_head: id["checkout_head"].as_str().unwrap().into(),
        entries: vec![Entry {
            path: fixture["path"].as_str().unwrap().into(),
            mode: "100644".into(),
            blob_oid,
            sha256: sha256.clone(),
            size: asset.len() as u64,
        }],
    };
    let bytes = serde_json::to_vec(&manifest).unwrap();
    let exchange = |name: &str| {
        doc["exchanges"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["name"] == name)
            .unwrap()
            .clone()
    };
    let shown = exchange("manifest");
    assert_eq!(
        shown["response"]["body"].as_str().unwrap().as_bytes(),
        bytes
    );
    let descriptor: Lfs = serde_json::from_value(doc["primary_lfs_v1"].clone()).unwrap();
    assert_eq!(
        descriptor.manifest_sha256,
        aq_admission::Digest::of(&bytes).as_str()
    );
    assert_eq!(descriptor.manifest_size, bytes.len() as u64);
    assert_eq!(shown["response"]["body_sha256"], descriptor.manifest_sha256);
    verify_manifest(&descriptor, &bytes).unwrap();
    assert!(
        shown["request"]["path"]
            .as_str()
            .unwrap()
            .ends_with(&format!(
                "/workspaces/lfs/{}/{}",
                descriptor.repository_id, descriptor.manifest_sha256
            ))
    );
    let object = exchange("object");
    assert_eq!(object["response"]["headers"]["aq-source-sha256"], sha256);
    assert_eq!(
        object["response"]["headers"]["aq-source-size"],
        asset.len().to_string()
    );
    let query = object["request"]["path"]
        .as_str()
        .unwrap()
        .split_once('?')
        .unwrap()
        .1;
    assert_eq!(
        query,
        format!(
            "binding_generation={}&checkout_head={}&size={}",
            descriptor.binding_generation,
            descriptor.checkout_head,
            asset.len()
        )
    );
}

#[test]
fn only_competing_asset_bytes_at_the_same_path_need_conflict_resolution() {
    let asset = |path: &str, digest: &str| Entry {
        path: path.into(),
        mode: "100644".into(),
        blob_oid: "a".repeat(40),
        sha256: digest.repeat(64),
        size: 12,
    };
    let lease = [asset("first", "b"), asset("second", "c")];
    assert!(!divergent_assets(&[], &lease));
    assert!(!divergent_assets(&[asset("new", "a")], &lease));
    assert!(!divergent_assets(&[asset("second", "c")], &lease));
    assert!(divergent_assets(&[asset("second", "b")], &lease));
}
