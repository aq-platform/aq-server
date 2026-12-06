//! Host-owned calendar occurrences and domain-event collection.
use super::{domain::*, review_domain::CatalogProfile, service::*};
use aq_playbook_host::model::{ContractRef, EventEnvelope};
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

pub use aq_playbook_domain::daily_schedules::{DailySchedule, Misfire};
use aq_playbook_domain::{daily_schedules, route_store};

impl Service {
    pub(super) fn monitoring(&self) -> Result<()> {
        if self.profile != CatalogProfile::Monitoring6 {
            return Err(Error::Forbidden);
        }
        Ok(())
    }
    pub(super) fn interval_event(&self) -> Result<Option<ContractRef>> {
        self.registry()
            .events
            .get("aq.signal.reported")
            .map(|event| {
                Ok(ContractRef {
                    name: event.name.clone(),
                    fingerprint: event.fingerprint().map_err(|_| Error::Invalid)?,
                })
            })
            .transpose()
    }
    /// Trusted host API, requiring the actual acquired namespace owner; there
    /// is no worker HTTP schedule-registration endpoint.
    pub async fn put_schedule(
        &self,
        owner: &RuntimeOwner,
        schedule: DailySchedule,
        expected_revision: i64,
    ) -> Result<i64> {
        self.monitoring()?;
        schedule.validate_request(expected_revision)?;
        let mut tx = self.tx().await?;
        let ns = self.namespace_locked(&mut tx).await?;
        self.runtime(&ns, owner)?;
        Self::owner(&mut tx, self.namespace.owner_user_id).await?;
        let revision = daily_schedules::put(
            &mut tx,
            &self.namespace,
            &schedule,
            expected_revision,
            self.now()?,
        )
        .await?;
        tx.commit().await?;
        Ok(revision)
    }
    pub async fn collect_domain_events(&self, owner: &RuntimeOwner, limit: u32) -> Result<usize> {
        self.monitoring()?;
        Ok(self.collect_graph_events(owner, limit).await?
            + self.collect_settlement_events(owner, limit).await?)
    }
    /// At most `limit` schedules and 32 catch-up dates per schedule. Refusal
    /// rolls back both cursor and outgoing work; no occurrence is dropped.
    pub async fn collect_schedule_events(&self, owner: &RuntimeOwner, limit: u32) -> Result<usize> {
        self.monitoring()?;
        if !(1..=aq_role_settings::driver::EVENTS_MAX).contains(&limit) {
            return Err(Error::Invalid);
        }
        let now = self.now()?;
        let mut tx = self.tx().await?;
        let ns = self.namespace_locked(&mut tx).await?;
        self.runtime(&ns, owner)?;
        Self::owner(&mut tx, self.namespace.owner_user_id).await?;
        let contract = self.interval_event()?.ok_or(Error::Invalid)?;
        let events =
            daily_schedules::collect(&mut tx, &self.namespace, now, limit, &contract).await?;
        let count = events.len();
        for (id, event) in events {
            self.queue_occurrence(&mut tx, id, &event).await?;
        }
        tx.commit().await?;
        Ok(count)
    }
    /// B5: the server asks for a route. One `aq.work.route_needed` per cause
    /// for each ready task placement recorded as waiting
    /// (`routing::placements`), while a routing artifact is active; see
    /// `host9::route_needed_due`. R1: every project with
    /// `installation_routing`, else the namespace's.
    pub async fn collect_route_needed(&self, owner: &RuntimeOwner, limit: u32) -> Result<usize> {
        use aq_playbook_domain::host9;
        if !self.profile.has_routing() || self.host.is_none() {
            return Ok(0);
        }
        let now = self.now()?;
        let mut tx = self.tx().await?;
        let ns = self.namespace_locked(&mut tx).await?;
        self.runtime(&ns, owner)?;
        let (Some(artifact), _) = self.routing_artifact(&mut tx).await? else {
            return Ok(0);
        };
        let rows = route_store::candidates(
            &mut tx,
            &self.namespace,
            self.installation_routing,
            now,
            limit,
        )
        .await?;
        let not_offered = |row: &route_store::RouteCandidate| {
            row.emission.outcome.as_deref() == Some("not_offered")
        };
        let options = match rows.iter().any(not_offered) {
            true => Some(
                self.host
                    .as_deref()
                    .ok_or(Error::Forbidden)?
                    .routing
                    .options()
                    .await?,
            ),
            false => None,
        };
        let contract = self.registry().events["aq.work.route_needed"].clone();
        let mut count = 0;
        for row in rows {
            // Raise waiting tasks once per version before deciding whether to ask again.
            if let Some(at) = row.escalation(now) {
                self.routing_failure(aq_playbook_domain::route_effect::RoutingFailure {
                    at,
                    outcome: "unrouted",
                    version: row.emission.wanted_version,
                    input: &serde_json::Value::Null,
                })
                .await?;
            }
            let offers = match options.as_ref().filter(|_| not_offered(&row)) {
                Some(o) => {
                    let project = row.project.unwrap_or(self.namespace.project_id);
                    Some(self.offers_digest(o, project).await?)
                }
                None => None,
            };
            if !host9::route_needed_due(&row.emission, now, &artifact, offers.as_deref()) {
                row.checked(&mut tx, now).await?;
                continue;
            }
            let (id, event) = row.event(&self.namespace, now, &contract)?;
            self.queue_occurrence(&mut tx, id, &event).await?;
            row.sent(&mut tx, now, &artifact).await?;
            count += 1;
        }
        tx.commit().await?;
        Ok(count)
    }
    /// Announce an unsettled result or a publication whose lease is usable again.
    pub async fn collect_result_ready(&self, owner: &RuntimeOwner, limit: u32) -> Result<usize> {
        use aq_playbook_domain::delivery_store as store;
        let (Some(host), true) = (self.host.as_deref(), self.profile.is_delivery()) else {
            return Ok(0);
        };
        let (limits, _) = aq_role_settings::delivery_limits(&self.pool)
            .await
            .map_err(|_| Error::Unknown)?;
        let (now, ns_key) = (
            self.now()?,
            (self.namespace.namespace_id, self.namespace.generation),
        );
        let mut tx = self.tx().await?;
        self.runtime(&self.namespace_locked(&mut tx).await?, owner)?;
        let project = (!self.installation_routing).then_some(self.namespace.project_id);
        let due = store::plan(
            &mut tx,
            ns_key,
            (&*self.delivery, host.delivery_ops.as_ref()),
            project,
            limit,
            now,
            &limits,
        )
        .await?;
        let contract = self.registry().events["aq.work.result_ready"].clone();
        let (mut count, mut failed) = (0, false);
        for d in due {
            // One result whose Graph task cannot be read, or whose event cannot
            // be built, must not roll back the announcement of every other
            // result in this pass (and in every later one). It is looked at
            // again behind the others; the pass reports the failure.
            let node = host
                .graph
                .node(d.pending.workspace_id, d.pending.task_id)
                .await;
            let event = node
                .and_then(|node| match node {
                    Some(node) => d.event(&node, ns_key, now, &contract),
                    None => Ok(None),
                })
                .and_then(|event| {
                    if let Some((_, event)) = &event {
                        aq_playbook_host::model::validate_event(event, self.registry())
                            .map_err(|_| Error::Invalid)?;
                    }
                    Ok(event)
                });
            let Some((id, event)) = event.unwrap_or_else(|_| {
                failed = true;
                None
            }) else {
                store::checked(&mut tx, d.pending.task_id, now).await?;
                continue;
            };
            self.queue_occurrence(&mut tx, id, &event).await?;
            store::sent(&mut tx, &d, now).await?;
            count += 1;
        }
        tx.commit().await?;
        if failed {
            return Err(Error::Unknown);
        }
        Ok(count)
    }
    /// Spec 0017 §6.4: `aq.environment.base_changed` once per project whose
    /// environments were built on another base than the newest one.
    #[cfg(feature = "project_environments")]
    pub async fn collect_base_changes(&self, owner: &RuntimeOwner, limit: u32) -> Result<usize> {
        use aq_environments::commands as environments;
        if !self.profile.has_environments() || self.host.is_none() {
            return Ok(0);
        }
        let (now, ns) = (self.now()?, &self.namespace);
        let mut tx = self.tx().await?;
        self.runtime(&self.namespace_locked(&mut tx).await?, owner)?;
        let only = (!self.installation_routing).then_some(ns.project_id);
        let due = environments::base_changes(&mut tx, only, limit).await?;
        let contract = self.registry().events["aq.environment.base_changed"].clone();
        for (project, base) in &due {
            let key = format!("{project}/{base}");
            let id = aq_playbook_domain::stable_id(
                "aq.environment.base_changed",
                ns.namespace_id,
                ns.generation,
                &key,
            )?;
            let event =
                aq_playbook_domain::host10::base_changed_event(id, *project, now, &contract);
            self.queue_occurrence(&mut tx, id, &event.map_err(|_| Error::Invalid)?)
                .await?;
            environments::told(&mut tx, *project, base).await?;
        }
        tx.commit().await?;
        Ok(due.len())
    }
    async fn queue_occurrence(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        id: Uuid,
        event: &EventEnvelope,
    ) -> Result<()> {
        aq_playbook_host::model::validate_event(event, self.registry())
            .map_err(|_| Error::Invalid)?;
        self.seal_outbox(
            tx,
            super::host_adapters::OutboxEntry {
                row_id: id,
                event,
                at: self.now()?,
                retention: None,
            },
        )
        .await
    }
}
