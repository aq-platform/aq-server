//! Authoring runs linked to one parent run form the unit of publication.
use crate::{Error, Result, Run, Server, SourceRecord, now_ms, runs, save, store};
use aq_playbooks_model::Artifact;
use serde_json::Value;
use sqlx::{PgConnection, PgExecutor, Postgres, Transaction, types::Json};

use super::saving::SavedRun;

pub(super) struct CheckedChild {
    pub name: String,
    pub record: SourceRecord,
    pub checked: save::Saved,
}

type ChildRow = (
    String,
    Json<Artifact>,
    Option<String>,
    Option<Json<Vec<Value>>>,
);

pub(super) type PreviousChild = (String, crate::request::PreviousPlaybook);

/// Only restore the latest saved family onto its exact predecessor. Never
/// supersede a newer authoring attempt or resurrect a changed source.
pub(super) async fn restore_target(
    db: &mut PgConnection,
    record: &SourceRecord,
    run: i64,
    expected: &str,
    document: &str,
    facts: &str,
    record_digest: &str,
) -> Result<Value> {
    let row: Option<Json<Value>> = sqlx::query_scalar(
        "SELECT r.artifact FROM playbook_authoring_runs r
         JOIN playbook_authoring_runs a ON a.id=r.previous_run_id AND a.source_id=r.source_id
         WHERE r.id=$1 AND r.source_id=$2 AND r.status='saved' AND NOT r.active
           AND r.parent_run_id IS NULL
           AND a.active AND a.status='saved' AND a.artifact_digest=$3
           AND r.source_digest=$4 AND r.facts_digest=$5 AND r.record_digest=$6
           AND NOT EXISTS (SELECT 1 FROM playbook_authoring_runs n
                           WHERE n.source_id=r.source_id AND n.id>r.id)
         FOR UPDATE OF a,r",
    )
    .bind(run)
    .bind(&record.id)
    .bind(expected)
    .bind(document)
    .bind(facts)
    .bind(record_digest)
    .fetch_optional(db)
    .await?;
    row.map(|artifact| artifact.0).ok_or_else(|| Error::Conflict(
        "Restore requires the latest saved family, its active predecessor and unchanged authoring inputs.".into()
    ))
}

pub(super) async fn previous(db: impl PgExecutor<'_>, run: i64) -> Result<Vec<PreviousChild>> {
    let rows: Vec<ChildRow> = sqlx::query_as(
        "SELECT s.child_name,r.artifact,COALESCE(r.description,p.markdown),r.case_files
         FROM playbook_authoring_runs r JOIN playbook_sources s ON s.id=r.source_id
         JOIN playbook_authoring_runs p ON p.id=r.parent_run_id
         WHERE p.id=$1 AND r.status='saved' ORDER BY s.child_name",
    )
    .bind(run)
    .fetch_all(db)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(name, artifact, markdown, cases)| {
            let playbook = crate::request::PreviousPlaybook {
                artifact: artifact.0,
                markdown,
                cases: cases.map(|c| c.0).unwrap_or_default(),
            };
            (name, playbook)
        })
        .collect())
}

pub(super) async fn bindings(db: impl PgExecutor<'_>, source: &str) -> Result<Vec<String>> {
    Ok(sqlx::query_scalar(
        "SELECT binding FROM playbook_sources WHERE parent_source_id=$1 ORDER BY binding",
    )
    .bind(source)
    .fetch_all(db)
    .await?)
}

/// Child runs and the parent's new active run are written in the same
/// transaction. Only a parent may write its child rows.
pub(super) async fn record_child(
    tx: &mut Transaction<'_, Postgres>,
    parent: &Run,
    markdown: &str,
    child: CheckedChild,
) -> Result<()> {
    let CheckedChild {
        name,
        record,
        checked,
    } = child;
    let revision = store::write_child(tx, &record, &parent.source_id, &name)
        .await
        .map_err(|e| match e {
            Error::Conflict(message) => Error::Invalid(message),
            other => other,
        })?;
    let description = description(markdown, &name);
    let run: i64 = sqlx::query_scalar(
        "INSERT INTO playbook_authoring_runs
            (source_id,source_revision,source_digest,facts_digest,record_digest,
             created_at_ms,parent_run_id,description,started_by)
         VALUES($1,$2,$3,$4,$5,$6,$7,$8,(SELECT started_by FROM playbook_authoring_runs WHERE id=$7)) RETURNING id",
    )
    .bind(&record.id)
    .bind(i64::try_from(revision).map_err(|_| Error::Corrupt)?)
    .bind(&parent.source_digest)
    .bind(&parent.facts_digest)
    .bind(crate::record_digest(&record))
    .bind(now_ms())
    .bind(parent.id)
    .bind(description)
    .fetch_one(&mut **tx)
    .await?;
    let mut finished = SavedRun {
        checked,
        markdown: None,
    }
    .finished(None)?;
    finished.activate = false;
    if !runs::finish_in(tx, run, &finished).await? {
        return Err(Error::Corrupt);
    }
    Ok(())
}

