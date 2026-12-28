use super::*;
use crate::api::{Boot, LanAttachment};
use serde::{Deserialize, Serialize};

#[derive(Serialize)]
pub(super) struct Settings {
    editable: bool,
    settings: Option<Update>,
    lan_editable: bool,
    rbd_data_disks: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Update {
    name: String,
    hardware: Hardware,
    boot: BootOptions,
    share: Share,
    data_disks: Vec<String>,
    #[serde(default)]
    lan: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Hardware {
    cpus: u8,
    memory_mib: u32,
    memory_stats: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    guest_agent: Option<bool>,
    free_page_reporting: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    serial_log: Option<bool>,
    graphics: bool,
    vram_mib: u16,
    max_width: u16,
    max_height: u16,
    nic: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    gpu_devices: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    dxg_proxy: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    dxg_vram_max_mib: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    dxg_vram_fixed_mib: Option<u32>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct BootOptions {
    firmware: String,
    order: String,
    disk_controller: String,
    bios: String,
    kernel: String,
    initrd: String,
    append: String,
    seed: String,
    debug_firmware: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Share {
    shared_folder: String,
    shared_mount_path: String,
    #[serde(default)]
    shared_group_users: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    file_transfer: Option<bool>,
}

fn settings(request: Request, guest: &Guest, editable: bool) -> Settings {
    let (lan, lan_editable) = lan_settings(&request);
    let rbd_data_disks = request
        .boot
        .as_ref()
        .is_some_and(|boot| crate::rbd::is_uri(&boot.disk));
    Settings {
        editable: editable && request.boot.is_some(),
        lan_editable,
        rbd_data_disks,
        settings: request.boot.map(|boot| Update {
            name: request.name,
            hardware: Hardware {
                cpus: boot.cpus,
                memory_mib: boot.memory_mib,
                memory_stats: boot.memory_stats,
                guest_agent: Some(boot.guest_agent),
                free_page_reporting: boot.free_page_reporting,
                serial_log: Some(boot.serial_log),
                graphics: boot.graphics,
                vram_mib: boot.vram_mib,
                max_width: boot.max_width,
                max_height: if boot.graphics && guest.max_height.is_none() {
                    1200
                } else {
                    boot.max_height
                },
                nic: boot.nic,
                gpu_devices: Some(boot.gpu_devices),
                dxg_proxy: Some(boot.dxg_proxy),
                dxg_vram_max_mib: Some(boot.dxg_vram_max_mib),
                dxg_vram_fixed_mib: Some(boot.dxg_vram_fixed_mib),
            },
            boot: BootOptions {
                firmware: boot.firmware,
                order: boot.order,
                disk_controller: boot.disk_controller,
                bios: boot.bios,
                kernel: boot.kernel,
                initrd: boot.initrd,
                append: boot.append,
                seed: boot.seed,
                debug_firmware: boot.debug_firmware,
            },
            share: Share {
                shared_folder: boot.shared_folder,
                shared_mount_path: boot.shared_mount_path,
                shared_group_users: Some(boot.shared_group_users),
                file_transfer: Some(boot.file_transfer),
            },
            data_disks: boot.data_disks,
            lan,
        }),
    }
}

fn lan_settings(request: &Request) -> (Option<String>, bool) {
    let Ok(lans) = crate::net::lan_requests(request) else {
        return (None, false);
    };
    if crate::net::mode(request) != "lan" || lans.len() > 1 || !request.hostfwd.is_empty() {
        return (None, false);
    }
    let name = if request.boot.as_ref().is_some_and(|boot| boot.no_network) {
        String::new()
    } else {
        lans.first()
            .map_or_else(|| "default".into(), |lan| lan.name.clone())
    };
    (Some(name), true)
}

pub(super) const SELECT: &str = "SELECT v.request, v.guest, v.observed,
    EXISTS (SELECT 1 FROM remu_cluster_service_member m WHERE m.cluster=v.cluster AND m.vm_id=v.id AND m.managed), v.node
    FROM remu_cluster_vm v WHERE v.cluster=$1 AND v.id=$2";

pub(super) fn read_row(row: tokio_postgres::Row) -> Http<(Request, Guest, bool)> {
    let request = serde_json::from_value(row.get(0)).map_err(internal)?;
    let guest: Guest = serde_json::from_value(row.get(1)).map_err(internal)?;
    let editable = row.get::<_, bool>(2) && guest.state.finished() && !row.get::<_, bool>(3);
    Ok((request, guest, editable))
}

pub(super) async fn get(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(vm): Path<String>,
) -> Http<Json<Settings>> {
    auth(&controller, &headers)?;
    let slot = controller.db().await.map_err(internal)?;
    let row = slot
        .as_ref()
        .unwrap()
        .query_opt(SELECT, &[&controller.0.name, &vm])
        .await
        .map_err(internal)?
        .ok_or_else(|| missing("VM not found"))?;
    let (mut request, guest, editable) = read_row(row)?;
    if let Some(item) = access::resource(slot.as_ref().unwrap(), &controller.0.name, "vm", &vm)
        .await
        .map_err(internal)?
    {
        request.name = item.name;
    }
    Ok(Json(settings(request, &guest, editable)))
}

pub(super) async fn update(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(vm): Path<String>,
    Json(update): Json<Update>,
) -> Http<Json<Settings>> {
    auth(&controller, &headers)?;
    let _operation = access::lock_vm_operation(&controller, &vm).await?;
    if update.name.len() > 128 || update.name.chars().any(char::is_control) {
        return Err(bad("invalid VM name"));
    }
    let cluster = &controller.0.name;
    let mut slot = controller.db().await.map_err(internal)?;
    let tx = slot
        .as_mut()
        .unwrap()
        .transaction()
        .await
        .map_err(internal)?;
    controller.lock(&tx).await.map_err(internal)?;
    let managed = access::require_vm_manage(&tx, cluster, &vm).await?;
    let row = tx
        .query_opt(&format!("{SELECT} FOR UPDATE OF v"), &[cluster, &vm])
        .await
        .map_err(internal)?
        .ok_or_else(|| missing("VM not found"))?;
    let node_name: String = row.get(4);
    let (mut request, mut guest, editable) = read_row(row)?;
    if !editable {
        return Err(conflict(
            "only stopped VMs managed individually can change settings",
        ));
    }
    let original_request = request.clone();
    let (current_lan, _) = lan_settings(&request);
    let changed_lan = update.lan.filter(|lan| current_lan.as_ref() != Some(lan));
    let boot = request
        .boot
        .as_mut()
        .ok_or_else(|| conflict("VM has no editable boot settings"))?;
    // Older clients may submit the unchanged backend name they read before
    // settings responses exposed grouped display names.
    let display_name = managed
        .as_ref()
        .filter(|_| update.name == original_request.name)
        .map(|item| item.name.clone())
        .unwrap_or(update.name);
    request.name = display_name.clone();
    apply(
        boot,
        update.hardware,
        update.boot,
        update.share,
        update.data_disks,
    );
    if let Some(lan) = changed_lan {
        if current_lan.is_none() {
            return Err(conflict(
                "custom network attachments cannot be replaced with a single LAN",
            ));
        }
        if tx
            .query_opt(
                "SELECT 1 FROM remu_cluster_network_lease WHERE cluster=$1 AND vm_id=$2 LIMIT 1",
                &[cluster, &vm],
            )
            .await
            .map_err(internal)?
            .is_some()
        {
            return Err(conflict(
                "remove the fixed-IP forward before changing the VM LAN",
            ));
        }
        if !lan.is_empty() && (!valid_name(&lan) || tx.query_opt(
            "SELECT 1 FROM remu_cluster_network WHERE cluster=$1 AND name=$2 AND kind='overlay'",
            &[cluster, &lan],
        ).await.map_err(internal)?.is_none()) {
            return Err(bad("unknown LAN"));
        }
        boot.no_network = lan.is_empty();
        request.lan.clear();
        request.lan_cidr.clear();
        request.lan_nat = false;
        request.lans = if boot.no_network {
            vec![]
        } else {
            vec![LanAttachment {
                name: lan,
                cidr: String::new(),
                nat: false,
            }]
        };
        request.cluster_leases.clear();
        guest.lan = None;
        guest.lans.clear();
    }
    boot::validate(boot).map_err(|error| bad(error.to_string()))?;
    let check_pci = !boot.gpu_devices.is_empty()
        && original_request.boot.as_ref().is_none_or(|previous| previous.gpu_devices != boot.gpu_devices);
    let check_dxg = boot.dxg_proxy
        && original_request.boot.as_ref().is_none_or(|previous| !previous.dxg_proxy);
    if check_pci || check_dxg {
        let nodes = controller.nodes(&tx).await.map_err(internal)?;
        let tracked = controller.tracked(&tx).await.map_err(internal)?;
        let node = nodes.iter().find(|node| node.endpoint.name == node_name)
            .ok_or_else(|| missing("VM node not found"))?;
        let status = node.status(&tracked);
        if check_dxg && !status.dxg_proxy_available {
            return Err(conflict("DXG proxy is unavailable on the VM node"));
        }
        let devices = status.gpu_devices;
        let mut groups = std::collections::BTreeSet::new();
        for address in &boot.gpu_devices {
            let device = devices.iter().find(|device| device.address == *address && device.available)
                .ok_or_else(|| conflict(&format!("GPU {address} is unavailable on the VM node")))?;
            if !groups.insert(device.iommu_group.clone()) {
                return Err(bad("select at most one GPU per IOMMU group"));
            }
        }
    }
    let no_network = boot.no_network;
    guest.name = request.name.clone();
    guest.cpus = Some(boot.cpus);
    guest.memory_mib = Some(boot.memory_mib);
    guest.memory_stats_enabled = boot.memory_stats;
    guest.graphics = boot.graphics;
    guest.gpu_devices = boot.gpu_devices.clone();
    guest.dxg_proxy = boot.dxg_proxy;
    guest.dxg_vram_max_mib = boot.dxg_vram_max_mib;
    guest.dxg_vram_fixed_mib = boot.dxg_vram_fixed_mib;
    guest.vram_mib = boot.graphics.then_some(boot.vram_mib);
    guest.max_width = boot.graphics.then_some(boot.max_width);
    guest.max_height = boot.graphics.then_some(boot.max_height);
    crate::net::validate(&request, no_network).map_err(|error| bad(error.to_string()))?;
    access::validate_vm_settings(
        &tx,
        cluster,
        &vm,
        &original_request,
        &mut request,
        &mut guest,
    )
    .await?;
    access::update_vm_usage(&tx, cluster, &vm, &guest).await?;
    tx.execute(
        "UPDATE remu_cluster_vm SET name=$3,request=$4,guest=$5,desired='stopped',request_key=NULL
        WHERE cluster=$1 AND id=$2",
        &[
            cluster,
            &vm,
            &request.name,
            &serde_json::to_value(&request).map_err(internal)?,
            &serde_json::to_value(&guest).map_err(internal)?,
        ],
    )
    .await
    .map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    if managed.is_some() {
        request.name = display_name;
    }
    Ok(Json(settings(request, &guest, true)))
}

fn apply(
    boot: &mut Boot,
    hardware: Hardware,
    options: BootOptions,
    share: Share,
    data_disks: Vec<String>,
) {
    boot.cpus = hardware.cpus;
    boot.memory_mib = hardware.memory_mib;
    boot.memory_stats = hardware.memory_stats;
    boot.free_page_reporting = hardware.free_page_reporting;
    if let Some(enabled) = hardware.serial_log {
        boot.serial_log = enabled;
    }
    boot.graphics = hardware.graphics;
    boot.vram_mib = hardware.vram_mib;
    boot.max_width = hardware.max_width;
    boot.max_height = hardware.max_height;
    boot.nic = hardware.nic;
    if let Some(devices) = hardware.gpu_devices {
        boot.gpu_devices = devices;
    }
    if let Some(dxg_proxy) = hardware.dxg_proxy {
        boot.dxg_proxy = dxg_proxy;
    }
    if let Some(max) = hardware.dxg_vram_max_mib {
        boot.dxg_vram_max_mib = max;
    }
    if let Some(fixed) = hardware.dxg_vram_fixed_mib {
        boot.dxg_vram_fixed_mib = fixed;
    }
    if !boot.dxg_proxy && hardware.dxg_proxy == Some(false) {
        if hardware.dxg_vram_max_mib.is_none() {
            boot.dxg_vram_max_mib = 0;
        }
        if hardware.dxg_vram_fixed_mib.is_none() {
            boot.dxg_vram_fixed_mib = 0;
        }
    }
    boot.firmware = options.firmware;
    if let Some(enabled) = hardware.guest_agent {
        boot.guest_agent = enabled;
        if !enabled {
            boot.guest_agent_install = false;
        }
    }
    boot.order = options.order;
    boot.disk_controller = options.disk_controller;
    boot.bios = options.bios;
    boot.kernel = options.kernel;
    boot.initrd = options.initrd;
    boot.append = options.append;
    boot.seed = options.seed;
    boot.debug_firmware = options.debug_firmware;
    if let Some(enabled) = share.file_transfer {
        boot.file_transfer = enabled;
    }
    boot.shared_folder = share.shared_folder;
    boot.shared_mount_path = share.shared_mount_path;
    if let Some(users) = share.shared_group_users {
        boot.shared_group_users = users;
    } else if boot.shared_mount_path.is_empty() {
        boot.shared_group_users.clear();
    }
    boot.data_disks = data_disks;
    boot.create_disk_gib = 0;
    boot.overlay_base.clear();
    boot.overlay_size_bytes = None;
    if boot.order != "disk" || !boot.kernel.is_empty() {
        boot.fast_boot = false;
    }
}
