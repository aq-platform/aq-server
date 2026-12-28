use super::*;

pub(super) fn open<S: Storage>(
    shared: &Shared,
    namespace: String,
    store: S,
) -> Result<Engine<S>, Error> {
    open_as(shared, namespace, store, uuid::Uuid::new_v4().to_string())
}

fn open_as<S: Storage>(
    shared: &Shared,
    namespace: String,
    store: S,
    owner: String,
) -> Result<Engine<S>, Error> {
    let mut engine = Engine::new(store, namespace, owner).map_err(engine_error)?;
    engine.config = shared.limits.engine.clone();
    let state = engine.snapshot().map_err(engine_error)?;
    if state
        .artifacts
        .values()
        .any(|a| !accepts_base(&shared.registry, &a.content.registry))
    {
        let _ = engine.release();
        return Err(Error::Invalid);
    }
    let mut stale_artifacts = BTreeSet::new();
    for (digest, artifact) in &state.artifacts {
        remember_contracts(shared, &artifact.content.registry);
        if !plugins_match(&shared.registry, &artifact.content.registry) {
            stale_artifacts.insert(digest.clone());
        }
    }
    let _ = shared.stale_artifacts.set(stale_artifacts);
    if let Some(policy) = shared
        .limits
        .engine_retention
        .changed(&state.retention.policy)
        && let Err(error) = engine.set_retention_policy(policy)
    {
        let _ = engine.release();
        return Err(engine_error(error));
    }
    Ok(engine)
}

pub(super) fn host<S: Storage, H: DomainHost>(
    engine: &Engine<S>,
    shared: &Shared,
    host_factory: impl FnOnce(AcquiredOwner) -> Result<H, Error>,
) -> Result<H, Error> {
    // Probe only interface support at startup, through the actual
    // acquired Engine. Never retain the returned current metadata.
    match engine.inspect_catalog(&runner::CatalogQuery::first(
        runner::CatalogKind::Definitions,
        1,
    )) {
        Ok(_) => {
            shared.catalog_supported.store(true, Ordering::Release);
        }
        Err(runner::CatalogError::Unsupported) => {}
        Err(error) => {
            return Err(engine_error(error));
        }
    }
    host_factory(AcquiredOwner {
        namespace: engine.namespace.clone(),
        incarnation: engine.owner.clone(),
    })
}

impl Shared {
    fn next(&self) -> Option<Envelope> {
        let mut q = self.queues.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if q.closing {
                q.clear();
                break None;
            }
            // Reads are served ahead of queued work: an inspection waits for
            // the operation in progress only, never for the work queue.
            let next = q.control.pop_front();
            if let Some(e) = next
                .or_else(|| q.read.pop_front())
                .or_else(|| q.work.pop_front())
            {
                break Some(e);
            }
            q = self.wake.wait(q).unwrap_or_else(|e| e.into_inner());
        }
    }
    pub(super) fn serve<S: Storage>(
        &self,
        engine: &mut Engine<S>,
        host: &mut impl DomainHost,
        factory: &mut impl FnMut() -> Result<S, Error>,
    ) {
        while let Some(envelope) = self.next() {
            match self.handle(engine, host, envelope) {
                Handled::Stop => break,
                Handled::Failed => self.reacquire(engine, factory),
                Handled::Done => {}
            }
        }
        {
            let mut q = self.queues.lock().unwrap_or_else(|e| e.into_inner());
            q.closing = true;
            q.clear();
        }
    }
    /// A failed operation whose storage session no longer answers left the
    /// namespace on no live session: take it again on a new one under the
    /// same owner. The namespace's session advisory lock refuses the new
    /// session while the old one lives, so only an ended session is replaced.
    fn reacquire<S: Storage>(
        &self,
        engine: &mut Engine<S>,
        factory: &mut impl FnMut() -> Result<S, Error>,
    ) {
        if engine
            .store
            .transition_v1_support(&engine.namespace)
            .is_ok()
        {
            return;
        }
        let (namespace, owner) = (engine.namespace.clone(), engine.owner.clone());
        match factory().and_then(|store| open_as(self, namespace, store, owner)) {
            Ok(fresh) => {
                *engine = fresh;
                self.reacquired.fetch_add(1, Ordering::AcqRel);
                tracing::warn!("playbook engine session was lost; the namespace is taken again");
            }
            Err(error) => {
                tracing::warn!(%error, "playbook engine session was lost; taking the namespace again failed")
            }
        }
    }
    fn handle<S: Storage>(
        &self,
        engine: &Engine<S>,
        host: &mut impl DomainHost,
        envelope: Envelope,
    ) -> Handled {
        let stop = matches!(
            &envelope,
            Envelope::Operation {
                request: Request::Stop,
                ..
            }
        );
        if stop {
            self.catalog_supported.store(false, Ordering::Release);
        }
        match envelope {
            Envelope::Operation { request, reply } => {
                let result = if stop {
                    engine.release().map(|_| Value::Null).map_err(engine_error)
                } else {
                    operations::execute(engine, host, request, self)
                };
                // A size failure after a commit is unknown, never 'not applied'.
                let result = result.and_then(|v| {
                    if bounded_json(&v, self.limits.response_bytes) {
                        Ok(v)
                    } else {
                        Err(Error::Unknown)
                    }
                });
                let failed = result.is_err();
                let _ = reply.send(result);
                if stop {
                    return Handled::Stop;
                }
                if failed {
                    return Handled::Failed;
                }
            }
            Envelope::ActiveArtifacts { bindings, reply } => {
                let result = engine.snapshot().map_err(engine_error).and_then(|state| {
                    let selected = bindings.into_iter().filter_map(|binding| {
                        let activation = state.bindings.get(&binding)?;
                        Some((binding, state.artifacts.get(&activation.artifact)))
                    });
                    let artifacts = selected
                        .map(|(binding, artifact)| Ok((binding, artifact.ok_or(Error::Unknown)?)))
                        .collect::<Result<std::collections::BTreeMap<_, _>, Error>>()?;
                    if !bounded_json(&artifacts, self.limits.response_bytes) {
                        return Err(Error::Unknown);
                    }
                    Ok(artifacts
                        .into_iter()
                        .map(|(binding, artifact)| (binding, artifact.clone()))
                        .collect())
                });
                let _ = reply.send(result);
            }
            Envelope::Catalog { query, reply } => {
                let result = engine
                    .inspect_catalog(&query)
                    .map_err(CatalogCallError::Catalog)
                    .and_then(|page| {
                        if serde_json::to_vec(&page)
                            .is_ok_and(|bytes| bytes.len() <= self.limits.response_bytes)
                        {
                            Ok(page)
                        } else {
                            Err(Error::Unknown.into())
                        }
                    });
                let _ = reply.send(result);
            }
        }
        Handled::Done
    }
}

enum Handled {
    Done,
    Failed,
    Stop,
}
