//! The internal work service (spec 0012 §3, §4, §8): turning a request into a
//! task, the in-server loop that runs API candidates and moves failures on to
//! a supervisor or the owner, and waiting for a task to finish. The server
//! builds one [`Service`] from its pool, clock, registry and
//! `[internal_work]` config, and gives it the way to tell a supervisor.
//!
//! Internal work is outside swarm capacity: nothing here reads the swarm
//! settings, the provider mask or the availability switch.
use crate::*;
use aq_intelligence_config::LoadedRegistry;
use aq_selection::AvailabilityObservation;
use sqlx::PgPool;
use std::{future::Future, pin::Pin, sync::Arc, time::Duration};

/// The current time in Unix milliseconds.
pub type Now = Arc<dyn Fn() -> i64 + Send + Sync>;

/// Tells a supervisor: the project's when `project` is set (the global one
/// when that project has none), else the global supervisor. The server sends
/// it as a message in that supervisor's conversation and answers its id.
pub type NotifySupervisor = Arc<
    dyn Fn(
            Option<Uuid>,
            String,
        ) -> Pin<Box<dyn Future<Output = std::result::Result<Uuid, String>> + Send>>
        + Send
        + Sync,
>;

/// How many API tasks the in-server loop runs at once, so that one slow
/// provider call does not hold up the tasks queued behind it.
pub const API_CONCURRENCY: usize = 4;
/// How long API attempts in flight at stop get to record what they got.
pub const STOP_DRAIN: Duration = Duration::from_secs(3);
/// The failure detail of an API candidate of agent work.
pub const AGENT_NEEDS_LOGIN: &str = "agent work runs only on a logged-in harness";

pub struct Service {
    pool: PgPool,
    now: Now,
    api: ApiBackend,
    registry: Option<Arc<LoadedRegistry>>,
    poll: Duration,
    enabled: bool,
    /// Who claims tasks: this server process.
    runner: String,
    notify: Option<NotifySupervisor>,
}

impl Service {
    /// No `[internal_work]` section means no API endpoints, the default poll
    /// interval, and the loop on.
    pub fn new(
        pool: PgPool,
        now: Now,
        config: Option<&InternalWorkConfig>,
        registry: Option<Arc<LoadedRegistry>>,
    ) -> Result<Self> {
        let config = config.cloned().unwrap_or_else(|| {
            serde_json::from_value(serde_json::json!({})).expect("every field has a default")
        });
        Ok(Self {
            pool,
            now,
            api: ApiBackend::new(config.api)?,
            registry,
            poll: Duration::from_millis(config.poll_ms),
            enabled: config.enabled,
            runner: format!("server/{}", Uuid::new_v4()),
            notify: None,
        })
    }

    /// How [`Service::escalate`] tells a supervisor. Without it a run still
    /// moves to `supervisor` and on to the owner when nobody answers.
    pub fn notify_supervisor(mut self, notify: NotifySupervisor) -> Self {
        self.notify = Some(notify);
        self
    }

    /// Settings (or the request's override) pick the profile; the profile
    /// resolves to candidates; the task is queued, or stored `no_candidate`.
    pub async fn submit(&self, request: &Request) -> Result<Uuid> {
        self.submit_as(Uuid::new_v4(), request).await
    }

    /// [`Service::submit`] under the caller's `id`. Submitting again with an
    /// id already stored makes no second task and returns the id.
    pub async fn submit_as(&self, id: Uuid, request: &Request) -> Result<Uuid> {
        request.validate()?;
        let (pool, now_ms) = (&self.pool, (self.now)());
        let candidates = self.resolve(request, now_ms).await?;
        let candidates = candidates.as_deref().map_err(String::as_str);
        store::Queue::at(pool, now_ms)
            .submit_as(id, request, candidates)
            .await
    }

