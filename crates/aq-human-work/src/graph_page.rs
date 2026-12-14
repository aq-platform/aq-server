//! Owner Graph pages and the opaque cursors that bind their request filters.
use crate::task_list::Error;
use aq_human_cursor::{Binding as SharedBinding, CursorCodec};
use serde::{Deserialize, Serialize};
use uuid::Uuid;
type Result<T> = std::result::Result<T, Error>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Page {
    pub limit: Option<u16>,
    pub cursor: Option<String>,
    pub q: Option<String>,
    /// Task lists only: an exact label.
    pub label: Option<String>,
    /// Task pages: one open-task readiness state (`ready`, `running`,
    /// `waiting`, `held` or `draft`).
    pub state: Option<String>,
    /// Task pages: `updated` (Graph's order, the default) or `readiness`.
    pub sort: Option<String>,
}
impl Page {
    pub fn valid(&self, kind: &str) -> bool {
        let state = self.state.as_deref();
        let sort = self.sort.as_deref();
        let task = kind == "task";
        (1..=64).contains(&self.limit.unwrap_or(25))
            && self.q.as_ref().is_none_or(|q| {
                !q.trim().is_empty() && q.len() <= 256 && !q.chars().any(char::is_control)
            })
            && self
                .label
                .as_deref()
                .is_none_or(|l| task && crate::valid_label(l))
            && state.is_none_or(|s| task && crate::list_states::ORDER.contains(&s))
            && sort.is_none_or(|s| task && matches!(s, "updated" | "readiness"))
    }
    /// Pages come from the open tasks' readiness instead of Graph's order.
    pub fn by_readiness(&self) -> bool {
        self.state.is_some() || self.sort.as_deref() == Some("readiness")
    }
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Binding {
    pub actor: Uuid,
    pub project: Uuid,
    pub revision: u64,
    pub workspace: Uuid,
    pub kind: String,
    pub limit: u16,
    pub q: Option<String>,
    /// An exact label filter; bound only when set, so other cursors keep their binding.
    pub label: Option<String>,
}
#[derive(Default)]
pub struct Codec {
    pub shared: CursorCodec,
}
impl Codec {
    fn binding(b: &Binding) -> SharedBinding {
        let mut filters = serde_json::json!({"q": b.q});
        if let Some(label) = &b.label {
            filters["label"] = serde_json::json!(label);
        }
        SharedBinding {
            principal: b.actor,
            authorization_partition: b.revision.to_string(),
            scope: serde_json::json!({"project": b.project, "workspace": b.workspace}),
            filters,
            sort: "graph_owner_order,id".into(),
            page_size: b.limit,
            resource: b.kind.clone(),
        }
    }
    pub fn encode(&self, b: &Binding, upstream: &str, now: i64) -> Result<String> {
        self.encode_for(b, upstream, validity(now, 30000)?)
    }
    pub fn encode_for(
        &self,
        b: &Binding,
        upstream: &str,
        validity: std::ops::Range<u64>,
    ) -> Result<String> {
        let valid = (1..=256).contains(&upstream.len()) && !upstream.chars().any(char::is_control);
        if !valid {
            return Err(Error::Unavailable);
        }
        self.shared
            .encode(Self::binding(b).position("graph_owner_snapshot", upstream, validity))
            .map_err(|_| Error::Unavailable)
    }
    pub fn decode(&self, token: &str, b: &Binding, now: i64) -> Result<String> {
        if token.len() > 4096 {
            return Err(Error::Invalid);
        }
        self.shared
            .decode(
                token,
                &Self::binding(b),
                u64::try_from(now).map_err(|_| Error::Changed)?,
            )
            .map(|v| v.position)
            .map_err(|_| Error::Changed)
    }
}
pub fn validity(now: i64, ttl: u64) -> Result<std::ops::Range<u64>> {
    let now = u64::try_from(now).map_err(|_| Error::Unavailable)?;
    Ok(now..now.checked_add(ttl).ok_or(Error::Unavailable)?)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cursors_bind_actor_project_revision_filters_clock_and_boot() {
        let c = Codec::default();
        let b = Binding {
            actor: Uuid::new_v4(),
            project: Uuid::new_v4(),
            revision: 1,
            workspace: Uuid::new_v4(),
            kind: "task".into(),
            limit: 1,
            q: None,
            label: None,
        };
        let token = c.encode(&b, "private-upstream-cursor", 1000).unwrap();
        assert_eq!(
            c.decode(&token, &b, 1001).unwrap(),
            "private-upstream-cursor"
        );
        assert!(!token.contains("private-upstream-cursor"));
        for changed in [
            Binding {
                actor: Uuid::new_v4(),
                ..b.clone()
            },
            Binding {
                revision: 2,
                ..b.clone()
            },
            Binding {
                project: Uuid::new_v4(),
                ..b.clone()
            },
            Binding {
                kind: "knowledge".into(),
                ..b.clone()
            },
            Binding {
                limit: 2,
                ..b.clone()
            },
            Binding {
                q: Some("different".into()),
                ..b.clone()
            },
            Binding {
                label: Some("group:alpha".into()),
                ..b.clone()
            },
        ] {
            assert!(c.decode(&token, &changed, 1001).is_err())
        }
        assert!(c.decode(&token, &b, 999).is_err());
        assert!(c.decode(&token, &b, 31000).is_err());
        assert!(Codec::default().decode(&token, &b, 1001).is_err());
        let mut tampered = token.into_bytes();
        tampered[20] = if tampered[20] == b'A' { b'B' } else { b'A' };
        assert!(
            c.decode(std::str::from_utf8(&tampered).unwrap(), &b, 1001)
                .is_err()
        );
    }
}
