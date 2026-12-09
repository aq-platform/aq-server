//! One native supervisor sweep. A later sweep reconciles pending GitHub receipts.
mod forge;
mod journal;

use super::{GITHUB_IDENTITY, Reply, execute_raw, scrub};
use anyhow::{Result, ensure};
use chrono::{DateTime, Utc};
use forge::{Forge, Gh, Heads, Run, RunKey};
use journal::{Audit, Journal};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use std::{
    collections::BTreeSet,
    path::Path,
    time::{Duration, Instant},
};
use uuid::Uuid;

const FORCE_AFTER: chrono::Duration = chrono::Duration::minutes(5);

pub(super) async fn run(
    args: &[String],
    token: &str,
    pool: &PgPool,
    actor: Uuid,
    project: Option<Uuid>,
) -> Reply {
    match command(args, token, pool, actor, project).await {
        Ok(results) => Reply {
            stdout: format!("{results}\n"),
            stderr: String::new(),
            code: 0,
        },
        Err(error) => Reply {
            stdout: String::new(),
            stderr: format!(
                "Queue cleanup stopped: {}\n",
                bounded(&scrub(&error.to_string(), token))
            ),
            code: 1,
        },
    }
}

async fn command(
    args: &[String],
    token: &str,
    pool: &PgPool,
    actor: Uuid,
    project: Option<Uuid>,
) -> Result<Value> {
    let repo = args.get(1).map(String::as_str).unwrap_or_default();
    let force = args.get(2).is_some_and(|flag| flag == "--force");
    ensure!(
        valid_repo(repo) && (args.len() == 2 || (args.len() == 3 && force)),
        "usage: gh queue-cleanup OWNER/REPO [--force]"
    );
    let forge = Forge {
        gh: Proxy(token),
        repo: repo.to_owned(),
    };
    scan(
        &forge,
        &Audit {
            pool,
            actor,
            project,
        },
        force,
    )
    .await
}

fn valid_repo(value: &str) -> bool {
    value.split_once('/').is_some_and(|(owner, name)| {
        !owner.is_empty()
            && owner.len() <= 100
            && !owner.starts_with('-')
            && owner
                .bytes()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == b'-')
            && !name.is_empty()
            && name.len() <= 100
            && !matches!(name, "." | "..")
            && name
                .bytes()
                .all(|ch| ch.is_ascii_alphanumeric() || b"._-".contains(&ch))
    })
}

struct Proxy<'a>(&'a str);

impl Gh for Proxy<'_> {
    // Inventories are parsed here and never shown raw, so stdout must stay
    // byte-exact JSON: only the selected token is removed (see `execute_raw`).
    async fn call(&self, args: Vec<String>) -> Result<Reply> {
        execute_raw(
            Path::new("/usr/local/libexec/gh"),
            &args,
            self.0,
            GITHUB_IDENTITY,
            Some(Duration::from_secs(15)),
        )
        .await
        .map_err(|_| anyhow::anyhow!("GitHub CLI execution failed or timed out"))
    }
}

async fn scan(forge: &Forge<impl Gh>, journal: &impl Journal, force: bool) -> Result<Value> {
    let heads = forge.heads().await?;
    let runs = forge.runs().await?;
    let pending = journal.pending(heads.repository_id).await?;
    let tracked: BTreeSet<_> = pending.iter().map(|entry| entry.id).collect();
    let mut results = Vec::new();
    for entry in pending {
        let outcome = observe(forge, journal, entry.id, &entry.run).await?;
        let can_force = force && entry.force_ready() && !outcome.terminal();
        let result = if can_force && outcome.candidate(&heads) {
            cancel(forge, journal, &heads, &outcome, entry.id, true).await?
        } else {
            let mut result = observation(entry.id, &outcome);
            result["receipts"] = entry.receipts();
            result
        };
        results.push(result);
    }
    for run in runs.iter().filter(|run| run.candidate(&heads)) {
        let id = audit_id(&run.key);
        if !tracked.contains(&id) {
            results.push(cancel(forge, journal, &heads, run, id, false).await?);
        }
    }

    Ok(json!({"repository":forge.repo, "base":heads.base,"runs":results}))
}

