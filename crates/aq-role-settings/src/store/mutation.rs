use super::*;
/// The most bytes of the supervisor document. The supervisor host installs
/// each turn, with this text in it, as a file of at most 64 KiB.
const SUPERVISOR_DOCUMENT_BYTES: usize = 16_384;
/// Apply one change (see the crate documentation). `Error::Problems` when the
/// resulting set is not valid, `Error::Conflict` when `expected_revision` is
/// stale or the operation id was used for another request.
pub async fn apply(
    pool: &PgPool,
    actor: Uuid,
    mutation: &Mutation,
    now_ms: i64,
) -> Result<Receipt> {
    apply_referenced(Writer::new(pool, actor, now_ms), mutation, None).await
}
/// [`apply`], with the references from outside this store that a delete must
/// respect. They are read in the change's transaction, after its lock, so a
/// reference saved under [`check_binding`] is always seen.
pub async fn apply_referenced(
    writer: Writer<'_>,
    mutation: &Mutation,
    references: Option<References>,
) -> Result<Receipt> {
    let operation = Operation::new(writer, mutation, None)?;
    let mut tx = writer.pool.begin().await?;
    let receipt = apply_in(&mut tx, &operation, references).await?;
    tx.commit().await?;
    Ok(receipt)
}

/// Save the document and its pre-checked delivery family in one transaction.
pub async fn save_delivery_document_in(
    conn: &mut PgConnection,
    edit: Edit<'_>,
    markdown: &str,
) -> Result<Receipt> {
    let mutation = Mutation {
        change: Change::DeliveryDocument(markdown.into()),
        expected_revision: edit.expected_revision,
        operation_id: edit.operation_id,
    };
    let operation = Operation::new(edit.writer, &mutation, None)?;
    apply_in(conn, &operation, None).await
}

async fn apply_in(
    conn: &mut PgConnection,
    operation: &Operation<'_>,
    references: Option<References>,
) -> Result<Receipt> {
    let state = read_settings(conn, Lock::Update).await?;
    let applied = apply_locked(conn, state, operation, references)
        .await
        .map_err(|error| error.legacy(operation.mutation.expected_revision))?;
    Ok(applied.receipt)
}

/// Used by the settings backend after taking the same lock as legacy calls.
pub(super) async fn apply_locked(
    conn: &mut PgConnection,
    state: Settings,
    operation: &Operation<'_>,
    references: Option<References>,
) -> std::result::Result<Applied, ApplyError> {
    if let Some(receipt) = operation.replay(conn).await? {
        return Ok(Applied {
            receipt,
            replayed: true,
            changed: false,
        });
    }
    let mutation = operation.mutation;
    // A supervisor may not change an owner-write field: compare the unit's
    // value before and after the change, under the same lock.
    let guarded = match (
        operation.writer.supervisor,
        values::guarded(&mutation.change),
    ) {
        (true, Some(group)) => Some((group, values::read_group(conn, &state, group).await?.0)),
        _ => None,
    };
    let mut change = Candidate {
        version: Version {
            revision: state.revision + 1,
            now_ms: operation.writer.now_ms,
        },
        documents: documents(conn, None).await?,
        state,
        problems: Vec::new(),
    };
    let changed = match &mutation.change {
        Change::Save { kind, id, markdown } => change
            .position(*kind, id)
            .is_none_or(|at| change.documents[at].markdown != *markdown),
        Change::Delete { kind, id }
            if operation.settings
                && change.position(*kind, id).is_none()
                && mutation.expected_revision != 0 =>
        {
            return Err(ApplyError::Stale(0));
        }
        _ => true,
    };
    let current = change.stage(&mutation.change, conn).await?;
    if current != mutation.expected_revision {
        return Err(ApplyError::Stale(current));
    }
    if let Some((group, before)) = guarded {
        let after = values::value_after(&mutation.change, &change.state)?;
        if let Some(field) = values::owner_write_change(group, &before, &after) {
            return Err(ApplyError::Forbidden(field));
        }
    }
    change
        .check_references(&mutation.change, references, conn)
        .await?;
    let snapshot = change.snapshot(&mutation.change)?;
    persist(conn, &mutation.change, &change).await?;
    let receipt = change.activate(conn, &mutation.change, snapshot).await?;
    operation
        .record(conn, &receipt, change.state.limits.operations_kept)
        .await?;
    Ok(Applied {
        receipt,
        replayed: false,
        changed,
    })
}

