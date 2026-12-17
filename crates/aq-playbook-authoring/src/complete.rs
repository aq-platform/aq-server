//! A run from request to effect (spec 0013 §4.2-§4.5): the internal task is
//! submitted with the workspace, its outcome is checked by the server itself,
//! and a save that passes is installed, recorded and activated. A rollback
//! puts the previous playbook back. All of it can be repeated after a
//! restart: [`tick`] finds what is unfinished.
use crate::{
    Ended, Error, Finished, Result, Run, Server, SourceKind, SourceRecord, facts_digest, finish,
    in_flight, now_ms, request, running, running_for_task, runs, source_digest, store, stranded,
    task_for,
};
#[cfg(feature = "scoped_playbooks")]
pub mod defaults;
mod family;
mod saving;
use aq_internal_work::{Outcome, Reason, store as internal};
use aq_playbooks_model::Artifact;
use aq_playbooks_simulation::cases::{Outcome as Authored, quote};
#[cfg(feature = "delivery_enrollment")]
pub use saving::enrollment;
use serde_json::{Value, json};
use sqlx::PgPool;
use std::time::Duration;
use uuid::Uuid;

/// The refusal of a save whose facts changed while the agent worked.
pub const FACTS_CHANGED: &str = "Settings changed while the playbook was being written, so it was not put into effect. Authoring has started again with the new settings.";
const DOCUMENT_CHANGED: &str = if cfg!(feature = "scoped_playbooks") {
    "The description changed while the playbook was being written. Start a compile to use the saved description."
} else {
    "The document changed while the playbook was being written. Authoring has started again."
};
/// What the owner reads beside an `unable` that blames a host file.
const UNREADABLE: &str = "The agent's result could not be read.";
const HOST_FAULT: &str = "This is a fault in what the server gave the agent, not in your document.";

fn not_found(source: &str) -> Error {
    Error::NotFound(format!("There is no playbook source {source}"))
}

async fn fail(pool: &PgPool, run: i64, status: Ended, owner: &str) -> Result<bool> {
    let finished = Finished {
        status,
        refusal: Some(owner.to_owned()),
        ..Finished::default()
    };
    finish(pool, run, &finished).await
}

/// Makes sure the source's grant exists, records a run for the source as it
/// is now, and submits its internal task. `None` when nothing the agent would
/// see changed since the active playbook was authored.
pub async fn author<S: Server>(s: &S, source: &str) -> Result<Option<i64>> {
    author_by(s, source, None).await
}

pub(crate) async fn author_by<S: Server>(
    s: &S,
    source: &str,
    by: Option<&Value>,
) -> Result<Option<i64>> {
    let pool: &PgPool = s.as_ref();
    store::require_parent(pool, source).await?;
    let record = (store::get(pool, source).await?).ok_or_else(|| not_found(source))?;
    if !cfg!(feature = "scoped_playbooks") {
        s.ensure_grant(source, &record.capabilities).await?;
    }
    let Some(run) = runs::requested_by(s, source, None, by).await? else {
        return Ok(None);
    };
    submit_run(s, run).await?;
    Ok(Some(run))
}

/// What a run is checked against: the source as the server has it now.
struct Now {
    record: SourceRecord,
    markdown: String,
    facts: std::collections::BTreeMap<String, Value>,
    owner_tests: Vec<crate::owner_tests::OwnerTest>,
    owner_tests_revision: i64,
}

impl Now {
    async fn read<S: Server>(s: &S, source: &str) -> Result<Self> {
        let pool: &PgPool = s.as_ref();
        let record = (store::get(pool, source).await?).ok_or_else(|| not_found(source))?;
        let (markdown, _) = crate::source::markdown(s, &record).await?;
        let facts = s.facts(&record).await?;
        Ok(Self {
            record,
            markdown,
            facts,
            owner_tests: crate::owner_tests::list(pool, source).await?,
            owner_tests_revision: crate::owner_tests::revision(pool, source).await?,
        })
    }

    // Select the runtime contracts only after the saved source digest
    // check. The workspace and the server's independent reseal must agree.
    #[cfg(feature = "scoped_playbooks")]
    fn for_catalog(mut self, catalog: &crate::model::Registry) -> Result<Self> {
        crate::library::apply_catalog(&mut self.record, catalog)?;
        Ok(self)
    }

    fn document_is(&self, run: &Run) -> bool {
        source_digest(&self.markdown) == run.source_digest
            && crate::owner_tests::record_digest(
                &self.record,
                &self.owner_tests,
                self.owner_tests_revision,
            ) == run.record_digest
    }

