//! Controller-owned reservations for transient hotplug attachments.
use super::*;
use serde::{Deserialize, Serialize};
use tokio_postgres::GenericClient;

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Volume {
    kind: String,
    name: String,
}

#[derive(Clone, Serialize)]
pub(super) struct Attachment {
    id: String,
    volume: Volume,
    slot: Option<i32>,
    serial: Option<String>,
    guest_ready: bool,
    error: Option<String>,
}

fn from_row(row: tokio_postgres::Row) -> Attachment {
    Attachment {
        id: row.get(0),
        volume: Volume {
            kind: row.get(1),
            name: row.get(2),
        },
        slot: row.get(3),
        serial: row.get(4),
        guest_ready: row.get(5),
        error: row.get(6),
    }
}

const FIELDS: &str = "id,kind,name,slot,serial,guest_ready,error";

pub(super) async fn lock_volume(
    controller: &Controller,
    key: &str,
) -> Http<access::operations::OperationLock> {
    let slot = controller.db().await.map_err(internal)?;
    if slot.as_ref().unwrap().query_opt("SELECT 1 FROM remu_cluster_archive a WHERE cluster=$1 AND phase IN ('backing_up','cleanup','restoring') AND EXISTS (SELECT 1 FROM jsonb_array_elements_text(a.plan->'disks') d(path) WHERE d.path=$2 OR ('raw:' || a.node || '/' || regexp_replace(d.path, '^.*/|\\.raw$', '', 'g'))=$2) LIMIT 1", &[&controller.0.name,&key]).await.map_err(internal)?.is_some() {
        return Err(conflict("volume archive operation pending"));
    }
    drop(slot);
    access::operations::try_lock(controller, "hotplug-volume", key)
        .await
        .map_err(internal)?
        .ok_or_else(|| conflict("volume operation in progress"))
}

pub(super) async fn reserved(controller: &Controller, key: &str) -> Http<bool> {
    let slot = controller.db().await.map_err(internal)?;
    Ok(slot
        .as_ref()
        .unwrap()
        .query_opt(
            "SELECT 1 FROM remu_cluster_hot_disk WHERE cluster=$1 AND volume_key=$2",
            &[&controller.0.name, &key],
        )
        .await
        .map_err(internal)?
        .is_some())
}

async fn target(controller: &Controller, vm: &str) -> Http<(Guest, Endpoint, String)> {
    let (nodes, tracked) = controller.inventory().await.map_err(internal)?;
    let guest = lookup(guests(&nodes, &tracked), vm)?;
    let node = nodes
        .into_iter()
        .find(|node| node.fresh && Some(&node.endpoint.name) == guest.node.as_ref())
        .ok_or_else(|| unavailable("VM node unavailable"))?;
    let instance = node
        .sample
        .as_ref()
        .ok_or_else(|| unavailable("missing node sample"))?
        .instance
        .clone();
    Ok((guest, node.endpoint, instance))
}

fn key_for(kind: &str, name: &str, node: &str) -> String {
    if kind == "rbd" {
        name.to_owned()
    } else {
        format!("{node}/{name}")
    }
}

async fn release_one(client: &impl GenericClient, cluster: &str, id: &str) -> anyhow::Result<()> {
    if let Some(row) = client.query_opt(
        "DELETE FROM remu_cluster_hot_disk WHERE cluster=$1 AND id=$2 RETURNING vm_id,node,kind,name,volume_key,dependency_added",
        &[&cluster,&id]).await?
    {
        let vm: String = row.get(0);
        let node: String = row.get(1);
        let kind: String = row.get(2);
        let name: String = row.get(3);
        let volume_key: String = row.get(4);
        if row.get::<_,bool>(5) {
            client.execute("DELETE FROM remu_access_dependency WHERE cluster=$1 AND consumer_kind='vm' AND consumer_key=$2 AND target_kind=$3 AND target_key=$4",
                &[&cluster,&vm,&kind,&key_for(&kind,&name,&node)]).await?;
        }
        if kind == "rbd" {
            client.execute("DELETE FROM remu_cluster_disk_lease WHERE cluster=$1 AND uri=$2 AND vm_id=$3",
                &[&cluster,&volume_key,&vm]).await?;
        }
    }
    Ok(())
}

pub(in crate::cluster) async fn release_vm(
    client: &impl GenericClient,
    cluster: &str,
    vm: &str,
) -> anyhow::Result<()> {
    for row in client
        .query(
            "SELECT id FROM remu_cluster_hot_disk WHERE cluster=$1 AND vm_id=$2",
            &[&cluster, &vm],
        )
        .await?
    {
        release_one(client, cluster, &row.get::<_, String>(0)).await?;
    }
    Ok(())
}

