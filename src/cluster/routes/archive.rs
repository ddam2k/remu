use super::*;
use crate::server::storage::archive::Plan;
use serde_json::Value;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Memo {
    #[serde(default)]
    memo: String,
}

fn actor() -> Http<access::Context> {
    access::current().ok_or_else(|| bad("missing access context"))
}
fn validate_memo(memo: &str) -> Http<()> {
    if memo.chars().count() > 4096 {
        Err(bad("memo too long"))
    } else {
        Ok(())
    }
}

pub(super) async fn list(State(c): State<Controller>) -> Http<Json<Value>> {
    let ctx = actor()?;
    let slot = c.db().await.map_err(internal)?;
    let groups: Vec<_> = ctx.members.keys().collect();
    let rows = slot.as_ref().unwrap().query("SELECT jsonb_build_object('id',id,'vm_id',vm_id,'name',name,'node',node,'memo',memo,'state',phase,'size_bytes',size_bytes,'error',error,'created_at',created_at,'snapshot_count',jsonb_array_length(plan->'snapshots')) FROM remu_cluster_archive WHERE cluster=$1 AND ($2 OR (actor=$3 AND (NOT $4 OR NOT EXISTS(SELECT 1 FROM jsonb_array_elements(plan->'config'->'resources') r WHERE NOT (r->>'group_id'=ANY($5)))))) ORDER BY created_at DESC", &[&c.0.name,&ctx.actor.admin,&ctx.actor.id,&ctx.enabled,&groups]).await.map_err(internal)?;
    Ok(Json(json!(
        rows.into_iter()
            .map(|r| r.get::<_, Value>(0))
            .collect::<Vec<_>>()
    )))
}