    fn facts_are(&self, run: &Run) -> bool {
        facts_digest(&self.facts) == run.facts_digest
    }
}

/// The previous playbook as the next run's agent is shown it.
async fn previous(pool: &PgPool, source: &str) -> Result<Option<(i64, request::PreviousPlaybook)>> {
    type Row = (
        i64,
        sqlx::types::Json<Value>,
        Option<String>,
        Option<sqlx::types::Json<Vec<Value>>>,
    );
    let row: Option<Row> = sqlx::query_as(
        "SELECT id,artifact,markdown,case_files FROM playbook_authoring_runs
         WHERE source_id=$1 AND status='saved' AND active",
    )
    .bind(source)
    .fetch_optional(pool)
    .await?;
    let Some((run, artifact, markdown, cases)) = row else {
        return Ok(None);
    };
    // An artifact this engine no longer reads is shown as no previous one.
    Ok((serde_json::from_value(artifact.0).ok()).map(|artifact| {
        (
            run,
            request::PreviousPlaybook {
                artifact,
                markdown,
                cases: cases.map(|c| c.0).unwrap_or_default(),
            },
        )
    }))
}

/// Builds the workspace of run `id` and submits its internal task. A run
/// recorded for a document or facts that have changed since is replaced by a
/// run for what they are now.
pub async fn submit_run<S: Server>(s: &S, id: i64) -> Result<()> {
    let pool: &PgPool = s.as_ref();
    let mut id = id;
    for _ in 0..3 {
        let Some(run) = running(pool, id).await? else {
            return Ok(());
        };
        let now = Now::read(s, &run.source_id).await?;
        if cfg!(feature = "scoped_playbooks") && !now.document_is(&run) {
            fail(pool, run.id, Ended::Failed, DOCUMENT_CHANGED).await?;
            return Ok(());
        }
        if !now.document_is(&run) || !now.facts_are(&run) {
            let expected = cfg!(feature = "scoped_playbooks").then_some(run.source_revision);
            match runs::requested_at(s, &run.source_id, expected).await? {
                Some(newer) if newer != id => id = newer,
                _ => return Ok(()),
            }
            continue;
        }
        return submit_workspace(s, &run, now).await;
    }
    Ok(())
}

async fn submit_workspace<S: Server>(s: &S, run: &Run, now: Now) -> Result<()> {
    let pool: &PgPool = s.as_ref();
    let previous = previous(pool, &run.source_id).await?;
    let catalog = s.catalog(&now.record)?;
    #[cfg(feature = "scoped_playbooks")]
    let now = now.for_catalog(&catalog)?;
    let callables = crate::calls::callables(s, &now.record).await?;
    let files = request::workspace_files_with_callables(
        &now.record,
        request::WorkspaceSource {
            markdown: &now.markdown,
            facts: &now.facts,
            facts_version: &run.facts_digest,
        },
        &catalog,
        previous.as_ref().map(|(_, playbook)| playbook),
        callables,
    );
    let mut files = match files {
        Ok(files) => files,
        Err(e) => {
            tracing::warn!(source = %run.source_id, error = %e, "authoring workspace refused");
            let owner = "The server could not prepare the agent's workspace for this source.";
            fail(pool, run.id, Ended::Failed, owner).await?;
            return Ok(());
        }
    };
    if let Some((previous, _)) = previous {
        for (name, child) in family::previous(pool, previous).await? {
            let path = format!("previous/children/{name}");
            request::write_previous(&mut files, &path, &format!("{path}/artifact.json"), &child)?;
        }
    }
    crate::owner_tests::write_workspace(&mut files, &now.owner_tests)?;
    let Some(task) = task_for(pool, run.id).await? else {
        return Ok(());
    };
    let request = request::request(&now.record, files, &s.config().await?);
    match s.submit(task, &request).await {
        // Not a passing fault: the request is refused as it is, or there
        // is no internal work here to take it.
        Err(Error::Invalid(why) | Error::Conflict(why)) => {
            tracing::warn!(source = %run.source_id, %why, "authoring request refused");
            let owner = format!("The agent's work could not be submitted: {why}.");
            fail(pool, run.id, Ended::Failed, &owner).await.map(drop)
        }
        other => other,
    }
}

