use super::*;

// A node the owner removed in worker settings is not a worker that needs attention.
const WORKERS: &str = "SELECT id,name,worker_version,protocol_version,enrolled_at,last_seen_at,revoked_at,xmin::text AS revision FROM nodes WHERE revoked_at IS NULL AND NOT EXISTS(SELECT 1 FROM worker_settings s WHERE s.kind='node' AND s.removed AND s.id=nodes.id::text) ORDER BY id LIMIT 101";
/// An offline worker is not attention (its own read, Agents/workers, shows it),
/// and its last admission deferral is no longer current.
fn offline(state: &AppState, w: &sqlx::postgres::PgRow) -> bool {
    let worker = crate::store::Node {
        id: w.get("id"),
        name: w.get("name"),
        worker_version: w.get("worker_version"),
        protocol_version: w.get::<i32, _>("protocol_version") as u32,
        enrolled_at: w.get("enrolled_at"),
        last_seen_at: w.get("last_seen_at"),
        revoked_at: w.get("revoked_at"),
    };
    let after = Duration::from_secs(state.config.workers.offline_after_secs);
    crate::admin_api::worker_status(&worker, (state.clock)(), after) == "offline"
}
/// An online worker whose machine has deferred sandbox admission for at least `after_ms` (the
/// Settings value `node-limits`), measured on the worker's own clock.
fn deferred(
    w: &sqlx::postgres::PgRow,
    deferral: Option<&(aq_swarm::machine::AdmissionDeferral, u64)>,
    after_ms: u64,
) -> Result<Option<AttentionItem>> {
    let Some((deferral, observed_at_ms)) = deferral else {
        return Ok(None);
    };
    if deferral.deferred_ms(*observed_at_ms) < after_ms {
        return Ok(None);
    }
    let hold = aq_swarm::assemble::sandbox_hold(
        &deferral.code,
        deferral.available_bytes,
        deferral.required_bytes,
    );
    let name: &str = w.get("name");
    let reason = format!(
        "{name} · {}. {}",
        hold.message,
        hold.remedy.unwrap_or_default()
    );
    let id: Uuid = w.get("id");
    Ok(Some(attention(
        AttentionKind::SandboxAdmissionDeferred,
        reference("worker", id, Revision(w.get("revision")).into()),
        None,
        AttentionDescription {
            title: "Worker cannot admit sandboxes",
            reason: &reason,
            since: Some(timestamp(deferral.since_ms)?),
        },
    )))
}
#[derive(Default)]
struct Activity {
    running: usize,
    recovering: usize,
    unknown_running: bool,
    per_project_running: BTreeMap<Uuid, u32>,
    workers: BTreeMap<Uuid, AttentionItem>,
}
impl OverviewRead<'_> {
    pub(super) async fn attempts(&self, installation: bool) -> Result<Contribution> {
        let state = &self.request.state;
        let runtime = &self.request.runtime;
        let ids = &self.ids;
        let truncated = self.truncated;
        let mut transaction = tx(runtime).await?;
        // Only an attempt that holds its task can be running or recovering; all
        // history here would fill the bounded sample with finished attempts.
        let rows = sqlx::query("SELECT attempt_id,node_id FROM execution_attempts WHERE holds_task AND (CASE WHEN kind='profiled_v1' THEN state#>>'{offer,manifest,bindings,project_id}' ELSE state#>>'{offer,spec,project_id}' END)=ANY($1) ORDER BY attempt_id LIMIT 101")
        .bind(ids.iter().map(ToString::to_string).collect::<Vec<_>>()).fetch_all(&mut *transaction).await?;
        let more = truncated || rows.len() > MEMBERS;
        let mut c = Contribution::default();
        let mut activity = Activity::default();
        for row in rows.iter().take(MEMBERS) {
            activity.observe(self, &mut transaction, row).await?;
        }
        transaction.commit().await?;
        c.sources.push(source(
            "attempts",
            None,
            SourceSample {
                at: stamp(state)?,
                count: rows.len().min(MEMBERS),
                truncated: more,
            },
            None,
        )?);
        // Across all projects, a worker deferring sandbox admission past the
        // node-limits Setting is attention. Offline workers are not (2026-12-09).
        if installation {
            let nodes_more = activity.worker_inventory(self.request).await?;
            c.sources.push(source(
                "workers",
                None,
                SourceSample {
                    at: stamp(state)?,
                    count: activity.workers.len(),
                    truncated: nodes_more,
                },
                None,
            )?);
        }
        c.attention.extend(activity.workers.into_values());
        c.running = (!activity.unknown_running).then(|| total(activity.running, more));
        if activity.unknown_running {
            c.sources.push(unavailable(
                "running",
                "process_start_observation_unavailable",
            ));
        }
        c.recovering = Some(total(activity.recovering, more));
        c.per_project_running = activity.per_project_running;
        Ok(c)
    }
}

impl Activity {
    fn count(&mut self, state: &AppState, v: &authority::AuthorityView) -> Result<()> {
        if v.running_at(stamp(state)?) {
            self.running += 1;
            *self.per_project_running.entry(v.project_id).or_insert(0) += 1;
        } else if v.active_at(stamp(state)?).is_ok() {
            self.unknown_running = true;
        }
        let awaiting_retention =
            v.stopped && matches!(v.retention, Some(Retention::Pending | Retention::Unknown));
        let interrupted = matches!(v.status, Status::Cancelling | Status::Unknown);
        let pending_recovery = interrupted || awaiting_retention;
        if v.holds_task && pending_recovery {
            self.recovering += 1;
        }
        Ok(())
    }
    async fn observe(
        &mut self,
        read: &OverviewRead<'_>,
        transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        row: &sqlx::postgres::PgRow,
    ) -> Result<()> {
        let state = &read.request.state;
        let node = row.get("node_id");
        let attempt = row.get("attempt_id");
        let v = authority::read_attempt(state, transaction, node, attempt, Policy::IdentityOnly)
            .await
            .map_err(|_| Error::Unavailable)?;
        if !read.ids.contains(&v.project_id) {
            return Err(Error::Unavailable);
        }
        self.count(state, &v)
    }
    async fn worker_inventory(&mut self, request: &DashboardRequest) -> Result<bool> {
        let (state, runtime, _) = request.parts();
        let mut transaction = tx(runtime).await?;
        let rows = sqlx::query(WORKERS).fetch_all(&mut *transaction).await?;
        let ids: Vec<Uuid> = rows.iter().take(MEMBERS).map(|w| w.get("id")).collect();
        let deferrals = aq_swarm::machine::deferrals(&mut transaction, &ids, stamp(state)?).await?;
        let limits = aq_role_settings::node_limits(&mut transaction).await?.0;
        transaction.commit().await?;
        let nodes_more = rows.len() > MEMBERS;
        for w in rows.iter().take(MEMBERS) {
            let id: Uuid = w.get("id");
            if offline(state, w) {
                continue;
            }
            if let Some(item) = deferred(
                w,
                deferrals.get(&id),
                limits.admission_deferral_attention_ms,
            )? {
                self.workers.insert(id, item);
            }
        }
        Ok(nodes_more)
    }
}
