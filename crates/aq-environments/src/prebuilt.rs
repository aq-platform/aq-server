//! Owner admission of reviewed images through the existing version catalog.
use crate::{commands::recipe_name, store};
use aq_admission::{DOCKER_LOCAL_PROFILES, Digest, Text};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

const COMMAND: &str = "environment.admit_prebuilt";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    operation_id: Uuid,
    evidence: Text,
    pub environment: Environment,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Environment {
    pub id: String,
    version: String,
    digest: String,
    image: String,
    provides: Vec<String>,
    harnesses: Vec<Harness>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Harness {
    harness: String,
    version: Text,
}

#[derive(Debug)]
pub enum Error {
    Invalid(String),
    Conflict(&'static str),
    Database(sqlx::Error),
}

impl From<sqlx::Error> for Error {
    fn from(error: sqlx::Error) -> Self {
        Self::Database(error)
    }
}

impl Request {
    fn validate(&mut self) -> Result<(), String> {
        if self.operation_id.is_nil() || self.evidence.as_str().trim().is_empty() {
            return Err(
                "admission requires a non-nil operation_id and a review evidence reference".into(),
            );
        }
        let environment = &mut self.environment;
        if !recipe_name(&environment.id)
            || !(1..=128).contains(&environment.version.len())
            || matches!(environment.version.as_str(), "." | "..")
            || !environment
                .version
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-'))
        {
            return Err(
                "admission requires an unqualified environment ID and an explicit catalog version"
                    .into(),
            );
        }
        if !pinned_image(&environment.image, &environment.digest) {
            return Err(
                "image must be repository@sha256:<64 lowercase hex> with the supplied digest"
                    .into(),
            );
        }
        aq_project_policy::environments::check_needs(&environment.provides)
            .map_err(|error| error.replacen("needs", "provides", 1))?;
        environment.provides.sort();
        environment
            .harnesses
            .sort_by(|a, b| a.harness.cmp(&b.harness));
        if environment.harnesses.is_empty()
            || environment.harnesses.iter().any(|h| {
                h.version.as_str().trim().is_empty()
                    || !DOCKER_LOCAL_PROFILES.iter().any(|p| p.harness == h.harness)
            })
            || environment
                .harnesses
                .windows(2)
                .any(|pair| pair[0].harness == pair[1].harness)
        {
            return Err("harnesses must list distinct Docker-local harness names with their installed versions".into());
        }
        Ok(())
    }
}

fn pinned_image(image: &str, digest: &str) -> bool {
    let valid_digest = digest.strip_prefix("sha256:").is_some_and(|hex| {
        hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    });
    let Some((repository, pinned)) = image.split_once('@') else {
        return false;
    };
    let mut parts = repository.split('/');
    let first = parts.next().unwrap_or_default();
    let mut path = parts.peekable();
    // A colon is allowed in the first component for a registry port.
    let host = match first.split_once(':') {
        Some((host, port)) if path.peek().is_some() && port.parse::<u16>().is_ok_and(|p| p > 0) => {
            host
        }
        Some(_) => return false,
        None => first,
    };
    let component = |part: &str| {
        let alphanumeric = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
        part.bytes().next().is_some_and(alphanumeric)
            && part.bytes().next_back().is_some_and(alphanumeric)
            && part
                .bytes()
                .all(|b| alphanumeric(b) || matches!(b, b'.' | b'_' | b'-'))
    };
    image.len() <= 512 && valid_digest && pinned == digest && component(host) && path.all(component)
}

/// Reads the exact prebuilt version from the catalog.
pub async fn read<'e>(
    db: impl sqlx::PgExecutor<'e>,
    id: &str,
    version: &str,
) -> sqlx::Result<Option<Value>> {
    sqlx::query_scalar(
        "SELECT jsonb_build_object('id',environment_id,'version',version,'digest',template_digest,\
         'image',image,'provides',provides,'harnesses',harnesses) FROM environment_versions \
         WHERE environment_id=$1 AND version=$2 AND prebuilt",
    )
    .bind(id)
    .bind(version)
    .fetch_optional(db)
    .await
}

/// Saves the immutable version and its command audit receipt in one transaction.
pub async fn admit(
    pool: &PgPool,
    owner: Uuid,
    now_ms: i64,
    mut request: Request,
) -> Result<Value, Error> {
    request.validate().map_err(Error::Invalid)?;
    let env = request.environment;
    let evidence = request.evidence;
    let operation = request.operation_id;
    let environment = json!(env);
    let reviewed = json!({"environment": environment, "evidence": evidence});
    let request_digest = Digest::of(reviewed.to_string().as_bytes());
    let audit_id = Uuid::new_v5(&operation, COMMAND.as_bytes());

    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("{COMMAND}:{operation}"))
        .execute(&mut *tx)
        .await?;
    let prior: Option<(Uuid, String, Value)> = sqlx::query_as(
        "SELECT caller_id,target->>'request_digest',target->'receipt' FROM command_audit \
         WHERE audit_id=$1 AND command=$2 AND decision='allow'",
    )
    .bind(audit_id)
    .bind(COMMAND)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some((actor, digest, receipt)) = prior {
        return if actor == owner && digest == request_digest.as_str() {
            Ok(receipt)
        } else {
            Err(Error::Conflict(
                "operation_id belongs to a different admission request",
            ))
        };
    }

    store::lock_global_name(&mut tx, &env.id).await?;
    // Settings may select an existing digest under a new name without
    // inserting a version. Check that reservation under the same name lock.
    let configured: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM environment_settings WHERE singleton AND value #>> '{base,id}' = $1)",
    )
    .bind(&env.id)
    .fetch_one(&mut *tx)
    .await?;
    if configured {
        return Err(Error::Conflict(
            "environment ID is configured as the AQ build base",
        ));
    }
    let inserted = sqlx::query(
        "INSERT INTO environment_versions(environment_id,version,template_digest,image,provides,harnesses,prebuilt) \
         SELECT $1,$2,$3,$4,$5,$6,true WHERE NOT EXISTS (\
             SELECT 1 FROM environment_versions WHERE environment_id=$1 AND NOT prebuilt\
         ) ON CONFLICT(environment_id,version) DO NOTHING",
    )
    .bind(&env.id)
    .bind(&env.version)
    .bind(&env.digest)
    .bind(&env.image)
    .bind(&environment["provides"])
    .bind(&environment["harnesses"])
    .execute(&mut *tx)
    .await?
    .rows_affected() == 1;
    if !inserted && read(&mut *tx, &env.id, &env.version).await?.as_ref() != Some(&environment) {
        return Err(Error::Conflict(
            "environment ID or version is already admitted with different content",
        ));
    }
    let receipt = json!({
        "operation_id": operation,
        "audit_id": audit_id,
        "actor_id": owner,
        "recorded_at_ms": now_ms,
        "created": inserted,
        "environment": environment,
        "evidence": evidence,
    });
    sqlx::query(
        "INSERT INTO command_audit(audit_id,recorded_at_ms,caller_kind,caller_id,command,\
         grant_operation,target,decision,operation_id,request_id) \
         VALUES($1,$2,'owner',$3,$4,$4,$5,'allow',$6,$1)",
    )
    .bind(audit_id)
    .bind(now_ms)
    .bind(owner)
    .bind(COMMAND)
    .bind(json!({"request_digest": request_digest, "receipt": receipt}))
    .bind(operation)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(receipt)
}