pub(super) async fn list(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(vm): Path<String>,
) -> Http<Json<Vec<Attachment>>> {
    auth(&controller, &headers)?;
    // Reservations remain visible when the owner's node is unreachable.
    let (nodes, tracked) = controller.inventory().await.map_err(internal)?;
    let guest = lookup(guests(&nodes, &tracked), &vm)?;
    let slot = controller.db().await.map_err(internal)?;
    let rows = slot.as_ref().unwrap().query(&format!("SELECT {FIELDS} FROM remu_cluster_hot_disk WHERE cluster=$1 AND vm_id=$2 ORDER BY slot NULLS LAST,id"),
        &[&controller.0.name,&guest.id]).await.map_err(internal)?;
    let mut records: Vec<_> = rows.into_iter().map(from_row).collect();
    drop(slot);
    if !records.is_empty()
        && let Some(node) = nodes
            .into_iter()
            .find(|node| node.fresh && Some(&node.endpoint.name) == guest.node.as_ref())
        && let Ok(reply) = controller
            .node_request(
                node.endpoint,
                Method::GET,
                format!("/v1/vms/{}/hotplug", guest.id),
                Bytes::new(),
                None,
            )
            .await
        && reply.status.is_success()
        && let Ok(disks) = serde_json::from_slice::<Vec<serde_json::Value>>(&reply.body)
    {
        for record in &mut records {
            if let Some(disk) = disks.iter().find(|disk| {
                disk["volume"]["kind"] == record.volume.kind
                    && disk["volume"]["name"] == record.volume.name
            }) {
                record.guest_ready = disk["guest_ready"].as_bool().unwrap_or(false);
                record.slot = disk["slot"]
                    .as_i64()
                    .and_then(|slot| i32::try_from(slot).ok());
                record.serial = disk["serial"].as_str().map(str::to_owned);
                record.error = disk["error"].as_str().map(str::to_owned);
            } else {
                record.guest_ready = false;
                record.error = Some(
                    "node does not report the device; retry attachment or release reservation"
                        .into(),
                );
            }
        }
    }
    Ok(Json(records))
}