fn failure_words(reason: Reason) -> &'static str {
    match reason {
        Reason::NoCandidate => {
            "No model that can work with tools is set up for writing playbooks. Choose one in Settings, then author again."
        }
        Reason::DeadlineExceeded | Reason::BudgetExceeded => {
            "The agent ran out of time before it finished. Author again, or make the document shorter."
        }
        Reason::InvalidOutput => "The agent ended without saving, asking or giving up.",
        _ => "The agent could not finish because the model service failed. Author again.",
    }
}

/// Records what the internal task of a run came to. A run that already
/// ended, or was superseded, is left as it is.
pub async fn completed<S: Server>(s: &S, internal_task: Uuid, outcome: &Outcome) -> Result<()> {
    let pool: &PgPool = s.as_ref();
    let Some(run) = running_for_task(pool, internal_task).await? else {
        return Ok(());
    };
    let answer = match outcome {
        Outcome::Failed { reason, detail, .. } => {
            tracing::warn!(source = %run.source_id, ?reason, %detail, "authoring run failed");
            fail(pool, run.id, Ended::Failed, failure_words(*reason)).await?;
            return prune(s, &run.source_id).await;
        }
        Outcome::Answered { answer, .. } => answer,
    };
    let authored = serde_json::from_value::<Authored>(answer.clone())
        .map_err(|e| e.to_string())
        .and_then(|authored| authored.check().map(|()| authored));
    let authored = match authored {
        Ok(authored) => authored,
        Err(why) => {
            tracing::warn!(source = %run.source_id, %why, "authoring outcome refused");
            fail(pool, run.id, Ended::Failed, UNREADABLE).await?;
            return prune(s, &run.source_id).await;
        }
    };
    let now = Now::read(s, &run.source_id).await?;
    if !now.document_is(&run) {
        fail(pool, run.id, Ended::Failed, DOCUMENT_CHANGED).await?;
        if cfg!(feature = "scoped_playbooks") {
            return Ok(());
        }
        return author(s, &run.source_id).await.map(drop);
    }
    record_outcome(s, &run, now, authored).await
}

async fn record_outcome<S: Server>(s: &S, run: &Run, now: Now, authored: Authored) -> Result<()> {
    let finished = match authored {
        Authored::Question {
            question,
            sentences,
        } => {
            // The owner is shown the server's text of each line, never the agent's.
            let quoted: std::result::Result<Vec<_>, String> = (sentences.iter())
                .map(|s| quote(&now.markdown, s.line, s.end_line))
                .collect();
            match quoted {
                Ok(sentences) => Finished {
                    status: Ended::Question,
                    question: Some(json!({"question": question, "sentences": sentences})),
                    ..Finished::default()
                },
                Err(why) => {
                    tracing::warn!(source = %run.source_id, %why, "question quotes no sentence");
                    refusal(Ended::Failed, UNREADABLE)
                }
            }
        }
        Authored::Unable {
            reason,
            line: Some(line),
            end_line,
            ..
        } => match quote(&now.markdown, line, end_line) {
            Ok(sentence) => Finished {
                status: Ended::Unable,
                unable: Some(json!({"reason": reason, "line": line, "sentence": sentence.text})),
                ..Finished::default()
            },
            Err(why) => {
                tracing::warn!(source = %run.source_id, %why, "unable quotes no sentence");
                refusal(Ended::Failed, UNREADABLE)
            }
        },
        Authored::Unable { reason, file, .. } => {
            tracing::warn!(source = %run.source_id, ?file, %reason, "agent blames a host file");
            Finished {
                status: Ended::Unable,
                unable: Some(json!({"reason": reason, "sentence": HOST_FAULT, "host_fault": true})),
                ..Finished::default()
            }
        }
        Authored::Saved {
            draft,
            cases,
            artifact,
            children,
            ..
        } => {
            return saving::saved(
                s,
                run,
                now,
                saving::Claim {
                    draft,
                    cases,
                    artifact,
                    children,
                },
            )
            .await;
        }
    };
    finish(s.as_ref(), run.id, &finished).await?;
    prune(s, &run.source_id).await
}

fn refusal(status: Ended, owner: &str) -> Finished {
    Finished {
        status,
        refusal: Some(owner.to_owned()),
        ..Finished::default()
    }
}

async fn prune<S: Server>(s: &S, source: &str) -> Result<()> {
    if cfg!(feature = "scoped_playbooks") {
        return Ok(());
    }
    let keep = s.config().await?.keep_finished_runs;
    runs::prune(s.as_ref(), source, keep).await?;
    Ok(())
}

