//! Assignment keys shared with the later assignment UI. No assignment policy
//! is imposed here: S1 only protects records named by Settings.
use crate::{Error, Result};
use serde_json::{Value, json};
use sqlx::PgConnection;

pub async fn assigned(conn: &mut PgConnection, id: &str) -> Result<Vec<Value>> {
    let rows: Vec<(String, Value)> = sqlx::query_as(
        "SELECT k.key,k.value FROM playbook_library_settings k
         WHERE k.value IN (SELECT to_jsonb(s.id) FROM playbook_sources s
             WHERE s.id=$1 OR s.parent_source_id=$1) ORDER BY k.key FOR SHARE OF k",
    )
    .bind(id)
    .fetch_all(conn)
    .await?;
    let mut assigned = Vec::new();
    for (key, value) in rows {
        if value.as_str().is_none() {
            continue;
        }
        let (prefix, role) = key.rsplit_once('.').ok_or(Error::Corrupt)?;
        if !matches!(role, "delivery" | "routing") {
            continue;
        }
        if prefix == "global.playbooks" {
            assigned.push(json!({"project_id": null, "role": role}));
        } else if let Some(project) = prefix
            .strip_prefix("project.")
            .and_then(|p| p.strip_suffix(".playbooks"))
        {
            let project: uuid::Uuid = project.parse().map_err(|_| Error::Corrupt)?;
            assigned.push(json!({"project_id": project, "role": role}));
        }
    }
    Ok(assigned)
}