/// Publish the target children and parent together. Known child bindings
/// outside the target set are removed, including on restart after a crash.
pub(super) async fn publish(
    s: &impl Server,
    db: impl PgExecutor<'_>,
    record: &SourceRecord,
    run: i64,
    parent: Artifact,
    known: Vec<String>,
) -> Result<()> {
    let children: Vec<Json<Artifact>> = sqlx::query_scalar(
        "SELECT artifact FROM playbook_authoring_runs WHERE parent_run_id=$1 ORDER BY id",
    )
    .bind(run)
    .fetch_all(db)
    .await?;
    let mut artifacts: Vec<_> = children.into_iter().map(|artifact| artifact.0).collect();
    let removed: Vec<_> = known
        .into_iter()
        .filter(|binding| !artifacts.iter().any(|a| &a.content.playbook.id == binding))
        .collect();
    artifacts.push(parent);
    s.publish_family(&record.id, &artifacts, &removed).await
}

pub(super) async fn switch_children(db: &mut PgConnection, source: &str, run: i64) -> Result<()> {
    let now = now_ms();
    sqlx::query(
        "UPDATE playbook_authoring_runs r SET active=FALSE
         FROM playbook_sources s WHERE r.source_id=s.id AND s.parent_source_id=$1 AND r.active",
    )
    .bind(source)
    .execute(&mut *db)
    .await?;
    sqlx::query(
        "UPDATE playbook_sources s SET deleted_at_ms=$3
         WHERE s.parent_source_id=$1 AND s.deleted_at_ms IS NULL AND NOT EXISTS
            (SELECT 1 FROM playbook_authoring_runs r WHERE r.parent_run_id=$2 AND r.source_id=s.id)",
    )
    .bind(source)
    .bind(run)
    .bind(now)
    .execute(&mut *db)
    .await?;
    sqlx::query(
        "UPDATE playbook_sources s SET deleted_at_ms=NULL,purpose=r.artifact#>>'{content,playbook,purpose}'
         FROM playbook_authoring_runs r WHERE r.parent_run_id=$1 AND r.source_id=s.id",
    )
    .bind(run)
    .execute(&mut *db)
    .await?;
    sqlx::query(
        "UPDATE playbook_authoring_runs SET active=TRUE,deployed=TRUE,activated_at_ms=$2
         WHERE parent_run_id=$1",
    )
    .bind(run)
    .bind(now)
    .execute(db)
    .await?;
    Ok(())
}

/// A named Markdown heading introduces a child's section, up to the next
/// heading of the same or higher rank.
fn description<'a>(markdown: &'a str, name: &str) -> Option<&'a str> {
    let slug = |title: &str| {
        title
            .trim_matches(|c: char| c.is_whitespace() || c == '#' || c == '`')
            .split(|c: char| c.is_whitespace() || c == '-' || c == '_')
            .filter(|word| !word.is_empty())
            .collect::<Vec<_>>()
            .join("-")
            .to_ascii_lowercase()
    };
    let name = slug(name);
    let mut section = None;
    let mut offset = 0;
    let mut fence = None;
    for line in markdown.split_inclusive('\n') {
        let text = line.trim_start();
        let marker = text.chars().next().filter(|c| matches!(c, '`' | '~'));
        if let Some(marker) = marker {
            let count = text.chars().take_while(|&c| c == marker).count();
            if count >= 3 {
                match fence {
                    None => fence = Some((marker, count)),
                    Some((open, min)) if open == marker && count >= min => fence = None,
                    Some(_) => {}
                }
            }
        }
        if fence.is_none() {
            let rank = text.bytes().take_while(|&c| c == b'#').count();
            if (1..=6).contains(&rank) && text[rank..].starts_with([' ', '\t']) {
                match section {
                    Some((start, level)) if rank <= level => {
                        return Some(markdown[start..offset].trim_end());
                    }
                    None if slug(&text[rank..]) == name => section = Some((offset, rank)),
                    _ => {}
                }
            }
        }
        offset += line.len();
    }
    section.map(|(start, _)| markdown[start..].trim_end())
}
