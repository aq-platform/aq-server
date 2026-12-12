use super::*;
use aq_human_work::epic_retirement::{
    Register,
    dispatch::{self, *},
    settle::*,
};

/// Spec 0020 owner actions: the plan comes from `dispatch`, never `operations`.
macro_rules! retirement {
    ($($payload:ident $kind:literal $entity:literal;)*) => {$(
        impl GraphPayload for $payload {
            common!($kind, $entity, $kind);
            fn valid(&self) -> bool {
                $payload::valid(self)
            }
            fn tasks(&self) -> Vec<Uuid> {
                Action::$payload(self).tasks()
            }
            fn operations(&self, _: &Current<'_>) -> ApiResult<Vec<Value>> {
                Err(ApiError::invalid())
            }
            fn retirement(&self) -> Option<Action<'_>> {
                Some(Action::$payload(self))
            }
        }
    )*
        pub(super) fn register(state: &AppState, r: &mut Registry) {
            $(r.register(GraphAction::<$payload>::new(state)).expect($kind);)*
        }
        pub(super) fn schemas(r: &mut Registry) {
            $(r.register_schema::<GraphAction<$payload>>().expect($kind);)*
        }
    };
}
retirement! {
    Register "epic.retirement.register" "task";
    Restore "epic.retirement.restore" "knowledge";
    Decide "epic.retirement.decide" "knowledge";
    Evidence "epic.retirement.evidence" "knowledge";
    Close "epic.retirement.close" "knowledge";
}

/// Why no batch was planned: refused or unavailable, or a restore that would
/// discard closure gate content newer than its revision.
pub enum Failed {
    App(AppError),
    Newer(Newer),
}
impl Reads for Runtime {
    type Error = Failed;
    async fn get(&self, path: String, schema: &'static str) -> std::result::Result<Value, Failed> {
        let raw = self
            .human_get(&path, &[], 1_000_000)
            .await
            .map_err(Failed::App)?;
        contract::upstream_valid(schema, &raw)
            .then_some(raw)
            .ok_or_else(|| Failed::App(unavailable()))
    }
    fn fail(&self, refusal: Option<&'static str>) -> Failed {
        tracing::info!(?refusal, "epic retirement action refused or unavailable");
        Failed::App(refusal.map_or_else(unavailable, |_| invalid()))
    }
    fn newer(&self, newer: Newer) -> Failed {
        tracing::info!(
            ?newer,
            "epic retirement restore would discard newer content"
        );
        Failed::Newer(newer)
    }
}

/// The conflict a restore that would discard newer gate content returns:
/// `closure_gate_revision` holds the content, `restore_revision` is the
/// verified revision the request named.
pub(super) fn newer_content(newer: Newer) -> Outcome {
    Outcome::conflict(BTreeMap::from([
        ("closure_gate_revision".into(), newer.current.to_string()),
        ("restore_revision".into(), newer.revision.to_string()),
    ]))
}

pub(super) use dispatch::GraphReads;
pub(super) async fn plan(
    reads: GraphReads<'_, Runtime>,
    (workspace, actor, project): (Uuid, Uuid, Uuid),
    subject: &Value,
    action: Action<'_>,
) -> Result<std::result::Result<Vec<Value>, Outcome>> {
    let service = reads
        .graph
        .mutation_actor
        .as_deref()
        .ok_or_else(unavailable)?;
    let at = aq_human_work::epic_retirement::Scope {
        workspace,
        actor,
        project,
        service,
    };
    match dispatch::plan(reads, at, subject, action).await {
        Ok(operations) => Ok(Ok(operations)),
        Err(Failed::App(error)) => Err(error),
        Err(Failed::Newer(newer)) => Ok(Err(newer_content(newer))),
    }
}
