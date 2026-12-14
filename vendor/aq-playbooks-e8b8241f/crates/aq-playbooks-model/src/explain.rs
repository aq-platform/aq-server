//! Step reference Markdown shared by the engine and the published site.
use crate::Operation;

/// Return the reference for an operation's kind, independent of its field values.
///
/// Keep this match exhaustive: adding an operation requires adding its page here.
pub fn step_reference(kind: &Operation) -> &'static str {
    match kind {
        Operation::Invoke { .. } => include_str!("../../../docs/steps/invoke.md"),
        Operation::Decide { .. } => include_str!("../../../docs/steps/decide.md"),
        Operation::Wait { .. } => include_str!("../../../docs/steps/wait.md"),
        Operation::Call { .. } => include_str!("../../../docs/steps/call.md"),
        Operation::Join { .. } => include_str!("../../../docs/steps/join.md"),
        Operation::ForEach { .. } => include_str!("../../../docs/steps/for_each.md"),
        Operation::Return { .. } => include_str!("../../../docs/steps/return.md"),
    }
}

#[cfg(feature = "scoped_playbooks")]
mod describe;
#[cfg(feature = "scoped_playbooks")]
pub use describe::*;