/// The saved run a rollback of `source` would make active again: the newest
/// one holding the artifact the active run replaced.
pub(crate) async fn rollback_target(
    db: impl sqlx::PgExecutor<'_>,
    source: &str,
    lock: bool,
) -> Result<Option<(i64, Value, Option<i64>)>> {
    type Row = (i64, sqlx::types::Json<Value>, Option<i64>, Option<i64>);
    let lock = if lock { "FOR UPDATE OF p" } else { "" };
    let row: Option<Row> = sqlx::query_as(&format!(
        "SELECT p.id,p.artifact,p.activated_at_ms,p.finished_at_ms
         FROM playbook_authoring_runs a JOIN playbook_authoring_runs p
           ON p.source_id=a.source_id AND
             (p.id=a.previous_run_id OR (a.previous_run_id IS NULL AND p.artifact_digest=a.previous_digest))
          AND p.status='saved' AND NOT p.active
         WHERE a.source_id=$1 AND a.active ORDER BY p.id DESC LIMIT 1 {lock}"
    ))
    .bind(source)
    .fetch_optional(db)
    .await?;
    Ok(row.map(|(id, artifact, activated, finished)| (id, artifact.0, activated.or(finished))))
}

/// Puts the previous playbook of `source` back in effect. A run in flight is
/// superseded: the owner chose the previous playbook, and a later save of
/// the document starts a new run.
///
/// The target is chosen, activated in the engine and recorded under the
/// source's lock and its own row lock, so a save that finishes meanwhile
/// waits and cannot have it deleted; nothing is recorded unless exactly the
/// chosen run became active.
pub async fn rollback<S: Server>(s: &S, source: &str) -> Result<()> {
    switch(s, source, Selection::Rollback).await
}

/// Restore a saved family without submitting new authoring work.
/// The saved run identifies the exact set, even if two parents have the
/// same digest and different child implementations.
pub(crate) async fn restore(
    s: &impl Server,
    source: &str,
    run: i64,
    expected_artifact: &str,
) -> Result<()> {
    switch(
        s,
        source,
        Selection::Latest {
            run,
            expected_artifact,
        },
    )
    .await
}

/// The machine bridge also holds this credential lock. Retain its share until
/// the source commit if the HTTP future drops during an authorized restore.
#[cfg(feature = "scoped_playbooks")]
pub(crate) type Admission = std::sync::Arc<sqlx::Transaction<'static, sqlx::Postgres>>;

enum Selection<'a> {
    Rollback,
    Latest {
        run: i64,
        expected_artifact: &'a str,
    },
    #[cfg(feature = "scoped_playbooks")]
    Compile(i64, Value, Option<Admission>),
}

async fn switch(s: &impl Server, source: &str, selection: Selection<'_>) -> Result<()> {
    #[cfg(feature = "scoped_playbooks")]
    let restore_description = match &selection {
        Selection::Compile(_, by, guard) => Some((by.clone(), guard.clone())),
        _ => None,
    };
    let pool: &PgPool = s.as_ref();
    let (gate, mut tx) = crate::calls::lock(pool).await?;
    store::require_parent(&mut *tx, source).await?;
    sqlx::query("SELECT 1 FROM playbook_sources WHERE id=$1 FOR UPDATE")
        .bind(source)
        .execute(&mut *tx)
        .await?;
    let record = (store::get(pool, source).await?).ok_or_else(|| not_found(source))?;
    let (target, artifact) = match selection {
        Selection::Latest {
            run,
            expected_artifact,
        } => {
            let (markdown, _) = crate::source::markdown(s, &record).await?;
            let facts = s.facts(&record).await?;
            let artifact = family::restore_target(
                &mut tx,
                &record,
                run,
                expected_artifact,
                &source_digest(&markdown),
                &facts_digest(&facts),
                // Owner tests are authoring inputs: restore only onto the same set.
                &crate::owner_tests::record_digest(
                    &record,
                    &crate::owner_tests::list(pool, source).await?,
                    crate::owner_tests::revision(pool, source).await?,
                ),
            )
            .await?;
            (run, artifact)
        }
        Selection::Rollback => {
            let Some((target, artifact, _)) = rollback_target(&mut *tx, source, true).await? else {
                return Err(Error::Conflict(
                    "There is no earlier playbook to go back to.".into(),
                ));
            };
            (target, artifact)
        }
        #[cfg(feature = "scoped_playbooks")]
        Selection::Compile(selected, _, _) => {
            let row: Option<sqlx::types::Json<Value>> = sqlx::query_scalar(
                "SELECT artifact FROM playbook_authoring_runs WHERE source_id=$1 AND id=$2 AND status='saved' AND parent_run_id IS NULL FOR UPDATE"
            ).bind(source).bind(selected).fetch_optional(&mut *tx).await?;
            let artifact =
                row.ok_or_else(|| Error::NotFound("There is no saved compile to restore".into()))?;
            (selected, artifact.0)
        }
    };
    let artifact: Artifact = serde_json::from_value(artifact).map_err(|_| Error::Corrupt)?;
    {
        let callers = crate::calls::callers(s, &mut *tx, &record.binding).await?;
        crate::calls::verify_callers(&artifact, &callers)
            .map_err(|refused| Error::Conflict(refused.owner))?;
    }
    if !cfg!(feature = "scoped_playbooks") {
        s.ensure_grant(source, &record.capabilities).await?;
    }
    let children = family::bindings(&mut *tx, source).await?;
    if children.is_empty() {
        s.install(&artifact).await?;
    }
    // Authorization, selection and locking stay cancellable. Once the
    // owner can commit, retain the same transaction and admission fences
    // even if HTTP stops waiting. The gate limits continuations to one.
    let s = s.clone();
    let finish = async move {
        let _guard = gate;
        publish_switch(
            &s,
            tx,
            record,
            target,
            artifact,
            children,
            #[cfg(feature = "scoped_playbooks")]
            restore_description,
        )
        .await
    };
    #[cfg(not(feature = "scoped_playbooks"))]
    return finish.await;
    // One default engine deadline (60.5s), plus projection and commit.
    #[cfg(feature = "scoped_playbooks")]
    finish_switch(finish, Duration::from_secs(75)).await
}

