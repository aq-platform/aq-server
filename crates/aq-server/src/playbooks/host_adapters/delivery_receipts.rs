//! Narrow recovery of a pre-project-marker completion already accepted by
//! the home project with no listeners. Never deliver that event again.
use super::*;

impl Service {
    /// A lost completion may settle a tracked effect after its join timed
    /// out. The runner keeps the chosen return, including any policy hold.
    pub(in crate::playbooks) async fn retained_delivery_completion(
        &self,
        owner: &RuntimeOwner,
        root: &str,
        command: HostIntent<'_>,
        pinned: &aq_playbook_host::model::EventContract,
    ) -> Result<HostResult> {
        let intent = command.intent;
        let project = self.project_id();
        let operation = self.operation(intent)?;
        let handle = operation.to_string();
        let contract = self
            .registry()
            .events
            .get("aq.delivery.completed")
            .ok_or(Error::Invalid)?;
        if !self.profile.is_delivery()
            || pinned != &aq_playbook_host::project_scopes::event(contract.clone())
            || !pinned.trusted_producers.contains("aq.host.bridge@1")
            || project == self.namespace.project_id
            || intent.authority.scope != aq_playbook_authoring::scoped_activations::scope(project)
            || intent.handle.as_ref() != Some(&handle)
            || !aq_playbook_host::ASYNC_DELIVERY_COMMANDS.contains(&intent.command.name.as_str())
        {
            return Err(Error::Forbidden);
        }
        // Verify the current owner and the original command, input, grant
        // revision and authority against the retained effect identity.
        let (mut tx, stage, _) = self.begin(Some(owner), command).await?;
        let Some(Stage::Retained(admission)) = stage else {
            return Err(Error::Unknown);
        };
        if admission.outcome != "accepted" || admission.output != json!({"handle": handle}) {
            return Err(Error::Conflict);
        }
        self.grant_locked(
            &mut tx,
            GrantRevision::new(command.grant, command.revision),
            true,
        )
        .await?;
        let id = stable_id(
            &format!("aq.playbook.{}.completion", intent.command.name),
            self.namespace.namespace_id,
            self.namespace.generation,
            &intent.id,
        )?;
        // The root received exactly this result. Both the trusted operation
        // ledger and the sealed event must agree; neither alone suffices.
        let row = sqlx::query(
            "SELECT c.*,o.status AS outcome,o.output FROM playbook_effects e
             JOIN playbook_project_grants g ON g.grant_id=e.grant_id
             JOIN playbook_host_operations o USING(namespace_id,generation,intent_id,operation_id,command_name)
             JOIN playbook_outbox c USING(namespace_id,generation)
             WHERE e.namespace_id=$1 AND e.generation=$2 AND e.intent_id=$3 AND e.run_id=$4
               AND e.operation_id=$5 AND e.grant_id=$6 AND e.grant_revision=$7
               AND e.command_fingerprint=$8 AND e.input_digest=$9 AND e.status='accepted'
               AND o.completed_at_ms IS NOT NULL AND NOT (o.request ? '_aq_project_id')
               AND o.request#>>'{result_ready,project_id}'=$10
               AND EXISTS (SELECT 1 FROM playbook_outbox r WHERE r.namespace_id=e.namespace_id
                   AND r.generation=e.generation AND r.producer='aq.host.bridge@1'
                   AND r.status='engine_accepted' AND r.engine_receipt->'runs' ? $11
                   AND r.engine_receipt->>'project_id'=$10
                   AND r.engine_receipt->'result_ready'=o.request->'result_ready')
               AND c.event_id=$12 AND c.epoch=0 AND c.producer='aq.host.bridge@1'
               AND c.status='engine_accepted' AND c.fanout_complete
               AND c.engine_receipt @> $13")
            .bind(self.namespace.namespace_id).bind(self.namespace.generation)
            .bind(&intent.id).bind(&intent.run).bind(operation)
            .bind(command.grant).bind(command.revision)
            .bind(intent.command.fingerprint().map_err(|_| Error::Invalid)?).bind(&intent.input_digest)
            .bind(project.to_string()).bind(root).bind(id)
            .bind(json!({"project_id":self.namespace.project_id,"destinations":0}))
            .fetch_optional(&mut *tx).await?.ok_or(Error::Unknown)?;
        let receipt: Value = row.try_get("engine_receipt")?;
        let event_digest: String = row.try_get("event_digest")?;
        let aad = self.aad("aq.playbooks.outbox", id, &event_digest)?;
        let bytes = self
            .keys
            .open(&aad, &Self::sealed_outbox(&row))
            .map_err(|_| Error::Unknown)?;
        let event: EventEnvelope = serde_json::from_slice(&bytes)?;
        let outcome: String = row.try_get("outcome")?;
        let output: Value = row.try_get("output")?;
        if receipt["runs"] != json!([])
            || receipt["key"] != digest(&(&event.producer, 0_u64, &event.event_id))?
            || digest(&event)? != event_digest
            || event.producer != "aq.host.bridge@1"
            || event.scope != "project"
            || event.event_id != id.to_string()
            || event.contract.name != "aq.delivery.completed"
            || event.causation.as_ref() != Some(&intent.id)
            || event.correlation.get("operation") != Some(&handle)
            || event.payload != json!({"outcome":outcome, "output":output})
        {
            return Err(Error::Conflict);
        }
        aq_playbook_host::model::validate_event(&event, self.registry())
            .map_err(|_| Error::Invalid)?;
        let asynchronous = intent.command.asynchronous.as_ref().ok_or(Error::Invalid)?;
        asynchronous
            .completion
            .validate(&event.payload)
            .map_err(|_| Error::Invalid)?;
        self.validated(intent, &outcome, &output)?;
        tx.commit().await?;
        Ok(HostResult { outcome, output })
    }
}
