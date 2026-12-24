use super::*;

fn tables(state: &AppState) -> bool {
    since(state, 315)
}

fn since(_state: &AppState, _format: u32) -> bool {
    #[cfg(feature = "test-support")]
    return _state
        .store
        .fixture_profile
        .is_none_or(|version| version >= _format);
    #[cfg(not(feature = "test-support"))]
    true
}

/// Retain the task's leased commit under a recorded handle. The row precedes
/// the Git operation of the same ID, so a repeat after a crash or a lost reply
/// completes that operation instead of retaining the commit twice.
pub(super) async fn hold_lease(state: &AppState, parent: Parent<'_>) -> Result<Uuid> {
    let handle: Uuid = sqlx::query_scalar(
        "INSERT INTO task_lease_handles AS h
           (handle,task_id,repository_id,binding_generation,commit_oid,used_at_ms)
         VALUES ($1,$2,$3,$4,$5,$6)
         ON CONFLICT (task_id,repository_id,binding_generation,commit_oid) WHERE released_at_ms IS NULL
         DO UPDATE SET used_at_ms=GREATEST(h.used_at_ms,EXCLUDED.used_at_ms) RETURNING handle",
    )
    .bind(Uuid::new_v4())
    .bind(parent.task)
    .bind(parent.repository.id)
    .bind(parent.repository.generation as i64)
    .bind(parent.commit)
    .bind((state.clock)().timestamp_millis())
    .fetch_one(&state.store.pool)
    .await
    .map_err(crate::error::db)?;
    let target = aq_delivery::commands::GitTarget {
        repository_id: parent.repository.id,
        binding_generation: parent.repository.generation,
    };
    aq_delivery::commands::SocketGit::new(&runtime(state)?.config.git_socket)
        .retain_source(&target, handle, parent.commit)
        .await
        .map_err(|error| {
            tracing::warn!(%handle, task = %parent.task, ?error, "leased commit was not retained");
            pending()
        })?;
    Ok(handle)
}

/// Release the lease handles of tasks that no attempt holds, whose LFS custody
/// finished and that no offer used for the retention age.
async fn release_leases(state: &AppState) -> Result<()> {
    use crate::profiled_execution::git_grant::workspaces::extensions::registered;
    let now = (state.clock)().timestamp_millis();
    let max_age = i64::try_from(runtime(state)?.config.max_age)
        .unwrap_or(i64::MAX)
        .saturating_mul(1000);
    let rows: Vec<(Uuid, Uuid, i64)> = sqlx::query_as(
        "SELECT h.handle,h.repository_id,h.binding_generation FROM task_lease_handles h
         WHERE h.released_at_ms IS NULL AND h.used_at_ms <= $1
           AND NOT EXISTS (SELECT 1 FROM execution_attempts a WHERE a.task_id=h.task_id AND a.holds_task)
           AND NOT EXISTS (SELECT 1 FROM lfs_source_receipts r
                           WHERE r.task_id=h.task_id AND r.released_at_ms IS NULL)
         ORDER BY h.used_at_ms,h.handle LIMIT 8",
    )
    .bind(now.saturating_sub(max_age))
    .fetch_all(&state.store.pool)
    .await
    .map_err(crate::error::db)?;
    for (handle, id, generation) in rows {
        let repo = Repository {
            id,
            generation: generation as u64,
        };
        let reason = "AQ task lease custody finished";
        if let Err(error) = registered::release(state, repo, handle, Uuid::new_v4(), reason).await {
            tracing::warn!(%handle, ?error, "task lease retention release deferred");
            continue;
        }
        sqlx::query("UPDATE task_lease_handles SET released_at_ms=$2 WHERE handle=$1")
            .bind(handle)
            .bind(now)
            .execute(&state.store.pool)
            .await
            .map_err(crate::error::db)?;
    }
    Ok(())
}

