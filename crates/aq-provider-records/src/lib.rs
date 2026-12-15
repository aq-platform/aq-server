//! Spec 0022 §2: provider records. One record per provider account replaces
//! a hand-written `[[intelligence.credentials]]` entry, and the server
//! generates the rest from the vendored harness catalog: the credential, the
//! composite adapter definition and harness qualification of every (enabled
//! harness, environment, runtime), and the accounting source of every
//! (provider, harness) pair.
//!
//! This crate is pure data and storage. The server owns the commands, the
//! admission fence and the live registry (`aq-server`, feature
//! `provider_records`).
mod generate;
mod record;
pub mod settings;
pub mod store;

pub use generate::{
    Base, Generated, GeneratedDefinition, HARNESS_QUALIFICATION_PREFIX, compose, generate,
    generate_with_native_terminal, generated_version,
};
pub use record::{AllMachines, LocalEndpoint, Machines, NONE_KIND, Record, Spec};
pub use store::Limits;

/// A refusal the owner can act on; the message names what to change.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    Limit(String),
}
pub type Result<T> = std::result::Result<T, Error>;
fn invalid(text: impl Into<String>) -> Error {
    Error::Invalid(text.into())
}

#[cfg(test)]
mod tests;
