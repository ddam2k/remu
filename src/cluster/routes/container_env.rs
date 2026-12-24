use super::*;
use crate::api::{ContainerDiskEnv, ContainerEnv};

pub(super) async fn inspect_disk<T: serde::de::DeserializeOwned>(
    controller: &Controller,
    node: Endpoint,
    disk: String,
    setting: &str,
) -> Http<Option<T>> {
    let reply = controller
        .node_request(
            node,
            Method::POST,
            format!("/v1/node/storage/{setting}"),
            Bytes::from(serde_json::to_vec(&ContainerDiskEnv { disk }).map_err(internal)?),
            None,
        )
        .await
        .map_err(internal)?;
    if !reply.status.is_success() {
        let body: serde_json::Value = serde_json::from_slice(&reply.body).unwrap_or_default();
        return Err(Error(
            reply.status,
            body["error"]
                .as_str()
                .unwrap_or("Docker settings could not be read from the VM node")
                .to_owned(),
            None,
        ));
    }
    serde_json::from_slice(&reply.body).map_err(internal)
}

pub(super) async fn disk(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(node): Path<String>,
    Json(body): Json<ContainerDiskEnv>,
) -> Http<Json<Option<ContainerEnv>>> {
    auth(&controller, &headers)?;
    let node = raw_node(&controller, &node).await?;
    Ok(Json(
        inspect_disk(&controller, node, body.disk, "container-env").await?,
    ))
}

pub(super) async fn get(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(vm): Path<String>,
) -> Http<Json<Option<ContainerEnv>>> {
    auth(&controller, &headers)?;
    let slot = controller.db().await.map_err(internal)?;
    let row = slot
        .as_ref()
        .unwrap()
        .query_opt(vm_settings::SELECT, &[&controller.0.name, &vm])
        .await
        .map_err(internal)?
        .ok_or_else(|| missing("VM not found"))?;
    let node: String = row.get(4);
    let (request, _, editable) = vm_settings::read_row(row)?;
    drop(slot);
    let Some(boot) = request.boot.filter(|_| editable) else {
        return Ok(Json(None));
    };
    if boot.container_env.is_some() || boot.disk.is_empty() || crate::rbd::is_uri(&boot.disk) {
        return Ok(Json(boot.container_env));
    }
    let node = raw_node(&controller, &node).await?;
    Ok(Json(
        inspect_disk(&controller, node, boot.disk, "container-env").await?,
    ))
}

pub(super) async fn update(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(vm): Path<String>,
    Json(env): Json<ContainerEnv>,
) -> Http<Json<ContainerEnv>> {
    auth(&controller, &headers)?;
    env.validate().map_err(|error| bad(error.to_string()))?;
    let cluster = &controller.0.name;
    let _operation = access::lock_vm_operation(&controller, &vm).await?;
    let (row, node) = {
        let slot = controller.db().await.map_err(internal)?;
        let client = slot.as_ref().unwrap();
        access::require_vm_manage(client, cluster, &vm).await?;
        let row = client
            .query_opt(vm_settings::SELECT, &[cluster, &vm])
            .await
            .map_err(internal)?
            .ok_or_else(|| missing("VM not found"))?;
        let node_name: String = row.get(4);
        let node = controller
            .nodes(client)
            .await
            .map_err(internal)?
            .into_iter()
            .find(|node| node.endpoint.name == node_name && node.ready_for_vms())
            .ok_or_else(|| unavailable("VM node is unreachable"))?;
        (row, node.endpoint)
    };
    let original: serde_json::Value = row.get(0);
    let (mut request, _, editable) = vm_settings::read_row(row)?;
    if !editable {
        return Err(conflict(
            "only stopped VMs managed individually can change the container environment",
        ));
    }
    let boot = request
        .boot
        .as_mut()
        .ok_or_else(|| conflict("VM has no editable boot settings"))?;
    boot.container_env = Some(env.clone());
    boot::validate(boot).map_err(|error| bad(error.to_string()))?;
    if inspect_disk::<ContainerEnv>(
        &controller,
        node.clone(),
        boot.disk.clone(),
        "container-env",
    )
    .await?
    .is_none()
    {
        return Err(conflict(
            "container environment requires a Docker RAW image",
        ));
    }
    let mut slot = controller.db().await.map_err(internal)?;
    let tx = slot
        .as_mut()
        .unwrap()
        .transaction()
        .await
        .map_err(internal)?;
    controller.lock(&tx).await.map_err(internal)?;
    access::require_vm_manage(&tx, cluster, &vm).await?;
    let updated = tx.execute(
        "UPDATE remu_cluster_vm v SET request=$3, desired='stopped', request_key=NULL
         WHERE cluster=$1 AND id=$2 AND request=$4 AND node=$5 AND observed
           AND guest->>'state' IN ('stopped','failed') AND NOT EXISTS
           (SELECT 1 FROM remu_cluster_service_member m WHERE m.cluster=v.cluster AND m.vm_id=v.id AND m.managed)",
        &[cluster, &vm, &serde_json::to_value(&request).map_err(internal)?, &original, &node.name],
    ).await.map_err(internal)?;
    if updated != 1 {
        return Err(conflict(
            "VM status or boot settings changed during the operation",
        ));
    }
    tx.commit().await.map_err(internal)?;
    Ok(Json(env))
}
