//! The credential catalog exposes metadata from the startup registry and login store.
use aq_intelligence_config::LoadedRegistry;
use aq_selection::{AuthorizedCredential, Digest};
use aq_settings::{
    Backend, Class, Error, Member, Pattern, Presence, Read, Receipt, Shape, Unit, WriteRequest,
    encode_segment,
};
use async_trait::async_trait;
use serde_json::json;
use sqlx::PgPool;
<<<<<<< HEAD
=======
use uuid::Uuid;
>>>>>>> refs/remotes/central/main

pub static PATTERNS: &[Pattern] = &[Pattern {
    key: "global.credentials",
    shape: Shape::Collection,
    fields: false,
    class: Class::Secret,
    value_type: "object",
    summary: "Credential profile presence and login state",
    grammar: "Presence only. Keys use the encoded profile ID, or a key derived from ID and version for long or repeated IDs. Reload through provider.credential.reload.",
    replaces: None,
}];

pub struct Credentials<'a> {
    pool: &'a PgPool,
    registry: Option<&'a LoadedRegistry>,
}

impl<'a> Credentials<'a> {
    pub fn new(pool: &'a PgPool, registry: Option<&'a LoadedRegistry>) -> Self {
        Self { pool, registry }
    }
}

fn segment(credential: &AuthorizedCredential, credentials: &[AuthorizedCredential]) -> String {
    let id = credential.profile.id.as_str();
    if id.len() <= 128
        && !id.starts_with('~')
        && credentials
            .iter()
            .filter(|other| other.profile.id == credential.profile.id)
            .count()
            == 1
    {
        return encode_segment(id);
    }
    // Some configured IDs exceed the key segment bound or have several versions.
    // Reserve '~' for keys derived from the public ID and version.
    let identity = format!("{id}\0{}", credential.profile.version.as_str());
    encode_segment(&format!("~{}", Digest::of(identity.as_bytes()).as_str()))
}

#[async_trait]
impl Backend for Credentials<'_> {
    fn patterns(&self) -> &'static [Pattern] {
        PATTERNS
    }

<<<<<<< HEAD
    async fn list(&self, _: &Pattern) -> Result<Vec<Unit>, Error> {
        let Some(registry) = self.registry else {
            return Ok(Vec::new());
        };
        Ok(registry
            .credentials
            .iter()
            .map(|credential| Unit {
                id: segment(credential, &registry.credentials),
                revision: credential.revision.to_string(),
            })
            .collect())
=======
    async fn list(&self, pattern: &Pattern, _: Option<Uuid>) -> Result<Vec<Unit>, Error> {
        let mut units = vec![Unit::collection(pattern.key.into())];
        if let Some(registry) = self.registry {
            units.extend(registry.credentials.iter().map(|credential| {
                let id = segment(credential, &registry.credentials);
                Unit::new(format!("{}.{id}", pattern.key), credential.revision)
            }));
        }
        Ok(units)
>>>>>>> refs/remotes/central/main
    }

    async fn read(&self, member: Member<'_>) -> Result<Option<Read>, Error> {
        Err(Error::Secret(member.key.into()))
    }

    async fn read_presence(&self, member: Member<'_>) -> Result<Option<Presence>, Error> {
        let Some(registry) = self.registry else {
            return Ok(None);
        };
        let Some((index, credential)) = registry
            .credentials
            .iter()
            .enumerate()
            .find(|(_, credential)| segment(credential, &registry.credentials) == member.id)
        else {
            return Ok(None);
        };
        let base = registry.fingerprints[index].as_deref();
        let (needs_reload, last_validated_at_ms): (bool, Option<i64>) =
            sqlx::query_as(
                "SELECT EXISTS(SELECT 1 FROM credential_login_states
                               WHERE credential_identity=$1 AND credential_revision=$2 AND base_digest=$3),
                        (SELECT validated_at_ms FROM credential_login_validations
                         WHERE credential_identity=$1 AND credential_revision=$2 AND base_digest=$3)",
            )
            .bind(crate::identity(&credential.profile))
            .bind(credential.revision as i64)
            .bind(base)
            .fetch_one(self.pool)
            .await?;
        let revision = credential.revision.to_string();
        Ok(Some(Presence {
            present: base.is_some(),
            state: json!({
                "id": credential.profile.id,
                "kind": credential.kind,
                "configured_version": credential.profile.version,
                "registry_revision": revision,
                "needs_reload": needs_reload,
                "last_validated_at_ms": last_validated_at_ms,
            }),
            revision,
        }))
    }

    async fn write(&self, request: WriteRequest<'_>) -> Result<Receipt, Error> {
        Err(Error::Secret(request.set.key.clone()))
    }
}
