//! The settings command backend for the three role-store document collections.
use super::{
    mutation::{self, ApplyError, Operation},
    *,
};
use aq_settings::{Backend, Class, Member, Pattern, Read, Unit, WriteRequest, journal};
use async_trait::async_trait;
use serde_json::Value;
use std::result::Result;

const PATTERNS: &[(Kind, Pattern)] = &[
    (
        Kind::Intelligence,
        pattern(
            "global.intelligence.profiles",
            "Intelligence level: candidates and selection overrides",
            Some("intelligence.list"),
        ),
    ),
    (
        Kind::Role,
        pattern("global.roles", "Role: agent instructions and grants", None),
    ),
    (
        Kind::Execution,
        pattern(
            "global.execution.profiles",
            "Execution profile: harness and runtime configuration",
            None,
        ),
    ),
];

const fn pattern(
    collection: &'static str,
    summary: &'static str,
    replaces: Option<&'static str>,
) -> Pattern {
    Pattern {
        collection,
        class: Class::Global,
        value_type: "markdown_document",
        summary,
        replaces,
        grammar: "Profile Markdown grammar in crates/aq-profiles/README.md",
    }
}

fn kind(pattern: &Pattern) -> Kind {
    PATTERNS
        .iter()
        .find(|(_, p)| p.collection == pattern.collection)
        .expect("role document collection")
        .0
}

pub struct Documents<'a> {
    pool: &'a PgPool,
    references: References,
}

impl<'a> Documents<'a> {
    pub fn new(pool: &'a PgPool, references: References) -> Self {
        Self { pool, references }
    }
}

#[async_trait]
impl Backend for Documents<'_> {
    fn patterns(&self) -> &'static [Pattern] {
        const CATALOG: &[Pattern] = &[PATTERNS[0].1, PATTERNS[1].1, PATTERNS[2].1];
        CATALOG
    }

    async fn list(&self, pattern: &Pattern) -> Result<Vec<Unit>, aq_settings::Error> {
        let rows: Vec<(String, i64)> =
            sqlx::query_as("SELECT id,revision FROM role_documents WHERE kind=$1 ORDER BY id")
                .bind(kind_name(kind(pattern)))
                .fetch_all(self.pool)
                .await?;
        Ok(rows
            .into_iter()
            .map(|(id, revision)| Unit {
                id,
                revision: revision.to_string(),
            })
            .collect())
    }

    async fn read(&self, member: Member<'_>) -> Result<Option<Read>, aq_settings::Error> {
        let key = member.key;
        get(self.pool, kind(member.pattern), member.id)
            .await
            .map_err(|e| store_error(key, e))?
            .map(|document| {
                let (parsed, problem) =
                    crate::http::parsed(&document).map_err(|e| store_error(key, e))?;
                Ok(Read {
                    revision: document.revision.to_string(),
                    value: Value::String(document.markdown),
                    parsed: (!parsed.is_null()).then_some(parsed),
                    problem: problem.as_str().map(str::to_owned),
                })
            })
            .transpose()
    }

    async fn write(
        &self,
        request: WriteRequest<'_>,
    ) -> Result<aq_settings::Receipt, aq_settings::Error> {
        let key = request.member.key;
        let request_digest = journal::request_digest(&request);
        let mut tx = self.pool.begin().await?;
        let state = read_settings(&mut tx, Lock::Update)
            .await
            .map_err(|e| store_error(key, e))?;
        let kept = state.limits.settings_journal_kept;
        if let Some(receipt) =
            journal::replay(&mut tx, request.set.operation_id, &request_digest).await?
        {
            return Ok(receipt);
        }
        let kind = kind(request.member.pattern);
        let id = request.member.id.to_owned();
        let change = match &request.set.value {
            Value::String(markdown) => Change::Save {
                kind,
                id,
                markdown: markdown.clone(),
            },
            Value::Null => Change::Delete { kind, id },
            _ => {
                return Err(aq_settings::Error::invalid(
                    key,
                    "Supply Markdown or null to delete the document.",
                ));
            }
        };
        let raw_revision = &request.set.expected_revision;
        let revision = raw_revision
            .parse::<i64>()
            .ok()
            .filter(|r| *r >= 0 && r.to_string() == *raw_revision)
            .ok_or(aq_settings::Error::Request(
                "expected_revision must be a decimal revision string.",
            ))?;
        let mutation = Mutation {
            change,
            expected_revision: revision,
            operation_id: request.set.operation_id,
        };
        let writer = Writer::new(
            self.pool,
            request.actor.on_behalf_of.unwrap_or(request.actor.id),
            request.now_ms,
        );
        let operation = Operation::new(writer, &mutation, Some(request_digest.clone()))
            .map_err(|e| store_error(key, e))?;
        let applied = mutation::apply_locked(&mut tx, state, &operation, Some(self.references))
            .await
            .map_err(|error| match error {
                ApplyError::Store(error) => store_error(key, error),
                ApplyError::Stale(current) => aq_settings::Error::Stale {
                    key: key.into(),
                    unit: key.into(),
                    current_revision: current.to_string(),
                },
                ApplyError::OperationConflict => {
                    aq_settings::Error::Conflict(request.set.operation_id)
                }
            })?;
        let receipt = aq_settings::Receipt {
            key: key.into(),
            unit: key.into(),
            previous_revision: revision.to_string(),
            revision: applied.receipt.revision.to_string(),
            digest: Some(applied.receipt.digest),
            replayed: applied.replayed,
        };
        if !applied.replayed {
            let changed = if applied.changed {
                vec![key.to_owned()]
            } else {
                Vec::new()
            };
            journal::record(&mut tx, &request, &request_digest, &receipt, &changed, kept).await?;
        }
        tx.commit().await?;
        Ok(receipt)
    }
}

fn store_error(key: &str, error: Error) -> aq_settings::Error {
    match error {
        Error::Invalid(message) => aq_settings::Error::invalid(key, message),
        Error::Problems(problems) => aq_settings::Error::Invalid {
            key: key.into(),
            messages: problems.into_iter().map(|p| p.to_string()).collect(),
        },
        Error::NotFound(_) => aq_settings::Error::Unknown(key.into()),
        error => {
            tracing::error!(%error, "role document settings backend");
            aq_settings::Error::Internal
        }
    }
}