    /// Settings (or the request's override) pick the profile; the profile
    /// resolves to candidates, or the reason there are none.
    async fn resolve(
        &self,
        request: &Request,
        now_ms: i64,
    ) -> Result<std::result::Result<Vec<Candidate>, String>> {
        let active = aq_role_settings::active_snapshot(&self.pool).await;
        let active = active.map_err(|error| match error {
            aq_role_settings::Error::Database(e) => Error::Database(e),
            _ => Error::Corrupt,
        })?;
        let Some(snapshot) = active.map(|a| a.snapshot) else {
            return Ok(Err("no roles and profiles are active".into()));
        };
        let profile = match &request.profile_override {
            Some(id) => id.clone(),
            None => {
                let levels = (snapshot.intelligence_profiles().map(|p| p.id.clone())).collect();
                let document = settings::document(&self.pool).await?;
                match settings::level_for(&document, request.purpose, &levels) {
                    Ok(id) => id,
                    Err(reason) => return Ok(Err(reason)),
                }
            }
        };
        let candidates = self.candidates(&snapshot, &profile, now_ms).await?;
        if request.agent.is_none() {
            return Ok(candidates);
        }
        // Agent work needs a harness with tools: an API candidate could only
        // fail, and would take a fallback's reserve from the budget.
        Ok(candidates.and_then(|candidates| {
            let logins: Vec<Candidate> = candidates
                .into_iter()
                .filter(|c| c.way == Way::Login)
                .collect();
            match logins.is_empty() {
                true => Err(format!(
                    "agent work needs a logged-in harness, and intelligence profile {profile:?} lists none"
                )),
                false => Ok(logins),
            }
        }))
    }

    /// Re-submits the stored request of a failed run ([`Request::for_retry`]:
    /// with at least [`crate::RETRY_MIN_DEADLINE_MS`]), resolving candidates
    /// afresh from Settings, and links the new run to it. A supervisor's retry
    /// counts as one of its [`SUPERVISOR_ATTEMPTS`] on the failed run, and the
    /// new run carries the count; anyone else's carries it unchanged.
    pub async fn retry(&self, id: Uuid, by_supervisor: bool) -> Result<Uuid> {
        let row = store::get(&self.pool, id)
            .await?
            .ok_or_else(|| Error::NotFound("Internal run not found".into()))?;
        if row.status != "failed" {
            return Err(Error::Conflict("Only a failed run can be retried".into()));
        }
        let supervisor_attempts = if by_supervisor {
            store::count_supervisor_attempt(&self.pool, id).await?
        } else {
            row.supervisor_attempts
        };
        let lineage = store::Lineage {
            retry_of: id,
            supervisor_attempts,
        };
        let now_ms = (self.now)();
        // A run recorded before the retry deadline existed carries 1 s.
        let request = row.request.for_retry();
        let candidates = self.resolve(&request, now_ms).await?;
        let candidates = candidates.as_deref().map_err(String::as_str);
        store::Queue::at(&self.pool, now_ms)
            .submit_retry(&request, candidates, lineage)
            .await
    }

    /// The `/escalate` of a supervisor: the owner gets the failed run, with
    /// the supervisor's diagnosis.
    pub async fn escalate_to_owner(&self, id: Uuid, diagnosis: &str) -> Result<()> {
        if diagnosis.trim().is_empty() || diagnosis.len() > MAX_DIAGNOSIS_BYTES {
            return Err(Error::Invalid("diagnosis must be 1 to 4000 bytes".into()));
        }
        store::mark_owner(&self.pool, id, diagnosis, (self.now)()).await
    }

    /// The escalation step (spec 0012 §8 steps 2 and 3): moves failed runs on
    /// with [`store::escalate_due`] and tells a supervisor once about each run
    /// now in its hands. Returns how many supervisors were told.
    pub async fn escalate(&self) -> Result<usize> {
        let moved = store::escalate_due(&self.pool, (self.now)()).await?;
        let mut told = 0;
        for row in moved {
            let Some(notify) = &self.notify else { continue };
            // A failed send is not repeated: the run waits in `supervisor`,
            // and silence takes it to the owner.
            // The notice's runs routes name no project, so under full access
            // only the global supervisor can follow them.
            let project = row
                .project_id
                .filter(|_| !cfg!(feature = "supervisor_full_access"));
            match notify(project, notice::supervisor(&row)).await {
                Ok(_) => told += 1,
                Err(error) => tracing::warn!(run = %row.id, %error, "telling a supervisor failed"),
            }
        }
        Ok(told)
    }