/// Called by the settled-task sweep. A retained result/checkpoint or live base
/// keeps its exact dependency after other revisions of this task are collected.
pub(crate) async fn collect(state: &AppState, task: Uuid) -> Result<()> {
    if !tables(state) {
        return Ok(());
    }
    sqlx::query(
        "DELETE FROM source_child_dependencies d WHERE d.task_id=$1
         AND NOT EXISTS (SELECT 1 FROM execution_attempts a
             WHERE a.task_id=d.task_id AND a.holds_task)
         AND NOT EXISTS (
             SELECT 1 FROM source_transfers t JOIN execution_attempts a USING(attempt_id)
             LEFT JOIN source_retention_releases r USING(transfer_id)
             WHERE a.task_id=d.task_id AND t.repository_id=d.parent_repository_id
               AND t.manifest#>>'{source,binding_generation}'=d.parent_binding_generation::text
               AND t.manifest#>>'{checkpoint,hex}'=d.parent_oid
               AND t.state IN ('import_pending','retained') AND r.released_at IS NULL)
         AND NOT EXISTS (
             SELECT 1 FROM source_bases b JOIN execution_attempts a USING(attempt_id)
             LEFT JOIN profiled_source_exports e ON e.operation_id=b.profiled_export_operation_id
             WHERE a.task_id=d.task_id AND b.manifest#>>'{source,repository_id}'=d.parent_repository_id::text
               AND b.manifest#>>'{source,binding_generation}'=d.parent_binding_generation::text
               AND b.manifest#>>'{checkpoint,hex}'=d.parent_oid AND e.state IS DISTINCT FROM 'released')",
    ).bind(task).execute(&state.store.pool).await.map_err(crate::error::db)?;
    Ok(())
}

pub(crate) async fn reconcile(state: &AppState) -> Result<()> {
    if !tables(state) {
        return Ok(());
    }
    if since(state, 353) {
        release_leases(state).await?;
    }
    let now = (state.clock)().timestamp_millis();
    let pins: Vec<Uuid> = sqlx::query_scalar(
        "SELECT p.export_id FROM source_child_pins p
         WHERE p.released_at IS NULL AND p.retry_at_ms <= $1
           AND NOT EXISTS (SELECT 1 FROM source_child_dependencies d WHERE d.export_id=p.export_id)
         ORDER BY p.retry_at_ms,p.export_id LIMIT 8",
    )
    .bind(now)
    .fetch_all(&state.store.pool)
    .await
    .map_err(crate::error::db)?;
    for id in pins {
        if let Err(error) = release(state, id).await {
            tracing::warn!(export_id=%id, ?error, "child source retention release deferred");
        }
        sqlx::query("UPDATE source_child_pins SET retry_at_ms=$2 WHERE export_id=$1 AND released_at IS NULL")
            .bind(id).bind(now.saturating_add(60_000)).execute(&state.store.pool)
            .await.map_err(crate::error::db)?;
    }
    Ok(())
}

async fn release(state: &AppState, id: Uuid) -> Result<()> {
    use crate::profiled_execution::source_exports::orphans::try_own_operation;
    let Some(_owner) = try_own_operation(state, id).await? else {
        return Ok(());
    };
    let pool = &state.store.pool;
    let mut tx = pool.begin().await.map_err(crate::error::db)?;
    let row = sqlx::query(
        "SELECT * FROM source_child_pins WHERE export_id=$1 AND released_at IS NULL FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(crate::error::db)?;
    let Some(row) = row else { return Ok(()) };
    let owned: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM source_child_dependencies WHERE export_id=$1)",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await
    .map_err(crate::error::db)?;
    if owned {
        return Ok(());
    }
    let pin = Pin::from_row(&row).map_err(crate::error::db)?;
    let mut intent: Value = row
        .try_get::<Option<Value>, _>("release_intent")
        .map_err(crate::error::db)?
        .unwrap_or_else(|| json!({}));
    sqlx::query("UPDATE source_child_pins SET release_intent=$2 WHERE export_id=$1")
        .bind(id)
        .bind(&intent)
        .execute(&mut *tx)
        .await
        .map_err(crate::error::db)?;
    tx.commit().await.map_err(crate::error::db)?;
    let rt = runtime(state)?;
    for handle in [pin.export_id, pin.pin_id] {
        let key = handle.to_string();
        if intent.get(&key).is_none() {
            intent[&key] = release_request(&rt, &pin, handle).await?;
            sqlx::query("UPDATE source_child_pins SET release_intent=$2 WHERE export_id=$1")
                .bind(id)
                .bind(&intent)
                .execute(pool)
                .await
                .map_err(crate::error::db)?;
        }
        let request = &intent[&key];
        if !request.is_null() {
            let result = exchange(&rt, request, MAX_RETENTION, Duration::from_secs(15)).await?;
            if !aq_delivery::source_transport::release_confirmed(request, &result) {
                return Err(refused());
            }
        }
    }
    sqlx::query("UPDATE source_child_pins SET released_at=now() WHERE export_id=$1")
        .bind(id)
        .execute(pool)
        .await
        .map_err(crate::error::db)?;
    Ok(())
}

async fn release_request(rt: &Runtime, pin: &Pin, handle: Uuid) -> Result<Value> {
    let repo = pin.repository();
    let request_id = Uuid::new_v4();
    let repo_request = |operation, params| {
        json!({
            "protocol_version":1,"request_id":request_id,"repository_id":repo.id,
            "expected_binding_generation":repo.generation,"operation":operation,"params":params,"deadline_ms":5000
        })
    };
    let request = repo_request("retention.inspect", json!({"handle_id":handle,"limit":1}));
    let reply = tokio::time::timeout(
        Duration::from_secs(6),
        crate::source_retention::git_reply(rt, &request),
    )
    .await
    .map_err(|_| pending())?
    .map_err(|_| pending())?;
    if reply["protocol_version"] != 1 || reply["request_id"] != json!(request_id) {
        return Err(refused());
    }
    if reply["ok"] == false && reply["error"]["code"] == "retention_not_found" {
        // A reservation can be abandoned before either Git operation starts.
        let show = repo_request("operation.show", json!({"target_operation_id":handle}));
        let reply = tokio::time::timeout(
            Duration::from_secs(6),
            crate::source_retention::git_reply(rt, &show),
        )
        .await
        .map_err(|_| pending())?
        .map_err(|_| pending())?;
        if reply["protocol_version"] == 1
            && reply["request_id"] == json!(request_id)
            && ((reply["ok"] == false && reply["error"]["code"] == "operation_not_found")
                || (reply["ok"] == true
                    && reply["result"]["id"] == json!(handle)
                    && reply["result"]["status"] == "failed"))
        {
            return Ok(Value::Null);
        }
        return Err(pending());
    }
    if !successful_reply(&reply, &request["request_id"]) {
        return Err(refused());
    }
    let record = &reply["result"];
    if handle == pin.export_id {
        verify_active(pin, record)?;
    } else if !retention_holds(record, handle, repo, pin.commit())
        || record["resource"] != "retained_commit"
        || record["refs"]
            != json!([{"name":format!("refs/aq-git/retained/{handle}"),"oid":pin.commit()}])
    {
        return Err(refused());
    }
    let operation = Uuid::new_v5(&handle, b"aq.child-source.release");
    Ok(json!({
        "protocol_version":1,"request_id":operation,"operation_id":operation,"repository_id":repo.id,
        "expected_binding_generation":repo.generation,"operation":"retention.release","deadline_ms":10000,
        "params":{"handle_id":handle,"expected_generation":record["generation"],
            "refs":record["refs"],"reason":"source_child.no_parent_dependents"}
    }))
}
