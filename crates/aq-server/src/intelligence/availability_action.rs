//! `swarm.availability.set` (spec 0007 Q2): the owner's sticky availability
//! switch. While on, selection synthesizes the owner's attestation from the
//! switch (no observation row is written); off stops new offers.
use crate::AppState;
use crate::dashboard_api::{
    actions::{ActionKind, ActionRequest, Operation, Outcome, Registry, existing},
    contract::Scope,
    errors::ApiError,
};
use crate::error::AppError;
use crate::machine_actions::{generation, lookup, unavailable};
use crate::store::User;
use aq_machine_control as mc;
use async_trait::async_trait;
use axum::http::StatusCode;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use uuid::Uuid;

pub(super) const SUBJECT: (&str, &str) = ("swarm", "owner-availability");
#[derive(Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct AvailabilityChange {
    pub operation_id: Uuid,
    pub available: bool,
    #[schemars(regex(pattern = "^[1-9][0-9]{0,18}$"))]
    pub expected_generation: String,
}
impl AvailabilityChange {
    fn applies_to(&self, request: &ActionRequest) -> bool {
        let subject = &request.subject;
        let matches_subject = (subject.entity_type.as_str(), subject.id.as_str()) == SUBJECT
            && subject.revision.is_none();
        let matches_operation =
            request.operation_id == self.operation_id && request.expected_versions.is_empty();
        matches_subject && matches_operation && generation(&self.expected_generation).is_some()
    }
}
pub(crate) struct SetAvailability;
pub(crate) fn register(r: &mut Registry) {
    r.register(SetAvailability).expect("availability adapter");
}
pub(crate) fn schemas(r: &mut Registry) {
    r.register_schema::<SetAvailability>()
        .expect("availability schema");
}
pub(super) fn confirmed(operation_id: Uuid, generation: u64) -> Outcome {
    let g = || Some(generation.to_string());
    let receipt = existing::entity("owner_availability", operation_id, g());
    Outcome::confirmed(
        vec![receipt],
        vec![existing::entity(SUBJECT.0, SUBJECT.1, g())],
    )
}

#[async_trait]
impl ActionKind for SetAvailability {
    type Payload = AvailabilityChange;
    const KIND: &'static str = "swarm.availability.set";
    const GRANT: &'static str = "swarm.availability";
    const TARGET: aq_command_registry::TargetRule = aq_command_registry::TargetRule::Subject;
    async fn authorize(
        &self,
        state: &AppState,
        user: &User,
        request: &ActionRequest,
        p: &AvailabilityChange,
    ) -> Result<Scope, ApiError> {
        existing::owner(state, user).await?;
        if !p.applies_to(request) {
            return Err(ApiError::invalid());
        }
        if state.config.intelligence.is_none() {
            return Err(ApiError::for_status(StatusCode::CONFLICT));
        }
        Ok(Scope::AllAuthorized)
    }
    async fn authorize_lookup(
        &self,
        state: &AppState,
        user: &User,
        scope: &Scope,
        op: Option<&Operation>,
    ) -> Result<(), ApiError> {
        lookup(state, user, scope, op, SUBJECT.0).await
    }
    /// Confirmed by its receipt; a conflict once the switch moved past the
    /// generation it expected without it ([`super::availability_settlement`]).
    async fn reconcile(
        &self,
        state: &AppState,
        _: &User,
        op: &Operation,
    ) -> Result<Option<Outcome>, ApiError> {
        super::availability_settlement::settle(&state.store.pool, op)
            .await
            .map_err(unavailable)
    }
    async fn execute(
        &self,
        state: &AppState,
        user: &User,
        _: &ActionRequest,
        p: AvailabilityChange,
    ) -> Outcome {
        let Some(expected) = generation(&p.expected_generation) else {
            return Outcome::unknown();
        };
        let run = async {
            let mut tx = state.store.pool.begin().await?;
            let (available, actor, now) = (p.available, user.id, (state.clock)());
            let op = p.operation_id;
            let set = mc::set_owner_availability(
                &mut tx,
                available,
                mc::OwnerChange {
                    expected_generation: expected,
                    actor,
                    operation_id: op,
                    now,
                },
            );
            let set = set.await?;
            tx.commit().await?;
            Ok::<_, mc::Error>(set.generation)
        };
        match run.await {
            Ok(g) => confirmed(p.operation_id, g),
            Err(mc::Error::Conflict { generation: g }) => Outcome::conflict(BTreeMap::from([(
                "owner_availability".into(),
                g.to_string(),
            )])),
            Err(_) => existing::failure(AppError::Internal),
        }
    }
}
