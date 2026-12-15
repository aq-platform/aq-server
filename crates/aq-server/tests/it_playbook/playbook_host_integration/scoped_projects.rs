use super::*;
use aq_playbook_host::model::{ContractRef, EventEnvelope};
use aq_server::playbooks::host_adapters::{
    JudgmentProvider, JudgmentReply, JudgmentRequest, ProviderFailure,
};

struct Projects {
    bindings: BTreeMap<Uuid, IntegrationBinding>,
    base: Arc<FakeIntegration>,
    credentials: Mutex<Vec<(Uuid, Uuid)>>,
}
#[async_trait::async_trait]
impl Integration for Projects {
    async fn binding(&self, _: Uuid, project: Uuid) -> Result<Option<IntegrationBinding>> {
        Ok(self.bindings.get(&project).cloned())
    }
    async fn prepare(&self, call: &PrepareCall) -> Result<PrepareReply> {
        self.base.prepare(call).await
    }
    async fn publish(&self, _: &PublishCall) -> Result<PublishReply> {
        panic!("unexpected publish")
    }
    async fn reconcile(&self, _: &ReconcileCall) -> Result<ReconcileReply> {
        panic!("unexpected reconcile")
    }
    async fn review(&self, _: Uuid, _: Uuid, _: Uuid) -> Result<Option<ReviewEvidence>> {
        Ok(None)
    }
}
#[async_trait::async_trait]
impl JudgmentProvider for Projects {
    fn credential_profile(&self, workspace: Uuid, project: Uuid) -> Option<String> {
        self.credentials.lock().unwrap().push((workspace, project));
        Some(format!("profile/{project}"))
    }
    async fn complete(
        &self,
        request: &JudgmentRequest,
    ) -> std::result::Result<JudgmentReply, ProviderFailure> {
        assert!(
            self.bindings
                .keys()
                .any(|p| request.credential_profile == format!("profile/{p}"))
        );
        Err(ProviderFailure::Unavailable)
    }
}