pub(super) struct Applied {
    pub receipt: Receipt,
    pub replayed: bool,
    pub changed: bool,
}

pub(super) enum ApplyError {
    Store(Error),
    Stale(i64),
    OperationConflict,
    /// A supervisor's change to this owner-write key.
    Forbidden(String),
}

impl From<Error> for ApplyError {
    fn from(error: Error) -> Self {
        Self::Store(error)
    }
}

impl ApplyError {
    fn legacy(self, expected: i64) -> Error {
        match self {
            Self::Store(error) => error,
            Self::Stale(current) => conflict(&format!(
                "This changed since it was read; reload before saving. Its current revision is {current}, not the expected_revision {expected}"
            )),
            Self::OperationConflict => conflict("Operation ID already used for another request"),
            Self::Forbidden(key) => Error::Forbidden(key),
        }
    }
}

pub(super) struct Operation<'a> {
    writer: Writer<'a>,
    mutation: &'a Mutation,
    digest: String,
    settings: bool,
}
impl<'a> Operation<'a> {
    pub(super) fn new(
        writer: Writer<'a>,
        mutation: &'a Mutation,
        settings_digest: Option<String>,
    ) -> Result<Self> {
        if mutation.operation_id.is_nil() {
            return Err(invalid("Enter a valid operation ID"));
        }
        if mutation.expected_revision < 0 {
            return Err(invalid("Invalid revision"));
        }
        let settings = settings_digest.is_some();
        let request_digest = if let Some(digest) = settings_digest {
            format!("settings:{digest}")
        } else {
            aq_profiles::digest(&serde_json::json!({
                "change": mutation.change,
                "expected_revision": mutation.expected_revision,
            }))
            .map_err(|_| Error::Internal)?
        };
        Ok(Self {
            writer,
            mutation,
            digest: request_digest,
            settings,
        })
    }
    async fn replay(
        &self,
        conn: &mut PgConnection,
    ) -> std::result::Result<Option<Receipt>, ApplyError> {
        let replayed = sqlx::query(
        "SELECT actor_id,request_digest,receipt FROM role_settings_operations WHERE operation_id=$1",
    )
    .bind(self.mutation.operation_id)
    .fetch_optional(conn)
    .await.map_err(Error::from)?;
        if let Some(row) = replayed {
            if (!self.settings && row.get::<Uuid, _>("actor_id") != self.writer.actor)
                || row.get::<String, _>("request_digest") != self.digest
            {
                return Err(ApplyError::OperationConflict);
            }
            return serde_json::from_value(row.get("receipt"))
                .map(Some)
                .map_err(|_| Error::Internal.into());
        }
        Ok(None)
    }
    async fn record(&self, conn: &mut PgConnection, receipt: &Receipt, kept: u32) -> Result<()> {
        sqlx::query(
        "INSERT INTO role_settings_operations(operation_id,actor_id,request_digest,receipt,revision,created_at_ms) VALUES($1,$2,$3,$4,$5,$6)",
    )
    .bind(self.mutation.operation_id)
    .bind(self.writer.actor)
    .bind(&self.digest)
    .bind(serde_json::to_value(receipt).map_err(|_| Error::Internal)?)
    .bind(receipt.revision)
    .bind(self.writer.now_ms)
    .execute(&mut *conn)
    .await?;
        // Receipts are a rolling set too: a repeat is recognised while its id is
        // among the most recent `operations_kept`; later it is a new request.
        sqlx::query(
            "DELETE FROM role_settings_operations WHERE operation_id NOT IN
         (SELECT operation_id FROM role_settings_operations ORDER BY revision DESC LIMIT $1)",
        )
        .bind(i64::from(kept))
        .execute(&mut *conn)
        .await?;
        Ok(())
    }
}