async fn publish_switch(
    s: &impl Server,
    mut tx: sqlx::Transaction<'static, sqlx::Postgres>,
    record: SourceRecord,
    target: i64,
    artifact: Artifact,
    children: Vec<String>,
    #[cfg(feature = "scoped_playbooks")] restore_description: Option<(Value, Option<Admission>)>,
) -> Result<()> {
    let source = record.id.as_str();
    if children.is_empty() {
        s.activate(source, &record.binding, &artifact.digest)
            .await?;
    } else {
        family::switch_children(&mut tx, source, target).await?;
    }
    let now = now_ms();
    sqlx::query("UPDATE playbook_authoring_runs SET active=FALSE WHERE source_id=$1 AND active")
        .bind(source)
        .execute(&mut *tx)
        .await?;
    let activated = sqlx::query(
        "UPDATE playbook_authoring_runs SET active=TRUE,deployed=TRUE,activated_at_ms=$2
         WHERE id=$1 AND status='saved'",
    )
    .bind(target)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    if activated.rows_affected() != 1 {
        // Dropping the transaction leaves what was active as it was.
        return Err(Error::Conflict(
            "The earlier playbook is no longer kept; nothing was changed.".into(),
        ));
    }
    sqlx::query(
        "UPDATE playbook_authoring_runs SET status='superseded',finished_at_ms=$2
         WHERE source_id=$1 AND status='running'",
    )
    .bind(source)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    if !children.is_empty() {
        family::publish(s, &mut *tx, &record, target, artifact, children).await?;
    }
    #[cfg(feature = "scoped_playbooks")]
    if let Some((by, _)) = &restore_description {
        sqlx::query(
        "UPDATE playbook_sources s SET description_markdown=COALESCE(r.markdown,r.description,''),
         revision=s.revision+1,updated_at_ms=$3 FROM playbook_authoring_runs r
         WHERE s.id=$1 AND r.id=$2",
    )
    .bind(source)
    .bind(target)
    .bind(now)
    .execute(&mut *tx)
    .await?;
        crate::library::supervision::edited(&mut tx, source, by, now).await?;
    }
    tx.commit().await?;
    Ok(())
}

#[cfg(feature = "scoped_playbooks")]
async fn finish_switch(
    finish: impl Future<Output = Result<()>> + Send + 'static,
    limit: Duration,
) -> Result<()> {
    let unknown =
        || Error::Host("Playbook switch interrupted. Check the active run before retrying.".into());
    tokio::spawn(async move {
        let result = tokio::time::timeout(limit, finish)
            .await
            .unwrap_or_else(|_| Err(unknown()));
        if let Err(ref error) = result {
            tracing::warn!(%error, "playbook switch did not finish");
        }
        result
    })
    .await
    .map_err(|_| unknown())?
}

