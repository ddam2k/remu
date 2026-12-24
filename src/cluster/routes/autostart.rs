use super::*;
use crate::api::{Autostart, ContainerDiskEnv};

async fn inspect(controller: &Controller, node: Endpoint, disk: String) -> Http<Autostart> {
    if disk.is_empty() || crate::rbd::is_uri(&disk) {
        return Ok(Autostart::default());
    }
    Ok(
        container_env::inspect_disk::<Autostart>(controller, node, disk, "autostart")
            .await?
            .unwrap_or_default(),
    )
}

pub(super) async fn disk(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(node): Path<String>,
    Json(body): Json<ContainerDiskEnv>,
) -> Http<Json<Autostart>> {
    auth(&controller, &headers)?;
    let node = raw_node(&controller, &node).await?;
    Ok(Json(inspect(&controller, node, body.disk).await?))
}

pub(super) async fn get(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(vm): Path<String>,
) -> Http<Json<Option<Autostart>>> {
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
    let Some(boot) = request.boot else {
        return Ok(Json(None));
    };
    if let Some(startup) = boot.autostart {
        return Ok(Json(Some(startup)));
    }
    if !editable {
        return Ok(Json(None));
    }
    let node = raw_node(&controller, &node).await?;
    Ok(Json(Some(inspect(&controller, node, boot.disk).await?)))
}

pub(super) async fn update(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(vm): Path<String>,
    Json(startup): Json<Autostart>,
) -> Http<Json<Autostart>> {
    auth(&controller, &headers)?;
    startup.validate().map_err(|error| bad(error.to_string()))?;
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
            "only stopped VMs managed individually can change autostart",
        ));
    }
    let boot = request
        .boot
        .as_mut()
        .ok_or_else(|| conflict("VM has no editable boot settings"))?;
    if startup.container
        != inspect(&controller, node.clone(), boot.disk.clone())
            .await?
            .container
    {
        return Err(bad("autostart type does not match the boot disk"));
    }
    boot.autostart = Some(startup.clone());
    boot::validate(boot).map_err(|error| bad(error.to_string()))?;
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
    Ok(Json(startup))
}
