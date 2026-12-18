//! Host-owned calendar occurrences and domain-event collection.
use super::{domain::*, review_domain::CatalogProfile, service::*};
use crate::platform_diagnostics::{DISPATCH_TARGET, DISPATCH_TICK_TARGET};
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
        let (artifact, _) = self.routing_artifact(&mut tx).await?;
        if !cfg!(feature = "scoped_playbooks") && artifact.is_none() {
            return Ok(0);
        }
        let rows = route_store::candidates(
            &mut tx,
            &self.namespace,
            self.installation_routing || cfg!(feature = "scoped_playbooks"),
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
            let project = row.project.unwrap_or(self.namespace.project_id);
            let artifact = if cfg!(feature = "scoped_playbooks") {
                self.routing_artifact_for(&mut tx, project).await?.0
            } else {
                artifact.clone()
            };
            let Some(artifact) = artifact else {
                continue;
            };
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
    /// One result whose check fails, whose Graph task cannot be read or whose
    /// event cannot be built does not stop the others: it is marked as looked
    /// at, so it goes behind them, and the pass reports the failure after
    /// committing the rest. A result looked at and not announced (its Graph
    /// task is gone or no longer active) goes behind the others too; otherwise
    /// enough of them would hold the head of the line in every pass. Each pass
    /// logs a tick, each announcement (a claim) and each failure under
    /// [`DISPATCH_TARGET`], kept for `platform.diagnostics`.
    pub async fn collect_result_ready(&self, owner: &RuntimeOwner, limit: u32) -> Result<usize> {
        let (Some(host), true) = (self.host.as_deref(), self.profile.is_delivery()) else {
            return Ok(0);
        };
        if let Err(error) = self.collect_delivery_repairs(owner).await {
            tracing::warn!(target: DISPATCH_TARGET, %error, "delivery repair pass deferred");
        }
        let pass = self.announce_results(host, owner, limit).await;
        self.expire_hold().await;
        if let Err(error) = &pass
            && *error != Error::Overloaded
        {
            tracing::warn!(target: DISPATCH_TARGET, namespace = %self.namespace.namespace_id,
                %error, "delivery dispatch pass failed; aq.work.result_ready retried next pass");
        }
        pass
    }
    /// A delivery hold ends after `hold_followup_interval_ms` held while this service
    /// watched it: its merged pull request is recorded, or its task returns to an agent.
    /// The watch is persisted, so a restart within `hold_watch_restart_gap_ms` of the
    /// last pass continues it; after a longer absence a new watch begins.
    async fn expire_hold(&self) {
        use aq_playbook_domain::delivery_decisions::{
            expire_hold, hold_expiry_cutoff, hold_watch_start, record_hold_watch,
        };
        let Ok((limits, _)) = aq_role_settings::delivery_limits(&self.pool).await else {
            return;
        };
        let Ok(now) = self.now() else { return };
        let (namespace, gap) = (
            self.namespace.namespace_id,
            limits.hold_watch_restart_gap_ms as i64,
        );
        let start = || hold_watch_start(&self.pool, namespace, now, gap);
        let since = match self.holds_watched_since.get_or_try_init(start).await {
            Ok(since) => *since,
            Err(error) => {
                tracing::warn!(target: DISPATCH_TARGET, %error, "hold watch not read; no hold expires this pass");
                return;
            }
        };
        if let Err(error) = record_hold_watch(&self.pool, namespace, since, now).await {
            tracing::warn!(target: DISPATCH_TARGET, %error, "hold watch not recorded");
        }
        // Source custody has its own bounded window, independent of delivery's
        // day-long hold watch and preserved across server restarts.
        if let Err(error) = self
            .settlement
            .release_unavailable_source(self.namespace.owner_user_id)
            .await
        {
            tracing::warn!(target: DISPATCH_TARGET, %error, "source custody reconciliation deferred");
        }
        let after = limits.hold_followup_interval_ms as i64;
        let owner = self.namespace.owner_user_id;
        match expire_hold(&*self.settlement, &self.pool, owner, now, (after, since)).await {
            Ok(Some(task)) => {
                tracing::info!(target: DISPATCH_TARGET, %task, "delivery hold expired; its merged pull request was recorded or the task returned to an agent")
            }
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(target: DISPATCH_TARGET, %error, "expired delivery hold not ended")
            }
        }
        self.settle_recorded_merges(now).await;
        let Some(cutoff) = hold_expiry_cutoff(now, after, since) else {
            return;
        };
        for task in (self.settlement.release_stopped(owner, cutoff).await).unwrap_or_default() {
            tracing::info!(target: DISPATCH_TARGET, %task, "stopped attempt's hold expired; its task was released to run again")
        }
    }
    /// Task a013e310: a result whose merge a still running playbook merge
    /// recorded is settled from that merge, and the operation then closes.
    async fn settle_recorded_merges(&self, now: i64) {
        use aq_playbook_domain::delivery_decisions::{
            RECORDED_MERGE_GRACE_MS, settle_recorded_merges,
        };
        let before = now.saturating_sub(RECORDED_MERGE_GRACE_MS);
        match settle_recorded_merges(&*self.settlement, &self.pool, now, before).await {
            Ok(tasks) => tasks.iter().for_each(|task| tracing::info!(target: DISPATCH_TARGET, %task, "a recorded merge settled its stuck result")),
            Err(error) => tracing::warn!(target: DISPATCH_TARGET, %error, "recorded merges not settled"),
        }
    }
    async fn announce_results(
        &self,
        host: &super::host_adapters::HostPorts,
        owner: &RuntimeOwner,
        limit: u32,
    ) -> Result<usize> {
        use aq_playbook_domain::delivery_store as store;
        let (limits, _) = aq_role_settings::delivery_limits(&self.pool)
            .await
            .map_err(|_| Error::Unknown)?;
        let (now, ns_key) = (
            self.now()?,
            (self.namespace.namespace_id, self.namespace.generation),
        );
        let mut tx = self.tx().await?;
        self.runtime(&self.namespace_locked(&mut tx).await?, owner)?;
        let project = (!(self.installation_routing || cfg!(feature = "scoped_playbooks")))
            .then_some(self.namespace.project_id);
        let planned = store::plan(
            &mut tx,
            ns_key,
            (&*self.delivery, host.delivery_ops.as_ref()),
            project,
            limit,
            now,
            &limits,
        )
        .await?;
        let namespace = ns_key.0;
        for failed in &planned.failed {
            let (task, result) = failed
                .pending
                .map_or((None, None), |p| (Some(p.task_id), Some(p.result_id)));
            tracing::warn!(target: DISPATCH_TARGET, %namespace, task = ?task, result = ?result,
                error = %failed.error, "delivery dispatch could not check a result; it goes behind the others");
        }
        let contract = self.registry().events["aq.work.result_ready"].clone();
        let (due, waiting) = (planned.due.len(), planned.waiting);
        // Results waiting with none due always say what they wait for: the
        // tick line (kept for `platform.diagnostics`) names the reasons and
        // the earliest clock wake.
        let (wakes, next_wake_ms) = (planned.wake_summary(), planned.next_wake_ms());
        let (mut count, mut skipped, mut failures) = (0, 0, planned.failed.len());
        for d in planned.due {
            let p = d.pending;
            match self.result_event(host, &d, ns_key, now, &contract).await {
                Ok(Some((id, event))) => {
                    if !self.delivery.lock_announcement(&mut tx, &p).await? {
                        store::checked(&mut tx, p.task_id, now).await?;
                        skipped += 1;
                        continue;
                    }
                    self.queue_occurrence(&mut tx, id, &event).await?;
                    store::sent(&mut tx, &d, now, id).await?;
                    tracing::info!(target: DISPATCH_TARGET, %namespace, task = %p.task_id,
                        result = %p.result_id, attempt = %p.attempt_id, project = %p.project_id,
                        event = %id, redispatch = ?d.redispatch, external_merge = ?d.external_merge,
                        "delivery dispatch claimed a result: aq.work.result_ready queued");
                    count += 1;
                }
                Ok(None) => {
                    store::checked(&mut tx, p.task_id, now).await?;
                    tracing::info!(target: DISPATCH_TARGET, %namespace, task = %p.task_id,
                        result = %p.result_id, "delivery dispatch skipped a result: its Graph task is missing or not active");
                    skipped += 1;
                }
                Err(error) => {
                    store::checked(&mut tx, p.task_id, now).await?;
                    tracing::warn!(target: DISPATCH_TARGET, %namespace, task = %p.task_id,
                        result = %p.result_id, %error,
                        "delivery dispatch could not announce a result; it goes behind the others");
                    failures += 1;
                }
            }
        }
        tx.commit().await?;
        tracing::debug!(target: DISPATCH_TICK_TARGET, %namespace, due, waiting, %wakes,
            next_wake_ms = ?next_wake_ms, announced = count, skipped, failed = failures,
            "delivery dispatch tick: aq.work.result_ready");
        if failures > 0 {
            return Err(Error::Unknown);
        }
        Ok(count)
    }
    /// The `aq.work.result_ready` of `d`, valid against the registry; `None`
    /// when its Graph task is gone or no longer active.
    async fn result_event(
        &self,
        host: &super::host_adapters::HostPorts,
        d: &aq_playbook_domain::delivery_store::Due,
        ns_key: (Uuid, i64),
        now: i64,
        contract: &aq_playbook_host::model::EventContract,
    ) -> Result<Option<(Uuid, EventEnvelope)>> {
        let p = &d.pending;
        let Some(node) = host.graph.node(p.workspace_id, p.task_id).await? else {
            return Ok(None);
        };
        let Some((id, event)) = d.event(&node, ns_key, now, contract)? else {
            return Ok(None);
        };
        aq_playbook_host::model::validate_event(&event, self.registry())
            .map_err(|_| Error::Invalid)?;
        Ok(Some((id, event)))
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
        let only = (!(self.installation_routing || cfg!(feature = "scoped_playbooks")))
            .then_some(ns.project_id);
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
    /// Epic research-loops: one `aq.research.round_started` for each round
    /// a loop started since the last pass (`research.loop.start`,
    /// `research.round.start`), for the loops of this namespace's project, or
    /// of every project when it serves the installation.
    #[cfg(feature = "research_loops")]
    pub async fn collect_round_started(&self, owner: &RuntimeOwner, limit: u32) -> Result<usize> {
        use aq_research::rounds;
        let name = aq_playbook_host::RESEARCH_ROUND_STARTED;
        let Some(contract) = aq_playbook_host::served_event(self.registry(), name).cloned() else {
            return Ok(0);
        };
        if self.host.is_none() {
            return Ok(0);
        }
        let (now, ns) = (self.now()?, &self.namespace);
        let mut tx = self.tx().await?;
        self.runtime(&self.namespace_locked(&mut tx).await?, owner)?;
        let only = (!(self.installation_routing || cfg!(feature = "scoped_playbooks")))
            .then_some(ns.project_id);
        let due = rounds::due(&mut tx, only, limit).await?;
        for round in &due {
            let key = format!("{}/{}", round.loop_id, round.round);
            let id = aq_playbook_domain::stable_id(name, ns.namespace_id, ns.generation, &key)?;
            let event = EventEnvelope {
                producer: "aq.host.bridge@1".into(),
                event_id: id.to_string(),
                contract: ContractRef {
                    name: contract.name.clone(),
                    fingerprint: contract.fingerprint().map_err(|_| Error::Invalid)?,
                },
                scope: "project".into(),
                correlation: Default::default(),
                subject: None,
                revision: None,
                causation: None,
                occurred_at_ms: Some(now),
                observed_at_ms: Some(now),
                payload: round.payload(),
            };
            self.queue_occurrence(&mut tx, id, &event).await?;
            let at = chrono::DateTime::from_timestamp_millis(now).ok_or(Error::Invalid)?;
            rounds::announced(&mut tx, round.loop_id, round.round, at).await?;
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
        aq_playbook_host::validate_served_event(event, self.registry())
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
