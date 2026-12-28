use super::*;

type Outcome = Result<Value, (&'static str, &'static str)>;
fn reply(r: &Value, outcome: Result<Value, (&str, &str)>) -> Vec<u8> {
    let mut out = json!({"protocol_version":1,"request_id":r["request_id"]});
    match outcome {
        Ok(result) => {
            out["ok"] = true.into();
            out["result"] = result;
        }
        Err((code, message)) => {
            out["ok"] = false.into();
            out["error"] =
                json!({"code":code,"message":message,"details":{},"retry":"refresh_inputs"});
        }
    }
    let mut bytes = serde_json::to_vec(&out).unwrap();
    bytes.push(b'\n');
    bytes
}

pub(super) fn fake_git(path: &std::path::Path, fake: Shared) -> tokio::task::JoinHandle<()> {
    let listener = tokio::net::UnixListener::bind(path).unwrap();
    tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let fake = fake.clone();
            tokio::spawn(async move {
                let mut reader = BufReader::new(stream);
                let mut line = Vec::new();
                reader.read_until(b'\n', &mut line).await.unwrap();
                let r: Value = serde_json::from_slice(&line).unwrap();
                let target = {
                    let f = fake.lock().unwrap();
                    format!("refs/heads/{}", f.branch)
                };
                let outcome = answer(&fake, &r, &target);
                let bytes = reply(&r, outcome);
                reader.into_inner().write_all(&bytes).await.unwrap();
            });
        }
    })
}

fn answer(fake: &Shared, r: &Value, target: &str) -> Outcome {
    match r["operation"].as_str().unwrap() {
        "repo.register" => {
            assert_eq!(r["expected_binding_generation"], 0);
            fake.lock().unwrap().registers.push(r["params"].clone());
            if r["params"].get("credential_profile").is_some()
                && r["params"]["credential_profile"] != "aq-github-app"
                && !fake.lock().unwrap().allow_profiles
            {
                Err((
                    "unsupported_feature",
                    "Named credential profiles are not enabled",
                ))
            } else {
                Ok(
                    json!({"repository_id":r["repository_id"],"binding_generation":1,"mode":"central","object_format":"sha1","allowed_refs":[target],"allowed_targets":[target]}),
                )
            }
        }
        "repo.sync" => sync(fake, r, target),
        "repo.binding-update" => binding_update(fake, r, target),
        "inspect" => {
            assert_eq!(r["params"]["oid"], json!({"algorithm":"sha1","hex":HEAD}));
            let mut result =
                json!({"oid":r["params"]["oid"],"tree":{"algorithm":"sha1","hex":HEAD}});
            if let Some(profile) = &fake.lock().unwrap().source_profile {
                result.as_object_mut().unwrap().extend(profile.clone());
            }
            Ok(result)
        }
        "tree" => {
            assert_eq!(r["params"]["oid"], json!({"algorithm":"sha1","hex":HEAD}));
            Ok(json!({"entries":fake.lock().unwrap().tree,"truncated":false}))
        }
        "repo.show" => show(fake, r, target),
        "repo.observation" => observation(fake, r, target),
        other => panic!("unexpected aq-git operation {other}"),
    }
}
fn show(fake: &Shared, r: &Value, target: &str) -> Outcome {
    let f = fake.lock().unwrap();
    if r["expected_binding_generation"] != f.generation {
        Err(("binding_conflict", "stale"))
    } else {
        let allowed: Vec<&str> = std::iter::once(target)
            .chain(f.extra_refs.iter().map(String::as_str))
            .collect();
        let mut shown = json!({"repository_id":r["repository_id"],"binding_generation":f.generation,"mode":"central","object_format":"sha1","identity":"historical-seed","allowed_refs":allowed,"allowed_targets":allowed,"remote_url":f.remote});
        if let Some(binding) = &f.binding {
            shown = binding.clone();
        }
        shown
            .as_object_mut()
            .unwrap()
            .extend(f.show_overrides.clone());
        Ok(shown)
    }
}
fn observation(fake: &Shared, r: &Value, target: &str) -> Outcome {
    let f = fake.lock().unwrap();
    if r["expected_binding_generation"] != f.generation {
        Err(("binding_conflict", "stale"))
    } else {
        assert_eq!(r["params"]["refs"], json!([target]));
        let head = (!f.absent_ref).then_some(HEAD);
        Ok(
            json!({"observation_id":Uuid::new_v4(),"binding_generation":f.generation,
                                "started_at_ms":1000,"completed_at_ms":2000,"availability":"available",
                                "covered_refs":[target],"refs":{target:head},"last_refresh_error":null}),
        )
    }
}
fn sync(fake: &Shared, r: &Value, target: &str) -> Outcome {
    let mut f = fake.lock().unwrap();
    f.syncs.push(r["params"].clone());
    if std::mem::take(&mut f.fail_sync) {
        return Err(("remote_unavailable", "fixture remote unavailable"));
    }
    let requested: Vec<String> = match r["params"]["refs"].as_array() {
        Some(refs) => refs
            .iter()
            .map(|r| r.as_str().unwrap().to_owned())
            .collect(),
        None => vec![target.to_owned()],
    };
    let refs: serde_json::Map<String, Value> = requested
        .iter()
        .filter(|r| *r == target || f.remote_branches.contains(r))
        .map(|r| (r.clone(), json!(HEAD)))
        .collect();
    Ok(
        json!({"observation_id":"obs-1","binding_generation":f.generation.max(1),"covered_refs":requested,"refs":refs,"availability":"available"}),
    )
}
/// aq-git's binding replacement: the full binding at the next generation,
/// idempotent by operation id.
fn binding_update(fake: &Shared, r: &Value, target: &str) -> Outcome {
    let mut f = fake.lock().unwrap();
    let operation = r["operation_id"].as_str().unwrap().to_owned();
    if let Some(done) = f.updated.get(&operation) {
        return Ok(done.clone());
    }
    if r["expected_binding_generation"] != f.generation {
        return Err(("binding_conflict", "stale"));
    }
    let binding = r["params"]["binding"].clone();
    assert_eq!(binding["binding_generation"], f.generation + 1);
    assert!(
        binding["allowed_targets"]
            .as_array()
            .unwrap()
            .contains(&json!(target))
    );
    assert!(
        r["params"]["reason"]
            .as_str()
            .is_some_and(|s| !s.is_empty())
    );
    f.generation += 1;
    f.binding = Some(binding.clone());
    f.extra_refs = binding["allowed_refs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r.as_str().unwrap().to_owned())
        .filter(|r| r != target)
        .collect();
    f.binding_updates.push(r["params"].clone());
    f.updated.insert(operation, binding.clone());
    Ok(binding)
}