pub(super) async fn attach(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(vm): Path<String>,
    Json(volume): Json<Volume>,
) -> Http<Json<Attachment>> {
    auth(&controller, &headers)?;
    if !matches!(volume.kind.as_str(), "raw" | "rbd")
        || !valid_name(&volume.name)
        || volume.name.len() > 48
    {
        return Err(bad("invalid managed volume"));
    }
    let (guest, endpoint, instance) = target(&controller, &vm).await?;
    if guest.state != api::State::Running {
        return Err(conflict("VM must be running"));
    }
    let _vm = access::lock_vm_operation(&controller, &guest.id).await?;
    let path = if volume.kind == "rbd" {
        managed_rbd_name(&volume.name)?
    } else {
        let reply = controller
            .node_request(
                endpoint.clone(),
                Method::GET,
                format!("/v1/node/storage/raw/{}", volume.name),
                Bytes::new(),
                None,
            )
            .await
            .map_err(internal)?;
        if !reply.status.is_success() {
            return Err(missing("RAW volume not found on VM node"));
        }
        let value: serde_json::Value = serde_json::from_slice(&reply.body).map_err(internal)?;
        value["path"]
            .as_str()
            .ok_or_else(|| internal("missing RAW path"))?
            .to_owned()
    };
    let key = if volume.kind == "rbd" {
        path.clone()
    } else {
        format!("raw:{}/{}", endpoint.name, volume.name)
    };
    let _volume = lock_volume(&controller, &key).await?;
    let id = {
        let mut slot = controller.db().await.map_err(internal)?;
        let tx = slot
            .as_mut()
            .unwrap()
            .transaction()
            .await
            .map_err(internal)?;
        controller.lock(&tx).await.map_err(internal)?;
        let cluster = &controller.0.name;
        let row = tx.query_opt("SELECT node,instance,guest,desired,request FROM remu_cluster_vm WHERE cluster=$1 AND id=$2 FOR UPDATE", &[cluster,&guest.id]).await.map_err(internal)?
            .ok_or_else(|| missing("VM not found"))?;
        let actual: Guest = serde_json::from_value(row.get(2)).map_err(internal)?;
        let request: serde_json::Value = row.get(4);
        if row.get::<_, String>(0) != endpoint.name
            || row.get::<_, String>(1) != instance
            || actual.state != api::State::Running
            || row.get::<_, String>(3) != "running"
        {
            return Err(conflict("VM state changed"));
        }
        if request["boot"]["guest_agent"] != true {
            return Err(conflict("guest agent is disabled"));
        }
        if tx
            .query_opt(
                "SELECT 1 FROM remu_cluster_service_member WHERE cluster=$1 AND vm_id=$2 AND managed",
                &[cluster, &guest.id],
            )
            .await
            .map_err(internal)?
            .is_some()
        {
            return Err(conflict("service group VM disks are managed by the group"));
        }
        if let Some(existing) = tx.query_opt("SELECT id,vm_id,instance FROM remu_cluster_hot_disk WHERE cluster=$1 AND volume_key=$2", &[cluster,&key]).await.map_err(internal)? {
            if existing.get::<_,String>(1) != guest.id || existing.get::<_,String>(2) != instance {
                return Err(conflict("volume is reserved by another VM"));
            }
            // Recheck use rights even on retry.
            access::require_vm_manage(&tx,cluster,&guest.id).await?;
            let id: String = existing.get(0);
            if access::reserve_hot_disk_dependency(&tx,cluster,&guest.id,&volume.kind,&key_for(&volume.kind,&volume.name,&endpoint.name)).await? {
                tx.execute("UPDATE remu_cluster_hot_disk SET dependency_added=true WHERE cluster=$1 AND id=$2",&[cluster,&id]).await.map_err(internal)?;
            }
            tx.commit().await.map_err(internal)?;
            id
        } else {
            if volume.kind == "rbd" {
                let inserted = tx.execute("INSERT INTO remu_cluster_disk_lease(cluster,uri,vm_id) VALUES($1,$2,$3) ON CONFLICT DO NOTHING",
                    &[cluster,&path,&guest.id]).await.map_err(internal)?;
                if inserted == 0 { return Err(conflict("RBD image is already attached")); }
            } else if tx.query_opt("SELECT 1 FROM remu_cluster_vm WHERE cluster=$1 AND node=$2 AND request->'boot'->>'disk'=$3 AND (desired='running' OR NOT observed OR guest->>'state' NOT IN ('stopped','failed'))",
                &[cluster,&endpoint.name,&path]).await.map_err(internal)?.is_some() {
                return Err(conflict("RAW disk is assigned to an active VM"));
            }
            let added = access::reserve_hot_disk_dependency(&tx,cluster,&guest.id,&volume.kind,&key_for(&volume.kind,&volume.name,&endpoint.name)).await?;
            let id = format!("att-{}",api::random_id().map_err(internal)?);
            tx.execute("INSERT INTO remu_cluster_hot_disk(cluster,id,vm_id,node,instance,kind,name,volume_key,path,dependency_added) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10)",
                &[cluster,&id,&guest.id,&endpoint.name,&instance,&volume.kind,&volume.name,&key,&path,&added]).await.map_err(internal)?;
            tx.commit().await.map_err(internal)?;
            id
        }
    };
    let reply = controller
        .node_request(
            endpoint,
            Method::POST,
            format!("/v1/vms/{}/hotplug", guest.id),
            Bytes::from(serde_json::to_vec(&volume).map_err(internal)?),
            Some((guest.id.clone(), instance.clone())),
        )
        .await;
    let slot = controller.db().await.map_err(internal)?;
    let client = slot.as_ref().unwrap();
    match reply {
        Ok(reply) if reply.status.is_success() => {
            let value: serde_json::Value = serde_json::from_slice(&reply.body).map_err(internal)?;
            let number = value["slot"]
                .as_u64()
                .filter(|v| (13..=19).contains(v))
                .ok_or_else(|| internal("invalid node slot"))? as i32;
            let serial = value["serial"]
                .as_str()
                .ok_or_else(|| internal("missing disk serial"))?;
            let ready = value["guest_ready"].as_bool().unwrap_or(false);
            let error = value["error"].as_str();
            client.execute("UPDATE remu_cluster_hot_disk SET slot=$3,serial=$4,guest_ready=$5,error=$6 WHERE cluster=$1 AND id=$2",
                &[&controller.0.name,&id,&number,&serial,&ready,&error]).await.map_err(internal)?;
        }
        result => {
            let error = match result {
                Ok(reply) => String::from_utf8_lossy(&reply.body).into_owned(),
                Err(error) => error.to_string(),
            };
            client
                .execute(
                    "UPDATE remu_cluster_hot_disk SET error=$3 WHERE cluster=$1 AND id=$2",
                    &[&controller.0.name, &id, &error],
                )
                .await
                .map_err(internal)?;
        }
    }
    let row = client
        .query_opt(
            &format!("SELECT {FIELDS} FROM remu_cluster_hot_disk WHERE cluster=$1 AND id=$2"),
            &[&controller.0.name, &id],
        )
        .await
        .map_err(internal)?
        .ok_or_else(|| conflict("VM stopped during attachment"))?;
    Ok(Json(from_row(row)))
}

