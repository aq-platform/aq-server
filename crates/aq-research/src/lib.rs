//! Research loops (epic `research-loops`): the pure parts the server's
//! `research_loops` feature builds on.
//!
//! - [`plan`] turns one batch's [`plan::BatchSpec`] into deterministic task ids
//!   and chunks of graph operations within the limits the caller passes.
//! - [`output`] reads a task's structured output file,
//!   [`output::OUTPUT_PATH`] in its pushed commit.
//! - [`summary`] counts a finished batch and folds it into the loop's facts.
//! - `finish` (with `research_loops`) observes a batch's tasks and closes it.
//!
//! The server gives stage names, scores and stop rules no meaning here: a
//! stage is an opaque label, a score is a finite number ranked by the loop's
//! [`summary::Direction`], and nothing here decides when a loop stops.
#[cfg(feature = "research_loops")]
pub mod base;
#[cfg(feature = "research_loops")]
pub mod finish;
pub mod output;
pub mod plan;
#[cfg(feature = "research_loops")]
pub use aq_delivery::project_execution;
#[cfg(feature = "research_loops")]
pub mod start;
pub mod summary;
