//! Read-only, boot-fenced template advertisements and matching harness metadata.
use aq_dashboard_contract::{SandboxTemplateEntry, SandboxTemplateInventory};
use serde_json::Value;
use sqlx::{PgConnection, Row};
use std::collections::BTreeMap;
use uuid::Uuid;

/// Read registration and capability snapshot in one statement so a refresh
/// receipt's revision and body describe the same committed inventory.
pub async fn load(
    conn: &mut PgConnection,
    nodes: &[Uuid],
) -> sqlx::Result<BTreeMap<Uuid, SandboxTemplateInventory>> {
    let rows = sqlx::query(
        "SELECT n.id, COALESCE(b.boot_id,(e.state#>>'{identity,boot_id}')::uuid) AS boot_id,
                CASE WHEN b.registration#>>'{registration,identity,boot_id}' IS NULL
                       OR b.registration#>>'{registration,identity,boot_id}'=b.boot_id::text
                     THEN b.registration END AS registration,
                i.revision, jsonb_build_object('observed_at_ms',i.snapshot->'observed_at_ms',
                                              'harnesses',i.snapshot->'harnesses') AS snapshot
         FROM nodes n
         LEFT JOIN execution_nodes e ON e.node_id=n.id
         LEFT JOIN delegated_node_boots b ON b.node_id=n.id
         LEFT JOIN intelligence_node_snapshots i ON i.node_id=n.id
           AND i.boot_id=COALESCE(b.boot_id,(e.state#>>'{identity,boot_id}')::uuid)
         WHERE n.id=ANY($1)",
    )
    .bind(nodes)
    .fetch_all(conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| {
            let registration: Option<Value> = row.get("registration");
            let snapshot: Option<Value> = row.get("snapshot");
            (
                row.get("id"),
                project(
                    row.get("boot_id"),
                    row.get("revision"),
                    registration.as_ref(),
                    snapshot.as_ref(),
                ),
            )
        })
        .collect())
}

fn text(value: &Value) -> String {
    value
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or("unreported")
        .to_owned()
}

fn project(
    boot_id: Option<Uuid>,
    inventory_revision: Option<i64>,
    registration: Option<&Value>,
    snapshot: Option<&Value>,
) -> SandboxTemplateInventory {
    let snapshot = snapshot.unwrap_or(&Value::Null);
    let reported_at_ms = snapshot["observed_at_ms"].as_u64();
    let advertised = registration.and_then(|r| r["backend"]["templates"].as_array());
    let mut inventory = SandboxTemplateInventory {
        boot_id,
        reported_at_ms,
        inventory_revision,
        templates_reported: advertised.is_some(),
        templates: Vec::new(),
    };
    let Some(boot_id) = boot_id else {
        return inventory;
    };
    let installed = snapshot["harnesses"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    for template in advertised.into_iter().flatten() {
        let explicit = template["harnesses"].as_array().filter(|hs| !hs.is_empty());
        // The advertisement contract defines an empty harness list as the
        // node-level installed set, not as a template without harness support.
        let harnesses = explicit.unwrap_or(&installed);
        let unknown = Value::Null;
        let harnesses: Vec<&Value> = if harnesses.is_empty() {
            vec![&unknown]
        } else {
            harnesses.iter().collect()
        };
        for harness in harnesses {
            let version = if explicit.is_some() {
                &harness["version"]
            } else {
                &harness["cli_version"]
            };
            let mut matching = installed.iter().filter(|h| {
                h["harness"].as_str().is_some()
                    && h["harness"] == harness["harness"]
                    && h["cli_version"] == *version
            });
            let adapter = if explicit.is_none() {
                &harness["adapter"]
            } else if let Some(first) = matching.next()
                && matching.all(|h| h["adapter"] == first["adapter"])
            {
                &first["adapter"]
            } else {
                &Value::Null
            };
            inventory.templates.push(SandboxTemplateEntry {
                boot_id,
                reported_at_ms,
                template_digest: text(&template["digest"]),
                harness: text(&harness["harness"]),
                cli_version: text(version),
                adapter_id: text(&adapter["id"]),
                adapter_digest: text(&adapter["digest"]),
            });
        }
    }
    inventory
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn templates_keep_all_harnesses_and_only_exact_adapters() {
        let boot = Uuid::new_v4();
        let registration = json!({"backend":{"templates":[
            {"digest":"template-a", "harnesses":[{"harness":"codex","version":"1"},{"harness":"opencode","version":"2"}]},
            {"digest":"template-b", "harnesses":[{"harness":"codex","version":"3"}]}
        ]}});
        let snapshot = json!({"observed_at_ms":123,"harnesses":[
            {"harness":"codex","cli_version":"1","adapter":{"id":"adapter","digest":"adapter-digest"}}
        ]});
        let value = serde_json::to_value(project(
            Some(boot),
            Some(7),
            Some(&registration),
            Some(&snapshot),
        ))
        .unwrap();
        assert_eq!(value["inventory_revision"], 7);
        let rows = value["templates"].as_array().unwrap();
        assert_eq!(rows.len(), 3);
        for row in rows {
            assert_eq!(row["boot_id"], boot.to_string());
            assert_eq!(row["reported_at_ms"], 123);
        }
        assert_eq!(rows[0]["adapter_id"], "adapter");
        assert_eq!(rows[0]["adapter_digest"], "adapter-digest");
        assert_eq!(rows[1]["adapter_id"], "unreported");
        assert_eq!(rows[2]["adapter_digest"], "unreported");
    }

    #[test]
    fn empty_harnesses_use_node_inventory_but_never_drop_a_template() {
        let registration = json!({"backend":{"templates":[{"digest":"template","harnesses":[]}]}});
        let boot = Some(Uuid::new_v4());
        let unknown = project(boot, None, Some(&registration), None);
        assert_eq!(unknown.templates.len(), 1);
        assert_eq!(unknown.templates[0].harness, "unreported");
        assert_eq!(unknown.templates[0].cli_version, "unreported");
        assert_eq!(unknown.templates[0].reported_at_ms, None);
        let snapshot = json!({"harnesses":[{"harness":"codex","cli_version":"1","adapter":{"id":"a","digest":"d"}}]});
        let known = project(boot, Some(1), Some(&registration), Some(&snapshot));
        assert_eq!(known.templates[0].harness, "codex");
        assert_eq!(known.templates[0].cli_version, "1");
        assert_eq!(known.templates[0].adapter_digest, "d");
    }

    #[test]
    fn ambiguous_adapter_is_unreported_instead_of_picking_a_definition() {
        let registration = json!({"backend":{"templates":[{"digest":"template","harnesses":[{"harness":"codex","version":"1"}]}]}});
        let snapshot = json!({"harnesses":[
            {"harness":"codex","cli_version":"1","adapter":{"id":"a","digest":"a"}},
            {"harness":"codex","cli_version":"1","adapter":{"id":"a","digest":"b"}}
        ]});
        let inventory = project(
            Some(Uuid::new_v4()),
            Some(1),
            Some(&registration),
            Some(&snapshot),
        );
        assert_eq!(inventory.templates[0].adapter_id, "unreported");
        assert_eq!(inventory.templates[0].adapter_digest, "unreported");
    }

    #[test]
    fn no_templates_is_distinct_from_an_unreported_inventory() {
        let registration = json!({"backend":{"templates":[]}});
        let empty = project(Some(Uuid::new_v4()), None, Some(&registration), None);
        assert!(empty.templates_reported);
        assert!(empty.templates.is_empty());
        let unknown = project(None, None, None, None);
        assert!(!unknown.templates_reported);
        assert!(unknown.templates.is_empty());
        assert!(unknown.boot_id.is_none());
    }
}
