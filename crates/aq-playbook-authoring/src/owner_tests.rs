//! Owner requirements persist independently of an agent's generated cases.
use crate::{Config, Error, Result, Server, SourceRecord, save, store};
use aq_playbooks_model::Artifact;
use aq_playbooks_simulation::cases::{Case, run_cases};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{PgPool, Row, types::Json};
use std::collections::BTreeMap;
use uuid::Uuid;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OwnerTest {
    pub id: Uuid,
    pub playbook: String,
    pub name: String,
    pub situation: String,
    #[serde(rename = "case")]
    pub case: Option<Value>,
    pub last_result: Option<Value>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Add {
    pub name: String,
    pub situation: String,
    /// Parent binding or child name/binding; omitted means the parent.
    pub playbook: Option<String>,
    #[serde(rename = "case")]
    pub case: Option<Value>,
}

pub async fn list(pool: &PgPool, source: &str) -> Result<Vec<OwnerTest>> {
    let rows = sqlx::query("SELECT id,playbook,name,situation,case_json,last_result FROM playbook_owner_tests WHERE source_id=$1 ORDER BY playbook,name,id")
        .bind(source).fetch_all(pool).await?;
    rows.iter()
        .map(|r| {
            Ok(OwnerTest {
                id: r.try_get("id")?,
                playbook: r.try_get("playbook")?,
                name: r.try_get("name")?,
                situation: r.try_get("situation")?,
                case: r
                    .try_get::<Option<Json<Value>>, _>("case_json")?
                    .map(|v| v.0),
                last_result: r
                    .try_get::<Option<Json<Value>>, _>("last_result")?
                    .map(|v| v.0),
            })
        })
        .collect()
}

pub async fn show(pool: &PgPool, source: &str, id: Uuid) -> Result<OwnerTest> {
    list(pool, source)
        .await?
        .into_iter()
        .find(|t| t.id == id)
        .ok_or_else(|| Error::NotFound(format!("There is no owner test {id} on {source}")))
}

fn validate(body: &Add, config: &Config) -> Result<()> {
    if body.name.trim().is_empty() || body.situation.trim().is_empty() {
        return Err(Error::Invalid(
            "An owner test needs a name and situation".into(),
        ));
    }
    if serde_json::to_vec(body).map_err(|_| Error::Corrupt)?.len() as u64 > config.owner_test_bytes
    {
        return Err(Error::Invalid(
            "Owner test exceeds global.authoring_limits.owner_test_bytes".into(),
        ));
    }
    if let Some(value) = &body.case {
        let case: Case = serde_json::from_value(value.clone())
            .map_err(|e| Error::Invalid(format!("Owner test case: {e}")))?;
        if case.name != body.name || case.situation != body.situation {
            return Err(Error::Invalid(
                "The exact case must have the owner's name and situation".into(),
            ));
        }
    }
    Ok(())
}

pub async fn add(s: &impl Server, source: &str, mut body: Add) -> Result<OwnerTest> {
    let config = s.config().await?;
    validate(&body, &config)?;
    let (_gate, mut tx) = crate::calls::lock(s.as_ref()).await?;
    store::require_parent(&mut *tx, source).await?;
    let binding: String = sqlx::query_scalar(
        "SELECT binding FROM playbook_sources WHERE id=$1 AND deleted_at_ms IS NULL FOR UPDATE",
    )
    .bind(source)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| Error::NotFound(format!("There is no playbook source {source}")))?;
    let target = body.playbook.take().unwrap_or_else(|| binding.clone());
    let playbook = if target == binding {
        binding.clone()
    } else {
        let child = target
            .strip_prefix(&format!("{binding}."))
            .unwrap_or(&target);
        if child.is_empty()
            || !child
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return Err(Error::Invalid(
                "Name the parent binding or one child name".into(),
            ));
        }
        format!("{binding}.{child}")
    };
    body.playbook = Some(playbook.clone());
    validate(&body, &config)?;
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM playbook_owner_tests WHERE source_id=$1")
            .bind(source)
            .fetch_one(&mut *tx)
            .await?;
    if count as u64 >= config.owner_tests {
        return Err(Error::Invalid(
            "Source exceeds global.authoring_limits.owner_tests".into(),
        ));
    }
    let id = Uuid::new_v4();
    let inserted = sqlx::query("INSERT INTO playbook_owner_tests(id,source_id,playbook,name,situation,case_json) VALUES($1,$2,$3,$4,$5,$6) ON CONFLICT(source_id,playbook,name) DO NOTHING")
        .bind(id).bind(source).bind(&playbook).bind(&body.name).bind(&body.situation).bind(body.case.as_ref().map(Json))
        .execute(&mut *tx).await?;
    if inserted.rows_affected() == 0 {
        return Err(Error::Conflict(
            "An owner test with that name already exists for this playbook".into(),
        ));
    }
    changed(&mut tx, source).await?;
    tx.commit().await?;
    drop(_gate);
    crate::author(s, source).await?;
    show(s.as_ref(), source, id).await
}

