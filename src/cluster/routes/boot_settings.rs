use super::*;
use crate::api::{Boot, BootProfileRequest, BootProfileResult};
use serde_json::Value;

#[derive(serde::Serialize)]
pub(super) struct Settings {
    firmware: Option<String>,
    direct: bool,
    editable: bool,
    profile_available: bool,
    error: Option<String>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Action {
    Extract,
    Direct,
    Firmware,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Update {
    action: Action,
}

struct Target {
    request: Value,
    boot: Option<Boot>,
    node: String,
    editable: bool,
}

impl Target {
    fn settings(&self) -> Settings {
        Settings {
            firmware: self.boot.as_ref().map(|boot| boot.firmware.clone()),
            direct: self
                .boot
                .as_ref()
                .is_some_and(|boot| boot.fast_boot || !boot.kernel.is_empty()),
            editable: self.editable,
            profile_available: false,
            error: None,
        }
    }
}

async fn target(controller: &Controller, vm: &str) -> Http<Target> {
    let slot = controller.db().await.map_err(internal)?;
    let row = slot.as_ref().unwrap().query_opt(
        "SELECT v.request,v.node,v.observed,v.guest->>'state',
                EXISTS (SELECT 1 FROM remu_cluster_service_member m WHERE m.cluster=v.cluster AND m.vm_id=v.id AND m.managed)
         FROM remu_cluster_vm v WHERE v.cluster=$1 AND v.id=$2",
        &[&controller.0.name, &vm],
    ).await.map_err(internal)?.ok_or_else(|| missing("VM not found"))?;
    let request: Value = row.get(0);
    let boot = serde_json::from_value::<Request>(request.clone())
        .map_err(internal)?
        .boot;
    let state: String = row.get(3);
    let editable = row.get::<_, bool>(2)
        && matches!(state.as_str(), "stopped" | "failed")
        && !row.get::<_, bool>(4)
        && boot.as_ref().is_some_and(|boot| {
            boot.order == "disk"
                && !boot.disk.is_empty()
                && !crate::rbd::is_uri(&boot.disk)
                && boot.kernel.is_empty()
                && boot.initrd.is_empty()
                && boot.append.is_empty()
        });
    Ok(Target {
        request,
        boot,
        node: row.get(1),
        editable,
    })
}

async fn node_profile(
    controller: &Controller,
    target: &Target,
    extract: bool,
) -> Http<BootProfileResult> {
    let (nodes, _) = controller.inventory().await.map_err(internal)?;
    let node = nodes
        .into_iter()
        .find(|node| node.endpoint.name == target.node && node.fresh)
        .ok_or_else(|| unavailable("VM node is unavailable"))?;
    let disk = target
        .boot
        .as_ref()
        .ok_or_else(|| conflict("VM has no boot disk"))?
        .disk
        .clone();
    let body = serde_json::to_vec(&BootProfileRequest { disk, extract }).map_err(internal)?;
    let reply = controller
        .node_request(
            node.endpoint,
            Method::POST,
            "/v1/node/boot-profile".into(),
            Bytes::from(body),
            None,
        )
        .await
        .map_err(|_| unavailable("boot profile service is unavailable on the VM node"))?;
    if !reply.status.is_success() {
        return Err(unavailable(
            "boot profile service is unavailable on the VM node",
        ));
    }
    serde_json::from_slice(&reply.body).map_err(internal)
}

pub(super) async fn get_settings(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(vm): Path<String>,
) -> Http<Json<Settings>> {
    auth(&controller, &headers)?;
    let target = target(&controller, &vm).await?;
    let mut settings = target.settings();
    if settings.editable {
        settings.profile_available = node_profile(&controller, &target, false)
            .await
            .is_ok_and(|profile| profile.available);
    }
    Ok(Json(settings))
}

pub(super) async fn update(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(vm): Path<String>,
    Json(update): Json<Update>,
) -> Http<Json<Settings>> {
    auth(&controller, &headers)?;
    let _operation = access::lock_vm_operation(&controller, &vm).await?;
    let target = target(&controller, &vm).await?;
    if !target.editable {
        return Err(conflict(
            "stop a RAW disk VM with firmware boot settings before changing its boot profile",
        ));
    }
    let mut settings = target.settings();
    match update.action {
        Action::Extract => {
            let result = match node_profile(&controller, &target, true).await {
                Ok(profile) => profile,
                Err(Error(_, error, _)) => BootProfileResult {
                    available: false,
                    error: Some(error),
                },
            };
            settings.profile_available = result.available;
            settings.direct = result.available;
            settings.error = result.error;
        }
        Action::Direct => {
            let result = node_profile(&controller, &target, false).await?;
            if !result.available {
                return Err(conflict("extract a valid direct-boot profile first"));
            }
            settings.profile_available = true;
            settings.direct = true;
        }
        Action::Firmware => {
            settings.direct = false;
            settings.profile_available = node_profile(&controller, &target, false)
                .await
                .is_ok_and(|profile| profile.available);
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
    access::require_vm_manage(&tx, &controller.0.name, &vm).await?;
    let rows = tx.execute(
        "UPDATE remu_cluster_vm v
           SET request=jsonb_set(jsonb_set(v.request,'{boot,fast_boot}',to_jsonb($3::bool)),'{boot,create_disk_gib}','0'),
               desired='stopped',request_key=NULL
         WHERE v.cluster=$1 AND v.id=$2 AND v.request=$4 AND v.node=$5
           AND v.observed AND v.guest->>'state' IN ('stopped','failed')
           AND NOT EXISTS (SELECT 1 FROM remu_cluster_service_member m WHERE m.cluster=v.cluster AND m.vm_id=v.id AND m.managed)",
        &[&controller.0.name, &vm, &settings.direct, &target.request, &target.node],
    ).await.map_err(internal)?;
    if rows != 1 {
        return Err(conflict(
            "VM status or boot settings changed during the operation",
        ));
    }
    tx.commit().await.map_err(internal)?;
    Ok(Json(settings))
}
