use super::{SlotWriteError, Slots, set_slots};
use aq_settings::{
    Backend, Class, Error, Member, Pattern, Read, Receipt, Shape, Unit, WriteRequest, journal,
};
use async_trait::async_trait;
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

const SLOTS: Pattern = Pattern {
    key: "project.<id>.manual_slots",
    shape: Shape::Collection,
    fields: false,
    class: Class::Project,
    value_type: "integer",
    summary: "Hand-started session slots offered by a worker",
    grammar: "Integer between 0 and 1024, subject to the worker's capacity.",
    replaces: Some("session.manual.slots.set"),
};

pub struct ManualSlots<'a>(pub &'a PgPool);

#[async_trait]
impl Backend for ManualSlots<'_> {
    fn patterns(&self) -> &'static [Pattern] {
        &[SLOTS]
    }

    async fn list(&self, pattern: &Pattern, project: Option<Uuid>) -> Result<Vec<Unit>, Error> {
        let projects: Vec<Uuid> = sqlx::query_scalar(
            "SELECT project_id FROM project_execution_bindings WHERE deleted IS NULL
             AND ($1::uuid IS NULL OR project_id=$1)",
        )
        .bind(project)
        .fetch_all(self.0)
        .await?;
        let rows: Vec<(Uuid, Uuid, i64)> = sqlx::query_as(
            "SELECT s.project_id,s.node_id,s.revision FROM manual_project_slots s
             JOIN project_execution_bindings b USING(project_id)
             WHERE b.deleted IS NULL AND ($1::uuid IS NULL OR s.project_id=$1)",
        )
        .bind(project)
        .fetch_all(self.0)
        .await?;
        let mut units: Vec<_> = projects
            .into_iter()
            .map(|id| Unit::collection(pattern.base(Some(id))))
            .collect();
        units.extend(rows.into_iter().map(|(project, node, revision)| {
            Unit::new(format!("{}.{node}", pattern.base(Some(project))), revision)
        }));
        Ok(units)
    }

    async fn read(&self, member: Member<'_>) -> Result<Option<Read>, Error> {
        let (project, node) = ids(member)?;
        let row: Option<(i32, i64)> = sqlx::query_as(
            "SELECT s.slots,s.revision FROM manual_project_slots s
             JOIN project_execution_bindings b USING(project_id)
             WHERE s.project_id=$1 AND s.node_id=$2 AND b.deleted IS NULL",
        )
        .bind(project)
        .bind(node)
        .fetch_optional(self.0)
        .await?;
        Ok(row.map(|(slots, revision)| Read {
            revision: revision.to_string(),
            value: json!(slots),
            default: Some(json!(0)),
            ..Read::default()
        }))
    }

    async fn write(&self, request: WriteRequest<'_>) -> Result<Receipt, Error> {
        let (project, node) = ids(request.member)?;
        let operation_id = request.set.operation_id;
        let digest = journal::request_digest(&request);
        let mut tx = self.0.begin().await?;
        journal::lock_operation(&mut tx, operation_id).await?;
        if let Some(receipt) = journal::replay(&mut tx, operation_id, &digest).await? {
            return Ok(receipt);
        }
        let slots = request
            .set
            .value
            .as_u64()
            .filter(|&slots| slots <= 1024)
            .ok_or_else(|| {
                Error::invalid(&request.set.key, "Slots must be between zero and 1024.")
            })?;
        let change = Slots {
            operation_id,
            expected_revision: request.expected_revision()? as u64,
            slots: slots as u32,
        };
        let (saved, replayed) = set_slots(
            &mut tx,
            request.actor.store_actor(),
            node,
            project,
            &change,
            Some(&digest),
        )
        .await
        .map_err(|error| match error {
            SlotWriteError::Unknown => Error::Unknown(request.set.key.clone()),
            SlotWriteError::Stale(current) => Error::Stale {
                key: request.set.key.clone(),
                unit: request.member.key.into(),
                current_revision: current.to_string(),
            },
            SlotWriteError::OperationConflict => Error::Conflict(operation_id),
            SlotWriteError::Store(error) if error.0.is_client_error() => {
                Error::invalid(&request.set.key, error.1)
            }
            SlotWriteError::Store(_) => Error::Internal,
        })?;
        let receipt = request.receipt(saved["revision"].as_i64().ok_or(Error::Internal)?, replayed);
        if !replayed {
            journal::record_project(
                &mut tx,
                &request,
                &digest,
                &receipt,
                std::slice::from_ref(&request.set.key),
            )
            .await?;
        }
        tx.commit().await?;
        Ok(receipt)
    }
}

fn ids(member: Member<'_>) -> Result<(Uuid, Uuid), Error> {
    let project = member.project.ok_or(Error::Internal)?;
    let node = member
        .id
        .parse()
        .map_err(|_| Error::Unknown(member.key.into()))?;
    Ok((project, node))
}
