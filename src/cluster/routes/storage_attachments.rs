use super::*;
use std::collections::HashMap;

#[derive(serde::Serialize)]
pub(super) struct Attachment {
    vm_id: String,
    vm_name: String,
    node: String,
    state: api::State,
    unreachable: bool,
    kind: &'static str,
    path: String,
    device: &'static str,
}

pub(super) async fn list(
    State(controller): State<Controller>,
    headers: HeaderMap,
) -> Http<Json<Vec<Attachment>>> {
    auth(&controller, &headers)?;
    let slot = controller.read_db().await.map_err(internal)?;
    let client = slot.client();
    let nodes = controller.nodes(client).await.map_err(internal)?;
    let tracked = controller.tracked(client).await.map_err(internal)?;
    let boots: HashMap<String, serde_json::Value> = client
        .query(
            "SELECT id,request->'boot' FROM remu_cluster_vm WHERE cluster=$1",
            &[&controller.0.name],
        )
        .await
        .map_err(internal)?
        .into_iter()
        .filter_map(|row| Some((row.get(0), row.get::<_, Option<_>>(1)?)))
        .collect();
    let hot_disks = client.query("SELECT vm_id,kind,path FROM remu_cluster_hot_disk WHERE cluster=$1", &[&controller.0.name]).await.map_err(internal)?;
    drop(slot);

    let mut attachments = Vec::new();
    for guest in guests(&nodes, &tracked) {
        let mut add = |kind, path: &str, device| {
            if !path.is_empty() {
                attachments.push(Attachment {
                    vm_id: guest.id.clone(),
                    vm_name: guest.name.clone(),
                    node: guest.node.clone().unwrap_or_default(),
                    state: guest.state,
                    unreachable: guest.unreachable,
                    kind,
                    path: path.into(),
                    device,
                });
            }
        };
        if let Some(boot) = boots.get(&guest.id) {
            if let Some(disk) = boot["disk"].as_str() {
                add(
                    if crate::rbd::is_uri(disk) {
                        "rbd"
                    } else {
                        "raw"
                    },
                    disk,
                    "root",
                );
            }
            if let Some(disks) = boot["data_disks"].as_array() {
                for disk in disks.iter().filter_map(serde_json::Value::as_str) {
                    add("rbd", disk, "data");
                }
            }
            add(
                "cephfs",
                boot["shared_folder"].as_str().unwrap_or_default(),
                "share",
            );
        }
        add("iso", &guest.cdrom, "cdrom");
        for disk in &hot_disks {
            if disk.get::<_,String>(0) == guest.id {
                let kind = if disk.get::<_,String>(1) == "raw" { "raw" } else { "rbd" };
                add(kind, &disk.get::<_,String>(2), "data");
            }
        }
    }
    Ok(Json(attachments))
}
