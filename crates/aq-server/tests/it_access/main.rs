//! Agent access, messaging, graph mutations, intelligence, worker API and observations.
//!
//! One integration test binary for this area: each former `tests/<name>.rs`
//! binary is a module here, so its tests are named `<name>::...`. Add new
//! tests to an existing module (or a new module listed below), never a new
//! test binary. See AGENTS.md "Build health".

#[path = "../common/mod.rs"]
mod common;

mod agent_access;
mod agent_commands;
mod agent_launch;
mod agent_route_grants;
mod agent_task_comments;
mod checkpoint_wakes;
mod graph_mutations;
mod image_labels;
mod intelligence;
mod internal_work;
mod machine_store;
mod messaging;
mod observation_activity;
mod observation_owner_peer;
mod observation_transport;
mod observations;
mod role_settings;
mod routing;
mod scheduling_reads;
mod stall_guard;
mod stall_ladder;
mod worker_api;
mod worker_auth_context;
#[cfg(feature = "project_environments")]
mod worker_environments;