pub(super) async fn memo(
    State(c): State<Controller>,
    Path(id): Path<String>,
    Json(body): Json<Memo>,
) -> Http<StatusCode> {
    validate_memo(&body.memo)?;
    let ctx = actor()?;
    let slot = c.db().await.map_err(internal)?;
    let groups: Vec<_> = ctx.members.keys().collect();
    let changed = slot.as_ref().unwrap().execute("UPDATE remu_cluster_archive SET memo=$4 WHERE cluster=$1 AND id=$2 AND ($3 OR (actor=$5 AND (NOT $6 OR NOT EXISTS(SELECT 1 FROM jsonb_array_elements(plan->'config'->'resources') r WHERE NOT (r->>'group_id'=ANY($7))))))", &[&c.0.name,&id,&ctx.actor.admin,&body.memo,&ctx.actor.id,&ctx.enabled,&groups]).await.map_err(internal)?;
    if changed == 0 {
        return Err(missing("archive not found"));
    }
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn create(
    State(c): State<Controller>,
    Path(vm): Path<String>,
    Json(body): Json<Memo>,
) -> Http<(StatusCode, Json<Value>)> {
    validate_memo(&body.memo)?;
    let ctx = actor()?;
    let (nodes, tracked) = c.inventory().await.map_err(internal)?;
    let guest = lookup(guests(&nodes, &tracked), &vm)?;
    let vm = guest.id.clone();
    let operation = access::operations::try_lock(&c, "vm", &vm)
        .await
        .map_err(internal)?
        .ok_or_else(|| conflict("VM operation in progress"))?;
    if guest.state != api::State::Stopped || guest.unreachable || guest.vm_type != api::VmType::Vm {
        return Err(conflict("archive requires a stopped, reachable VM"));
    }
    let node = guest
        .node
        .clone()
        .ok_or_else(|| conflict("VM node unavailable"))?;
    let endpoint = raw_node(&c, &node).await?;
    let catalog = snapshots_on_node(&c, &node).await?;
    let mut snapshots = catalog
        .iter()
        .filter(|s| s.vm_id == vm)
        .cloned()
        .collect::<Vec<_>>();
    if catalog
        .iter()
        .any(|s| s.vm_id != vm && snapshots.iter().any(|p| p.id == s.parent))
    {
        return Err(conflict("snapshot has an external dependent"));
    }
    if snapshots.iter().any(|s| {
        s.state != api::SnapshotState::Complete
            || (!s.parent.is_empty() && !snapshots.iter().any(|p| p.id == s.parent))
    }) {
        return Err(conflict(
            "snapshot chain is incomplete or a snapshot is still being saved",
        ));
    }
    let mut ids = Vec::new();
    while !snapshots.is_empty() {
        let index = snapshots
            .iter()
            .position(|s| !snapshots.iter().any(|child| child.parent == s.id))
            .ok_or_else(|| conflict("snapshot dependency cycle"))?;
        ids.push(snapshots.remove(index).id);
    }
    let mut slot = c.db().await.map_err(internal)?;
    let tx = slot
        .as_mut()
        .unwrap()
        .transaction()
        .await
        .map_err(internal)?;
    c.lock(&tx).await.map_err(internal)?;
    access::require_archive_delete(&tx, &c.0.name, &vm).await?;
    let row = tx.query_opt("SELECT to_jsonb(v) FROM remu_cluster_vm v WHERE cluster=$1 AND id=$2 AND observed AND guest->>'state'='stopped'", &[&c.0.name,&vm]).await.map_err(internal)?.ok_or_else(|| conflict("VM is not stopped"))?;
    let vm_record: Value = row.get(0);
    let request: Request =
        serde_json::from_value(vm_record["request"].clone()).map_err(internal)?;
    let boot = request
        .boot
        .ok_or_else(|| conflict("VM boot configuration unavailable"))?;
    let mut disks = Vec::new();
    if !boot.disk.is_empty() {
        disks.push(boot.disk);
    }
    disks.extend(boot.data_disks);
    disks.sort();
    disks.dedup();
    let mut related = Vec::new();
    for id in &ids {
        related.push(
            access::operations::try_lock(&c, "snapshot", id)
                .await
                .map_err(internal)?
                .ok_or_else(|| conflict("snapshot operation in progress"))?,
        );
    }
    for disk in &disks {
        let key = if crate::rbd::is_uri(disk) {
            disk.clone()
        } else {
            format!(
                "raw:{node}/{}",
                std::path::Path::new(disk)
                    .file_stem()
                    .and_then(|v| v.to_str())
                    .ok_or_else(|| conflict("invalid RAW path"))?
            )
        };
        related.push(
            access::operations::try_lock(&c, "hotplug-volume", &key)
                .await
                .map_err(internal)?
                .ok_or_else(|| conflict("volume operation in progress"))?,
        );
    }
    if tx.query_opt("SELECT 1 FROM remu_cluster_service_member WHERE cluster=$1 AND vm_id=$2
        UNION ALL SELECT 1 FROM remu_cluster_service_group WHERE cluster=$1 AND config->>'source_vm_id'=$2
        UNION ALL SELECT 1 FROM remu_cluster_network_lease WHERE cluster=$1 AND vm_id=$2 AND state='held'
        UNION ALL SELECT 1 FROM remu_cluster_hot_disk WHERE cluster=$1 AND vm_id=$2 LIMIT 1", &[&c.0.name,&vm]).await.map_err(internal)?.is_some() { return Err(conflict("remove service group membership, fixed-IP forwards and hotplug attachments before archiving")); }
    for disk in &disks {
        access::check_root_delete(&tx, &c.0.name, &node, disk, &vm).await?;
        if tx.query_opt("SELECT 1 FROM remu_cluster_vm WHERE cluster=$1 AND id<>$2 AND ($3 OR node=$4) AND (request->'boot'->>'disk'=$5 OR (request->'boot'->'data_disks') ? $5) UNION ALL SELECT 1 FROM remu_cluster_hot_disk WHERE cluster=$1 AND path=$5 AND ($3 OR node=$4) LIMIT 1", &[&c.0.name,&vm,&crate::rbd::is_uri(disk),&node,disk]).await.map_err(internal)?.is_some() { return Err(conflict("a VM disk is in use by another VM")); }
    }
    for id in &ids {
        if tx.query_opt("SELECT 1 FROM remu_cluster_service_group WHERE cluster=$1 AND (config->>'snapshot_id'=$2 OR automatic_snapshot_id=$2) UNION ALL SELECT 1 FROM remu_cluster_vm WHERE cluster=$1 AND id<>$3 AND (request->>'snapshot_template_id'=$2 OR source_request->>'snapshot_template_id'=$2) LIMIT 1", &[&c.0.name,id,&vm]).await.map_err(internal)?.is_some() { return Err(conflict("snapshot is in use")); }
    }
    let resources: Value = tx.query_one("SELECT COALESCE(jsonb_agg(to_jsonb(r)), '[]') FROM remu_access_resource r WHERE cluster=$1 AND ((kind='vm' AND resource_key=$2) OR (kind='snapshot' AND resource_key=ANY($3)) OR (kind IN ('raw','rbd') AND reference=ANY($4) AND (node IS NULL OR node=$5)))", &[&c.0.name,&vm,&ids,&disks,&node]).await.map_err(internal)?.get(0);
    let keys = resources.as_array().unwrap();
    for item in keys {
        let kind = item["kind"].as_str().unwrap();
        let key = item["resource_key"].as_str().unwrap();
        if item["pending"] == true {
            return Err(conflict("resource operation pending"));
        }
        if tx.query_opt("SELECT 1 FROM remu_access_dependency d WHERE cluster=$1 AND target_kind=$2 AND target_key=$3 AND NOT EXISTS (SELECT 1 FROM jsonb_array_elements($4::jsonb) r WHERE r->>'kind'=d.consumer_kind AND r->>'resource_key'=d.consumer_key) LIMIT 1", &[&c.0.name,&kind,&key,&resources]).await.map_err(internal)?.is_some() { return Err(conflict("archive resource has external dependents")); }
    }
    let dependencies: Value = tx.query_one("SELECT COALESCE(jsonb_agg(to_jsonb(d)), '[]') FROM remu_access_dependency d WHERE cluster=$1 AND EXISTS (SELECT 1 FROM jsonb_array_elements($2::jsonb) r WHERE r->>'kind'=d.consumer_kind AND r->>'resource_key'=d.consumer_key)", &[&c.0.name,&resources]).await.map_err(internal)?.get(0);
    let shares: Value = tx.query_one("SELECT COALESCE(jsonb_agg(to_jsonb(s)), '[]') FROM remu_access_share s WHERE cluster=$1 AND EXISTS (SELECT 1 FROM jsonb_array_elements($2::jsonb) r WHERE r->>'kind'=s.kind AND r->>'resource_key'=s.resource_key)", &[&c.0.name,&resources]).await.map_err(internal)?.get(0);
    let id = format!("archive-{}", api::random_id().map_err(internal)?);
    let plan = Plan {
        id: id.clone(),
        vm: vm.clone(),
        disks,
        snapshots: ids,
        config: json!({"vm":vm_record,"resources":resources,"dependencies":dependencies,"shares":shares,"memo":body.memo}),
    };
    let display_name = plan.config["resources"]
        .as_array()
        .and_then(|items| items.iter().find(|item| item["kind"] == "vm"))
        .and_then(|item| item["display_name"].as_str())
        .unwrap_or(&guest.name);
    let value = serde_json::to_value(&plan).map_err(internal)?;
    tx.execute("INSERT INTO remu_cluster_archive(cluster,id,vm_id,node,name,actor,memo,phase,plan) VALUES($1,$2,$3,$4,$5,$6,$7,'backing_up',$8)", &[&c.0.name,&id,&vm,&node,&display_name,&ctx.actor.id,&body.memo,&value]).await.map_err(|_| conflict("VM already has an archive operation"))?;
    tx.execute(
        "UPDATE remu_cluster_vm SET desired='stopped' WHERE cluster=$1 AND id=$2",
        &[&c.0.name, &vm],
    )
    .await
    .map_err(internal)?;
    tx.execute("UPDATE remu_access_resource r SET pending=true WHERE cluster=$1 AND EXISTS (SELECT 1 FROM jsonb_array_elements($2::jsonb) i WHERE i->>'kind'=r.kind AND i->>'resource_key'=r.resource_key)", &[&c.0.name,&plan.config["resources"]]).await.map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    launch(
        c.clone(),
        endpoint,
        plan,
        "backing_up".into(),
        operation,
        related,
    );
    Ok((StatusCode::ACCEPTED, Json(json!({"id":id}))))
}

async fn get_plan(c: &Controller, id: &str) -> Http<(Plan, String, String)> {
    let ctx = actor()?;
    let slot = c.db().await.map_err(internal)?;
    let groups: Vec<_> = ctx.members.keys().collect();
    let row = slot.as_ref().unwrap().query_opt("SELECT plan,node,phase FROM remu_cluster_archive WHERE cluster=$1 AND id=$2 AND ($3 OR (actor=$4 AND (NOT $5 OR NOT EXISTS(SELECT 1 FROM jsonb_array_elements(plan->'config'->'resources') r WHERE NOT (r->>'group_id'=ANY($6))))))", &[&c.0.name,&id,&ctx.actor.admin,&ctx.actor.id,&ctx.enabled,&groups]).await.map_err(internal)?.ok_or_else(|| missing("archive not found"))?;
    Ok((
        serde_json::from_value(row.get(0)).map_err(internal)?,
        row.get(1),
        row.get(2),
    ))
}

pub(super) async fn retry(State(c): State<Controller>, Path(id): Path<String>) -> Http<StatusCode> {
    let (plan, node, phase) = get_plan(&c, &id).await?;
    if !matches!(phase.as_str(), "backing_up" | "cleanup" | "restoring") {
        return Err(conflict("archive operation is already complete"));
    }
    start(c, plan, node, phase).await
}

pub(super) async fn restore(
    State(c): State<Controller>,
    Path(id): Path<String>,
) -> Http<StatusCode> {
    let (plan, node, phase) = get_plan(&c, &id).await?;
    if phase != "complete" {
        return Err(conflict("archive is not ready for restore"));
    }
    start(c, plan, node, "restoring".into()).await
}

async fn start(c: Controller, plan: Plan, node: String, phase: String) -> Http<StatusCode> {
    let operation = access::operations::try_lock(&c, "vm", &plan.vm)
        .await
        .map_err(internal)?
        .ok_or_else(|| conflict("VM archive operation in progress"))?;
    let endpoint = raw_node(&c, &node).await?;
    let slot = c.db().await.map_err(internal)?;
    let changed = slot.as_ref().unwrap().execute("UPDATE remu_cluster_archive SET phase=$3,error=NULL WHERE cluster=$1 AND id=$2 AND (phase=$3 OR ($3='restoring' AND phase='complete'))", &[&c.0.name,&plan.id,&phase]).await.map_err(internal)?;
    if changed != 1 {
        return Err(conflict("archive state changed"));
    }
    launch(c.clone(), endpoint, plan, phase, operation, Vec::new());
    Ok(StatusCode::ACCEPTED)
}

fn launch(
    c: Controller,
    endpoint: Endpoint,
    plan: Plan,
    phase: String,
    operation: access::operations::OperationLock,
    related: Vec<access::operations::OperationLock>,
) {
    tokio::spawn(async move {
        let _operation = operation;
        let _related = related;
        if let Err(error) = work(&c, endpoint, &plan, &phase).await {
            eprintln!("archive {}: {}", plan.id, error.1);
            if let Err(record_error) = record_failure(&c, &plan, &error.1).await {
                eprintln!("archive failure state: {}", record_error.1);
            }
        }
    });
}

async fn record_failure(c: &Controller, plan: &Plan, error: &str) -> Http<()> {
    let mut slot = c.db().await.map_err(internal)?;
    let tx = slot
        .as_mut()
        .unwrap()
        .transaction()
        .await
        .map_err(internal)?;
    c.lock(&tx).await.map_err(internal)?;
    let phase: String = tx
        .query_one(
            "SELECT phase FROM remu_cluster_archive WHERE cluster=$1 AND id=$2 FOR UPDATE",
            &[&c.0.name, &plan.id],
        )
        .await
        .map_err(internal)?
        .get(0);
    if phase == "backing_up" {
        tx.execute("UPDATE remu_access_resource r SET pending=false WHERE cluster=$1 AND EXISTS (SELECT 1 FROM jsonb_array_elements($2::jsonb) i WHERE i->>'kind'=r.kind AND i->>'resource_key'=r.resource_key)", &[&c.0.name,&plan.config["resources"]]).await.map_err(internal)?;
        tx.execute(
            "UPDATE remu_cluster_archive SET phase='failed',error=$3 WHERE cluster=$1 AND id=$2",
            &[&c.0.name, &plan.id, &error],
        )
        .await
        .map_err(internal)?;
    } else {
        tx.execute(
            "UPDATE remu_cluster_archive SET error=$3 WHERE cluster=$1 AND id=$2",
            &[&c.0.name, &plan.id, &error],
        )
        .await
        .map_err(internal)?;
    }
    tx.commit().await.map_err(internal)?;
    Ok(())
}

async fn node_archive(node: Endpoint, op: &str, plan: &Plan) -> Http<Value> {
    let body = serde_json::to_vec(plan).map_err(internal)?;
    let url = format!("{}/v1/node/archives/{op}", node.url);
    tokio::task::spawn_blocking(move || -> Http<Value> {
        let agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .proxy(None)
            .max_redirects(0)
            .timeout_global(Some(Duration::from_secs(24 * 3600)))
            .build()
            .new_agent();
        let mut reply = agent
            .post(url)
            .header("Authorization", format!("Bearer {}", node.token))
            .header("Content-Type", "application/json")
            .send(body.as_slice())
            .map_err(internal)?;
        let success = reply.status().is_success();
        let result: Value = reply.body_mut().read_json().map_err(internal)?;
        if !success {
            return Err(conflict(
                result["error"]
                    .as_str()
                    .unwrap_or("archive node operation failed"),
            ));
        }
        Ok(result)
    })
    .await
    .map_err(internal)?
}

async fn work(c: &Controller, node: Endpoint, plan: &Plan, phase: &str) -> Http<()> {
    if phase == "restoring" {
        return restore_vm(c, node, plan).await;
    }
    let info = node_archive(
        node.clone(),
        if phase == "cleanup" {
            "verify"
        } else {
            "backup"
        },
        plan,
    )
    .await?;
    let size = info["size_bytes"]
        .as_u64()
        .ok_or_else(|| internal("archive size missing"))? as i64;
    {
        let slot = c.db().await.map_err(internal)?;
        slot.as_ref().unwrap().execute("UPDATE remu_cluster_archive SET phase='cleanup',size_bytes=$3,error=NULL WHERE cluster=$1 AND id=$2", &[&c.0.name,&plan.id,&size]).await.map_err(internal)?;
    }
    // The node only acknowledges backup after publishing and verifying every file.
    // Every destructive operation below is retryable with the Ceph archive intact.
    for id in &plan.snapshots {
        let reply = c
            .node_request(
                node.clone(),
                Method::DELETE,
                format!("/v1/node/snapshots/{id}"),
                Bytes::new(),
                None,
            )
            .await
            .map_err(internal)?;
        if !matches!(reply.status, StatusCode::NO_CONTENT | StatusCode::NOT_FOUND) {
            return Err(conflict("snapshot cleanup failed"));
        }
    }
    let reply = c
        .node_request(
            node.clone(),
            Method::DELETE,
            format!("/v1/vms/{}?delete_transfer=true", plan.vm),
            Bytes::new(),
            None,
        )
        .await
        .map_err(internal)?;
    if !matches!(reply.status, StatusCode::NO_CONTENT | StatusCode::NOT_FOUND) {
        return Err(conflict("VM cleanup failed"));
    }
    for disk in &plan.disks {
        remove_vm_root(c, node.clone(), disk).await?;
    }
    node_archive(node, "cleanup-vars", plan).await?;
    let mut slot = c.db().await.map_err(internal)?;
    let tx = slot
        .as_mut()
        .unwrap()
        .transaction()
        .await
        .map_err(internal)?;
    c.lock(&tx).await.map_err(internal)?;
    let resources = &plan.config["resources"];
    tx.execute("DELETE FROM remu_access_dependency d WHERE cluster=$1 AND EXISTS (SELECT 1 FROM jsonb_array_elements($2::jsonb) r WHERE r->>'kind'=d.consumer_kind AND r->>'resource_key'=d.consumer_key)", &[&c.0.name,resources]).await.map_err(internal)?;
    tx.execute("DELETE FROM remu_access_resource r WHERE cluster=$1 AND EXISTS (SELECT 1 FROM jsonb_array_elements($2::jsonb) i WHERE i->>'kind'=r.kind AND i->>'resource_key'=r.resource_key)", &[&c.0.name,resources]).await.map_err(internal)?;
    tx.execute(
        "DELETE FROM remu_cluster_disk_lease WHERE cluster=$1 AND vm_id=$2",
        &[&c.0.name, &plan.vm],
    )
    .await
    .map_err(internal)?;
    tx.execute(
        "DELETE FROM remu_cluster_network_lease WHERE cluster=$1 AND vm_id=$2",
        &[&c.0.name, &plan.vm],
    )
    .await
    .map_err(internal)?;
    tx.execute(
        "DELETE FROM remu_cluster_vm WHERE cluster=$1 AND id=$2",
        &[&c.0.name, &plan.vm],
    )
    .await
    .map_err(internal)?;
    tx.execute(
        "UPDATE remu_cluster_archive SET phase='complete',error=NULL WHERE cluster=$1 AND id=$2",
        &[&c.0.name, &plan.id],
    )
    .await
    .map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    Ok(())
}

async fn restore_vm(c: &Controller, node: Endpoint, plan: &Plan) -> Http<()> {
    let mut slot = c.db().await.map_err(internal)?;
    let tx = slot
        .as_mut()
        .unwrap()
        .transaction()
        .await
        .map_err(internal)?;
    c.lock(&tx).await.map_err(internal)?;
    let reserved: bool = tx
        .query_one(
            "SELECT restore_reserved FROM remu_cluster_archive WHERE cluster=$1 AND id=$2",
            &[&c.0.name, &plan.id],
        )
        .await
        .map_err(internal)?
        .get(0);
    if tx
        .query_opt(
            "SELECT 1 FROM remu_cluster_vm WHERE cluster=$1 AND id=$2",
            &[&c.0.name, &plan.vm],
        )
        .await
        .map_err(internal)?
        .is_some()
    {
        return Err(conflict("VM ID already exists"));
    }
    if !reserved {
        for item in plan.config["resources"]
            .as_array()
            .ok_or_else(|| internal("missing archived ownership"))?
        {
            access::restore_archive_resource(&tx, &c.0.name, item).await?;
        }
        // Reserve ownership and names before materializing storage. Keep the reservation for retry.
        tx.execute("INSERT INTO remu_access_share SELECT (jsonb_populate_record(NULL::remu_access_share,r)).* FROM jsonb_array_elements($1::jsonb) r", &[&plan.config["shares"]]).await.map_err(internal)?;
        tx.execute("INSERT INTO remu_access_dependency SELECT (jsonb_populate_record(NULL::remu_access_dependency,r)).* FROM jsonb_array_elements($1::jsonb) r", &[&plan.config["dependencies"]]).await.map_err(internal)?;
        tx.execute(
            "UPDATE remu_cluster_archive SET restore_reserved=true WHERE cluster=$1 AND id=$2",
            &[&c.0.name, &plan.id],
        )
        .await
        .map_err(internal)?;
    }
    tx.commit().await.map_err(internal)?;
    drop(slot);
    node_archive(node, "restore", plan).await?;
    let mut slot = c.db().await.map_err(internal)?;
    let tx = slot
        .as_mut()
        .unwrap()
        .transaction()
        .await
        .map_err(internal)?;
    c.lock(&tx).await.map_err(internal)?;
    tx.execute("UPDATE remu_access_resource r SET pending=false WHERE cluster=$1 AND EXISTS (SELECT 1 FROM jsonb_array_elements($2::jsonb) i WHERE i->>'kind'=r.kind AND i->>'resource_key'=r.resource_key)", &[&c.0.name,&plan.config["resources"]]).await.map_err(internal)?;
    let record = &plan.config["vm"];
    tx.execute("INSERT INTO remu_cluster_vm(cluster,id,node,name,request,guest,reserve_bytes,instance,desired,observed,source_request) SELECT cluster,id,node,name,request,guest,0,instance,'stopped',true,source_request FROM jsonb_populate_record(NULL::remu_cluster_vm,$1)", &[record]).await.map_err(internal)?;
    tx.execute(
        "UPDATE remu_cluster_archive SET phase='restored',error=NULL WHERE cluster=$1 AND id=$2",
        &[&c.0.name, &plan.id],
    )
    .await
    .map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    Ok(())
}
