//! Assignment keys shared with the later assignment UI. No assignment policy
//! is imposed here: S1 only protects records named by Settings.
use crate::{Error, Result};
use serde_json::{Value, json};
use sqlx::PgConnection;

pub async fn assigned(conn: &mut PgConnection, id: &str) -> Result<Vec<Value>> {
    let mut rows: Vec<(String, Value)> = sqlx::query_as(
        "SELECT k.key,k.value FROM scoped_playbook_settings k
         WHERE k.value IN (SELECT to_jsonb(s.id) FROM playbook_sources s
             WHERE s.id=$1 OR s.parent_source_id=$1) ORDER BY k.key FOR SHARE OF k",
    )
    .bind(id)
    .fetch_all(&mut *conn)
    .await?;
    // Unstored global Settings still assign the installed built-ins. Explicit
    // overrides replace these defaults rather than adding another assignment.
    let defaults: Vec<(String, Value)> = sqlx::query_as(
        "SELECT d.key,to_jsonb(d.id) FROM (VALUES
         ('global.playbooks.delivery','delivery'),
         ('global.playbooks.routing','routing')) AS d(key,id)
         WHERE NOT EXISTS (SELECT 1 FROM scoped_playbook_settings k WHERE k.key=d.key)
         AND d.id IN (SELECT id FROM playbook_sources WHERE id=$1 OR parent_source_id=$1)",
    )
    .bind(id)
    .fetch_all(conn)
    .await?;
    rows.extend(defaults);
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