#[tokio::test]
async fn two_event_projects_resolve_their_own_repository_and_credentials() {
    let f = common::profiled::fixture().await;
    common::profiled::insert(&f).await;
    let base = fake(&[], false);
    let home = f.selection.lineage.project_id;
    let other = Uuid::new_v4();
    let other_workspace = Uuid::new_v4();
    let mut binding = base.binding.lock().unwrap().clone().unwrap();
    let first_repository = binding.repository_id;
    let mut bindings = BTreeMap::from([(home, binding.clone())]);
    binding.repository_id = Uuid::new_v4();
    let second_repository = binding.repository_id;
    bindings.insert(other, binding);
    let ports = Arc::new(Projects {
        bindings,
        base: base.clone(),
        credentials: Mutex::default(),
    });
    let namespace = Namespace {
        namespace_id: Uuid::new_v4(),
        generation: 1,
        name: "scoped-event-projects".into(),
        workspace_id: f.selection.lineage.workspace_id,
        project_id: home,
        owner_user_id: f.actor,
    };
    let keys = Arc::new(super::super::playbook_fixtures::keyring());
    let service = Service::new_host2(
        &f.state,
        namespace.clone(),
        keys.clone(),
        CatalogProfile::Host10,
        Arc::new(FakeGraph),
        None,
        Some(ports.clone()),
        Some(ports.clone()),
    )
    .await
    .unwrap();
    service.initialize(f.actor).await.unwrap();
    let now = (f.state.clock)().timestamp_millis();
    let grant = Uuid::new_v4();
    let scope = GrantScope {
        workspace_id: namespace.workspace_id,
        project_id: home,
        recipients: vec![],
        capabilities: BTreeSet::from(
            aq_server::playbooks::review_domain::HOST9_CAPABILITIES.map(String::from),
        ),
    };
    service
        .grant(f.actor, grant, scope.clone(), now + 10_000)
        .await
        .unwrap();
    let runtime = service.adopt_runtime(Uuid::new_v4(), 0).await.unwrap();
    let h = Host {
        service,
        runtime,
        grant,
        scope,
        now,
        profile: CatalogProfile::Host10,
    };
    let pool = f.db.pool().await;
    sqlx::query("INSERT INTO project_execution_bindings(project_id,revision,binding,validated_at_ms,binding_observation) SELECT $2,revision,jsonb_set(jsonb_set(binding,'{project_id}',to_jsonb($2::uuid)),'{graph_workspace_id}',to_jsonb($3::uuid)),validated_at_ms,binding_observation FROM project_execution_bindings WHERE project_id=$1")
        .bind(home).bind(other).bind(other_workspace).execute(&pool).await.unwrap();
    for (index, project) in [home, other].into_iter().enumerate() {
        let id = Uuid::new_v4();
        let task_id = Uuid::new_v4();
        let event = EventEnvelope {
            producer: "aq.host.bridge@1".into(),
            event_id: id.to_string(),
            contract: ContractRef {
                name: "aq.work.result_ready".into(),
                fingerprint: h.profile.registry().events["aq.work.result_ready"]
                    .fingerprint()
                    .unwrap(),
            },
            scope: "project".into(),
            correlation: BTreeMap::new(),
            subject: Some(task_id.to_string()),
            revision: Some(1),
            causation: None,
            occurred_at_ms: None,
            observed_at_ms: Some(now),
            payload: json!({"project_id":project,"task_id":task_id,"attempt_id":Uuid::new_v4(),"result_id":Uuid::new_v4(),"version":1}),
        };
        let run = format!("event-sha256:{}", (index + 1).to_string().repeat(64));
        aq_playbook_host::model::validate_event(&event, &h.profile.registry()).unwrap();
        let event_digest = digest(&event).unwrap();
        let aad = aq_playbook_host::model::canonical_bytes(&(
            "aq.playbooks.outbox",
            1,
            namespace.namespace_id,
            namespace.generation,
            id,
            &event_digest,
        ))
        .unwrap();
        let sealed = keys
            .seal(
                &aad,
                &aq_playbook_host::model::canonical_bytes(&event).unwrap(),
            )
            .unwrap();
        sqlx::query("INSERT INTO playbook_outbox(namespace_id,generation,producer,epoch,event_id,event_digest,sealed_version,key_id,nonce,ciphertext,created_at_ms,status,engine_receipt) VALUES($1,1,'aq.host.bridge@1',0,$2,$3,1,$4,$5,$6,$7,'pending',$8)")
            .bind(namespace.namespace_id).bind(id).bind(event_digest).bind(sealed.key_id).bind(sealed.nonce).bind(sealed.ciphertext).bind(now).bind(json!({"project_id":project})).execute(&pool).await.unwrap();
        let key = digest(&(&event.producer, 0_u64, &event.event_id)).unwrap();
        h.service
            .acknowledge_event(
                &h.runtime,
                id,
                aq_playbook_host::runner::EventDisposition {
                    key,
                    duplicate: false,
                    destinations: 1,
                },
                false,
            )
            .await
            .unwrap();
        h.service
            .record_delivery_runs(&h.runtime, id, &event, &json!([run]))
            .await
            .unwrap();
        let mut intent = h.intent(&format!("prepare-{index}"), "candidate.prepare", json!({"base":{"id":format!("sha1:{}", "a".repeat(40)),"revision":0},"sources":[{"id":format!("aq.source/{}",Uuid::from_u128(7)),"revision":1}]}));
        intent.run = run.clone();
        assert_eq!(
            h.service
                .host_dispatch(&h.runtime, grant, 1, &intent)
                .await
                .unwrap()
                .outcome,
            "prepared"
        );
        let input = json!({"budget":{"deadline_ms":60000,"max_cost_microunits":50000,"max_input_tokens":8192,"max_output_tokens":512},"context":{"artifacts":[],"text":"Context"},"output":{"choices":["yes"],"rationale_max_bytes":2048},"question":"Ready?","subject":{"id":"candidate-subject","revision":1}});
        let mut intent = h.intent(&format!("judgment-{index}"), "judgment.request", input);
        intent.run = run.clone();
        assert_eq!(
            h.service
                .host_dispatch(&h.runtime, grant, 1, &intent)
                .await
                .unwrap()
                .outcome,
            "accepted"
        );

        // Routing judgments also finish asynchronously. The unavailable
        // provider must still produce exactly one answer for this caller.
        let input = json!({
            "subject":{"id":task_id,"revision":1},
            "question":"Classify this task for routing.",
            "context":{"items":[{"label":"Title","text":"Fix rounding"}]},
            "fields":[{"id":"risk","description":"Risk","choices":["low","high"]}],
            "flags":[{"id":"narrow","description":"Touches one module."}],
            "rationale_max_bytes":200,
            "budget":{"deadline_ms":120000,"max_output_tokens":2048}
        });
        let mut assess = h.intent(&format!("assess-{index}"), "judgment.assess", input);
        assess.run = run;
        let result = h
            .service
            .host_dispatch(&h.runtime, grant, 1, &assess)
            .await
            .unwrap();
        assert_eq!(result.outcome, "accepted");
        let event = stable_id(
            "aq.playbook.judgment.assess.completion",
            namespace.namespace_id,
            namespace.generation,
            &assess.id,
        )
        .unwrap();
        let saved = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let pair: Option<(String,String)> = sqlx::query_as(
                    "SELECT op.request->>'_aq_project_id',o.engine_receipt->>'project_id'
                     FROM playbook_host_operations op JOIN playbook_outbox o USING(namespace_id,generation)
                     WHERE op.intent_id=$1 AND o.event_id=$2 AND op.status='failed'"
                ).bind(&assess.id).bind(event).fetch_optional(&pool).await.unwrap();
                if let Some(pair) = pair {
                    break pair;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        }).await.unwrap();
        assert_eq!(saved, (project.to_string(), project.to_string()));
        let replay = h
            .service
            .host_dispatch(&h.runtime, grant, 1, &assess)
            .await
            .unwrap();
        assert_eq!(replay.output, result.output);
    }
    assert_eq!(
        base.prepares
            .lock()
            .unwrap()
            .iter()
            .map(|c| c.repository_id)
            .collect::<Vec<_>>(),
        vec![first_repository, second_repository]
    );
    assert_eq!(
        *ports.credentials.lock().unwrap(),
        vec![(namespace.workspace_id, home), (other_workspace, other)]
    );
}
