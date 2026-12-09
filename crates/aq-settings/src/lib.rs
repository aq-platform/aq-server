//! The settings command contract, scope and backend interface.
mod backends;
mod error;
pub mod journal;
mod key;
mod merge;
mod scope;
mod service;
pub mod transport;

pub use backends::{Backends, decode_segment, encode_segment, join, merged};
pub use error::{Error, Problem};
pub use key::{Key, decode_segment, encode_segment, under};
pub use merge::{authorize_changes, changed_fields, merge_field};
pub use scope::{Access, Actor, Caller, Class, OWNER_WRITE_KEYS, field_class};
pub use service::{
    Backend, Depth, List, Member, Pattern, Read, Service, Set, Shape, Unit, WriteRequest,
    collect_fields, field_value, resolve,
};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Receipt {
    pub key: String,
    pub unit: String,
    pub previous_revision: String,
    pub revision: String,
    pub replayed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
}

#[cfg(test)]
mod tests;
