//! Persistent supervisor sessions and the separate internal work controller.
pub mod config;
pub mod credentials;
pub mod github;
pub mod internal;
pub mod mcp;
#[cfg(feature = "supervisor_full_access")]
pub mod repo;

#[path = "session/service.rs"]
pub mod service;
mod service_config;

pub mod session;
pub mod subscription;
pub mod tool;
