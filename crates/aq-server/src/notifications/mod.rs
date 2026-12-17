//! Server HTTP and background adapters for the central notification service.
pub mod api;
pub mod runtime;
pub mod sources;
pub use aq_notification_service::{
    Error, Result, config, escalations, persistence, policy, settings_backend,
};
