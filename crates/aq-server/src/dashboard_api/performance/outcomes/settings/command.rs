//! Delivery-reporting preferences as project settings.
use super::{
    AppError, CURRENT, Change, Definition, Revision, WriteError, class, setting, write_locked,
};
use aq_settings::{
    Backend, Class, Error, Member, Pattern, Read, Receipt, Shape, Unit, WriteRequest,
    decode_segment, encode_segment, journal,
};
use async_trait::async_trait;
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

const DEFAULT: Pattern = Pattern {
    key: "project.<id>.delivery_reporting",
    shape: Shape::Unit,
    fields: false,
    class: Class::Delegable,
    value_type: "object",
    summary: "Project default for delivery reporting",
    grammar: "Delivery definition (not_tracked, confirmed_completion or target_branch_merge), or null.",
    replaces: Some("performance.delivery.set"),
};
const CLASSES: Pattern = Pattern {
    key: "project.<id>.delivery_reporting.work_classes",
    shape: Shape::Collection,
    summary: "Delivery reporting for a work class",
    ..DEFAULT
};

pub(crate) struct DeliveryReporting<'a>(pub &'a PgPool);

#[async_trait]
impl Backend for DeliveryReporting<'_> {
    fn patterns(&self) -> &'static [Pattern] {
        &[DEFAULT, CLASSES]
    }

    async fn list(&self, pattern: &Pattern, project: Option<Uuid>) -> Result<Vec<Unit>, Error> {
        let projects: Vec<(Uuid, i64)> = sqlx::query_as(
            "SELECT b.project_id, COALESCE((SELECT max(revision) FROM performance_delivery_definitions d
             WHERE d.project_id=b.project_id AND d.work_class=''),0)
             FROM project_execution_bindings b
             WHERE ($1::uuid IS NULL OR b.project_id=$1) AND b.deleted IS NULL",
        ).bind(project).fetch_all(self.0).await?;
        if pattern.key == DEFAULT.key {
            return Ok(projects
                .into_iter()
                .map(|(id, revision)| Unit::new(pattern.base(Some(id)), revision))
                .collect());
        }
        let mut units: Vec<_> = projects
            .into_iter()
            .map(|(id, _)| Unit::collection(pattern.base(Some(id))))
            .collect();
        let classes: Vec<(Uuid, String, i64)> = sqlx::query_as(
            "SELECT d.project_id,d.work_class,max(d.revision) FROM performance_delivery_definitions d
             JOIN project_execution_bindings b USING(project_id)
             WHERE ($1::uuid IS NULL OR d.project_id=$1) AND d.work_class<>'' AND b.deleted IS NULL
             GROUP BY d.project_id,d.work_class",
        ).bind(project).fetch_all(self.0).await?;
        units.extend(classes.into_iter().map(|(id, class, revision)| {
            let key = format!("{}.{}", pattern.base(Some(id)), encode_segment(&class));
            Unit::new(key, revision)
        }));
        Ok(units)
    }

    async fn read(&self, member: Member<'_>) -> Result<Option<Read>, Error> {
        let project = member.project.ok_or(Error::Internal)?;
        let work_class = work_class(member)?;
        let mut conn = self.0.acquire().await?;
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT FROM project_execution_bindings WHERE project_id=$1 AND deleted IS NULL)",
        ).bind(project).fetch_one(&mut *conn).await?;
        if !exists {
            return Ok(None);
        }
        let current: Option<Revision> = sqlx::query_as(CURRENT)
            .bind(project)
            .bind(&work_class)
            .fetch_optional(&mut *conn)
            .await?;
        let read = setting(&mut conn, project, &work_class, current, i64::MAX)
            .await
            .map_err(|error| store_error(member.key, error))?;
        let inherited = read.definition.is_none() && !work_class.is_empty();
        Ok(Some(Read {
            revision: read.revision.to_string(),
            value: json!(read.definition),
            default: work_class.is_empty().then(|| json!(Definition::NotTracked)),
            effective: Some(json!(read.effective_definition)),
            inherited_from: inherited.then(|| DEFAULT.base(Some(project))),
            ..Read::default()
        }))
    }

    async fn write(&self, request: WriteRequest<'_>) -> Result<Receipt, Error> {
        let project = request.member.project.ok_or(Error::Internal)?;
        let work_class = work_class(request.member)?;
        let operation_id = request.set.operation_id;
        let digest = journal::request_digest(&request);
        let mut tx = self.0.begin().await?;
        journal::lock_operation(&mut tx, operation_id).await?;
        if let Some(receipt) = journal::replay(&mut tx, operation_id, &digest).await? {
            return Ok(receipt);
        }
        let change = Change {
            operation_id,
            expected_revision: request.expected_revision()?,
            work_class: (!work_class.is_empty()).then(|| work_class.clone()),
            definition: serde_json::from_value(request.set.value.clone())
                .map_err(|error| Error::invalid(&request.set.key, error.to_string()))?,
        };
        let (saved, replayed) = write_locked(
            &mut tx,
            project,
            &work_class,
            request.actor.store_actor(),
            change,
            || request.now_ms,
            Some(&digest),
        )
        .await
        .map_err(|error| match error {
            WriteError::Stale(current) => Error::Stale {
                key: request.set.key.clone(),
                unit: request.member.key.into(),
                current_revision: current.to_string(),
            },
            WriteError::OperationConflict => Error::Conflict(operation_id),
            WriteError::Store(error) => store_error(&request.set.key, error),
        })?;
        let receipt = request.receipt(saved.revision, replayed);
        if !replayed {
            let changed = [request.set.key.clone()];
            journal::record_project(&mut tx, &request, &digest, &receipt, &changed).await?;
        }
        tx.commit().await?;
        Ok(receipt)
    }
}

fn work_class(member: Member<'_>) -> Result<String, Error> {
    if member.pattern.key == DEFAULT.key {
        return Ok(String::new());
    }
    decode_segment(member.id)
        .filter(|id| class(Some(id)).is_ok())
        .ok_or_else(|| Error::Unknown(member.key.into()))
}

fn store_error(key: &str, error: AppError) -> Error {
    match error {
        AppError::NotFound(_) => Error::Unknown(key.into()),
        AppError::BadRequest(message) => Error::invalid(key, message),
        _ => Error::Internal,
    }
}