    /// A project supervisor's escalation (`supervisor.escalate`), told to the
    /// global supervisor; answers the message id.
    pub async fn escalate_decision(
        &self,
        project: Uuid,
        task: Option<Uuid>,
        decision: &str,
    ) -> Result<Uuid> {
        let known: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM project_execution_bindings WHERE project_id=$1)",
        )
        .bind(project)
        .fetch_one(&self.pool)
        .await?;
        if !known {
            return Err(Error::NotFound("No such project".into()));
        }
        let unavailable = || Error::Conflict("The global supervisor cannot be told now".into());
        let notify = self.notify.as_ref().ok_or_else(unavailable)?;
        let task = task.map_or(String::new(), |task| format!(", task {task}"));
        let body = format!(
            "Escalation from the project supervisor of project {project}{task}. The decision it needs, in its words:\n{decision}\n\nDecide what you can and act on it. When the decision is the owner's, escalate it with supervisor.owner_escalate (the project, the task, the exact decision and revision, your choices and recommendation) and tell the project supervisor. For an open AQ owner question or startup exception, use its decision ID and current revision, so the owner can answer it directly."
        );
        notify(None, body).await.map_err(|_| unavailable())
    }

    /// The candidates of `profile`, or why there are none.
    async fn candidates(
        &self,
        snapshot: &aq_profiles::roles::Snapshot,
        profile: &str,
        now_ms: i64,
    ) -> Result<std::result::Result<Vec<Candidate>, String>> {
        let Some(registry) = self.registry.as_deref() else {
            return Ok(Err("intelligence registry is not configured".into()));
        };
        if snapshot.intelligence(profile).is_none() {
            return Ok(Err(format!("no level {profile:?} exists")));
        }
        let observations: Vec<serde_json::Value> = sqlx::query_scalar(
            "SELECT observation FROM intelligence_observations ORDER BY scope_source_digest LIMIT 1024",
        )
        .fetch_all(&self.pool)
        .await?;
        let observations = observations
            .into_iter()
            .map(serde_json::from_value)
            .collect::<std::result::Result<Vec<AvailabilityObservation>, _>>()
            .map_err(|_| Error::Corrupt)?;
        let now = u64::try_from(now_ms).unwrap_or(0);
        let resolved = resolve(
            snapshot,
            registry,
            ObservedAt {
                observations: &observations,
                now_ms: now,
            },
            profile,
        );
        Ok(resolved
            .map(|resolved| resolved.candidates)
            .map_err(|_| format!("intelligence profile {profile:?} has no usable candidate")))
    }

    /// Reads the task every poll interval until it has an answer or a failure.
    /// Past the deadline plus [`SWEEP_GRACE_MS`] it sweeps itself, so a
    /// stopped, disabled or failing loop cannot leave the caller waiting.
    pub async fn wait(&self, id: Uuid) -> Result<Outcome> {
        let mut swept = false;
        loop {
            let row = store::get(&self.pool, id)
                .await?
                .ok_or_else(|| Error::NotFound("Internal task not found".into()))?;
            if matches!(row.status.as_str(), "answered" | "failed") {
                return row.outcome().ok_or(Error::Corrupt);
            }
            // Re-read straight after a sweep; sleep before sweeping again.
            swept = !swept && (self.now)() > row.deadline_at_ms + SWEEP_GRACE_MS;
            if swept {
                store::sweep(&self.pool, (self.now)()).await?;
            } else {
                tokio::time::sleep(self.poll).await;
            }
        }
    }

    pub async fn run(&self, request: &Request) -> Result<Outcome> {
        let id = self.submit(request).await?;
        self.wait(id).await
    }

    /// Runs one claimed API task end to end: the provider call, stopped at
    /// [`Claimed::stop_at_ms`], the answer check, then the answer or the
    /// candidate's failure.
    async fn attempt(&self, claimed: Claimed) -> Result<()> {
        let (pool, now) = (&self.pool, &self.now);
        let result = if claimed.budget_ms() == 0 {
            Err((Reason::DeadlineExceeded, DEADLINE_PASSED.to_owned()))
        } else if claimed.request.agent.is_some() {
            // An API call is one prompt; agent work needs a harness with tools.
            Err((Reason::ProviderUnavailable, AGENT_NEEDS_LOGIN.to_owned()))
        } else {
            // ApiBackend stops at the task deadline; this stops at the
            // candidate budget, counted from the claim, so the failure is
            // recorded here before the sweep would take it.
            let wait_ms = u64::try_from(claimed.stop_at_ms() - now()).unwrap_or(0);
            let sent = tokio::time::timeout(Duration::from_millis(wait_ms), self.api.run(&claimed));
            sent.await.unwrap_or_else(|_| {
                let detail = claimed.unanswered(&claimed.candidate.provider);
                Err((Reason::DeadlineExceeded, detail))
            })
        };
        let request = &claimed.request;
        let checked = result.and_then(|(raw, usage)| {
            validate::answer(&request.answer, &raw, request.max_output_bytes)
                .map(|answer| (answer, usage))
                .map_err(|detail| (Reason::InvalidOutput, detail))
        });
        let (id, index) = (claimed.id, claimed.candidate_index);
        match checked {
            Ok((answer, usage)) => {
                store::Queue::at(pool, now())
                    .complete(
                        store::CandidateAttempt::new(id, index),
                        &answer,
                        usage.as_ref(),
                    )
                    .await
            }
            Err((reason, detail)) => {
                store::Queue::at(pool, now())
                    .fail_candidate(store::CandidateAttempt::new(id, index), reason, &detail)
                    .await
            }
        }
    }

    /// The in-server loop, until `stop` turns true or its sender is gone. Two
    /// loops run side by side, so neither waits for the other: every poll
    /// interval the sweep and the escalation step run, and queued API tasks
    /// are claimed while fewer than [`API_CONCURRENCY`] run, each in its own
    /// task. It runs regardless of swarm availability, and with
    /// `enabled = false` it still sweeps and escalates but claims nothing.
    pub async fn serve(self: Arc<Self>, stop: tokio::sync::watch::Receiver<bool>) {
        tokio::join!(self.sweep_loop(stop.clone()), self.claim_loop(stop));
    }

    /// Sweeps and runs the escalation step every poll interval.
    async fn sweep_loop(&self, mut stop: tokio::sync::watch::Receiver<bool>) {
        while !*stop.borrow() {
            if let Err(error) = store::sweep(&self.pool, (self.now)()).await {
                tracing::warn!(?error, "internal work sweep failed");
            }
            if let Err(error) = self.escalate().await {
                tracing::warn!(?error, "internal work escalation failed");
            }
            tokio::select! {
                _ = tokio::time::sleep(self.poll) => {}
                changed = stop.changed() => if changed.is_err() { return },
            }
        }
    }

    /// Claims queued API tasks while fewer than [`API_CONCURRENCY`] run and
    /// runs each in its own task; looks again when one ends or after the
    /// poll interval. At stop the attempts in flight get [`STOP_DRAIN`] to
    /// record what they got, in a task of their own, since the server aborts
    /// this loop as it shuts down; the rest are dropped, and the sweep moves
    /// them on.
    async fn claim_loop(self: &Arc<Self>, stop: tokio::sync::watch::Receiver<bool>) {
        let mut running = tokio::task::JoinSet::new();
        self.claim_until_stop(stop, &mut running).await;
        if !running.is_empty() {
            tokio::spawn(async move {
                let ended = async { while running.join_next().await.is_some() {} };
                let _ = tokio::time::timeout(STOP_DRAIN, ended).await;
            });
        }
    }

    async fn claim_until_stop(
        self: &Arc<Self>,
        mut stop: tokio::sync::watch::Receiver<bool>,
        running: &mut tokio::task::JoinSet<Result<()>>,
    ) {
        while !*stop.borrow() {
            while self.enabled && running.len() < API_CONCURRENCY {
                let claimed =
                    store::Queue::at(&self.pool, (self.now)()).claim(Way::Api, &[], &self.runner);
                match claimed.await {
                    Ok(Some(claimed)) => {
                        let service = Arc::clone(self);
                        running.spawn(async move { service.attempt(claimed).await });
                    }
                    Ok(None) => break,
                    Err(error) => {
                        tracing::warn!(?error, "internal work claim failed");
                        break;
                    }
                }
            }
            tokio::select! {
                Some(ended) = running.join_next(), if !running.is_empty() => match ended {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => tracing::warn!(?error, "internal work attempt failed"),
                    Err(error) => tracing::warn!(?error, "internal work attempt panicked"),
                },
                _ = tokio::time::sleep(self.poll) => {}
                changed = stop.changed() => if changed.is_err() { return },
            }
        }
    }
}
