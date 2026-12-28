//! Shipped, precompiled documents for a new installation (spec 0023 S10).
//! Use the same durable history and family publication path as an owner
//! compile. No internal task, compile request or supervisor notice is created.
use super::{family, saving::SavedRun};
use crate::{Error, Result, Run, SourceKind, SourceRecord, builtin, calls, runs, save, store};
use aq_playbooks_model::Artifact;
use aq_playbooks_simulation::cases::Case;
use serde::Deserialize;
use serde_json::Value;
use sqlx::{PgPool, Postgres, Transaction};

struct Document {
    record: SourceRecord,
    markdown: &'static str,
    family: &'static str,
}

fn shipped() -> [Document; 3] {
    [
        Document {
            record: builtin::delivery(false),
            markdown: include_str!("../../defaults/delivery/source.md"),
            family: include_str!("../../defaults/delivery/family.json"),
        },
        checks(),
        Document {
            record: builtin::routing(),
            markdown: include_str!("../../defaults/routing/source.md"),
            family: include_str!("../../defaults/routing/family.json"),
        },
    ]
}

/// The library playbook a task's agent starts to run its checks (P34).
fn checks() -> Document {
    Document {
        record: builtin::checks(),
        markdown: include_str!("../../defaults/checks/source.md"),
        family: include_str!("../../defaults/checks/family.json"),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Member {
    name: String,
    artifact: Artifact,
    cases: Vec<Case>,
    reports: Vec<Value>,
}

impl Member {
    fn checked(self, record: &SourceRecord, markdown: &str) -> Result<save::Saved> {
        self.artifact.verify().map_err(|_| Error::Corrupt)?;
        let content = &self.artifact.content;
        if content.playbook.id != record.binding
            || content.source.digest
                != crate::source::artifact_source_digest(&content.source.header, markdown)
            || self.cases.is_empty()
            || self.cases.len() != self.reports.len()
            || !self
                .cases
                .iter()
                .zip(&self.reports)
                .all(|(case, report)| report["passed"] == true && report["name"] == case.name)
        {
            return Err(Error::Corrupt);
        }
        Ok(save::Saved {
            artifact: self.artifact,
            comparison: None,
            cases: Value::Array(self.reports),
            case_files: self.cases,
        })
    }
}

impl Document {
    async fn save(mut self, tx: &mut Transaction<'_, Postgres>) -> Result<()> {
        let members: Vec<Member> = serde_json::from_str(self.family).map_err(|_| Error::Corrupt)?;
        let mut members = members.into_iter();
        let parent = members
            .next()
            .filter(|m| m.name == "parent")
            .ok_or(Error::Corrupt)?;
        let record = &mut self.record;
        record.kind = SourceKind::Registered;
        record.revision = 1;
        record
            .purpose
            .clone_from(&parent.artifact.content.playbook.purpose);
        let checked = parent.checked(record, self.markdown)?;
        store::upsert(tx, record, Some(self.markdown), 1, None).await?;
        sqlx::query("UPDATE playbook_sources SET name=id,description_markdown=markdown,requested_revision=1 WHERE id=$1")
            .bind(&record.id).execute(&mut **tx).await?;
        let mut run = Run {
            id: 0,
            source_id: record.id.clone(),
            source_revision: 1,
            source_digest: crate::source_digest(self.markdown),
            record_digest: crate::record_digest(record),
            facts_digest: crate::facts_digest(&Default::default()),
            internal_task_id: None,
            created_at_ms: crate::now_ms(),
        };
        run.id = sqlx::query_scalar(
            "INSERT INTO playbook_authoring_runs(source_id,source_revision,source_digest,
             facts_digest,record_digest,created_at_ms,description,started_by)
             VALUES ($1,1,$2,$3,$4,$5,$6,'{\"kind\":\"agent\",\"name\":\"Installed default\"}') RETURNING id"
        )
        .bind(&run.source_id)
        .bind(&run.source_digest)
        .bind(&run.facts_digest)
        .bind(&run.record_digest)
        .bind(run.created_at_ms)
        .bind(self.markdown)
        .fetch_one(&mut **tx)
        .await?;
        for member in members {
            let name = member.name.clone();
            let child = SourceRecord {
                id: format!("{}.{name}", record.id),
                binding: format!("{}.{name}", record.binding),
                purpose: member.artifact.content.playbook.purpose.clone(),
                ..record.clone()
            };
            let checked = member.checked(&child, self.markdown)?;
            family::record_child(
                tx,
                &run,
                self.markdown,
                family::CheckedChild {
                    name,
                    record: child,
                    checked,
                },
            )
            .await?;
        }
        let finished = SavedRun {
            checked,
            markdown: Some(self.markdown.to_owned()),
        }
        .finished(None)?;
        if !runs::finish_in(tx, run.id, &finished).await? {
            return Err(Error::Corrupt);
        }
        family::switch_children(tx, &record.id, run.id).await?;
        // The normal startup path republishes every active family as a set.
        // Do not queue a separate deployment of the parent alone.
        sqlx::query("UPDATE playbook_authoring_runs SET deployed=TRUE WHERE id=$1")
            .bind(run.id)
            .execute(&mut **tx)
            .await?;
        Ok(())
    }
}

/// Run before the first role documents are installed. Every document or
/// none is committed. Role receipts survive removing every document.
/// Source history includes deleted and renamed playbooks, so a restart or
/// upgrade never resurrects, replaces or changes an owner's selection.
pub async fn install(pool: &PgPool) -> Result<bool> {
    let (_gate, mut tx) = calls::lock(pool).await?;
    let untouched: bool = sqlx::query_scalar(
        "SELECT revision=0 AND active_digest IS NULL
            AND NOT EXISTS (SELECT FROM role_default_installs)
            AND NOT EXISTS (SELECT FROM playbook_sources)
         FROM role_settings WHERE singleton FOR UPDATE",
    )
    .fetch_one(&mut *tx)
    .await?;
    if untouched {
        // Migration 0277 imported a particular installation's project facts
        // unconditionally. Only clear the *exact* original seed on a pristine
        // database. Never touch an upgraded, configured or populated site.
        sqlx::query("LOCK TABLE scoped_playbook_settings IN SHARE ROW EXCLUSIVE MODE")
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            r#"DELETE FROM scoped_playbook_settings
            WHERE NOT EXISTS (SELECT FROM settings_journal)
              AND NOT EXISTS (SELECT FROM project_execution_bindings)
              AND NOT EXISTS (SELECT FROM scheduler_projects)
              AND (SELECT bool_and(revision=1) AND
                   encode(sha256(convert_to(string_agg(key || '=' || value::text,
                       chr(10) ORDER BY key COLLATE "C"), 'UTF8')), 'hex') =
                   '9b1983b6de62390bf5db9a6029a8da8e5b627fc98e02d68a425bb2515e7ea515'
                   FROM scoped_playbook_settings)"#,
        )
        .execute(&mut *tx)
        .await?;
        for document in shipped() {
            document.save(&mut tx).await?;
        }
    } else if sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT FROM playbook_sources)
            AND NOT EXISTS(SELECT FROM playbook_sources WHERE id=$1)",
    )
    .bind(builtin::CHECKS)
    .fetch_one(&mut *tx)
    .await?
    {
        // `checks` came after the other defaults: an installation with
        // playbooks that never had a source of that id gets it once. A
        // deleted one stays deleted; one without playbooks stays without.
        checks().save(&mut tx).await?;
    }
    tx.commit().await?;
    Ok(untouched)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        request,
        save::family::{Family, replay},
    };
    use aq_playbooks_compiler::draft;
    use aq_playbooks_simulation::cases::{
        CASES_TRANSITION_BUDGET, MAX_CASE_TRANSITIONS, run_cases,
    };

    // Independently reconstruct the authoring workspace from the document,
    // the executable body and the host's registry. A changed document, pin,
    // source map, child dependency or example requires a deliberate reseal.
    #[test]
    fn shipped_artifacts_match_markdown_and_cases() {
        for document in shipped() {
            let members: Vec<Member> = serde_json::from_str(document.family).unwrap();
            let (parent, children) = members.split_first().unwrap();
            assert_eq!(parent.name, "parent");
            let facts = Default::default();
            let ws = draft::Workspace {
                markdown: document.markdown.to_owned(),
                record: request::engine_record(&document.record, &crate::facts_digest(&facts)),
                facts,
                draft: draft::unfill(&parent.artifact),
                catalog: sealing_catalog(&document.record),
            };
            let drafts: Vec<_> = children
                .iter()
                .map(|m| draft::ChildDraft {
                    name: m.name.clone(),
                    draft: draft::unfill(&m.artifact),
                })
                .collect();
            let compiled = draft::seal_family(&ws, &drafts).unwrap();
            assert_eq!(compiled.artifact.digest, parent.artifact.digest);
            let artifacts: Vec<_> = compiled
                .children
                .into_iter()
                .zip(children)
                .map(|(c, m)| {
                    assert_eq!(c.name, m.name);
                    assert_eq!(c.artifact.digest, m.artifact.digest);
                    c.artifact
                })
                .collect();
            let family = Family {
                parent: &compiled.artifact,
                children: &artifacts,
            };
            for member in members {
                let mut record = document.record.clone();
                let reports = if member.name == "parent" {
                    member
                        .cases
                        .iter()
                        .map(|case| {
                            replay(family, case, MAX_CASE_TRANSITIONS, &mut vec![])
                                .unwrap()
                                .0
                        })
                        .collect()
                } else {
                    record.binding.push_str(&format!(".{}", member.name));
                    run_cases(&member.artifact, &member.cases, CASES_TRANSITION_BUDGET).unwrap()
                };
                for report in &reports {
                    assert!(report.passed, "{} {:?}", report.name, report.problems);
                }
                assert_eq!(
                    reports.iter().map(save::case_view).collect::<Vec<_>>(),
                    member.reports
                );
                member.checked(&record, document.markdown).unwrap();
            }
        }
    }

    #[test]
    fn checks_and_delivery_land_cases_survive_required_wait_fact() {
        // Checks now performs publication/check waiting directly; delivery's
        // land child performs check waiting and merging. Keep both paths covered.
        for (document, member_name) in [
            (checks(), "parent"),
            (shipped().into_iter().next().unwrap(), "land"),
        ] {
            let members: Vec<Member> = serde_json::from_str(document.family).unwrap();
            let member = members.into_iter().find(|m| m.name == member_name).unwrap();
            let mut inputs = crate::save::tests::inputs();
            inputs.record = document.record;
            inputs.previous = Some(member.artifact.clone());
            inputs.previous_cases = member.cases.clone();
            let mut affected = vec![];
            for case in &mut inputs.previous_cases {
                for answer in case.returns.get_mut("work.read").into_iter().flatten() {
                    if let aq_playbooks_simulation::cases::CaseReturn::Answer { output, .. } =
                        answer
                        && let Some(facts) = output["project_facts"].as_object_mut()
                        && facts.remove("longest_check_wait_ms").is_some()
                    {
                        affected.push(case.name.clone());
                    }
                }
            }
            assert!(!affected.is_empty());
            let config = crate::Config::default();
            let refused = save::check_cases(
                member.artifact.clone(),
                &[],
                &inputs.previous_cases,
                &inputs,
                &config,
            )
            .unwrap_err();
            for name in affected {
                assert!(
                    refused.detail.contains(&format!("case {name:?}")),
                    "{}",
                    refused.detail
                );
            }
            assert!(
                refused
                    .detail
                    .contains("output.project_facts.longest_check_wait_ms")
            );
            let saved = save::check_cases(member.artifact, &[], &member.cases, &inputs, &config)
                .unwrap_or_else(|e| panic!("{e:?}"));
            assert_eq!(saved.case_files, member.cases);
            assert!(
                saved
                    .cases
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|r| r["passed"] == true)
            );
            assert!(saved.comparison.unwrap()["cases"]["retired"].is_null());
        }
    }

    /// The catalog a shipped document is sealed against: the delivery and
    /// `checks` sources' 2.14.0 with the project facts, routing's 2.3.0.
    fn sealing_catalog(record: &SourceRecord) -> aq_playbooks_model::Registry {
        let catalog = if record.id == builtin::ROUTING {
            request::catalog_2_3().unwrap()
        } else {
            aq_playbook_host::project_facts::extend(request::catalog_2_14().unwrap())
        };
        request::catalog_for(record, &catalog).unwrap()
    }

    fn reseal_dir(id: &str) -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("../../target/reseal/{id}"))
    }

    /// Writes each shipped member's draft and cases to `target/reseal/<id>/`
    /// (`<member>.draft.json`, `<member>.cases.json`) for editing:
    /// `cargo test -p aq-playbook-authoring --lib dump_shipped_drafts -- --ignored`.
    #[test]
    #[ignore = "tool: dumps the shipped drafts for a reseal"]
    fn dump_shipped_drafts() {
        for document in shipped() {
            let dir = reseal_dir(&document.record.id);
            std::fs::create_dir_all(&dir).unwrap();
            let members: Vec<Member> = serde_json::from_str(document.family).unwrap();
            for member in members {
                let draft = serde_json::to_string_pretty(&draft::unfill(&member.artifact)).unwrap();
                let cases = serde_json::to_string_pretty(&member.cases).unwrap();
                std::fs::write(dir.join(format!("{}.draft.json", member.name)), draft).unwrap();
                std::fs::write(dir.join(format!("{}.cases.json", member.name)), cases).unwrap();
            }
        }
    }

    /// Seals the drafts and cases in `target/reseal/<id>/` against the
    /// document's `source.md` and writes its `family.json`, for every shipped
    /// document that has such a directory: `cargo test -p aq-playbook-authoring
    /// --lib reseal_shipped_defaults -- --ignored`. Every case must pass.
    #[test]
    #[ignore = "tool: reseals edited shipped drafts"]
    fn reseal_shipped_defaults() {
        let read = |path: std::path::PathBuf| -> Value {
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap())
                .unwrap_or_else(|e| panic!("{}: {e}", path.display()))
        };
        for document in shipped() {
            let dir = reseal_dir(&document.record.id);
            if !dir.is_dir() {
                continue;
            }
            let mut names: Vec<String> = std::fs::read_dir(&dir)
                .unwrap()
                .filter_map(|e| {
                    let name = e.unwrap().file_name().into_string().unwrap();
                    name.strip_suffix(".draft.json").map(str::to_owned)
                })
                .filter(|name| name != "parent")
                .collect();
            names.sort();
            let facts = Default::default();
            let ws = draft::Workspace {
                markdown: document.markdown.to_owned(),
                record: request::engine_record(&document.record, &crate::facts_digest(&facts)),
                facts,
                draft: read(dir.join("parent.draft.json")),
                catalog: sealing_catalog(&document.record),
            };
            let drafts: Vec<_> = names
                .iter()
                .map(|name| draft::ChildDraft {
                    name: name.clone(),
                    draft: read(dir.join(format!("{name}.draft.json"))),
                })
                .collect();
            let compiled = draft::seal_family(&ws, &drafts)
                .unwrap_or_else(|(stage, faults)| panic!("{stage:?}: {faults:#?}"));
            let artifacts: Vec<_> = compiled.children.into_iter().map(|c| c.artifact).collect();
            let family = Family {
                parent: &compiled.artifact,
                children: &artifacts,
            };
            let mut out = vec![];
            let members = std::iter::once(("parent".to_owned(), &compiled.artifact))
                .chain(names.iter().cloned().zip(&artifacts));
            for (name, artifact) in members {
                let cases: Vec<Case> =
                    serde_json::from_value(read(dir.join(format!("{name}.cases.json")))).unwrap();
                let reports: Vec<_> = if name == "parent" {
                    cases
                        .iter()
                        .map(|case| {
                            replay(family, case, MAX_CASE_TRANSITIONS, &mut vec![])
                                .unwrap()
                                .0
                        })
                        .collect()
                } else {
                    run_cases(artifact, &cases, CASES_TRANSITION_BUDGET).unwrap()
                };
                let failed: Vec<_> = reports
                    .iter()
                    .filter(|r| !r.passed)
                    .map(|r| format!("{name} {}: {:#?}", r.name, r.problems))
                    .collect();
                assert!(failed.is_empty(), "{}", failed.join("\n"));
                out.push(serde_json::json!({
                    "name": name,
                    "artifact": artifact,
                    "cases": cases,
                    "reports": reports.iter().map(save::case_view).collect::<Vec<_>>(),
                }));
            }
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join(format!("defaults/{}/family.json", document.record.id));
            std::fs::write(path, serde_json::to_string(&out).unwrap() + "\n").unwrap();
        }
    }

    #[test]
    fn host10_accepts_each_default_and_its_project_dependencies() {
        let host = request::catalog_2_3().unwrap();
        for document in shipped() {
            let members: Vec<Member> = serde_json::from_str(document.family).unwrap();
            let mut catalog = crate::scoped_activations::Catalog::default();
            for member in members {
                let artifact = member.artifact;
                catalog.active.insert(
                    artifact.content.playbook.id.clone(),
                    artifact.digest.clone(),
                );
                catalog.artifacts.insert(artifact.digest.clone(), artifact);
            }
            let project = uuid::Uuid::from_u128(1);
            let derived = catalog
                .specialize(project, &catalog.active[&document.record.binding])
                .unwrap();
            assert_eq!(derived.len(), catalog.artifacts.len());
            for artifact in catalog.artifacts.values().chain(derived.values()) {
                let registry = &artifact.content.registry;
                for command in registry.commands.values() {
                    assert!(
                        aq_playbook_host::accepts_command(&host, command),
                        "{}",
                        command.name
                    );
                }
                for event in registry.events.values() {
                    assert!(
                        aq_playbook_host::accepts_event(&host, event),
                        "{}",
                        event.name
                    );
                }
            }
        }
    }

    #[test]
    fn delivery_distinguishes_unset_empty_and_required_checks() {
        let [delivery, ..] = shipped();
        let members: Vec<Member> = serde_json::from_str(delivery.family).unwrap();
        let cases = &members[0].cases;
        let calls = |name: &str| {
            let case = cases.iter().find(|case| case.name == name).unwrap();
            serde_json::to_value(&case.expect.calls)
                .unwrap()
                .as_array()
                .unwrap()
                .clone()
        };
        let held = calls("unset-checks");
        let reason = "delivery is not configured for this project";
        assert_eq!(held.len(), 3);
        assert_eq!(held[1]["command"], "work.hold");
        assert_eq!(held[1]["input"]["detail"], reason);
        assert_eq!(held[2]["command"], "supervisor.notify");
        assert_eq!(held[2]["input"]["text"], reason);
        for name in ["no-checks", "checks", "renumber"] {
            let trace = calls(name);
            let has = |cmd: &str| trace.iter().any(|call| call["command"] == cmd);
            assert!(has("pull_request.merge"));
            assert_eq!(has("branch.renumber_migrations"), name == "renumber");
            let wait = trace
                .iter()
                .find(|call| call["command"] == "pull_request.await_checks");
            assert_eq!(wait.is_some(), name != "no-checks");
            if let Some(call) = wait {
                assert_eq!(
                    call["input"]["required"],
                    serde_json::json!(["Example verification"])
                );
            }
        }
    }
}
