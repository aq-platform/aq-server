//! The `environment_versions` rows the catalog reads (migration 0164).
use crate::Admitted;
use aq_admission::Digest;
use serde_json::{Value, json};
use uuid::Uuid;

/// One admitted environment version and the definition body it reads as.
pub(crate) struct Version {
    pub admitted: Admitted,
    /// `sha256:<hex>`, as the builder reported it.
    pub template: String,
    pub image: String,
    pub platform_text: Option<String>,
    pub harnesses: Value,
    pub warm: Value,
    pub body: String,
    pub body_digest: Digest,
    pub node: Option<Uuid>,
    pub project: Option<Uuid>,
}
type Row = (
    String,
    String,
    String,
    String,
    Value,
    Option<String>,
    Value,
    Value,
    Value,
    Option<Uuid>,
    Option<Uuid>,
);

// Historical stores have no repair column.
macro_rules! columns {
    () => { "environment_id,version,template_digest,image,provides,platform_text,toolchain,harnesses,warm,
             (to_jsonb(v)#>>'{desktop_pg_repair,node_id}')::uuid,project_id" };
}

/// Newest first: by admission, then by a numeric version.
macro_rules! newest {
    ($($sql:expr),+) => {
        concat!($($sql,)+ " ORDER BY admitted_at DESC,(CASE WHEN version ~ '^[0-9]{1,18}$' THEN version::bigint END) DESC NULLS LAST,version DESC")
    };
}
/// Every admitted version, newest first. Rolling records bound the rows.
pub(crate) async fn versions<'e>(db: impl sqlx::PgExecutor<'e>) -> sqlx::Result<Vec<Version>> {
    let rows: Vec<Row> = sqlx::query_as(newest!(
        "SELECT ",
        columns!(),
        " FROM environment_versions v"
    ))
    .fetch_all(db)
    .await?;
    rows.into_iter().map(version).collect()
}
/// Exact canonical bytes of one version for preflight checks. A poll does not
/// need to load the entire catalog or derive unrelated harness adapters.
pub async fn admitted_definition(
    db: &sqlx::PgPool,
    id: &str,
    revision: &str,
) -> sqlx::Result<Option<(Digest, String)>> {
    let row: Option<Row> = sqlx::query_as(concat!(
        "SELECT ",
        columns!(),
        " FROM environment_versions v WHERE environment_id=$1 AND version=$2",
    ))
    .bind(id)
    .bind(revision)
    .fetch_optional(db)
    .await?;
    Ok(row
        .map(version)
        .transpose()?
        .map(|v| (v.body_digest, v.body)))
}

/// The newest AQ base template (a version with no project) as `repo@sha256:…`.
pub(crate) async fn base<'e>(db: impl sqlx::PgExecutor<'e>) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar(newest!(
        "SELECT split_part(image,'@',1)||'@'||template_digest FROM environment_versions \
         WHERE project_id IS NULL"
    ))
    .fetch_optional(db)
    .await
}
pub(crate) fn version(row: Row) -> sqlx::Result<Version> {
    let (
        id,
        version,
        template,
        image,
        provides,
        platform_text,
        toolchain,
        harnesses,
        warm,
        node,
        project,
    ) = row;
    let hex = template.strip_prefix("sha256:").unwrap_or_default();
    let digest: Digest = serde_json::from_value(json!(hex))
        .map_err(|e| sqlx::Error::Decode(format!("template digest: {e}").into()))?;
    let body = json!({
        "schema_version": 1,
        "template": template,
        "image": image,
        "provides": provides,
        "platform_text": platform_text,
        "toolchain": toolchain,
    })
    .to_string();
    Ok(Version {
        admitted: Admitted {
            environment: id,
            version,
            digest,
            image: Some(image.clone()),
        },
        body_digest: Digest::of(body.as_bytes()),
        template,
        image,
        platform_text,
        harnesses,
        warm,
        body,
        node,
        project,
    })
}