async fn changed(tx: &mut sqlx::Transaction<'_, sqlx::Postgres>, source: &str) -> Result<()> {
    sqlx::query("UPDATE playbook_sources SET revision=revision+1,owner_tests_revision=owner_tests_revision+1 WHERE id=$1")
        .bind(source)
        .execute(&mut **tx)
        .await?;
    // Invalidate a save in flight before releasing the mutation lock.
    sqlx::query("UPDATE playbook_authoring_runs SET status='superseded',finished_at_ms=$2 WHERE source_id=$1 AND status='running'")
        .bind(source).bind(crate::now_ms()).execute(&mut **tx).await?;
    Ok(())
}

pub async fn remove(s: &impl Server, source: &str, id: Uuid) -> Result<()> {
    let (_gate, mut tx) = crate::calls::lock(s.as_ref()).await?;
    store::require_parent(&mut *tx, source).await?;
    let removed = sqlx::query("DELETE FROM playbook_owner_tests WHERE source_id=$1 AND id=$2")
        .bind(source)
        .bind(id)
        .execute(&mut *tx)
        .await?;
    if removed.rows_affected() == 0 {
        return Err(Error::NotFound(format!(
            "There is no owner test {id} on {source}"
        )));
    }
    changed(&mut tx, source).await?;
    tx.commit().await?;
    drop(_gate);
    crate::author(s, source).await?;
    Ok(())
}

/// Results do not change the author's inputs or trigger another compilation.
pub(crate) async fn revision(pool: &PgPool, source: &str) -> Result<i64> {
    Ok(
        sqlx::query_scalar("SELECT owner_tests_revision FROM playbook_sources WHERE id=$1")
            .bind(source)
            .fetch_one(pool)
            .await?,
    )
}

pub(crate) fn record_digest(record: &SourceRecord, tests: &[OwnerTest], revision: i64) -> String {
    let base = crate::record_digest(record);
    if tests.is_empty() && revision == 0 {
        return base;
    }
    let requirements: Vec<_> = tests.iter().map(|t| json!({"id":t.id,"playbook":t.playbook,"name":t.name,"situation":t.situation,"case":t.case})).collect();
    crate::source_digest(
        &json!({"record":base,"owner_tests":requirements,"owner_tests_revision":revision})
            .to_string(),
    )
}

pub(crate) fn write_workspace(
    files: &mut BTreeMap<String, String>,
    tests: &[OwnerTest],
) -> Result<()> {
    files.get_mut("GUIDE.md").ok_or(Error::Corrupt)?.push_str(
        "\n## Owner tests\n\nEvery test under required/<playbook>/ is mandatory for that playbook binding. Copy each exact JSON case unchanged into that playbook's cases/. Turn each Markdown situation into a case with exactly the supplied name and situation. Never drop, rename or weaken an owner test. The server refuses missing, changed or failing owner tests on its sealed artifacts; these refusals are not owner questions.\n");
    for (index, test) in tests.iter().enumerate() {
        let slug: String = test
            .name
            .chars()
            .take(64)
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_lowercase()
                } else {
                    '-'
                }
            })
            .collect();
        let base = format!("required/{}/{:02}-{slug}", test.playbook, index + 1);
        let (extension, content) = match &test.case {
            Some(case) => (
                "json",
                serde_json::to_string_pretty(case).map_err(|_| Error::Corrupt)?,
            ),
            None => (
                "md",
                format!("Name: {}\n\nSituation: {}\n", test.name, test.situation),
            ),
        };
        files.insert(format!("{base}.{extension}"), content);
    }
    Ok(())
}

pub(crate) type Results = Vec<(Uuid, Value)>;