async fn cancel(
    forge: &Forge<impl Gh>,
    journal: &impl Journal,
    heads: &Heads,
    run: &Run,
    id: Uuid,
    force: bool,
) -> Result<Value> {
    let sha = &run.key.head_sha;
    let branch = run.key.head_branch.as_deref().expect("validated candidate");
    if heads.refs.contains_key(branch) || heads.refs.values().any(|head| head == sha) {
        return Ok(json!({"run_id":run.key.id, "state":"advertised_ref"}));
    }

    let queue = heads.queue();
    let protected = BTreeSet::from_iter(
        queue
            .values()
            .chain(heads.refs.get(&heads.base))
            .chain(heads.refs.get("main")),
    );
    for head in protected {
        if forge.reachable(sha, head).await? {
            return Ok(json!({"run_id":run.key.id, "state":"reachable", "reachable_from":head}));
        }
    }

    // GitHub cannot bind cancellation to a ref snapshot. Re-read both sources
    // and the exact run immediately before committing the intent and sending it.
    let recheck = Instant::now();
    ensure!(
        forge.heads().await? == *heads,
        "GitHub ref inventory changed before cancellation"
    );
    let fresh = forge.run(&run.key, false).await?;
    if fresh != *run {
        return Ok(
            json!({"run_id":run.key.id,"state":"run_changed","status":fresh.status,"conclusion":fresh.conclusion}),
        );
    }
    ensure!(
        recheck.elapsed() <= forge::FRESHNESS,
        "GitHub recheck expired before cancellation"
    );
    let checked_at = Utc::now();
    let evidence = json!({
        "checked_at":checked_at, "run":fresh, "absent_branch":branch,
        "default_branch":heads.base, "default_head":heads.refs[&heads.base],
        "main_head":heads.refs.get("main"), "advertised_heads":heads.refs.len(),
        "heads_sha256":format!("{:x}", Sha256::digest(serde_json::to_vec(&heads.refs)?)),
        "live_queue_refs":queue,
    });
    if !journal
        .claim(id, &forge.repo, &run.key, evidence, force)
        .await?
    {
        return Ok(json!({"run_id":run.key.id,"audit_id":id,"state":"already_recorded"}));
    }
    let receipt = if recheck.elapsed() <= forge::FRESHNESS {
        forge.cancel(run.key.id, force).await
    } else {
        Receipt::unknown("GitHub recheck expired before sending cancellation")
    };
    let stage = if force { "force" } else { "normal" };
    journal.update(id, json!({stage: receipt})).await?;
    ensure!(
        receipt.accepted(),
        "run {} cancellation was not confirmed (audit {}): {}",
        run.key.id,
        id,
        receipt.error.as_deref().unwrap_or("no GitHub acceptance")
    );

    let outcome = observe(forge, journal, id, &run.key).await?;
    let mut result = observation(id, &outcome);
    result["cancellation"] = json!({"method":stage,"receipt":receipt});
    Ok(result)
}

async fn observe(
    forge: &Forge<impl Gh>,
    journal: &impl Journal,
    id: Uuid,
    key: &RunKey,
) -> Result<Run> {
    let result = forge.run(key, true).await.and_then(|run| {
        ensure!(
            run.key == *key,
            "GitHub returned a different workflow run attempt"
        );
        Ok(run)
    });
    match result {
        Ok(run) => {
            let details = observation(id, &run);
            let patch = if run.terminal() {
                json!({"terminal":details})
            } else {
                json!({"latest":details})
            };
            journal.update(id, patch).await?;
            Ok(run)
        }
        Err(err) => {
            journal
                .update(id, json!({"observation_error":bounded(&err.to_string())}))
                .await?;
            Err(err)
        }
    }
}

fn observation(id: Uuid, run: &Run) -> Value {
    json!({
        "run_id":run.key.id, "run_attempt":run.key.run_attempt, "audit_id":id,
        "state": if run.terminal() { "completed" } else { "pending" },
        "status":run.status, "conclusion":run.conclusion,
        "updated_at":run.updated_at, "observed_at":Utc::now(),
    })
}

fn audit_id(run: &RunKey) -> Uuid {
    let mut hash = Sha256::new();
    hash.update(b"aq supervisor merge group cancellation");
    for number in [run.repository.id, run.id, run.run_attempt] {
        hash.update(number.to_be_bytes());
    }
    let digest = hash.finalize();
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&digest[..16]);
    Uuid::from_bytes(bytes)
}

fn bounded(value: &str) -> &str {
    let end = value.floor_char_boundary(value.len().min(2048));
    &value[..end]
}

#[derive(Debug, Deserialize, Serialize)]
struct Receipt {
    status: Option<u16>,
    request_id: Option<String>,
    error: Option<String>,
    recorded_at: DateTime<Utc>,
}

impl Receipt {
    fn unknown(message: &str) -> Self {
        Self {
            status: None,
            request_id: None,
            error: Some(bounded(message).into()),
            recorded_at: Utc::now(),
        }
    }

    fn accepted(&self) -> bool {
        self.status == Some(202) && self.error.is_none()
    }
}

#[cfg(test)]
mod tests;
