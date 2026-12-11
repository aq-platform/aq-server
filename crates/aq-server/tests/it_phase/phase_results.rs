//! Actual phase/refresh issuance + terminal + B1 owners. Synthetic proof DTOs,
//! source/private providers and task observations; no kernel/provider/run claim.
use crate::common_phase_refresh_terminal as refresh_fixture;
use crate::common_phase_terminal as frozen_fixture;
mod frozen {
    use super::frozen_fixture as terminal;
    use aq_server::profiled_execution::phase_terminal as terminal_owner;
    const ORIGIN: &str = "phase_execution_v2";
    include!("phase_results/cases.rs");
    mod retained_checkpoint {
        use super::*;
        include!("phase_results/retained_checkpoint.rs");
    }
    mod compute {
        use super::*;
        include!("phase_results/compute.rs");
    }
    mod inventory {
        use super::*;
        include!("phase_results/receipt_inventory.rs");
        mod recovery {
            use super::*;
            include!("phase_results/receipt_recovery.rs");
        }
    }
    mod human_metadata {
        use super::*;
        include!("phase_results/human_results.rs");
    }
}
mod refresh {
    use super::refresh_fixture as terminal;
    use aq_server::profiled_execution::phase_refresh_terminal as terminal_owner;
    const ORIGIN: &str = "phase_refresh_execution_v1";
    include!("phase_results/cases.rs");
    mod retained_checkpoint {
        use super::*;
        include!("phase_results/retained_checkpoint.rs");
    }
    mod compute {
        use super::*;
        include!("phase_results/compute.rs");
    }
    mod inventory {
        use super::*;
        include!("phase_results/receipt_inventory.rs");
        mod recovery {
            use super::*;
            include!("phase_results/receipt_recovery.rs");
        }
    }
    mod human_metadata {
        use super::*;
        include!("phase_results/human_results.rs");
    }
}