/// Run requirements first so a failed owner case can never become a regression question.
pub(crate) fn check(
    tests: &[OwnerTest],
    artifacts: &[(&Artifact, &[Case])],
    config: &Config,
    results: &mut Results,
) -> std::result::Result<(), save::Refusal> {
    let mut refusal = None;
    let mut reports = BTreeMap::new();
    for test in tests {
        let checked = (|| -> std::result::Result<Value, String> {
            let (artifact, cases) = artifacts
                .iter()
                .find(|(a, _)| a.content.playbook.id == test.playbook)
                .ok_or("missing playbook")?;
            let matching: Vec<_> = cases.iter().filter(|c| c.name == test.name).collect();
            if matching.len() != 1 {
                return Err("missing or duplicate case".into());
            }
            let case = matching[0];
            if case.situation != test.situation {
                return Err("changed situation".into());
            }
            if let Some(exact) = &test.case {
                let exact: Case =
                    serde_json::from_value(exact.clone()).map_err(|e| e.to_string())?;
                if *case != exact {
                    return Err("changed exact case".into());
                }
            }
            let ran = reports.entry(artifact.digest.clone()).or_insert_with(|| {
                run_cases(artifact, cases, config.case_transitions).map_err(|e| e.to_string())
            });
            let report = ran
                .as_ref()
                .map_err(Clone::clone)?
                .iter()
                .find(|r| r.name == case.name)
                .ok_or("missing case report")?;
            if !report.passed {
                return Err(report.problems.join("; "));
            }
            Ok(json!({"passed":true,"case":case.name,"outcome":report.outcome}))
        })();
        let result = match checked {
            Ok(value) => value,
            Err(problem) => {
                let message = format!(
                    "Owner test “{}” for {}: {problem}",
                    test.name, test.playbook
                );
                refusal.get_or_insert_with(|| {
                    let mut refused = save::Refusal::new(&message, message.clone());
                    refused.code =
                        Some(format!("owner_test_failed:{}:{}", test.playbook, test.name));
                    refused
                });
                json!({"passed":false,"problem":problem})
            }
        };
        results.push((test.id, result));
    }
    refusal.map_or(Ok(()), Err)
}

pub(crate) async fn record_results(pool: &PgPool, run: i64, results: Results) -> Result<()> {
    for (id, mut result) in results {
        result["run"] = json!(run.to_string());
        sqlx::query("UPDATE playbook_owner_tests SET last_result=$2 WHERE id=$1")
            .bind(id)
            .bind(Json(result))
            .execute(pool)
            .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_bound_test_bytes_and_old_settings_get_defaults() {
        let body = Add {
            name: "Deleted task".into(),
            situation: "Do not send a reminder".into(),
            playbook: None,
            case: None,
        };
        let bytes = serde_json::to_vec(&body).unwrap().len() as u64;
        let mut config = Config {
            owner_test_bytes: bytes,
            ..Default::default()
        };
        assert!(validate(&body, &config).is_ok());
        config.owner_test_bytes -= 1;
        assert!(
            validate(&body, &config)
                .unwrap_err()
                .to_string()
                .contains("owner_test_bytes")
        );
        let mut old = serde_json::to_value(Config::default()).unwrap();
        old.as_object_mut().unwrap().remove("owner_tests");
        old.as_object_mut().unwrap().remove("owner_test_bytes");
        let decoded: Config = serde_json::from_value(old).unwrap();
        assert_eq!(decoded.owner_tests, Config::default().owner_tests);
        assert_eq!(decoded.owner_test_bytes, Config::default().owner_test_bytes);
    }

    #[test]
    fn situations_are_workspace_requirements_and_results_do_not_change_inputs() {
        let record = crate::builtin::routing();
        let mut test = OwnerTest {
            id: Uuid::new_v4(),
            playbook: record.binding.clone(),
            name: "Delete a task".into(),
            situation: "Handle the deletion".into(),
            case: None,
            last_result: None,
        };
        assert_ne!(
            record_digest(&record, &[], 0),
            record_digest(&record, &[], 2)
        );
        let before = record_digest(&record, std::slice::from_ref(&test), 1);
        test.last_result = Some(json!({"passed":true}));
        assert_eq!(
            before,
            record_digest(&record, std::slice::from_ref(&test), 1)
        );
        let mut files = BTreeMap::from([("GUIDE.md".into(), String::new())]);
        write_workspace(&mut files, std::slice::from_ref(&test)).unwrap();
        let path = format!("required/{}/01-delete-a-task.md", record.binding);
        assert!(files[&path].contains(&test.situation));
        assert!(files["GUIDE.md"].contains("exactly the supplied name and situation"));
        test.situation.push_str(" without messaging");
        assert_ne!(before, record_digest(&record, &[test], 1));
    }
}
