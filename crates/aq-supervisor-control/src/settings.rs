use aq_settings::{
    Backend, Class, Error, Member, Pattern, Read, Receipt, Shape, Unit, WriteRequest,
};
use async_trait::async_trait;
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

const CONTROL: Pattern = Pattern {
    key: "project.<id>.supervisor",
    shape: Shape::Unit,
    fields: false,
    class: Class::ReadOnly,
    value_type: "object",
    summary: "Project supervisor control",
    grammar: "Control state and selected profile. Changes use supervisor.set.",
    replaces: None,
};

pub struct ProjectSupervisor<'a>(pub &'a PgPool);

#[async_trait]
impl Backend for ProjectSupervisor<'_> {
    fn patterns(&self) -> &'static [Pattern] {
        &[CONTROL]
    }

    async fn list(&self, pattern: &Pattern, project: Option<Uuid>) -> Result<Vec<Unit>, Error> {
        let rows: Vec<(Uuid, i64)> = sqlx::query_as(
            "SELECT i.project_id,c.revision
             FROM supervisor_controls c JOIN supervisor_conversation_ids i USING(conversation_id)
             JOIN project_execution_bindings b USING(project_id)
             WHERE b.deleted IS NULL AND ($1::uuid IS NULL OR i.project_id=$1)",
        )
        .bind(project)
        .fetch_all(self.0)
        .await?;
        Ok(rows
            .into_iter()
            .map(|(project, revision)| Unit::new(pattern.base(Some(project)), revision))
            .collect())
    }

    async fn read(&self, member: Member<'_>) -> Result<Option<Read>, Error> {
        let row: Option<(i64, Value)> = sqlx::query_as(
            "SELECT c.revision,jsonb_build_object('conversation_id',c.conversation_id,'enabled',c.enabled,'profile',c.profile)
             FROM supervisor_controls c JOIN supervisor_conversation_ids i USING(conversation_id)
             JOIN project_execution_bindings b USING(project_id)
             WHERE i.project_id=$1 AND b.deleted IS NULL",
        ).bind(member.project.ok_or(Error::Internal)?).fetch_optional(self.0).await?;
        Ok(row.map(|(revision, value)| Read {
            revision: revision.to_string(),
            value,
            ..Read::default()
        }))
    }

    async fn write(&self, request: WriteRequest<'_>) -> Result<Receipt, Error> {
        Err(Error::read_only(&request.set.key, Some("supervisor.set")))
    }
}
