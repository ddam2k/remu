use super::*;
use crate::api::{ContainerDiskEnv, ContainerEnv};

async fn inspect_disk(
    controller: &Controller,
    node: Endpoint,
    disk: String,
) -> Http<Option<ContainerEnv>> {
    let reply = controller
        .node_request(
            node,
            Method::POST,
            "/v1/node/storage/container-env".into(),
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
                .unwrap_or("Docker environment could not be read from the VM node")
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
    Ok(Json(inspect_disk(&controller, node, body.disk).await?))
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
    Ok(Json(inspect_disk(&controller, node, boot.disk).await?))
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
    let mut slot = controller.db().await.map_err(internal)?;
    let tx = slot
        .as_mut()
        .unwrap()
        .transaction()
        .await
        .map_err(internal)?;
    controller.lock(&tx).await.map_err(internal)?;
    access::require_vm_manage(&tx, cluster, &vm).await?;
    let row = tx
        .query_opt(
            &format!("{} FOR UPDATE OF v", vm_settings::SELECT),
            &[cluster, &vm],
        )
        .await
        .map_err(internal)?
        .ok_or_else(|| missing("VM not found"))?;
    let node_name: String = row.get(4);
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
    let node = controller
        .nodes(&tx)
        .await
        .map_err(internal)?
        .into_iter()
        .find(|node| node.endpoint.name == node_name && node.ready_for_vms())
        .ok_or_else(|| unavailable("VM node is unreachable"))?;
    if inspect_disk(&controller, node.endpoint, boot.disk.clone())
        .await?
        .is_none()
    {
        return Err(conflict(
            "container environment requires a Docker RAW image",
        ));
    }
    tx.execute(
        "UPDATE remu_cluster_vm SET request=$3, desired='stopped', request_key=NULL WHERE cluster=$1 AND id=$2",
        &[cluster, &vm, &serde_json::to_value(&request).map_err(internal)?],
    ).await.map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    Ok(Json(env))
}