#[cfg(all(test, feature = "scoped_playbooks"))]
#[tokio::test]
async fn stalled_switch_stops_at_its_own_deadline() {
    let gate = tokio::sync::Mutex::new(());
    let gate = std::sync::Arc::new(gate);
    let guard = gate.clone().lock_owned().await;
    let stalled = async move {
        let _guard = guard;
        std::future::pending().await
    };
    let result = finish_switch(stalled, Duration::ZERO).await;
    assert!(matches!(result, Err(Error::Host(_))));
    assert!(gate.try_lock().is_ok());
}

/// Deletes a registered source: its grant is revoked, so its playbook can do
/// nothing more, its runs stop and nothing of it stays active. The run
/// history is kept. The built-in source is refused.
pub async fn remove<S: Server>(s: &S, source: &str) -> Result<()> {
    let pool: &PgPool = s.as_ref();
    let (_gate, mut tx) = crate::calls::lock(pool).await?;
    store::require_parent(&mut *tx, source).await?;
    let record = (store::get(pool, source).await?).ok_or_else(|| not_found(source))?;
    if record.kind != SourceKind::Registered {
        return Err(Error::Conflict(format!(
            "{source} is a built-in source and cannot be deleted"
        )));
    }
    let mut bindings = family::bindings(&mut *tx, source).await?;
    store::remove(&mut tx, source).await?;
    if !bindings.is_empty() {
        bindings.push(record.binding);
        s.publish_family(source, &[], &bindings).await?;
    }
    s.revoke_grant(source).await?;
    tx.commit().await?;
    Ok(())
}

/// Installs and activates every active run's artifact again, as the server
/// does at start: an engine that lost one, or a stop between recording a
/// save and activating it, is repaired. Returns how many are active.
pub async fn reinstall_active<S: Server>(s: &S) -> Result<usize> {
    let pool: &PgPool = s.as_ref();
    let (_gate, tx) = crate::calls::lock(pool).await?;
    type Row = (i64, String, String, sqlx::types::Json<Value>);
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT r.id,r.source_id,s.binding,r.artifact FROM playbook_authoring_runs r
         JOIN playbook_sources s ON s.id=r.source_id
         WHERE r.status='saved' AND r.active AND s.deleted_at_ms IS NULL
           AND s.parent_source_id IS NULL ORDER BY r.id",
    )
    .fetch_all(pool)
    .await?;
    // One source that cannot be put back does not keep the others out.
    let mut first = Ok(rows.len());
    for (run, source, binding, artifact) in &rows {
        if let Err(e) = reinstall_set(s, *run, source, binding, &artifact.0).await {
            tracing::warn!(%source, error = %e, "active playbook not reinstalled");
            first = first.and(Err(e));
        }
    }
    tx.commit().await?;
    first
}

async fn reinstall_set(
    s: &impl Server,
    run: i64,
    source: &str,
    binding: &str,
    artifact: &Value,
) -> Result<()> {
    let children = family::bindings(s.as_ref(), source).await?;
    if children.is_empty() {
        return reinstall(s, source, binding, artifact).await;
    }
    let record = store::get(s.as_ref(), source)
        .await?
        .ok_or_else(|| not_found(source))?;
    if !cfg!(feature = "scoped_playbooks") {
        s.ensure_grant(source, &record.capabilities).await?;
    }
    let artifact = serde_json::from_value(artifact.clone()).map_err(|_| Error::Corrupt)?;
    family::publish(s, s.as_ref(), &record, run, artifact, children).await
}

async fn reinstall<S: Server>(s: &S, source: &str, binding: &str, artifact: &Value) -> Result<()> {
    let artifact: Artifact =
        serde_json::from_value(artifact.clone()).map_err(|_| Error::Corrupt)?;
    let record = (store::get(s.as_ref(), source).await?).ok_or_else(|| not_found(source))?;
    if !cfg!(feature = "scoped_playbooks") {
        s.ensure_grant(source, &record.capabilities).await?;
    }
    s.install(&artifact).await?;
    s.activate(source, binding, &artifact.digest).await
}

/// One pass over the unfinished runs: a run without its internal task gets
/// it submitted, and a run whose task has ended has the result recorded.
/// Returns how many runs it looked at.
pub async fn tick<S: Server>(s: &S) -> Result<usize> {
    let pool: &PgPool = s.as_ref();
    let mut runs = stranded(pool, now_ms()).await?;
    runs.extend(in_flight(pool).await?);
    for run in &runs {
        let task = match run.internal_task_id {
            Some(task) => internal::get(pool, task).await.map_err(internal_error)?,
            None => None,
        };
        let stepped = advance(s, run, task).await;
        if let Err(e) = stepped {
            tracing::warn!(source = %run.source_id, run = run.id, error = %e, "authoring run not advanced");
        }
    }
    #[cfg(feature = "scoped_playbooks")]
    crate::library::supervision::deliver(s).await?;
    deploy_pending(s).await?;
    Ok(runs.len())
}

