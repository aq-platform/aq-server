//! Several store backends behind one catalog, and the unit merge they share.
use crate::{
    Backend, Error, Member, Pattern, Presence, Read, Receipt, Unit, WriteRequest, field_value,
    merge_field,
};
use async_trait::async_trait;
use serde_json::Value;

/// The store backends of one service. Each catalog pattern is served by the
/// backend whose own patterns have its key.
pub struct Backends<'b> {
    catalog: &'static [Pattern],
    parts: Vec<Box<dyn Backend + Send + 'b>>,
}

/// The patterns of every part, in order, for a `Backends` catalog.
pub fn join(parts: &[&[Pattern]]) -> Vec<Pattern> {
    parts.iter().flat_map(|part| part.iter().copied()).collect()
}

impl<'b> Backends<'b> {
    /// `catalog` is `join` of the parts' patterns, kept in a static.
    pub fn new(catalog: &'static [Pattern], parts: Vec<Box<dyn Backend + Send + 'b>>) -> Self {
        Self { catalog, parts }
    }

    fn part(&self, pattern: &Pattern) -> Result<&(dyn Backend + Send + 'b), Error> {
        self.parts
            .iter()
            .find(|part| part.patterns().iter().any(|p| p.key == pattern.key))
            .map(|part| part.as_ref())
            .ok_or_else(|| {
                tracing::error!(key = pattern.key, "settings pattern without a backend");
                Error::Internal
            })
    }
}

#[async_trait]
impl Backend for Backends<'_> {
    fn patterns(&self) -> &'static [Pattern] {
        self.catalog
    }

    async fn list(&self, pattern: &Pattern) -> Result<Vec<Unit>, Error> {
        self.part(pattern)?.list(pattern).await
    }

    async fn read(&self, member: Member<'_>) -> Result<Option<Read>, Error> {
        self.part(member.pattern)?.read(member).await
    }

    async fn read_presence(&self, member: Member<'_>) -> Result<Option<Presence>, Error> {
        self.part(member.pattern)?.read_presence(member).await
    }

    async fn write(&self, request: WriteRequest<'_>) -> Result<Receipt, Error> {
        self.part(request.member.pattern)?.write(request).await
    }
}

/// The unit value a set asks for: the stored unit with the one field replaced,
/// or the whole object a unit set supplies. `create` says whether a field the
/// unit does not have yet may be added (its parent object must exist or be
/// creatable by the caller beforehand).
pub fn merged(request: &WriteRequest<'_>, before: &Value, create: bool) -> Result<Value, Error> {
    let value = request.set.value.clone();
    match request.member.field {
        Some(path) => {
            if !create && field_value(before, path).is_none() {
                return Err(Error::Unknown(request.set.key.clone()));
            }
            let mut after = before.clone();
            let parts: Vec<&str> = path.split('.').collect();
            if !merge_field(&mut after, &parts, value) {
                return Err(Error::Unknown(request.set.key.clone()));
            }
            Ok(after)
        }
        None if value.is_object() => Ok(value),
        None => Err(Error::invalid(
            request.member.key,
            "Supply an object with the unit's fields, or set one field by its key.",
        )),
    }
}

/// Decode a percent-encoded key segment to the ID a store uses.
pub fn decode_segment(segment: &str) -> Option<String> {
    let bytes = segment.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = segment.get(index + 1..index + 3)?;
            decoded.push(u8::from_str_radix(hex, 16).ok()?);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).ok()
}

/// Encode a store ID as a key segment: bytes outside `[a-z0-9_-]`, and a
/// leading `_` or `-`, become `%XX`.
pub fn encode_segment(id: &str) -> String {
    let mut encoded = String::with_capacity(id.len());
    for (index, byte) in id.bytes().enumerate() {
        match byte {
            b'a'..=b'z' | b'0'..=b'9' => encoded.push(byte as char),
            b'-' | b'_' if index > 0 => encoded.push(byte as char),
            _ => encoded.push_str(&format!("%{byte:02x}")),
        }
    }
    encoded
}