pub(super) async fn detach(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path((vm, id)): Path<(String, String)>,
) -> Http<StatusCode> {
    auth(&controller, &headers)?;
    let (guest, endpoint, instance) = target(&controller, &vm).await?;
    let _operation = access::lock_vm_operation(&controller, &guest.id).await?;
    let (key, volume) = {
        let slot = controller.db().await.map_err(internal)?;
        let client = slot.as_ref().unwrap();
        access::require_vm_manage(client, &controller.0.name, &guest.id).await?;
        let row = client.query_opt("SELECT volume_key,kind,name,instance FROM remu_cluster_hot_disk WHERE cluster=$1 AND vm_id=$2 AND id=$3",
            &[&controller.0.name,&guest.id,&id]).await.map_err(internal)?.ok_or_else(|| missing("attachment not found"))?;
        if row.get::<_, String>(3) != instance {
            return Err(conflict("node instance changed; wait for reconciliation"));
        }
        (
            row.get::<_, String>(0),
            Volume {
                kind: row.get(1),
                name: row.get(2),
            },
        )
    };
    let _volume = lock_volume(&controller, &key).await?;
    let reply = controller
        .node_request(
            endpoint.clone(),
            Method::GET,
            format!("/v1/vms/{}/hotplug", guest.id),
            Bytes::new(),
            Some((guest.id.clone(), instance.clone())),
        )
        .await
        .map_err(internal)?;
    if !reply.status.is_success() {
        return Err(conflict("cannot confirm node attachment state"));
    }
    let disks: Vec<serde_json::Value> = serde_json::from_slice(&reply.body).map_err(internal)?;
    if let Some(disk) = disks
        .iter()
        .find(|disk| disk["volume"]["kind"] == volume.kind && disk["volume"]["name"] == volume.name)
    {
        let slot = disk["slot"]
            .as_u64()
            .filter(|v| (13..=19).contains(v))
            .ok_or_else(|| internal("invalid node slot"))?;
        let reply = controller
            .node_request(
                endpoint,
                Method::DELETE,
                format!("/v1/vms/{}/hotplug/{slot}", guest.id),
                Bytes::new(),
                Some((guest.id.clone(), instance)),
            )
            .await
            .map_err(internal)?;
        if !reply.status.is_success() {
            return Err(conflict(String::from_utf8_lossy(&reply.body).into_owned()));
        }
    }
    let mut slot = controller.db().await.map_err(internal)?;
    let tx = slot
        .as_mut()
        .unwrap()
        .transaction()
        .await
        .map_err(internal)?;
    controller.lock(&tx).await.map_err(internal)?;
    release_one(&tx, &controller.0.name, &id)
        .await
        .map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DevelopmentStart {
    attachment_id: String,
    user: String,
    port: u16,
}

pub(super) async fn development_status(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(vm): Path<String>,
) -> Http<Response> {
    auth(&controller, &headers)?;
    proxy(
        &controller,
        &vm,
        Method::GET,
        "development",
        Bytes::new(),
        false,
    )
    .await
}

pub(super) async fn development_start(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(vm): Path<String>,
    Json(body): Json<DevelopmentStart>,
) -> Http<Response> {
    auth(&controller, &headers)?;
    let (guest, _, _) = target(&controller, &vm).await?;
    let _operation = access::lock_vm_operation(&controller, &guest.id).await?;
    let number = {
        let slot = controller.db().await.map_err(internal)?;
        let client = slot.as_ref().unwrap();
        access::require_vm_manage(client, &controller.0.name, &guest.id).await?;
        let row=client.query_opt("SELECT slot FROM remu_cluster_hot_disk WHERE cluster=$1 AND vm_id=$2 AND id=$3 AND guest_ready", &[&controller.0.name,&guest.id,&body.attachment_id]).await.map_err(internal)?
            .ok_or_else(||conflict("development disk is not attached and ready"))?;
        row.get::<_, Option<i32>>(0)
            .ok_or_else(|| conflict("disk slot unknown"))?
    };
    let payload = serde_json::to_vec(&json!({"slot":number,"user":body.user,"port":body.port}))
        .map_err(internal)?;
    let mut response = proxy(
        &controller,
        &guest.id,
        Method::POST,
        "development",
        Bytes::from(payload),
        false,
    )
    .await?;
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    Ok(response)
}

pub(super) async fn development_stop(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(vm): Path<String>,
) -> Http<Response> {
    auth(&controller, &headers)?;
    let (guest, _, _) = target(&controller, &vm).await?;
    let _operation = access::lock_vm_operation(&controller, &guest.id).await?;
    proxy(
        &controller,
        &guest.id,
        Method::DELETE,
        "development",
        Bytes::new(),
        false,
    )
    .await
}