async fn advance<S: Server>(s: &S, run: &Run, task: Option<internal::Row>) -> Result<()> {
    match (run.internal_task_id, task) {
        (Some(id), Some(row)) => match row.outcome() {
            Some(outcome) => completed(s, id, &outcome).await,
            None => Ok(()),
        },
        _ => submit_run(s, run.id).await,
    }
}

/// Activates every active run the engine has not acknowledged yet: a save
/// whose activation failed is tried again on every pass.
async fn deploy_pending<S: Server>(s: &S) -> Result<()> {
    let pool: &PgPool = s.as_ref();
    let runs: Vec<(i64, String)> = sqlx::query_as(
        "SELECT id,source_id FROM playbook_authoring_runs
         WHERE status='saved' AND active AND NOT deployed ORDER BY id",
    )
    .fetch_all(pool)
    .await?;
    for (run, source) in &runs {
        if let Err(e) = deploy(s, *run).await {
            tracing::warn!(%source, error = %e, "active playbook not activated yet");
        }
    }
    Ok(())
}

/// Activates run `id`'s artifact in the engine and marks it deployed, if it
/// is still its source's active run. All of it happens under the source's
/// lock, as a rollback does, so the engine is never left on an artifact the
/// tables no longer call active. Returns whether it deployed anything.
pub async fn deploy<S: Server>(s: &S, id: i64) -> Result<bool> {
    let pool: &PgPool = s.as_ref();
    let mut tx = pool.begin().await?;
    let source: Option<String> = sqlx::query_scalar(
        "SELECT s.id FROM playbook_sources s JOIN playbook_authoring_runs r ON r.source_id=s.id
         WHERE r.id=$1 FOR UPDATE OF s",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(source) = source else {
        return Ok(false);
    };
    // Read again under the lock: a rollback may have made another run active.
    type Row = (String, sqlx::types::Json<Value>);
    let row: Option<Row> = sqlx::query_as(
        "SELECT s.binding,r.artifact FROM playbook_authoring_runs r
         JOIN playbook_sources s ON s.id=r.source_id
         WHERE r.id=$1 AND r.status='saved' AND r.active AND NOT r.deployed
           AND s.deleted_at_ms IS NULL",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((binding, artifact)) = row else {
        return Ok(false);
    };
    reinstall(s, &source, &binding, &artifact.0).await?;
    sqlx::query("UPDATE playbook_authoring_runs SET deployed=TRUE WHERE id=$1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(true)
}

/// [`author`], unless the newest run of the source was already for the
/// document, facts and record as they are now, however it ended. For the
/// server's own reconciliation (the engine opened, a slow periodic pass): a
/// save whose authoring was missed is authored, and a question or a refusal
/// is not asked again until something changes.
pub async fn author_missed<S: Server>(s: &S, source: &str) -> Result<Option<i64>> {
    if cfg!(feature = "scoped_playbooks") {
        return Ok(None);
    }
    let pool: &PgPool = s.as_ref();
    let now = Now::read(s, source).await?;
    let newest: Option<(String, String, String)> = sqlx::query_as(
        "SELECT source_digest,facts_digest,record_digest FROM playbook_authoring_runs
         WHERE source_id=$1 ORDER BY id DESC LIMIT 1",
    )
    .bind(source)
    .fetch_optional(pool)
    .await?;
    let same = newest.is_some_and(|(document, facts, record)| {
        document == source_digest(&now.markdown)
            && facts == facts_digest(&now.facts)
            && record
                == crate::owner_tests::record_digest(
                    &now.record,
                    &now.owner_tests,
                    now.owner_tests_revision,
                )
    });
    match same {
        true => Ok(None),
        false => author(s, source).await,
    }
}

pub fn internal_error(e: aq_internal_work::Error) -> Error {
    match e {
        aq_internal_work::Error::Invalid(m) => Error::Invalid(m),
        aq_internal_work::Error::Conflict(m) => Error::Conflict(m),
        aq_internal_work::Error::NotFound(m) => Error::NotFound(m),
        aq_internal_work::Error::Database(e) => Error::Database(e),
        aq_internal_work::Error::Corrupt => Error::Corrupt,
    }
}

/// Runs [`tick`] every [`config::POLL_MS`](crate::config::POLL_MS) until `stop`, after putting the active
/// playbooks back in the engine ([`reinstall_active`], tried until it
/// succeeds once: the engine may open after the server does).
pub async fn serve<S: Server>(s: S, mut stop: tokio::sync::watch::Receiver<bool>) {
    let poll = Duration::from_millis(crate::config::POLL_MS);
    let mut reinstalled = false;
    for pass in 0_u64.. {
        // Every 15th pass until it has succeeded once.
        if !reinstalled && pass % 15 == 0 {
            reinstalled = reinstall_active(&s).await.is_ok();
        }
        if let Err(e) = tick(&s).await {
            tracing::warn!(error = %e, "authoring runs not advanced");
        }
        // The delivery document is Settings' too: a missed save is caught up
        // on a slower pass (spec 0016 §8).
        if pass % 30 == 0
            && let Some(record) = s.delivery()
        {
            crate::catch_up(&s, &record).await;
        }
        tokio::select! {
            _ = stop.wait_for(|stop| *stop) => return,
            () = tokio::time::sleep(poll) => {}
        }
    }
}

#[cfg(feature = "scoped_playbooks")]
pub async fn restore_compile<S: Server>(s: &S, source: &str, selected: i64) -> Result<()> {
    restore_by(
        s,
        source,
        selected,
        json!({"kind":"agent","name":"AQ"}),
        None,
    )
    .await
}

#[cfg(feature = "scoped_playbooks")]
pub(crate) async fn restore_by<S: Server>(
    s: &S,
    source: &str,
    selected: i64,
    by: Value,
    guard: Option<Admission>,
) -> Result<()> {
    switch(s, source, Selection::Compile(selected, by, guard)).await
}

#[cfg(feature = "scoped_playbooks")]
pub async fn answer_compile<S: Server>(s: &S, source: &str, id: i64, intended: bool) -> Result<()> {
    let pool: &PgPool = s.as_ref();
    let mut tx = pool.begin().await?;
    let row: Option<(i64, String, String, String, Option<Value>)> = sqlx::query_as(
        "SELECT r.source_revision,r.source_digest,r.facts_digest,r.record_digest,r.pending_claim
         FROM playbook_authoring_runs r JOIN playbook_sources s ON s.id=r.source_id
         WHERE r.source_id=$1 AND r.id=$2 AND r.status='question' AND s.deleted_at_ms IS NULL
         AND s.revision=r.source_revision
         AND NOT EXISTS(SELECT 1 FROM playbook_authoring_runs newer WHERE newer.source_id=$1 AND newer.id>r.id)
         FOR UPDATE OF s,r",
    ).bind(source).bind(id).fetch_optional(&mut *tx).await?;
    let (revision, digest, facts, record, claim) = row.ok_or_else(|| Error::Conflict("This compile is no longer awaiting an answer; edit the description for a clarification".into()))?;
    let claim = claim.ok_or_else(|| {
        Error::Conflict(
            "This compile needs a description edit to answer the agent's question".into(),
        )
    })?;
    sqlx::query("UPDATE playbook_authoring_runs SET status=$2,comparison_intended=$3 WHERE id=$1")
        .bind(id)
        .bind(if intended { "running" } else { "refused" })
        .bind(intended)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    if intended {
        let run = Run {
            id,
            source_id: source.into(),
            source_revision: u64::try_from(revision).map_err(|_| Error::Corrupt)?,
            source_digest: digest,
            facts_digest: facts,
            record_digest: record,
            internal_task_id: None,
            created_at_ms: s.now_ms(),
        };
        let now = Now::read(s, source).await?;
        if !now.document_is(&run) {
            return Err(Error::Conflict("The description changed".into()));
        }
        let claim = serde_json::from_value(claim).map_err(|_| Error::Corrupt)?;
        saving::saved(s, &run, now, claim).await?;
    }
    Ok(())
}

#[cfg(feature = "scoped_playbooks")]
pub(crate) async fn remove_unassigned<S: Server>(
    s: &S,
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    source: &str,
) -> Result<()> {
    let record = store::get(s.as_ref(), source)
        .await?
        .ok_or_else(|| not_found(source))?;
    let mut bindings = family::bindings(&mut **tx, source).await?;
    store::remove(tx, source).await?;
    if !bindings.is_empty() {
        bindings.push(record.binding);
        s.publish_family(source, &[], &bindings).await?;
    }
    s.revoke_grant(source).await
}