struct Candidate {
    state: Settings,
    documents: Vec<Document>,
    problems: Vec<Problem>,
    version: Version,
}
impl Candidate {
    async fn stage(&mut self, change: &Change, conn: &mut PgConnection) -> Result<i64> {
        Ok(match change {
            Change::Save { kind, id, markdown } => self.save(*kind, id, markdown),
            Change::Delete { kind, id } => self.delete(*kind, id)?,
            Change::SelectionDefaults(defaults) => {
                self.state.selection_defaults = defaults.clone();
                self.state.selection_defaults_revision
            }
            Change::Limits(limits) => {
                self.state.limits = *limits;
                self.state.limits_revision
            }
            Change::RoutingDocument(_) => self.state.routing_revision,
            Change::ObservationLimits(_) => observation_limits(conn).await?.1,
            Change::NodeLimits(_) => node_limits(conn).await?.1,
            Change::AuthoringLimits(_) => authoring_limits(conn).await?.1,
            Change::SourceRetentionLimits(_) => source_retention_limits(conn).await?.1,
            Change::SupervisorDocument(_) => supervisor_document(conn).await?.1,
            Change::DeliveryDocument(_) => self.state.delivery_revision,
            Change::DeliveryLimits(limits) => {
                self.state.delivery_limits = limits.resolve(self.state.delivery_limits);
                self.state.delivery_limits_revision
            }

            Change::SupervisorLimits(limits) => {
                self.state.supervisor_limits = limits
                    .resolve(self.state.supervisor_limits.clone())
                    .map_err(|_| Error::Internal)?;
                self.state.supervisor_limits_revision
            }

            Change::GlobalSupervisorDocument(_) => self.state.global_supervisor_revision,
            #[cfg(feature = "project_environments")]
            Change::EnvironmentLimits(_) => environment_limits_on(conn).await?.1,
        })
    }
    fn position(&self, kind: Kind, id: &str) -> Option<usize> {
        self.documents
            .iter()
            .position(|document| document.kind == kind && document.id == id)
    }
    fn save(&mut self, kind: Kind, id: &str, markdown: &str) -> i64 {
        if let Some(stated) = stated_id(kind, markdown).filter(|stated| stated != id) {
            self.problems.push(Problem {
                reason: None,
                document: format!("{} document `{id}`", kind.label()),
                field: "id".into(),
                message: format!("is `{stated}`; a document saved as `{id}` must have that id"),
            });
        }
        let document = Document {
            kind,
            id: id.into(),
            markdown: markdown.into(),
            revision: self.version.revision,
            updated_at_ms: self.version.now_ms,
        };
        match self.position(kind, id) {
            Some(at) => std::mem::replace(&mut self.documents[at], document).revision,
            None => {
                self.documents.push(document);
                0
            }
        }
    }
    fn delete(&mut self, kind: Kind, id: &str) -> Result<i64> {
        let at = self
            .position(kind, id)
            .ok_or_else(|| Error::NotFound(format!("No {} `{id}` exists", kind.label())))?;
        Ok(self.documents.remove(at).revision)
    }
    async fn check_references(
        &mut self,
        change: &Change,
        references: Option<References>,
        conn: &mut PgConnection,
    ) -> Result<()> {
        if let (Change::Delete { kind, id }, Some(read)) = (change, references) {
            for reference in read(conn).await? {
                if reference.kind == *kind && reference.id == *id {
                    self.problems.push(Problem {
                        reason: None,
                        document: format!("{} `{id}`", kind.label()),
                        field: String::new(),
                        message: format!("is {}", reference.by),
                    });
                }
            }
        }
        Ok(())
    }
    fn snapshot(&mut self, change: &Change) -> Result<Option<Snapshot>> {
        if let Change::Limits(limits) = change {
            if !(1..=crate::MAX_PROFILED_PROJECTS).contains(&limits.profiled_projects) {
                return Err(invalid(&format!(
                    "profiled_projects must be between 1 and {}",
                    crate::MAX_PROFILED_PROJECTS
                )));
            }
            limits
                .graph
                .validate()
                .map_err(|message| invalid(&message))?;
            limits
                .driver
                .validate()
                .map_err(|message| invalid(&message))?;
            limits
                .startup
                .validate()
                .map_err(|message| invalid(&message))?;
        }
        match change {
            Change::RoutingDocument(markdown) => self.validate_markdown("routing", markdown)?,
            Change::ObservationLimits(limits) => {
                limits.validate().map_err(|message| invalid(&message))?
            }
            Change::NodeLimits(limits) => limits.validate().map_err(|message| invalid(&message))?,
            Change::AuthoringLimits(limits) => {
                limits.validate().map_err(|message| invalid(&message))?
            }
            Change::SourceRetentionLimits(limits) => {
                limits.validate().map_err(|message| invalid(&message))?
            }
            Change::SupervisorDocument(markdown) => {
                self.validate_markdown("supervisor", markdown)?;
                // It goes into every installed supervisor turn, which is bounded.
                if markdown.len() > SUPERVISOR_DOCUMENT_BYTES {
                    return Err(invalid(&format!(
                        "The supervisor document is {} bytes, over the limit of {SUPERVISOR_DOCUMENT_BYTES} bytes",
                        markdown.len()
                    )));
                }
            }
            Change::DeliveryDocument(markdown) => self.validate_markdown("delivery", markdown)?,
            Change::DeliveryLimits(_) => self
                .state
                .delivery_limits
                .validate()
                .map_err(|message| invalid(&message))?,

            Change::SupervisorLimits(_) => self
                .state
                .supervisor_limits
                .validate()
                .map_err(|message| invalid(&message))?,

            Change::GlobalSupervisorDocument(markdown) => {
                self.validate_markdown("global supervisor", markdown)?
            }
            // The environment limits, too, compile and activate nothing.
            #[cfg(feature = "project_environments")]
            Change::EnvironmentLimits(limits) => {
                limits.validate().map_err(|message| invalid(&message))?
            }
            _ => {
                let mut problems = std::mem::take(&mut self.problems);
                match compile(
                    &self.documents,
                    &self.state.selection_defaults,
                    &self.state.limits,
                ) {
                    Ok(snapshot) if problems.is_empty() => return Ok(Some(snapshot)),
                    Err(more) => problems.extend(more),
                    Ok(_) => (),
                }
                return Err(Error::Problems(problems));
            }
        }
        Ok(None)
    }
    fn validate_markdown(&self, kind: &str, markdown: &str) -> Result<()> {
        let limit = self.state.limits.documents.max_document_bytes;
        if markdown.len() > limit {
            return Err(invalid(&format!(
                "The {kind} document is {} bytes, over the limit of {limit} bytes",
                markdown.len()
            )));
        }
        Ok(())
    }
    /// What `change` stores for its group, tagged with the group; `None` for a
    /// document change, which is identified by the active snapshot.
    fn stored_value(&self, change: &Change) -> Result<Option<serde_json::Value>> {
        fn tagged<T: serde::Serialize>(
            group: &str,
            value: &T,
        ) -> Result<Option<serde_json::Value>> {
            serde_json::to_value(value)
                .map(|value| Some(serde_json::json!({"group": group, "value": value})))
                .map_err(|_| Error::Internal)
        }
        match change {
            Change::Save { .. } | Change::Delete { .. } => Ok(None),
            Change::SelectionDefaults(value) => tagged("selection_defaults", value),
            Change::Limits(value) => tagged("limits", value),
            Change::RoutingDocument(value) => tagged("routing_document", value),
            Change::ObservationLimits(value) => tagged("observation_limits", value),
            Change::NodeLimits(value) => tagged("node_limits", value),
            Change::AuthoringLimits(value) => tagged("authoring_limits", value),
            Change::SourceRetentionLimits(value) => tagged("source_retention_limits", value),
            Change::SupervisorDocument(value) => tagged("supervisor_document", value),
            Change::DeliveryDocument(value) => tagged("delivery_document", value),
            Change::DeliveryLimits(_) => tagged("delivery_limits", &self.state.delivery_limits),
            Change::SupervisorLimits(_) => {
                tagged("supervisor_limits", &self.state.supervisor_limits)
            }
            Change::GlobalSupervisorDocument(value) => tagged("global_supervisor_document", value),
            #[cfg(feature = "project_environments")]
            Change::EnvironmentLimits(value) => tagged("environment_limits", value),
        }
    }
    async fn activate(
        &self,
        conn: &mut PgConnection,
        change: &Change,
        snapshot: Option<Snapshot>,
    ) -> Result<Receipt> {
        let digest = match snapshot {
            Some(snapshot) => {
                activate(conn, &snapshot, self.version, &self.state.limits).await?;
                snapshot.digest().to_owned()
            }
            None => self.state.active_digest.clone().unwrap_or_default(),
        };
        // A setting that is not a document identifies its stored value, not the
        // snapshot that happens to be active.
        let digest = match self.stored_value(change)? {
            Some(stored) => aq_profiles::digest(&stored).map_err(|_| Error::Internal)?,
            None => digest,
        };
        Ok(Receipt {
            revision: self.version.revision,
            digest,
        })
    }
}
async fn persist(conn: &mut PgConnection, change: &Change, candidate: &Candidate) -> Result<()> {
    let Version { revision, now_ms } = candidate.version;
    match change {
        Change::Save { kind, id, markdown } => {
            sqlx::query(
                "INSERT INTO role_documents(kind,id,markdown,revision,updated_at_ms) VALUES($1,$2,$3,$4,$5)
                 ON CONFLICT(kind,id) DO UPDATE SET markdown=EXCLUDED.markdown,revision=EXCLUDED.revision,updated_at_ms=EXCLUDED.updated_at_ms",
            )
            .bind(kind_name(*kind))
            .bind(id)
            .bind(markdown)
            .bind(revision)
            .bind(now_ms)
            .execute(&mut *conn)
            .await?;
        }
        Change::Delete { kind, id } => {
            sqlx::query("DELETE FROM role_documents WHERE kind=$1 AND id=$2")
                .bind(kind_name(*kind))
                .bind(id)
                .execute(&mut *conn)
                .await?;
        }
        Change::SelectionDefaults(defaults) => update_json(conn, "UPDATE role_settings SET selection_defaults=$2,selection_defaults_revision=$1 WHERE singleton",revision,defaults).await?,
        Change::Limits(limits) => update_json(conn, "UPDATE role_settings SET limits=$2,limits_revision=$1 WHERE singleton",revision,limits).await?,
        Change::RoutingDocument(markdown) => update_markdown(conn, "UPDATE role_settings SET revision=$1,routing_markdown=$2,routing_revision=$1 WHERE singleton", revision,markdown).await?,
        Change::ObservationLimits(limits) => update_json(conn, "UPDATE role_settings SET revision=$1,observation_limits=$2,observation_limits_revision=$1 WHERE singleton",revision,limits).await?,
        Change::NodeLimits(limits) => update_json(conn, "UPDATE role_settings SET revision=$1,node_limits=$2,node_limits_revision=$1 WHERE singleton",revision,limits).await?,
        Change::AuthoringLimits(limits) => update_json(conn, "UPDATE role_settings SET revision=$1,authoring_limits=$2,authoring_limits_revision=$1 WHERE singleton",revision,limits).await?,
        Change::SourceRetentionLimits(limits) => update_json(conn, "UPDATE role_settings SET revision=$1,source_retention_limits=$2,source_retention_limits_revision=$1 WHERE singleton",revision,limits).await?,
        Change::SupervisorDocument(markdown) => update_markdown(conn, "UPDATE role_settings SET revision=$1,supervisor_markdown=$2,supervisor_revision=$1 WHERE singleton", revision,markdown).await?,
        Change::DeliveryDocument(markdown) => update_markdown(conn, "UPDATE role_settings SET revision=$1,delivery_markdown=$2,delivery_revision=$1 WHERE singleton", revision,markdown).await?,
        Change::DeliveryLimits(_) => update_json(conn, "UPDATE role_settings SET revision=$1,delivery_limits=$2,delivery_limits_revision=$1 WHERE singleton",revision,&candidate.state.delivery_limits).await?,

        Change::SupervisorLimits(_) => update_json(conn, "UPDATE role_settings SET revision=$1,supervisor=$2,supervisor_limits_revision=$1 WHERE singleton",revision,&candidate.state.supervisor_limits).await?,

        Change::GlobalSupervisorDocument(markdown) => update_markdown(conn, "UPDATE role_settings SET revision=$1,global_supervisor_markdown=$2,global_supervisor_revision=$1 WHERE singleton", revision,markdown).await?,
        #[cfg(feature = "project_environments")]
        Change::EnvironmentLimits(limits) => update_json(conn, "UPDATE role_settings SET revision=$1,environment_limits=$2,environment_limits_revision=$1 WHERE singleton",revision,limits).await?,
    }
    Ok(())
}
async fn update_json(
    conn: &mut PgConnection,
    sql: &'static str,
    revision: i64,
    value: &impl serde::Serialize,
) -> Result<()> {
    let value = serde_json::to_value(value).map_err(|_| Error::Internal)?;
    sqlx::query(sql)
        .bind(revision)
        .bind(value)
        .execute(conn)
        .await?;
    Ok(())
}
async fn update_markdown(
    conn: &mut PgConnection,
    sql: &'static str,
    revision: i64,
    markdown: &str,
) -> Result<()> {
    sqlx::query(sql)
        .bind(revision)
        .bind(markdown)
        .execute(conn)
        .await?;
    Ok(())
}
