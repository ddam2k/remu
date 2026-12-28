use super::{db::*, *};
use crate::{
    api::{self, Guest, Request},
    boot,
};
use axum::{
    Json, Router,
    extract::ws::{CloseFrame, Message as WsMessage, WebSocket, WebSocketUpgrade},
    extract::{DefaultBodyLimit, Path, Query, State},
    http::{Uri, header},
    response::{IntoResponse, Response},
    routing::get,
};
use futures_util::{SinkExt, StreamExt};
use serde_json::json;
use std::collections::{HashMap, HashSet};
use subtle::ConstantTimeEq;
use tokio_tungstenite::{
    connect_async_with_config,
    tungstenite::{
        Error as NodeWsError, Message as NodeMessage, client::IntoClientRequest,
        protocol::WebSocketConfig,
    },
};

pub(super) mod access;
mod archive;
mod autostart;
mod boot_settings;
mod container_env;
pub(super) mod container_jobs;
mod ingress;
pub(super) mod hotplug;
pub(super) mod image_versions;
pub(super) mod inventory_cache;
mod raw_qcow2;
mod raw_upload;
pub(super) mod rollouts;
mod storage_attachments;
mod transfer;
mod volume_files;
mod vm_settings;

pub(super) struct Error(
    pub(super) StatusCode,
    pub(super) String,
    pub(super) Option<serde_json::Value>,
);
type Http<T> = std::result::Result<T, Error>;

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let mut body = json!({"error": self.1});
        if let Some(details) = self.2 {
            body["details"] = details;
        }
        (self.0, Json(body)).into_response()
    }
}
fn bad(message: impl Into<String>) -> Error {
    Error(StatusCode::BAD_REQUEST, message.into(), None)
}
fn conflict(message: impl Into<String>) -> Error {
    Error(StatusCode::CONFLICT, message.into(), None)
}
fn missing(message: impl Into<String>) -> Error {
    Error(StatusCode::NOT_FOUND, message.into(), None)
}
fn unavailable(message: impl Into<String>) -> Error {
    Error(StatusCode::SERVICE_UNAVAILABLE, message.into(), None)
}
fn internal(error: impl std::fmt::Display) -> Error {
    eprintln!("cluster API: {error}");
    unavailable("cluster operation unavailable")
}

fn auth(controller: &Controller, headers: &HeaderMap) -> Http<()> {
    let valid = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .is_some_and(|value| bool::from(value.as_bytes().ct_eq(controller.0.token.as_bytes())));
    if valid {
        Ok(())
    } else {
        Err(Error(
            StatusCode::UNAUTHORIZED,
            "invalid bearer token".into(),
            None,
        ))
    }
}

pub(super) fn router(controller: Controller) -> Router {
    let router = Router::new()
        .route(
            "/v1/container-jobs",
            get(container_jobs::list).post(container_jobs::submit),
        )
        .route("/v1/container-jobs/{id}", get(container_jobs::show))
        .route("/v1/container-images", get(image_versions::list))
        .route("/v1/container-images/{id}", get(image_versions::show).delete(image_versions::delete))
        .route(
            "/v1/container-jobs/image/{node}",
            axum::routing::post(container_jobs::image_settings),
        )
        .route("/v1/cluster/status", get(cluster_status))
        .route("/v1/nodes", get(node_list).post(node_add))
        .route(
            "/v1/nodes/{node}",
            get(node_show).put(node_update).delete(node_delete),
        )
        .route("/v1/networks", get(network_list).post(network_create))
        .route(
            "/v1/networks/{network}",
            get(network_show).delete(network_delete),
        )
        .route("/v1/routers", get(router_list).post(router_create))
        .route(
            "/v1/routers/{name}",
            get(router_show).put(router_update).delete(router_delete),
        )
        .route("/v1/routers/{name}/nodes", get(router_nodes))
        .route(
            "/v1/network-forwards",
            get(forward_list).post(forward_create),
        )
        .route(
            "/v1/network-forwards/{name}",
            get(forward_show).put(forward_update).delete(forward_delete),
        )
        .route("/v1/ingresses", get(ingress::list).post(ingress::create))
        .route(
            "/v1/ingresses/{name}",
            get(ingress::show)
                .put(ingress::update)
                .delete(ingress::delete),
        )
        .route(
            "/v1/ingress-certificates",
            get(ingress::certificates).post(ingress::register_certificate),
        )
        .route(
            "/v1/ingress-certificates/{name}",
            get(ingress::certificate_show)
                .put(ingress::replace_certificate)
                .delete(ingress::delete_certificate),
        )
        .route(
            "/v1/service-groups",
            get(service_group_list).post(service_group_create),
        )
        .route(
            "/v1/service-groups/{group}",
            get(service_group_show).put(service_group_update).delete(service_group_delete),
        )
        .route("/v1/service-groups/{group}/scale", axum::routing::put(service_group_scale))
        .route("/v1/service-groups/{group}/revisions", get(rollouts::revisions))
        .route("/v1/service-groups/{group}/rollouts", axum::routing::post(rollouts::start))
        .route("/v1/service-groups/{group}/rollouts/{id}", get(rollouts::show))
        .route("/v1/service-groups/{group}/rollouts/{id}/retry", axum::routing::post(rollouts::retry))
        .route("/v1/service-groups/{group}/rollback", axum::routing::post(rollouts::rollback))
        .route("/v1/service-groups/{group}/deployments", axum::routing::post(container_jobs::deploy))
        .route("/v1/service-groups/{group}/deployments/{id}", get(container_jobs::deployment))
        .route("/v1/service-groups/{group}/deployments/{id}/logs/{vm}", get(container_jobs::deployment_log))
        .route(
            "/v1/storage/raw/{node}",
            get(raw_collection).post(raw_collection),
        )
        .route(
            "/v1/storage/raw/{node}/{name}",
            get(raw_item).put(raw_item).delete(raw_item),
        )
        .route(
            "/v1/storage/raw/{node}/{name}/qcow2",
            get(raw_qcow2::export).post(raw_qcow2::import),
        )
        .route(
            "/v1/storage/raw/{node}/{name}/volumes",
            get(volume_files::raw),
        )
        .route("/v1/storage/raw/{node}/{name}/files", get(volume_files::raw))
        .route("/v1/storage/raw/{node}/{name}/upload/{kind}", axum::routing::post(raw_upload::upload))
        .route("/v1/storage/raw/{node}/{name}/boot", get(access::raw_boot::download).put(access::raw_boot::save).delete(access::raw_boot::remove))
        .route(
            "/v1/storage/raw/{node}/{name}/file",
            get(volume_files::raw)
                .put(volume_files::raw)
                .delete(volume_files::raw),
        )
        .route(
            "/v1/storage/raw/{node}/{name}/overlay",
            axum::routing::post(raw_overlay_create),
        )
        .route(
            "/v1/storage/raw/{node}/{name}/docker",
            axum::routing::post(raw_docker_create),
        )
        .route(
            "/v1/storage/raw/{node}/qcow2/capabilities",
            get(raw_qcow2::capabilities),
        )
        .route("/v1/storage/rbd", get(rbd_list).post(rbd_create))
        .route(
            "/v1/storage/rbd/{name}",
            get(rbd_show).put(rbd_resize).delete(rbd_delete),
        )
        .route("/v1/storage/rbd/{name}/volumes", get(volume_files::rbd))
        .route("/v1/storage/rbd/{name}/files", get(volume_files::rbd))
        .route(
            "/v1/storage/rbd/{name}/file",
            get(volume_files::rbd)
                .put(volume_files::rbd)
                .delete(volume_files::rbd),
        )
        .route(
            "/v1/storage/cephfs",
            get(cephfs_collection).post(cephfs_collection),
        )
        .route(
            "/v1/storage/cephfs/{name}",
            get(cephfs_item).delete(cephfs_item),
        )
        .route("/v1/storage/iso", get(iso_collection))
        .route("/v1/storage/iso/{name}", get(iso_item).delete(iso_item))
        .route(
            "/v1/storage/iso/{name}/chunks/{offset}",
            axum::routing::put(iso_chunk)
                .layer(DefaultBodyLimit::max(crate::server::iso::MAX_CHUNK)),
        )
        .route(
            "/v1/storage/iso/{name}/complete",
            axum::routing::post(iso_complete),
        )
        .route(
            "/v1/storage/iso/{name}/upload",
            axum::routing::delete(iso_cancel),
        )
        .route("/v1/snapshots", get(snapshot_list))
        .route(
            "/v1/snapshots/{id}",
            get(snapshot_show).delete(snapshot_delete),
        )
        .route(
            "/v1/snapshots/{id}/template-demand",
            get(access::snapshot_template_demand),
        )
        .route("/v1/vms", get(vm_list).post(vm_start))
        .route("/v1/vms/{vm}/archive", axum::routing::post(archive::create))
        .route("/v1/archives", get(archive::list))
        .route("/v1/archives/{id}", axum::routing::put(archive::memo))
        .route("/v1/archives/{id}/retry", axum::routing::post(archive::retry))
        .route("/v1/archives/{id}/restore", axum::routing::post(archive::restore))
        .route("/v1/storage/attachments", get(storage_attachments::list))
        .route(
            "/v1/storage/container-env/{node}",
            axum::routing::post(container_env::disk),
        )
        .route(
            "/v1/vms/{vm}/container-env",
            get(container_env::get).put(container_env::update),
        )
        .route(
            "/v1/storage/autostart/{node}",
            axum::routing::post(autostart::disk),
        )
        .route(
            "/v1/vms/{vm}/autostart",
            get(autostart::get).put(autostart::update),
        )
        .route("/v1/vms/{vm}", get(vm_status).delete(vm_delete))
        .route("/v1/vms/{vm}/delete-plan", get(vm_delete_plan))
        .route("/v1/vms/{vm}/start", axum::routing::post(vm_restart))
        .route("/v1/vms/{vm}/agent/install", get(agent_install_check).post(agent_install))
        .route("/v1/vms/{vm}/agent/install/serial", axum::routing::post(agent_install_serial))
        .route("/v1/vms/{vm}/hotplug", get(hotplug::list).post(hotplug::attach))
        .route("/v1/vms/{vm}/hotplug/{id}", axum::routing::delete(hotplug::detach))
        .route("/v1/vms/{vm}/development", get(hotplug::development_status).post(hotplug::development_start).delete(hotplug::development_stop))
        .route(
            "/v1/vms/{vm}/transfer",
            get(transfer::status).put(transfer::attach),
        )
        .route(
            "/v1/vms/{vm}/transfer/files",
            get(transfer::list).post(transfer::mkdir),
        )
        .route(
            "/v1/vms/{vm}/transfer/file",
            get(transfer::download).put(transfer::upload),
        )
        .route(
            "/v1/vms/{vm}/boot",
            get(boot_settings::get_settings).put(boot_settings::update),
        )
        .route(
            "/v1/vms/{vm}/settings",
            get(vm_settings::get).put(vm_settings::update),
        )
        .route(
            "/v1/vms/{vm}/compute",
            axum::routing::put(vm_compute_update),
        )
        .route(
            "/v1/vms/{vm}/display",
            axum::routing::put(vm_display_update),
        )
        .route(
            "/v1/vms/{vm}/{action}",
            get(proxy_action).post(proxy_action),
        )
        .route(
            "/v1/vms/{vm}/screen/delta",
            axum::routing::post(proxy_screen_delta),
        )
        .route("/v1/vms/{vm}/screen/ws", get(proxy_screen_ws))
        .route("/v1/vms/{vm}/console/ws", get(proxy_console_ws))
        .route(
            "/v1/vms/{vm}/console/size",
            get(proxy_console_size).put(proxy_console_size),
        )
        .route("/v1/vms/{vm}/snapshots/{id}", get(proxy_snapshot))
        .route(
            "/v1/vms/{vm}/snapshots/{id}/restore-check",
            get(vm_restore_check),
        )
        .route(
            "/v1/vms/{vm}/snapshots/{id}/restore",
            axum::routing::post(vm_restore),
        )
        .route(
            "/v1/vms/{vm}/cdrom",
            axum::routing::put(proxy_cdrom).delete(proxy_cdrom),
        )
        .layer(DefaultBodyLimit::max((1 << 20) + (64 << 10)));
    access::routes(router)
        .layer(axum::middleware::from_fn_with_state(
            controller.clone(),
            access::middleware,
        ))
        .with_state(controller)
}

async fn all_snapshots(controller: &Controller) -> Http<Vec<api::Snapshot>> {
    let (nodes, _) = controller.inventory().await.map_err(internal)?;
    let requests = nodes
        .into_iter()
        .filter(|node| !node.network_only())
        .map(|node| async move {
            if !node.fresh {
                return Err(unavailable(format!(
                    "node {} is unreachable; snapshot list would be incomplete",
                    node.endpoint.name
                )));
            }
            let reply = controller
                .node_request(
                    node.endpoint.clone(),
                    Method::GET,
                    "/v1/node/snapshots".into(),
                    Bytes::new(),
                    None,
                )
                .await
                .map_err(internal)?;
            if !reply.status.is_success() {
                return Err(unavailable(format!(
                    "node {} could not list snapshots",
                    node.endpoint.name
                )));
            }
            let mut items: Vec<api::Snapshot> =
                serde_json::from_slice(&reply.body).map_err(internal)?;
            for item in &mut items {
                item.node = node.endpoint.name.clone();
            }
            Ok(items)
        });
    let mut snapshots: Vec<_> = futures_util::future::try_join_all(requests)
        .await?
        .into_iter()
        .flatten()
        .collect();
    snapshots.sort_by(|a, b| {
        b.created_at_unix_ms
            .cmp(&a.created_at_unix_ms)
            .then_with(|| b.id.cmp(&a.id))
    });
    access::reconcile_snapshots(controller, &snapshots, None).await?;
    mark_automatic_snapshots(controller, &mut snapshots).await?;
    Ok(snapshots)
}

async fn snapshots_on_node(controller: &Controller, node: &str) -> Http<Vec<api::Snapshot>> {
    let endpoint = raw_node(controller, node).await?;
    let reply = controller
        .node_request(
            endpoint,
            Method::GET,
            "/v1/node/snapshots".into(),
            Bytes::new(),
            None,
        )
        .await
        .map_err(internal)?;
    if !reply.status.is_success() {
        return Err(unavailable("snapshot node could not list snapshots"));
    }
    let mut items: Vec<api::Snapshot> = serde_json::from_slice(&reply.body).map_err(internal)?;
    for item in &mut items {
        item.node = node.to_owned();
    }
    access::reconcile_snapshots(controller, &items, Some(node)).await?;
    mark_automatic_snapshots(controller, &mut items).await?;
    Ok(items)
}

async fn mark_automatic_snapshots(controller: &Controller, snapshots: &mut [api::Snapshot]) -> Http<()> {
    let slot = controller.read_db().await.map_err(internal)?;
    let ids: HashSet<String> = slot.client().query("SELECT automatic_snapshot_id FROM remu_cluster_service_group WHERE cluster=$1 AND automatic_snapshot_id IS NOT NULL", &[&controller.0.name]).await.map_err(internal)?.into_iter().map(|row| row.get(0)).collect();
    for snapshot in snapshots { snapshot.system_managed = ids.contains(&snapshot.id); }
    Ok(())
}

async fn reject_automatic_snapshot(controller: &Controller, id: &str) -> Http<()> {
    if id.is_empty() { return Ok(()); }
    let reservation = controller.db().await.map_err(internal)?;
    if reservation.as_ref().unwrap().query_opt("SELECT 1 FROM remu_cluster_archive WHERE cluster=$1 AND phase IN ('backing_up','cleanup','restoring') AND (plan->'snapshots') ? $2 LIMIT 1", &[&controller.0.name,&id]).await.map_err(internal)?.is_some() { return Err(conflict("snapshot archive operation pending")); }
    drop(reservation);
    let slot = controller.read_db().await.map_err(internal)?;
    if slot.client().query_opt("SELECT 1 FROM remu_cluster_service_group WHERE cluster=$1 AND automatic_snapshot_id=$2", &[&controller.0.name,&id]).await.map_err(internal)?.is_some() {
        return Err(conflict("automatic snapshot is managed by its service group"));
    }
    Ok(())
}

async fn find_snapshot(controller: &Controller, id: &str) -> Http<api::Snapshot> {
    let record = {
        let slot = controller.db().await.map_err(internal)?;
        access::resource(slot.as_ref().unwrap(), &controller.0.name, "snapshot", id)
            .await
            .map_err(internal)?
    };
    let snapshots = if let Some(node) = record.as_ref().and_then(|item| item.node.as_deref()) {
        snapshots_on_node(controller, node).await?
    } else {
        all_snapshots(controller).await?
    };
    let snapshot = snapshots
        .into_iter()
        .find(|item| item.id == id)
        .ok_or_else(|| missing("snapshot not found"))?;
    if record.is_some_and(|item| item.reference.as_deref() != Some(snapshot.vm_id.as_str())) {
        return Err(conflict("snapshot ownership does not match node catalog"));
    }
    Ok(snapshot)
}

async fn snapshot_list(State(controller): State<Controller>, headers: HeaderMap) -> Http<Response> {
    auth(&controller, &headers)?;
    if let Some(sample) = inventory_cache::read(&controller, &headers, "snapshots").await? {
        return Ok(Json(sample).into_response());
    }
    Ok(Json(all_snapshots(&controller).await?).into_response())
}

async fn snapshot_show(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Http<Json<api::Snapshot>> {
    auth(&controller, &headers)?;
    if !api::valid_snapshot_id(&id) {
        return Err(bad("invalid snapshot ID"));
    }
    let item = find_snapshot(&controller, &id).await?;
    access::check_resource(&controller, "vm", &item.vm_id, "view").await?;
    Ok(Json(item))
}

async fn snapshot_delete(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Http<StatusCode> {
    auth(&controller, &headers)?;
    if !api::valid_snapshot_id(&id) {
        return Err(bad("invalid snapshot ID"));
    }
    // Group mode already holds this lock in the access middleware.
    let _operation = if access::current().is_some_and(|context| !context.enabled) {
        Some(
            access::operations::try_lock(&controller, "snapshot", &id)
                .await
                .map_err(internal)?
                .ok_or_else(|| conflict("snapshot operation in progress"))?,
        )
    } else {
        None
    };
    let item = find_snapshot(&controller, &id).await?;
    access::check_resource(&controller, "vm", &item.vm_id, "delete").await?;
    let slot = controller.db().await.map_err(internal)?;
    if let Some(record) =
        access::resource(slot.as_ref().unwrap(), &controller.0.name, "snapshot", &id)
            .await
            .map_err(internal)?
    {
        if access::has_dependents(slot.as_ref().unwrap(), &controller.0.name, &record).await? {
            return Err(conflict("snapshot_in_use"));
        }
    }
    let in_group = slot
        .as_ref()
        .unwrap()
        .query_opt(
            "SELECT 1 FROM remu_cluster_service_group
              WHERE cluster=$1 AND (config->>'snapshot_id'=$2 OR automatic_snapshot_id=$2) LIMIT 1",
            &[&controller.0.name, &id],
        )
        .await
        .map_err(internal)?
        .is_some();
    if in_group {
        return Err(conflict("snapshot is used by a service group"));
    }
    let in_clone = slot
        .as_ref()
        .unwrap()
        .query_opt(
            "SELECT 1 FROM remu_cluster_vm
             WHERE cluster=$1 AND desired='running'
               AND ((NOT observed AND request->>'snapshot_template_id'=$2)
                    OR (request->>'snapshot_id'=$2 AND (NOT observed OR guest->>'state'='starting'))) LIMIT 1",
            &[&controller.0.name, &id],
        )
        .await
        .map_err(internal)?
        .is_some();
    if in_clone {
        return Err(conflict("snapshot is being copied or restored"));
    }
    drop(slot);
    let (nodes, _) = controller.inventory().await.map_err(internal)?;
    let node = nodes
        .into_iter()
        .find(|node| node.endpoint.name == item.node && node.fresh)
        .ok_or_else(|| unavailable("snapshot node unavailable"))?;
    let reply = controller
        .node_request(
            node.endpoint,
            Method::DELETE,
            format!("/v1/node/snapshots/{id}"),
            Bytes::new(),
            None,
        )
        .await
        .map_err(internal)?;
    if reply.status != StatusCode::NO_CONTENT {
        let message = serde_json::from_slice::<serde_json::Value>(&reply.body)
            .ok()
            .and_then(|body| body.get("error")?.as_str().map(str::to_owned))
            .unwrap_or_else(|| "snapshot deletion failed".into());
        return Err(Error(reply.status, message, None));
    }
    access::remove_snapshot_record(&controller, &id, &item.vm_id).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct StorageCreate {
    name: String,
    size_gib: u16,
    #[serde(default)]
    clone_from: Option<String>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct StorageResize {
    size_gib: u16,
}

async fn rbd_in_use(controller: &Controller, uri: &str) -> Http<bool> {
    let slot = controller.db().await.map_err(internal)?;
    Ok(slot
        .as_ref()
        .unwrap()
        .query_opt(
            "SELECT 1 FROM remu_cluster_disk_lease WHERE cluster=$1 AND uri=$2",
            &[&controller.0.name, &uri],
        )
        .await
        .map_err(internal)?
        .is_some())
}

fn managed_rbd_name(name: &str) -> Http<String> {
    let uri = format!("rbd:remu-vm/{name}");
    crate::rbd::parse(&uri).map_err(|error| bad(error.to_string()))?;
    Ok(uri)
}

async fn rbd_list(State(controller): State<Controller>, headers: HeaderMap) -> Http<Response> {
    auth(&controller, &headers)?;
    if let Some(sample) = inventory_cache::read(&controller, &headers, "storage/rbd").await? {
        return Ok(Json(sample).into_response());
    }
    let images = tokio::task::spawn_blocking(crate::rbd::list_managed)
        .await
        .map_err(internal)?
        .map_err(internal)?;
    Ok(Json(images).into_response())
}

async fn rbd_show(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Http<Json<crate::rbd::ManagedImage>> {
    auth(&controller, &headers)?;
    managed_rbd_name(&name)?;
    let image = tokio::task::spawn_blocking(move || crate::rbd::managed_image(&name))
        .await
        .map_err(internal)?
        .map_err(|error| missing(&error.to_string()))?;
    Ok(Json(image))
}

async fn rbd_create(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Json(body): Json<StorageCreate>,
) -> Http<(StatusCode, Json<crate::rbd::ManagedImage>)> {
    auth(&controller, &headers)?;
    let uri = managed_rbd_name(&body.name)?;
    let _target = hotplug::lock_volume(&controller, &uri).await?;
    if !(1..=128).contains(&body.size_gib) {
        return Err(bad("size_gib must be 1–128"));
    }
    let _source = if let Some(source) = &body.clone_from {
        let source_uri = managed_rbd_name(source)?;
        if source_uri == uri {
            return Err(bad("RBD clone must have a different name"));
        }
        let lock = hotplug::lock_volume(&controller, &source_uri).await?;
        if rbd_in_use(&controller, &source_uri).await? {
            return Err(conflict("RBD clone source is assigned to an active VM"));
        }
        Some(lock)
    } else {
        None
    };
    let image = tokio::task::spawn_blocking(move || {
        if let Some(source) = body.clone_from {
            return crate::rbd::clone_managed(&source, &body.name, u64::from(body.size_gib) << 30);
        }
        crate::rbd::create(&uri, u64::from(body.size_gib) << 30)?;
        crate::rbd::managed_image(&body.name)
    })
    .await
    .map_err(internal)?
    .map_err(|error| conflict(&error.to_string()))?;
    Ok((StatusCode::CREATED, Json(image)))
}

async fn rbd_resize(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Json(body): Json<StorageResize>,
) -> Http<Json<crate::rbd::ManagedImage>> {
    auth(&controller, &headers)?;
    let uri = managed_rbd_name(&name)?;
    let _volume = hotplug::lock_volume(&controller, &uri).await?;
    if rbd_in_use(&controller, &uri).await? {
        return Err(conflict("RBD image is assigned to an active VM"));
    }
    if !(1..=128).contains(&body.size_gib) {
        return Err(bad("size_gib must be 1–128"));
    }
    let image = tokio::task::spawn_blocking(move || {
        crate::rbd::resize_managed(&name, u64::from(body.size_gib) << 30)
    })
    .await
    .map_err(internal)?
    .map_err(|error| conflict(&error.to_string()))?;
    Ok(Json(image))
}

async fn rbd_delete(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Http<StatusCode> {
    auth(&controller, &headers)?;
    let uri = managed_rbd_name(&name)?;
    let _volume = hotplug::lock_volume(&controller, &uri).await?;
    if rbd_in_use(&controller, &uri).await? {
        return Err(conflict("RBD image is assigned to an active VM"));
    }
    tokio::task::spawn_blocking(move || crate::rbd::remove_managed(&name))
        .await
        .map_err(internal)?
        .map_err(|error| conflict(&error.to_string()))?;
    Ok(StatusCode::NO_CONTENT)
}

async fn raw_collection(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(node): Path<String>,
    method: Method,
    body: Bytes,
) -> Http<Response> {
    auth(&controller, &headers)?;
    if !matches!(method, Method::GET | Method::POST) {
        return Err(missing("unsupported storage action"));
    }
    if method == Method::GET && valid_name(&node) {
        if let Some(sample) =
            inventory_cache::read(&controller, &headers, &format!("storage/raw/{node}")).await?
        {
            return Ok(Json(sample).into_response());
        }
    }
    let _volume = if method == Method::POST {
        let payload: serde_json::Value = serde_json::from_slice(&body).map_err(|_| bad("invalid RAW image request"))?;
        let name = payload["name"].as_str().filter(|name| valid_name(name)).ok_or_else(|| bad("invalid RAW image name"))?;
        Some(hotplug::lock_volume(&controller, &format!("raw:{node}/{name}")).await?)
    } else { None };
    raw_proxy(&controller, &node, None, method, body).await
}

async fn raw_item(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path((node, name)): Path<(String, String)>,
    method: Method,
    body: Bytes,
) -> Http<Response> {
    auth(&controller, &headers)?;
    if !matches!(method, Method::GET | Method::PUT | Method::DELETE) {
        return Err(missing("unsupported storage action"));
    }
    let _volume = if method != Method::GET {
        let key = format!("raw:{node}/{name}");
        let guard = hotplug::lock_volume(&controller, &key).await?;
        if hotplug::reserved(&controller, &key).await? { return Err(conflict("RAW image is reserved for hotplug")); }
        Some(guard)
    } else { None };
    if method == Method::DELETE && let Some(id) = headers.get("x-remu-image-version") {
        let expected = id.to_str().map_err(|_| bad("invalid image version"))?;
        let version = image_versions::source(&controller, expected).await?;
        if version.node != node || version.name != name {
            return Err(conflict("image version does not match RAW disk"));
        }
        let target = raw_node(&controller, &node).await?;
        let reply = controller.node_request(target, Method::GET,
            format!("/v1/node/storage/raw/{name}"), Bytes::new(), None).await.map_err(internal)?;
        let raw: serde_json::Value = serde_json::from_slice(&reply.body).map_err(internal)?;
        if raw["image_version_id"] != expected {
            return Err(conflict("RAW disk has been replaced"));
        }
    }
    raw_proxy(&controller, &node, Some(&name), method, body).await
}

async fn raw_overlay_create(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path((node, name)): Path<(String, String)>,
    Json(body): Json<api::CreateOverlay<api::OverlaySource>>,
) -> Http<Response> {
    auth(&controller, &headers)?;
    if !valid_name(&name) {
        return Err(bad("invalid RAW image name"));
    }
    if body
        .size_bytes
        .is_some_and(|size| !(512..=crate::disk::MAX_DISK).contains(&size) || size % 512 != 0)
    {
        return Err(bad(
            "overlay size must be a multiple of 512 bytes and at most 128 GiB",
        ));
    }
    let _volume = hotplug::lock_volume(&controller, &format!("raw:{node}/{name}")).await?;
    let _source = if let api::OverlaySource::Raw { name: source } = &body.source {
        if source == &name { return Err(bad("overlay source and target must differ")); }
        Some(hotplug::lock_volume(&controller, &format!("raw:{node}/{source}")).await?)
    } else { None };
    let target = raw_node(&controller, &node).await?;
    let source = match body.source {
        api::OverlaySource::Raw { name } if valid_name(&name) => {
            api::NodeOverlaySource::Raw { name }
        }
        api::OverlaySource::Snapshot { id, node } if api::valid_snapshot_id(&id) => {
            reject_automatic_snapshot(&controller, &id).await?;
            let source = raw_node(&controller, &node).await?;
            let disk = controller
                .prepare_snapshot_disk(&source, &target, &id)
                .await
                .map_err(|error| conflict(format!("prepare snapshot disk: {error:#}")))?;
            api::NodeOverlaySource::Snapshot {
                id,
                sha256: disk.sha256,
            }
        }
        _ => return Err(bad("invalid overlay source")),
    };
    let payload = api::CreateOverlay {
        source,
        size_bytes: body.size_bytes,
    };
    controller
        .node_request(
            target,
            Method::POST,
            format!("/v1/node/storage/raw/{name}/overlay"),
            Bytes::from(serde_json::to_vec(&payload).map_err(internal)?),
            None,
        )
        .await
        .map(storage_response)
        .map_err(internal)
}

async fn raw_docker_create(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path((node, name)): Path<(String, String)>,
    Json(mut body): Json<api::CreateDockerRaw>,
) -> Http<Response> {
    auth(&controller, &headers)?;
    if !valid_name(&name) || crate::disk::container::is_base(&name) || !body.valid() || body.version.is_some() {
        return Err(bad(
            "invalid Docker image reference, disk size, name or environment",
        ));
    }
    let _volume = hotplug::lock_volume(&controller, &format!("raw:{node}/{name}")).await?;
    let target = raw_node(&controller, &node).await?;
    body.version = container_jobs::import_version();
    let reply = controller
        .node_request(
            target,
            Method::POST,
            format!("/v1/node/storage/raw/{name}/docker"),
            Bytes::from(serde_json::to_vec(&body).map_err(internal)?),
            None,
        )
        .await
        .map_err(internal)?;
    if reply.status.is_success() {
        container_jobs::record_import(&controller, &node, &name, &reply).await?;
    }
    Ok(storage_response(reply))
}

async fn raw_proxy(
    controller: &Controller,
    node: &str,
    name: Option<&str>,
    method: Method,
    body: Bytes,
) -> Http<Response> {
    if name.is_some_and(|name| !valid_name(name)) {
        return Err(bad("invalid node or image name"));
    }
    let endpoint = raw_node(controller, node).await?;
    let path = format!(
        "/v1/node/storage/raw{}",
        name.map(|name| format!("/{name}")).unwrap_or_default()
    );
    let mut version_id = None;
    if matches!(method, Method::PUT | Method::DELETE) {
        let item = controller
            .node_request(
                endpoint.clone(),
                Method::GET,
                path.clone(),
                Bytes::new(),
                None,
            )
            .await
            .map_err(internal)?;
        if !item.status.is_success() {
            return Ok(storage_response(item));
        }
        let item: serde_json::Value = serde_json::from_slice(&item.body).map_err(internal)?;
        version_id = item["image_version_id"].as_str().map(str::to_owned);
        let is_overlay = item["overlay_base"]
            .as_str()
            .is_some_and(|base| !base.is_empty());
        if method == Method::DELETE || is_overlay {
            let disk = item["path"]
                .as_str()
                .ok_or_else(|| unavailable("node returned no image path"))?;
            let slot = controller.db().await.map_err(internal)?;
            let db = slot.as_ref().unwrap();
            let active_vm = if method == Method::DELETE {
                db.query_opt(
                    "SELECT 1 FROM remu_cluster_vm WHERE cluster=$1 AND desired='running' AND request->'boot'->>'disk'=$2 LIMIT 1",
                    &[&controller.0.name, &disk],
                )
                .await
            } else {
                db.query_opt(
                    "SELECT 1 FROM remu_cluster_vm WHERE cluster=$1 AND node=$2 AND request->'boot'->>'disk'=$3
                     AND (NOT observed OR guest->>'state' NOT IN ('stopped','failed')) LIMIT 1",
                    &[&controller.0.name, &node, &disk],
                )
                .await
            }
            .map_err(internal)?;
            if active_vm.is_some() {
                return Err(conflict("RAW image is assigned to an active VM"));
            }
        }
    }
    if let Some(id) = &version_id {
        image_versions::guard_raw(controller, id, &method).await?;
    }
    let deleting = method == Method::DELETE;
    let reply = controller.node_request(endpoint, method, path, body, None).await.map_err(internal)?;
    if deleting && let Some(id) = version_id {
        image_versions::finish_delete(controller, &id, reply.status.is_success()).await?;
    }
    Ok(storage_response(reply))
}

async fn raw_node(controller: &Controller, node: &str) -> Http<Endpoint> {
    if !valid_name(node) {
        return Err(bad("invalid node name"));
    }
    let (nodes, _) = controller.inventory().await.map_err(internal)?;
    let selected = nodes
        .into_iter()
        .find(|entry| entry.endpoint.name == node)
        .ok_or_else(|| missing("node not found"))?;
    if !selected.fresh {
        return Err(unavailable("node unreachable"));
    }
    if selected.network_only() {
        return Err(conflict("storage is disabled on this networkonly node"));
    }
    Ok(selected.endpoint)
}

async fn cephfs_collection(
    State(controller): State<Controller>,
    headers: HeaderMap,
    method: Method,
    body: Bytes,
) -> Http<Response> {
    auth(&controller, &headers)?;
    if method == Method::GET {
        if let Some(sample) = inventory_cache::read(&controller, &headers, "storage/cephfs").await?
        {
            return Ok(Json(sample).into_response());
        }
    }
    let body = match method {
        Method::GET => body,
        Method::POST => {
            let request: crate::cephfs::CreateShare =
                serde_json::from_slice(&body).map_err(|error| bad(error.to_string()))?;
            request
                .permissions()
                .map_err(|error| bad(error.to_string()))?;
            // Send the defaults explicitly so a legacy node cannot create the wrong mode.
            serde_json::to_vec(&request).map_err(internal)?.into()
        }
        _ => return Err(missing("unsupported CephFS action")),
    };
    cephfs_proxy(&controller, None, method, body).await
}

async fn cephfs_item(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(name): Path<String>,
    method: Method,
) -> Http<Response> {
    auth(&controller, &headers)?;
    if !matches!(method, Method::GET | Method::DELETE) {
        return Err(missing("unsupported CephFS action"));
    }
    cephfs_proxy(&controller, Some(&name), method, Bytes::new()).await
}

async fn cephfs_proxy(
    controller: &Controller,
    name: Option<&str>,
    method: Method,
    body: Bytes,
) -> Http<Response> {
    if name.is_some_and(|name| !crate::cephfs::CephFs::valid_share(name)) {
        return Err(bad("invalid CephFS share name"));
    }
    if method == Method::DELETE {
        let export = format!("remu-share/{}", name.unwrap());
        let slot = controller.db().await.map_err(internal)?;
        let in_use = slot.as_ref().unwrap().query_opt(
            "SELECT 1 FROM remu_cluster_vm WHERE cluster=$1 AND desired='running' AND request->'boot'->>'shared_folder'=$2 LIMIT 1",
            &[&controller.0.name, &export],
        ).await.map_err(internal)?.is_some();
        if in_use {
            return Err(conflict("CephFS share is assigned to an active VM"));
        }
    }
    let (nodes, _) = controller.inventory().await.map_err(internal)?;
    let mut candidates: Vec<_> = nodes
        .into_iter()
        .filter(StoredNode::ready_for_storage)
        .collect();
    candidates.sort_by_key(|node| (!node.vm_disabled(), !node.container_vms()));
    let mut ready = candidates.into_iter();
    let node = ready.next().ok_or_else(|| unavailable("no ready node"))?;
    let path = format!(
        "/v1/node/storage/cephfs{}",
        name.map(|name| format!("/{name}")).unwrap_or_default()
    );
    let mut reply = controller
        .node_request(
            node.endpoint,
            method.clone(),
            path.clone(),
            body.clone(),
            None,
        )
        .await
        .map_err(internal)?;
    // Older nodes reject the expanded creation body before touching CephFS.
    while method == Method::POST && reply.status == StatusCode::UNPROCESSABLE_ENTITY {
        let Some(node) = ready.next() else { break };
        reply = controller
            .node_request(
                node.endpoint,
                method.clone(),
                path.clone(),
                body.clone(),
                None,
            )
            .await
            .map_err(internal)?;
    }
    let mut response = (reply.status, reply.body).into_response();
    if let Some(value) = reply.headers.get(header::CONTENT_TYPE) {
        response
            .headers_mut()
            .insert(header::CONTENT_TYPE, value.clone());
    }
    Ok(response)
}

async fn iso_collection(
    State(controller): State<Controller>,
    headers: HeaderMap,
) -> Http<Response> {
    auth(&controller, &headers)?;
    if let Some(sample) = inventory_cache::read(&controller, &headers, "storage/iso").await? {
        return Ok(Json(sample).into_response());
    }
    iso_proxy(&controller, None, "", Method::GET, Bytes::new()).await
}

async fn iso_item(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(name): Path<String>,
    method: Method,
) -> Http<Response> {
    auth(&controller, &headers)?;
    if !matches!(method, Method::GET | Method::DELETE) {
        return Err(bad("unsupported ISO action"));
    }
    iso_proxy(&controller, Some(&name), "", method, Bytes::new()).await
}

async fn iso_chunk(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path((name, offset)): Path<(String, u64)>,
    body: Bytes,
) -> Http<Response> {
    auth(&controller, &headers)?;
    if body.is_empty()
        || body.len() > crate::server::iso::MAX_CHUNK
        || offset % crate::server::iso::CHUNK_ALIGNMENT != 0
    {
        return Err(bad("invalid ISO chunk"));
    }
    iso_proxy(
        &controller,
        Some(&name),
        &format!("/chunks/{offset}"),
        Method::PUT,
        body,
    )
    .await
}

async fn iso_complete(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(name): Path<String>,
    body: Bytes,
) -> Http<Response> {
    auth(&controller, &headers)?;
    iso_proxy(&controller, Some(&name), "/complete", Method::POST, body).await
}

async fn iso_cancel(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Http<Response> {
    auth(&controller, &headers)?;
    iso_proxy(
        &controller,
        Some(&name),
        "/upload",
        Method::DELETE,
        Bytes::new(),
    )
    .await
}

async fn iso_proxy(
    controller: &Controller,
    name: Option<&str>,
    tail: &str,
    method: Method,
    body: Bytes,
) -> Http<Response> {
    if name.is_some_and(|name| !crate::server::iso::valid_name(name)) {
        return Err(bad("invalid ISO name"));
    }
    let path = format!(
        "/v1/node/storage/iso{}{}",
        name.map(|name| format!("/{name}")).unwrap_or_default(),
        tail
    );
    let local = controller.0.local_iso_node.as_ref();
    if method == Method::DELETE && tail.is_empty() {
        let (nodes, tracked) = controller.inventory().await.map_err(internal)?;
        let selected = local
            .or_else(|| {
                nodes.iter().find(|entry| entry.ready_for_storage()).map(|node| &node.endpoint)
            })
            .ok_or_else(|| unavailable("ISO storage unavailable"))?;
        let item = controller
            .node_request(
                selected.clone(),
                Method::GET,
                path.clone(),
                Bytes::new(),
                None,
            )
            .await
            .map_err(internal)?;
        if item.status.is_success() {
            let item: serde_json::Value = serde_json::from_slice(&item.body).map_err(internal)?;
            let file = item
                .get("path")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| unavailable("node returned no ISO path"))?;
            let mounted = nodes.iter().any(|node| {
                node.sample.as_ref().is_some_and(|sample| {
                    sample
                        .guests
                        .iter()
                        .any(|guest| !guest.state.finished() && guest.cdrom == file)
                })
            }) || tracked
                .iter()
                .any(|vm| !vm.guest.state.finished() && vm.guest.cdrom == file);
            if mounted {
                return Err(conflict("ISO is mounted by an active VM"));
            }
            let slot = controller.db().await.map_err(internal)?;
            let in_use = slot
                .as_ref()
                .unwrap()
                .query_opt(
                    "SELECT 1 FROM remu_cluster_vm
                 WHERE cluster=$1 AND request->'boot'->>'cdrom'=$2 LIMIT 1",
                    &[&controller.0.name, &file],
                )
                .await
                .map_err(internal)?
                .is_some();
            if in_use {
                return Err(conflict("ISO is assigned to an active VM"));
            }
        } else if item.status != StatusCode::NOT_FOUND {
            return Ok((item.status, item.body).into_response());
        }
        return controller
            .node_request(selected.clone(), method, path, body, None)
            .await
            .map(storage_response)
            .map_err(internal);
    }
    let mut local_unavailable = None;
    if let Some(node) = local {
        let reply = controller
            .node_request(
                node.clone(),
                method.clone(),
                path.clone(),
                body.clone(),
                None,
            )
            .await
            .map_err(internal)?;
        if reply.status != StatusCode::SERVICE_UNAVAILABLE {
            return Ok(storage_response(reply));
        }
        local_unavailable = Some(reply);
    }
    let selected = controller
        .iso_node(local.map(|node| node.name.as_str()))
        .await
        .map_err(internal)?;
    if let Some(node) = selected {
        return controller
            .node_request(node, method, path, body, None)
            .await
            .map(storage_response)
            .map_err(internal);
    }
    local_unavailable
        .map(storage_response)
        .ok_or_else(|| unavailable("ISO storage unavailable"))
}

fn storage_response(reply: NodeReply) -> Response {
    let mut response = (reply.status, reply.body).into_response();
    if let Some(value) = reply.headers.get(header::CONTENT_TYPE) {
        response
            .headers_mut()
            .insert(header::CONTENT_TYPE, value.clone());
    }
    response
}

async fn proxy_cdrom(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(vm): Path<String>,
    method: Method,
    body: Bytes,
) -> Http<Response> {
    auth(&controller, &headers)?;
    if !matches!(method, Method::PUT | Method::DELETE) {
        return Err(bad("unsupported CD-ROM action"));
    }
    let (nodes, tracked) = controller.inventory().await.map_err(internal)?;
    let guest = lookup(guests(&nodes, &tracked), &vm)?;
    let _media_operation = access::lock_vm_operation(&controller, &guest.id).await?;
    let node = nodes
        .into_iter()
        .find(|node| Some(&node.endpoint.name) == guest.node.as_ref() && node.fresh)
        .ok_or_else(|| unavailable("VM node is unavailable"))?;
    let path = if method == Method::PUT {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Mount {
            name: String,
        }
        let mount: Mount =
            serde_json::from_slice(&body).map_err(|_| bad("invalid ISO selection"))?;
        if !crate::server::iso::valid_name(&mount.name) {
            return Err(bad("invalid ISO name"));
        }
        access::check_vm_reference(&controller, &guest.id, "iso", &mount.name).await?;
        let reply = controller
            .node_request(
                node.endpoint.clone(),
                Method::GET,
                format!("/v1/node/storage/iso/{}", mount.name),
                Bytes::new(),
                None,
            )
            .await
            .map_err(|_| unavailable("ISO storage unavailable"))?;
        if !reply.status.is_success() {
            return Err(conflict("ISO is unavailable"));
        }
        let item: serde_json::Value = serde_json::from_slice(&reply.body).map_err(internal)?;
        item.get("path")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| unavailable("node returned no ISO path"))?
            .to_owned()
    } else {
        String::new()
    };
    if guest.state.finished() {
        let mut slot = controller.db().await.map_err(internal)?;
        let tx = slot
            .as_mut()
            .unwrap()
            .transaction()
            .await
            .map_err(internal)?;
        controller.lock(&tx).await.map_err(internal)?;
        let row = tx.query_opt(
            "SELECT request,guest,observed FROM remu_cluster_vm WHERE cluster=$1 AND id=$2 FOR UPDATE",
            &[&controller.0.name, &guest.id],
        ).await.map_err(internal)?.ok_or_else(|| missing("VM not found"))?;
        let mut saved: Guest = serde_json::from_value(row.get(1)).map_err(internal)?;
        if !row.get::<_, bool>(2) || !saved.state.finished() {
            return Err(conflict("VM state changed; retry the ISO selection"));
        }
        if tx
            .query_opt(
                "SELECT 1 FROM remu_cluster_service_member WHERE cluster=$1 AND vm_id=$2 AND managed LIMIT 1",
                &[&controller.0.name, &guest.id],
            )
            .await
            .map_err(internal)?
            .is_some()
        {
            return Err(conflict("service group VM media is managed by the group"));
        }
        let mut request: Request = serde_json::from_value(row.get(0)).map_err(internal)?;
        let boot = request
            .boot
            .as_mut()
            .ok_or_else(|| conflict("snapshot VM has no editable boot settings"))?;
        access::prepare_vm_media(&tx, &controller.0.name, &guest.id, &path, false).await?;
        boot.cdrom = path.clone();
        saved.cdrom = path;
        saved.node = guest.node;
        tx.execute(
            "UPDATE remu_cluster_vm SET request=$3,guest=$4,desired='stopped',request_key=NULL WHERE cluster=$1 AND id=$2",
            &[&controller.0.name, &saved.id, &serde_json::to_value(&request).map_err(internal)?,
              &serde_json::to_value(&saved).map_err(internal)?],
        ).await.map_err(internal)?;
        tx.commit().await.map_err(internal)?;
        return Ok(Json(saved).into_response());
    }
    {
        let mut slot = controller.db().await.map_err(internal)?;
        let tx = slot
            .as_mut()
            .unwrap()
            .transaction()
            .await
            .map_err(internal)?;
        controller.lock(&tx).await.map_err(internal)?;
        if tx
            .query_opt(
                "SELECT 1 FROM remu_cluster_service_member WHERE cluster=$1 AND vm_id=$2 AND managed",
                &[&controller.0.name, &guest.id],
            )
            .await
            .map_err(internal)?
            .is_some()
        {
            return Err(conflict("service group VM media is managed by the group"));
        }
        access::prepare_vm_media(&tx, &controller.0.name, &guest.id, &path, true).await?;
        tx.commit().await.map_err(internal)?;
    }
    let reply = controller
        .node_request(
            node.endpoint,
            method,
            format!("/v1/vms/{}/cdrom", guest.id),
            body,
            None,
        )
        .await
        .map_err(|_| unavailable("node CD-ROM change failed"))?;
    if !reply.status.is_success() {
        return Ok((reply.status, reply.body).into_response());
    }
    let changed: Guest = serde_json::from_slice(&reply.body).map_err(internal)?;
    let mut slot = controller.db().await.map_err(internal)?;
    let tx = slot
        .as_mut()
        .unwrap()
        .transaction()
        .await
        .map_err(internal)?;
    controller.lock(&tx).await.map_err(internal)?;
    let row = tx
        .query_opt(
            "SELECT request FROM remu_cluster_vm WHERE cluster=$1 AND id=$2 FOR UPDATE",
            &[&controller.0.name, &guest.id],
        )
        .await
        .map_err(internal)?
        .ok_or_else(|| missing("VM not found"))?;
    let mut request: Request = serde_json::from_value(row.get(0)).map_err(internal)?;
    if let Some(boot) = request.boot.as_mut() {
        boot.cdrom = changed.cdrom.clone();
    }
    access::settle_vm_media(&tx, &controller.0.name, &guest.id, &changed.cdrom).await?;
    tx.execute(
        "UPDATE remu_cluster_vm SET request=$3,request_key=NULL WHERE cluster=$1 AND id=$2",
        &[
            &controller.0.name,
            &guest.id,
            &serde_json::to_value(&request).map_err(internal)?,
        ],
    )
    .await
    .map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    Ok(Json(changed).into_response())
}

async fn validated_router(
    controller: &Controller,
    mut config: api::RouterConfig,
) -> Http<api::RouterConfig> {
    let owner = config
        .owner_node
        .as_deref()
        .filter(|name| valid_name(name))
        .ok_or_else(|| bad("cluster router requires a valid owner_node"))?;
    if !valid_name(&config.name) || !(1..=16).contains(&config.interfaces.len()) {
        return Err(bad("invalid router name or interface count"));
    }
    let client = controller.db().await.map_err(internal)?;
    let client = client.as_ref().unwrap();
    if client
        .query_opt(
            "SELECT 1 FROM remu_cluster_node WHERE cluster=$1 AND name=$2 AND underlay_ip IS NOT NULL",
            &[&controller.0.name, &owner],
        )
        .await
        .map_err(internal)?
        .is_none()
    {
        return Err(bad("router owner node is not registered with an underlay IP"));
    }
    let mut used = std::collections::HashSet::new();
    for interface in &mut config.interfaces {
        if !valid_name(&interface.lan) || !used.insert(interface.lan.clone()) {
            return Err(bad("invalid or duplicate router LAN"));
        }
        let row = client
            .query_opt(
                "SELECT cidr,nat_enabled FROM remu_cluster_network WHERE cluster=$1 AND name=$2 AND kind='overlay'",
                &[&controller.0.name, &interface.lan],
            )
            .await
            .map_err(internal)?
            .ok_or_else(|| bad("router LAN does not exist"))?;
        let cidr: String = row.get(0);
        if row.get::<_, bool>(1) || (!interface.cidr.is_empty() && interface.cidr != cidr) {
            return Err(bad("router LAN has NAT or a different CIDR"));
        }
        interface.cidr = cidr;
    }
    config.gateway_owner = true;
    Ok(config)
}

async fn router_list(
    State(controller): State<Controller>,
    headers: HeaderMap,
) -> Http<Json<Vec<api::RouterConfig>>> {
    auth(&controller, &headers)?;
    let slot = controller.read_db().await.map_err(internal)?;
    let rows = slot.client()
        .query(
            "SELECT config FROM remu_cluster_router WHERE cluster=$1 AND NOT deleting ORDER BY name",
            &[&controller.0.name],
        )
        .await
        .map_err(internal)?;
    Ok(Json(
        rows.into_iter()
            .map(|row| serde_json::from_value(row.get(0)).map_err(internal))
            .collect::<Http<Vec<_>>>()?,
    ))
}

async fn router_show(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Http<Json<api::RouterConfig>> {
    auth(&controller, &headers)?;
    let slot = controller.db().await.map_err(internal)?;
    let row = slot
        .as_ref()
        .unwrap()
        .query_opt(
            "SELECT config FROM remu_cluster_router WHERE cluster=$1 AND name=$2 AND NOT deleting",
            &[&controller.0.name, &name],
        )
        .await
        .map_err(internal)?
        .ok_or_else(|| missing("router not found"))?;
    Ok(Json(serde_json::from_value(row.get(0)).map_err(internal)?))
}

async fn router_nodes(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Http<Json<Vec<RouterNodeStatus>>> {
    auth(&controller, &headers)?;
    let slot = controller.db().await.map_err(internal)?;
    let client = slot.as_ref().unwrap();
    let generation: i64 = client
        .query_opt(
            "SELECT generation FROM remu_cluster_router WHERE cluster=$1 AND name=$2 AND NOT deleting",
            &[&controller.0.name, &name],
        )
        .await
        .map_err(internal)?
        .ok_or_else(|| missing("router not found"))?
        .get(0);
    let rows = client
        .query(
            "SELECT nr.node,nr.applied_generation,nr.ready,nr.error,
                COALESCE(n.observed_at>clock_timestamp()-interval '15 seconds'
                    AND nr.instance=n.sample->>'instance',false)
             FROM remu_cluster_node_router nr
             JOIN remu_cluster_node n ON n.cluster=nr.cluster AND n.name=nr.node
             WHERE nr.cluster=$1 AND nr.router=$2 ORDER BY nr.node",
            &[&controller.0.name, &name],
        )
        .await
        .map_err(internal)?;
    Ok(Json(
        rows.into_iter()
            .map(|row| RouterNodeStatus {
                name: row.get(0),
                applied_generation: row.get(1),
                ready: row.get::<_, bool>(2)
                    && row.get::<_, i64>(1) == generation
                    && row.get::<_, bool>(4),
                error: row.get(3),
            })
            .collect(),
    ))
}

async fn router_create(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Json(config): Json<api::RouterConfig>,
) -> Http<(StatusCode, Json<api::RouterConfig>)> {
    auth(&controller, &headers)?;
    let config = validated_router(&controller, config).await?;
    let mut slot = controller.db().await.map_err(internal)?;
    let tx = slot
        .as_mut()
        .unwrap()
        .transaction()
        .await
        .map_err(internal)?;
    controller.lock(&tx).await.map_err(internal)?;
    let inserted = tx
        .execute(
            "INSERT INTO remu_cluster_router(cluster,name,config) VALUES($1,$2,$3) ON CONFLICT DO NOTHING",
            &[&controller.0.name, &config.name, &serde_json::to_value(&config).map_err(internal)?],
        )
        .await
        .map_err(internal)?;
    if inserted == 0 {
        return Err(conflict("router already exists"));
    }
    tx.execute(
        "INSERT INTO remu_cluster_node_router(cluster,node,router)
         SELECT cluster,name,$2 FROM remu_cluster_node WHERE cluster=$1 AND underlay_ip IS NOT NULL",
        &[&controller.0.name, &config.name],
    )
    .await
    .map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    drop(slot);
    controller.reconcile_routers().await.map_err(internal)?;
    Ok((StatusCode::CREATED, Json(config)))
}

async fn router_update(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Json(config): Json<api::RouterConfig>,
) -> Http<Json<api::RouterConfig>> {
    auth(&controller, &headers)?;
    if name != config.name {
        return Err(bad("router name must match the request path"));
    }
    let config = validated_router(&controller, config).await?;
    let mut slot = controller.db().await.map_err(internal)?;
    let tx = slot
        .as_mut()
        .unwrap()
        .transaction()
        .await
        .map_err(internal)?;
    controller.lock(&tx).await.map_err(internal)?;
    let changed = tx
        .execute(
            "UPDATE remu_cluster_router SET config=$3,generation=generation+1
             WHERE cluster=$1 AND name=$2 AND NOT deleting",
            &[
                &controller.0.name,
                &name,
                &serde_json::to_value(&config).map_err(internal)?,
            ],
        )
        .await
        .map_err(internal)?;
    if changed == 0 {
        return Err(missing("router not found"));
    }
    tx.execute(
        "UPDATE remu_cluster_node_router SET ready=false WHERE cluster=$1 AND router=$2",
        &[&controller.0.name, &name],
    )
    .await
    .map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    drop(slot);
    controller.reconcile_routers().await.map_err(internal)?;
    Ok(Json(config))
}

async fn router_delete(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Http<StatusCode> {
    auth(&controller, &headers)?;
    let slot = controller.db().await.map_err(internal)?;
    let changed = slot
        .as_ref()
        .unwrap()
        .execute(
            "UPDATE remu_cluster_router SET deleting=true WHERE cluster=$1 AND name=$2",
            &[&controller.0.name, &name],
        )
        .await
        .map_err(internal)?;
    if changed == 0 {
        return Err(missing("router not found"));
    }
    slot.as_ref()
        .unwrap()
        .execute(
            "UPDATE remu_cluster_node_router SET ready=false WHERE cluster=$1 AND router=$2",
            &[&controller.0.name, &name],
        )
        .await
        .map_err(internal)?;
    drop(slot);
    controller.reconcile_routers().await.map_err(internal)?;
    Ok(StatusCode::ACCEPTED)
}

async fn forward_list(
    State(controller): State<Controller>,
    headers: HeaderMap,
) -> Http<Json<Vec<NetworkForwardStatus>>> {
    auth(&controller, &headers)?;
    let slot = controller.read_db().await.map_err(internal)?;
    let client = slot.client();
    let rows = client
        .query(
            "SELECT config,generation,deleting FROM remu_cluster_forward
             WHERE cluster=$1 ORDER BY name",
            &[&controller.0.name],
        )
        .await
        .map_err(internal)?;
    let mut peers_by_forward = HashMap::<String, Vec<_>>::new();
    for peer in client
        .query(
            "SELECT nf.node,nf.applied_generation,nf.ready,host(nf.bind_ip),nf.targets,nf.error,
            COALESCE(n.observed_at>clock_timestamp()-interval '15 seconds'
                AND nf.instance=n.sample->>'instance',false),nf.forward
         FROM remu_cluster_node_forward nf
         JOIN remu_cluster_node n ON n.cluster=nf.cluster AND n.name=nf.node
         WHERE nf.cluster=$1 ORDER BY nf.forward,nf.node",
            &[&controller.0.name],
        )
        .await
        .map_err(internal)?
    {
        peers_by_forward.entry(peer.get(7)).or_default().push(peer);
    }
    let mut forwards = Vec::with_capacity(rows.len());
    for row in rows {
        let config: NetworkForwardConfig = serde_json::from_value(row.get(0)).map_err(internal)?;
        let generation: i64 = row.get(1);
        let peers = peers_by_forward.remove(&config.name).unwrap_or_default();
        let mut nodes = Vec::with_capacity(peers.len());
        for peer in peers {
            nodes.push(NetworkForwardNodeStatus {
                name: peer.get(0),
                applied_generation: peer.get(1),
                ready: peer.get::<_, bool>(2)
                    && peer.get::<_, i64>(1) == generation
                    && peer.get::<_, bool>(6),
                bind_ip: peer
                    .get::<_, Option<String>>(3)
                    .map(|ip| ip.parse())
                    .transpose()
                    .map_err(internal)?,
                targets: serde_json::from_value(peer.get(4)).map_err(internal)?,
                error: peer.get(5),
            });
        }
        forwards.push(NetworkForwardStatus {
            config,
            generation,
            deleting: row.get(2),
            nodes,
        });
    }
    Ok(Json(forwards))
}

async fn forward_show(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Http<Json<NetworkForwardStatus>> {
    let Json(forwards) = forward_list(State(controller), headers).await?;
    forwards
        .into_iter()
        .find(|forward| forward.config.name == name)
        .map(Json)
        .ok_or_else(|| missing("network forward not found"))
}

async fn forward_create(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Json(config): Json<NetworkForwardConfig>,
) -> Http<(StatusCode, Json<NetworkForwardStatus>)> {
    auth(&controller, &headers)?;
    if !valid_name(&config.name)
        || !matches!(config.protocol.as_str(), "tcp" | "udp")
        || config.external_port == 0
    {
        return Err(bad("invalid network forward"));
    }
    let mut slot = controller.db().await.map_err(internal)?;
    let tx = slot
        .as_mut()
        .unwrap()
        .transaction()
        .await
        .map_err(internal)?;
    controller.lock(&tx).await.map_err(internal)?;
    if tx
        .query_opt(
            "SELECT 1 FROM remu_cluster_forward WHERE cluster=$1 AND name=$2",
            &[&controller.0.name, &config.name],
        )
        .await
        .map_err(internal)?
        .is_some()
    {
        return Err(conflict("network forward name already exists"));
    }
    if tx
        .query_opt(
            "SELECT 1 FROM remu_cluster_forward WHERE cluster=$1 AND protocol=$2
             AND external_port=$3 AND NOT deleting",
            &[
                &controller.0.name,
                &config.protocol,
                &(config.external_port as i32),
            ],
        )
        .await
        .map_err(internal)?
        .is_some()
    {
        return Err(conflict("external port is already reserved"));
    }
    let lan = match &config.target {
        ForwardTarget::LanIp { lan, ip, port } => {
            if !valid_name(lan) || *port == 0 {
                return Err(bad("invalid fixed LAN target"));
            }
            let lease = tx
                .query_opt(
                    "SELECT 1 FROM remu_cluster_network_lease
                     WHERE cluster=$1 AND network=$2 AND address=$3::text::inet",
                    &[&controller.0.name, lan, &ip.to_string()],
                )
                .await
                .map_err(internal)?;
            if lease.is_none() {
                return Err(bad("fixed target IP must be reserved in its LAN"));
            }
            lan.clone()
        }
        ForwardTarget::ServiceGroup { name } => {
            if config.protocol != "tcp" {
                return Err(bad("service group forwards require TCP"));
            }
            if !valid_name(name) {
                return Err(bad("invalid service group target"));
            }
            let row = tx
                .query_opt(
                    "SELECT config->>'lan' FROM remu_cluster_service_group
                     WHERE cluster=$1 AND name=$2 AND NOT deleting",
                    &[&controller.0.name, name],
                )
                .await
                .map_err(internal)?
                .ok_or_else(|| bad("service group target does not exist"))?;
            row.get(0)
        }
    };
    if config.protocol == "udp"
        && tx
            .query_opt(
                "SELECT 1 FROM remu_cluster_forward
                 WHERE cluster=$1 AND protocol='udp' AND NOT deleting
                   AND config->'target'=$2::jsonb",
                &[
                    &controller.0.name,
                    &serde_json::to_value(&config.target).map_err(internal)?,
                ],
            )
            .await
            .map_err(internal)?
            .is_some()
    {
        return Err(conflict("UDP target already has a forward"));
    }
    let gateway = tx
        .query_opt(
            "SELECT net.nat_enabled,
                EXISTS(SELECT 1 FROM remu_cluster_node_network nn
                    JOIN remu_cluster_node n ON n.cluster=nn.cluster AND n.name=nn.node
                    WHERE nn.cluster=net.cluster AND nn.network=net.name
                      AND nn.node=net.gateway_node AND nn.ready
                      AND nn.applied_generation=net.generation
                      AND nn.instance=n.sample->>'instance'
                      AND n.observed_at>clock_timestamp()-interval '15 seconds')
             FROM remu_cluster_network net WHERE net.cluster=$1 AND net.name=$2",
            &[&controller.0.name, &lan],
        )
        .await
        .map_err(internal)?
        .ok_or_else(|| bad("forward LAN does not exist"))?;
    if !gateway.get::<_, bool>(0) || !gateway.get::<_, bool>(1) {
        return Err(conflict("forward LAN requires a ready NAT gateway"));
    }
    tx.execute(
        "INSERT INTO remu_cluster_forward(cluster,name,protocol,external_port,config,generation)
         VALUES($1,$2,$3,$4,$5,nextval('remu_forward_generation'))",
        &[
            &controller.0.name,
            &config.name,
            &config.protocol,
            &(config.external_port as i32),
            &serde_json::to_value(&config).map_err(internal)?,
        ],
    )
    .await
    .map_err(internal)?;
    tx.execute(
        "INSERT INTO remu_cluster_node_forward(cluster,node,forward)
         SELECT cluster,name,$2 FROM remu_cluster_node WHERE cluster=$1",
        &[&controller.0.name, &config.name],
    )
    .await
    .map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    drop(slot);
    let status = forward_show(State(controller), headers, Path(config.name))
        .await?
        .0;
    Ok((StatusCode::CREATED, Json(status)))
}

async fn forward_update(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Json(config): Json<NetworkForwardConfig>,
) -> Http<Json<NetworkForwardStatus>> {
    auth(&controller, &headers)?;
    if !valid_name(&name) || config.name != name {
        return Err(bad("forward name does not match the URL"));
    }
    let mut slot = controller.db().await.map_err(internal)?;
    let tx = slot
        .as_mut()
        .unwrap()
        .transaction()
        .await
        .map_err(internal)?;
    controller.lock(&tx).await.map_err(internal)?;
    let row = tx
        .query_opt(
            "SELECT config FROM remu_cluster_forward
         WHERE cluster=$1 AND name=$2 AND NOT deleting FOR UPDATE",
            &[&controller.0.name, &name],
        )
        .await
        .map_err(internal)?
        .ok_or_else(|| missing("network forward not found"))?;
    let old: NetworkForwardConfig = serde_json::from_value(row.get(0)).map_err(internal)?;
    if config.protocol != old.protocol || config.external_port != old.external_port {
        return Err(bad(
            "forward protocol and external port cannot change in place",
        ));
    }
    let old_lan: String = match &old.target {
        ForwardTarget::LanIp { lan, .. } => lan.clone(),
        ForwardTarget::ServiceGroup { name } => tx
            .query_one(
                "SELECT config->>'lan' FROM remu_cluster_service_group
             WHERE cluster=$1 AND name=$2",
                &[&controller.0.name, name],
            )
            .await
            .map_err(internal)?
            .get(0),
    };
    let lan: String = match &config.target {
        ForwardTarget::LanIp { lan, ip, port } => {
            if !valid_name(lan) || *port == 0 {
                return Err(bad("invalid fixed LAN target"));
            }
            if tx
                .query_opt(
                    "SELECT 1 FROM remu_cluster_network_lease
                 WHERE cluster=$1 AND network=$2 AND address=$3::text::inet",
                    &[&controller.0.name, lan, &ip.to_string()],
                )
                .await
                .map_err(internal)?
                .is_none()
            {
                return Err(bad("fixed target IP must be reserved in its LAN"));
            }
            lan.clone()
        }
        ForwardTarget::ServiceGroup { name } => {
            if config.protocol != "tcp" || !valid_name(name) {
                return Err(bad("service group forwards require TCP and a valid name"));
            }
            tx.query_opt(
                "SELECT config->>'lan' FROM remu_cluster_service_group
                 WHERE cluster=$1 AND name=$2 AND NOT deleting",
                &[&controller.0.name, name],
            )
            .await
            .map_err(internal)?
            .ok_or_else(|| bad("service group target does not exist"))?
            .get(0)
        }
    };
    if lan != old_lan {
        return Err(bad("changing the forward LAN requires delete and create"));
    }
    let gateway = tx
        .query_one(
            "SELECT net.nat_enabled,
            EXISTS(SELECT 1 FROM remu_cluster_node_network nn
                JOIN remu_cluster_node n ON n.cluster=nn.cluster AND n.name=nn.node
                WHERE nn.cluster=net.cluster AND nn.network=net.name
                  AND nn.node=net.gateway_node AND nn.ready
                  AND nn.applied_generation=net.generation
                  AND nn.instance=n.sample->>'instance'
                  AND n.observed_at>clock_timestamp()-interval '15 seconds')
         FROM remu_cluster_network net WHERE net.cluster=$1 AND net.name=$2",
            &[&controller.0.name, &lan],
        )
        .await
        .map_err(internal)?;
    if !gateway.get::<_, bool>(0) || !gateway.get::<_, bool>(1) {
        return Err(conflict("forward LAN requires a ready NAT gateway"));
    }
    let target_json = serde_json::to_value(&config.target).map_err(internal)?;
    if config.protocol == "udp"
        && tx
            .query_opt(
                "SELECT 1 FROM remu_cluster_forward
         WHERE cluster=$1 AND protocol='udp' AND NOT deleting AND name<>$2
           AND config->'target'=$3::jsonb",
                &[&controller.0.name, &name, &target_json],
            )
            .await
            .map_err(internal)?
            .is_some()
    {
        return Err(conflict("UDP target already has a forward"));
    }
    if target_json != serde_json::to_value(&old.target).map_err(internal)? {
        tx.execute(
            "UPDATE remu_cluster_forward SET config=$3,generation=nextval('remu_forward_generation')
             WHERE cluster=$1 AND name=$2",
            &[
                &controller.0.name,
                &name,
                &serde_json::to_value(&config).map_err(internal)?,
            ],
        )
        .await
        .map_err(internal)?;
        if let ForwardTarget::LanIp { lan, ip, .. } = &old.target {
            tx.execute(
                "DELETE FROM remu_cluster_network_lease l
                 WHERE l.cluster=$1 AND l.network=$2 AND l.address=$3::text::inet
                   AND l.state='held' AND NOT EXISTS (
                    SELECT 1 FROM remu_cluster_forward f
                    WHERE f.cluster=l.cluster AND NOT f.deleting
                      AND f.config->'target'->>'type'='lan_ip'
                      AND f.config->'target'->>'lan'=l.network
                      AND f.config->'target'->>'ip'=host(l.address))",
                &[&controller.0.name, lan, &ip.to_string()],
            )
            .await
            .map_err(internal)?;
        }
    }
    tx.commit().await.map_err(internal)?;
    drop(slot);
    forward_show(State(controller), headers, Path(name)).await
}

async fn forward_delete(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Http<StatusCode> {
    auth(&controller, &headers)?;
    let mut slot = controller.db().await.map_err(internal)?;
    let tx = slot
        .as_mut()
        .unwrap()
        .transaction()
        .await
        .map_err(internal)?;
    controller.lock(&tx).await.map_err(internal)?;
    let updated = tx
        .execute(
            "UPDATE remu_cluster_forward SET deleting=true,generation=nextval('remu_forward_generation')
             WHERE cluster=$1 AND name=$2 AND NOT deleting",
            &[&controller.0.name, &name],
        )
        .await
        .map_err(internal)?;
    if updated == 0 {
        return Err(missing("network forward not found"));
    }
    tx.commit().await.map_err(internal)?;
    Ok(StatusCode::ACCEPTED)
}

async fn service_group_list(
    State(controller): State<Controller>,
    headers: HeaderMap,
) -> Http<Json<Vec<ServiceGroupStatus>>> {
    auth(&controller, &headers)?;
    let slot = controller.read_db().await.map_err(internal)?;
    let client = slot.client();
    let rows = client
        .query(
            "SELECT config,error,deleting,automatic_snapshot_id,snapshot_phase,automatic_snapshot_vm,
                    policy_generation,saved_autoscale,active_revision,previous_revision,target_revision,rollout_id FROM remu_cluster_service_group
        WHERE cluster=$1 ORDER BY name",
            &[&controller.0.name],
        )
        .await
        .map_err(internal)?;
    let mut members_by_group = HashMap::<String, Vec<_>>::new();
    for member in client
        .query(
            "SELECT m.vm_id,vm.node,vm.guest->>'state',m.ready,m.draining,
             vm.guest->'lan'->>'address',m.group_name,vm.guest,m.revision,
             extract(epoch FROM clock_timestamp()-m.unready_since)::bigint,m.replacement_reason
         FROM remu_cluster_service_member m
         JOIN remu_cluster_vm vm ON vm.cluster=m.cluster AND vm.id=m.vm_id
         WHERE m.cluster=$1 ORDER BY m.group_name,m.member_index",
            &[&controller.0.name],
        )
        .await
        .map_err(internal)?
    {
        members_by_group
            .entry(member.get(6))
            .or_default()
            .push(member);
    }
    let mut groups = Vec::with_capacity(rows.len());
    for row in rows {
        let config: ServiceGroupConfig = serde_json::from_value(row.get(0)).map_err(internal)?;
        let members = members_by_group.remove(&config.name).unwrap_or_default();
        groups.push(ServiceGroupStatus {
            config,
            members: members
                .into_iter()
                .map(|member| {
                    let guest: serde_json::Value = member.get(7);
                    ServiceGroupMember {
                    vm_id: member.get(0),
                    revision: member.get(8),
                    unready_seconds: member.get(9),
                    replacement_reason: member.get(10),
                    node: member.get(1),
                    state: member.get(2),
                    ready: member.get(3),
                    draining: member.get(4),
                    address: member
                        .get::<_, Option<String>>(5)
                        .and_then(|ip| ip.parse().ok()),
                    cow_ram_private_bytes: guest["cow_ram_private_bytes"].as_u64(),
                    cow_ram_pss_bytes: guest["cow_ram_pss_bytes"].as_u64(),
                    disk_allocated_bytes: guest["disk_allocated_bytes"].as_u64(),
                }})
                .collect(),
            error: row.get(1),
            deleting: row.get(2),
            automatic_snapshot_id: row.get(3),
            snapshot_phase: row.get(4),
            original_vm_id: row.get(5),
            policy_generation: row.get(6),
            active_revision: row.get(8),
            previous_revision: row.get(9),
            target_revision: row.get(10),
            rollout_id: row.get(11),
            saved_autoscale: row.get::<_, Option<serde_json::Value>>(7)
                .map(serde_json::from_value).transpose().map_err(internal)?,
        });
    }
    Ok(Json(groups))
}

pub(super) async fn service_group_show(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Http<Json<ServiceGroupStatus>> {
    let Json(groups) = service_group_list(State(controller), headers).await?;
    groups
        .into_iter()
        .find(|group| group.config.name == name)
        .map(Json)
        .ok_or_else(|| missing("service group not found"))
}

pub(super) async fn service_group_create(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Json(config): Json<ServiceGroupConfig>,
) -> Http<(StatusCode, Json<ServiceGroupStatus>)> {
    auth(&controller, &headers)?;
    let name = config.name.clone();
    save_service_group(&controller, config, false).await?;
    let Json(status) = service_group_show(State(controller), headers, Path(name)).await?;
    Ok((StatusCode::CREATED, Json(status)))
}

pub(super) async fn service_group_update(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Json(config): Json<ServiceGroupConfig>,
) -> Http<Json<ServiceGroupStatus>> {
    auth(&controller, &headers)?;
    if config.name != name || (config.vm_ids.is_none() && config.source_vm_id.is_none()) {
        return Err(bad("only VM-based groups can be edited"));
    }
    save_service_group(&controller, config, true).await?;
    service_group_show(State(controller), headers, Path(name)).await
}

async fn save_service_group(
    controller: &Controller,
    mut config: ServiceGroupConfig,
    update: bool,
) -> Http<()> {
    if let Some(id) = &config.source_vm_id {
        if !valid_vm_id(id) || config.vm_ids.is_some() || config.boot.is_some()
            || !config.snapshot_id.is_empty() || !config.source_node.is_empty()
        {
            return Err(bad("select one source VM without a separate template"));
        }
    }
    if let Some(ids) = &config.vm_ids {
        if ids.is_empty() || ids.len() > 128
            || ids.iter().any(|id| !valid_vm_id(id))
            || ids.iter().collect::<HashSet<_>>().len() != ids.len()
        {
            return Err(bad("select 1 to 128 distinct VMs"));
        }
        if !config.source_node.is_empty() || config.boot.is_some()
            || !config.snapshot_id.is_empty() || config.live_snapshot
            || config.autoscale.connections_per_second != 0
            || config.autoscale.cpu_target_percent != 0 || config.autoscale.memory_target_percent != 0
        {
            return Err(bad("existing VM groups cannot use templates or autoscaling"));
        }
        config.autoscale.min = ids.len() as u16;
        config.autoscale.max = config.autoscale.min;
    }
    if !valid_name(&config.name)
        || !valid_name(&config.lan)
        || (config.vm_ids.is_none() && config.source_vm_id.is_none() && !valid_name(&config.source_node))
        || config.protocol != "tcp"
        || config.guest_port == 0
        || (config.autoscale.max == 0 && config.source_vm_id.is_none())
        || config.autoscale.max > 128
        || config.autoscale.min > config.autoscale.max
        || config.autoscale.request_timeout_secs == 0
        || config.autoscale.scale_in_delay_secs == 0
        || config.autoscale.cpu_target_percent > 100
        || config.autoscale.memory_target_percent > 100
    {
        return Err(bad("invalid service group configuration"));
    }
    if config.vm_ids.is_none() && config.source_vm_id.is_none() && config.snapshot_id.is_empty() == config.boot.is_none() {
        return Err(bad("provide exactly one snapshot_id or boot template"));
    }
    if !config.snapshot_id.is_empty() && !api::valid_snapshot_id(&config.snapshot_id) {
        return Err(bad("invalid snapshot ID"));
    }
    if !config.snapshot_id.is_empty() {
        reject_automatic_snapshot(controller, &config.snapshot_id).await?;
    }
    if config.image_version_id.is_some() {
        rollouts::validate_template(&config)?;
    }
    if config.live_snapshot && config.source_vm_id.is_none() && config.autoscale.min == 0 {
        return Err(bad("live snapshot groups require at least one replica"));
    }
    if let Some(boot) = &mut config.boot {
        if boot.cloud_init.is_some() {
            return Err(bad("cloud-init is supported for individual VM creation"));
        }
        if !boot.gpu_devices.is_empty() || boot.dxg_proxy {
            return Err(bad("GPU assignment requires an individually managed VM on a fixed node"));
        }
        boot.memory_stats |= config.autoscale.memory_target_percent != 0;
        boot::validate(boot).map_err(|error| bad(error.to_string()))?;
        if config.live_snapshot && (!boot::can_snapshot(boot) || boot.no_network || boot.fast_boot) {
            return Err(bad("live snapshot groups require a snapshot-compatible direct kernel boot with VirtIO networking"));
        }
        if crate::rbd::is_uri(&boot.disk) {
            return Err(bad("RBD service group templates are not supported"));
        }
    }
    let readiness = config.readiness.get_or_insert(GroupReadiness {
        kind: "tcp_connect".into(),
        port: config.guest_port,
        path: String::new(),
    });
    if readiness.port == 0 || !match readiness.kind.as_str() {
        "tcp_connect" => readiness.path.is_empty(),
        "http_get" => crate::api::valid_health_path(&readiness.path),
        _ => false,
    } {
        return Err(bad("invalid TCP or HTTP readiness check"));
    }
    let mut slot = controller.db().await.map_err(internal)?;
    let tx = slot
        .as_mut()
        .unwrap()
        .transaction()
        .await
        .map_err(internal)?;
    controller.lock(&tx).await.map_err(internal)?;
    let previous = tx
        .query_opt(
            "SELECT config, deleting, policy_generation, saved_autoscale FROM remu_cluster_service_group WHERE cluster=$1 AND name=$2 FOR UPDATE",
            &[&controller.0.name, &config.name],
        )
        .await
        .map_err(internal)?;
    let mut prepare_source = !update;
    let expected = config.expected_generation.take();
    let mut saved_autoscale = None;
    match previous {
        Some(_) if !update => return Err(conflict("service group name already exists")),
        None if update => return Err(missing("service group not found")),
        Some(row) => {
            if expected != Some(row.get(2)) {
                return Err(conflict("service_policy_changed"));
            }
            let saved: ServiceGroupConfig = serde_json::from_value(row.get(0)).map_err(internal)?;
            if config.autoscale.min == config.autoscale.max {
                saved_autoscale = previous_autoscale(&saved, row.get(3))?;
            }
            let converting = saved.vm_ids.is_some() && config.source_vm_id.is_some();
            let template_changed = saved.source_vm_id != config.source_vm_id
                || saved.vm_ids.is_some() != config.vm_ids.is_some()
                || (config.source_vm_id.is_some() && (saved.lan != config.lan || saved.live_snapshot != config.live_snapshot));
            if row.get::<_, bool>(1) || (!converting && template_changed) {
                return Err(conflict("cannot change the service group template"));
            }
            config.source_node = saved.source_node;
            prepare_source = converting;
        }
        _ => {}
    }
    if tx
        .query_opt(
            "SELECT 1 FROM remu_cluster_network WHERE cluster=$1 AND name=$2 AND kind='overlay'",
            &[&controller.0.name, &config.lan],
        )
        .await
        .map_err(internal)?
        .is_none()
    {
        return Err(bad("service group LAN does not exist"));
    }
    if let Some(ids) = &config.vm_ids {
        let rows = tx.query(
            "SELECT v.id FROM remu_cluster_vm v
             WHERE v.cluster=$1 AND v.id=ANY($2) AND v.guest#>>'{lan,name}'=$3
               AND v.guest#>>'{lan,address}' IS NOT NULL
               AND NOT EXISTS (SELECT 1 FROM remu_cluster_service_member m
                 WHERE m.cluster=v.cluster AND m.vm_id=v.id AND m.managed)
               AND NOT EXISTS (SELECT 1 FROM remu_access_resource r
                 WHERE r.cluster=v.cluster AND r.kind='vm' AND r.resource_key=v.id AND r.deleting)
             FOR UPDATE OF v",
            &[&controller.0.name, ids, &config.lan],
        ).await.map_err(internal)?;
        if rows.len() != ids.len() {
            return Err(conflict("select independent VMs on the service LAN"));
        }
    } else if let Some(id) = &config.source_vm_id && prepare_source {
        let row = tx.query_opt(
            "SELECT v.node,v.guest,v.request,v.observed FROM remu_cluster_vm v
             WHERE v.cluster=$1 AND v.id=$2 AND v.guest#>>'{lan,name}'=$3
               AND NOT EXISTS (SELECT 1 FROM remu_cluster_service_member m
                 WHERE m.cluster=v.cluster AND m.vm_id=v.id AND m.managed)
               AND NOT EXISTS (SELECT 1 FROM remu_access_resource r
                 WHERE r.cluster=v.cluster AND r.kind='vm' AND r.resource_key=v.id AND r.pending)
             FOR UPDATE OF v",
            &[&controller.0.name, id, &config.lan],
        ).await.map_err(internal)?.ok_or_else(|| conflict("select an independent source VM on the service LAN"))?;
        let guest: Guest = serde_json::from_value(row.get(1)).map_err(internal)?;
        let request: Request = serde_json::from_value(row.get(2)).map_err(internal)?;
        if !row.get::<_, bool>(3) || !matches!(guest.state, api::State::Running | api::State::Stopped) {
            return Err(conflict("source VM must be running or stopped"));
        }
        super::groups::validate_source_vm(&config, &guest, &request).map_err(|e| conflict(e.to_string()))?;
        config.source_node = row.get(0);
        if let Some(boot) = &request.boot {
            access::check_boot_artifacts(
                &tx, &controller.0.name, boot, Some(&config.source_node), Some(("service_group", &config.name)),
            ).await?;
        }
    } else if tx
        .query_opt(
            "SELECT 1 FROM remu_cluster_node WHERE cluster=$1 AND name=$2",
            &[&controller.0.name, &config.source_node],
        )
        .await
        .map_err(internal)?
        .is_none()
    {
        return Err(bad("source node is not registered"));
    }
    if let Some(boot) = &config.boot {
        access::check_boot_artifacts(
            &tx, &controller.0.name, boot, Some(&config.source_node), Some(("service_group", &config.name)),
        ).await?;
    }
    if config.live_snapshot
        && let Some(resource) = access::resource(&tx, &controller.0.name, "service_group", &config.name).await.map_err(internal)?
        && let Some(allowed) = access::allowed_nodes(&tx, &controller.0.name, &resource.group).await?
        && !allowed.contains(&config.source_node)
    {
        return Err(conflict("live snapshot source node is outside the group's allowed placement"));
    }
    let source = config.vm_ids.is_none().then_some(&config.source_node);
    tx.execute(
        "INSERT INTO remu_cluster_service_group(cluster,name,config,source_node,snapshot_phase)
        VALUES($1,$2,$3,$4,CASE WHEN $5 THEN 'warming' ELSE NULL END)
        ON CONFLICT(cluster,name) DO UPDATE SET config=EXCLUDED.config,
          policy_generation=EXCLUDED.policy_generation,
          saved_autoscale=$6,
          source_node=EXCLUDED.source_node,
          snapshot_phase=COALESCE(remu_cluster_service_group.snapshot_phase,EXCLUDED.snapshot_phase),
          next_attempt=clock_timestamp(),updated_at=clock_timestamp(),error=NULL,low_since=NULL",
        &[
            &controller.0.name,
            &config.name,
            &serde_json::to_value(&config).map_err(internal)?,
            &source,
            &(config.live_snapshot || config.source_vm_id.is_some()),
            &saved_autoscale,
        ],
    )
    .await
    .map_err(internal)?;
    if let Some(id) = &config.image_version_id {
        let inserted = tx.execute(
            "INSERT INTO remu_cluster_service_revision(cluster,group_name,revision,image_version_id,config)
             SELECT $1,$2,1,image_version_id,$4 FROM remu_cluster_image_version
             WHERE cluster=$1 AND image_version_id=$3 AND state='ready' AND node=$5 AND raw_path=$6",
            &[&controller.0.name,&config.name,&id,&json!(config),&config.source_node,
              &config.boot.as_ref().unwrap().disk],
        ).await.map_err(internal)?;
        if inserted != 1 { return Err(conflict("image version is unavailable")); }
        tx.execute("UPDATE remu_cluster_service_group SET active_revision=1 WHERE cluster=$1 AND name=$2",
            &[&controller.0.name,&config.name]).await.map_err(internal)?;
    }
    if update {
        tx.execute("DELETE FROM remu_cluster_service_member WHERE cluster=$1 AND group_name=$2 AND NOT managed",
            &[&controller.0.name, &config.name]).await.map_err(internal)?;
    }
    if let Some(ids) = &config.vm_ids {
        tx.execute("INSERT INTO remu_cluster_service_member(cluster,group_name,vm_id,member_index,managed)
            SELECT $1,$2,id,position,false FROM unnest($3::text[]) WITH ORDINALITY AS selected(id,position)",
            &[&controller.0.name, &config.name, ids]).await.map_err(internal)?;
    }
    tx.commit().await.map_err(internal)?;
    Ok(())
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct GroupScale {
    replicas: Option<u16>,
    mode: Option<String>,
    expected_generation: Option<i64>,
}

// The reconciler and placement queries consume config.autoscale as the effective
// range. A fixed target must never replace the last independent automatic policy.
fn previous_autoscale(
    config: &ServiceGroupConfig,
    saved: Option<serde_json::Value>,
) -> Http<Option<serde_json::Value>> {
    if config.autoscale.min < config.autoscale.max {
        return Ok(Some(serde_json::to_value(&config.autoscale).map_err(internal)?));
    }
    Ok(saved)
}

async fn service_group_scale(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(group): Path<String>,
    Json(scale): Json<GroupScale>,
) -> Http<StatusCode> {
    auth(&controller, &headers)?;
    access::check_resource(&controller, "service_group", &group, "manage").await?;
    let mut slot = controller.db().await.map_err(internal)?;
    let tx = slot.as_mut().unwrap().transaction().await.map_err(internal)?;
    controller.lock(&tx).await.map_err(internal)?;
    let row = tx.query_opt(
        "SELECT config,policy_generation,saved_autoscale,rollout_id FROM remu_cluster_service_group
         WHERE cluster=$1 AND name=$2 AND NOT deleting FOR UPDATE",
        &[&controller.0.name, &group],
    ).await.map_err(internal)?.ok_or_else(|| missing("service group not found"))?;
    let config: ServiceGroupConfig = serde_json::from_value(row.get(0)).map_err(internal)?;
    if row.get::<_, Option<String>>(3).is_some() {
        return Err(conflict("service rollout in progress"));
    }
    if config.vm_ids.is_some() {
        return Err(conflict("edit the selected VMs instead of scaling this group"));
    }
    // Legacy replicas-only clients set a manual target on the latest policy.
    if scale.expected_generation.is_some_and(|v| v != row.get::<_, i64>(1)) {
        return Err(conflict("service_policy_changed"));
    }
    let (effective, saved) = match (scale.mode.as_deref(), scale.replicas) {
        (None, Some(replicas)) => {
            if replicas > 128 {
                return Err(bad("replicas must be between 0 and 128"));
            }
            if replicas == 0 && config.source_vm_id.is_none() {
                return Err(conflict("zero replicas require a VM clone group"));
            }
            let saved = previous_autoscale(&config, row.get(2))?;
            let fixed = GroupAutoscale { min: replicas, max: replicas, ..config.autoscale };
            (serde_json::to_value(fixed).map_err(internal)?, saved)
        }
        (Some("auto"), None) if scale.expected_generation.is_some() => {
            let policy = row.get::<_, Option<serde_json::Value>>(2)
                .ok_or_else(|| conflict("no saved automatic policy"))?;
            (policy, None)
        }
        _ => return Err(bad("specify replicas or mode auto with expected_generation")),
    };
    tx.execute(
        "UPDATE remu_cluster_service_group SET config=jsonb_set(config,'{autoscale}',$3),
         saved_autoscale=$4,policy_generation=nextval('remu_service_policy_generation'),
         low_since=NULL,next_attempt=clock_timestamp(),updated_at=clock_timestamp()
         WHERE cluster=$1 AND name=$2",
        &[&controller.0.name, &group, &effective, &saved],
    ).await.map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    Ok(StatusCode::ACCEPTED)
}

pub(super) async fn service_group_delete(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Http<StatusCode> {
    auth(&controller, &headers)?;
    let mut slot = controller.db().await.map_err(internal)?;
    let tx = slot
        .as_mut()
        .unwrap()
        .transaction()
        .await
        .map_err(internal)?;
    controller.lock(&tx).await.map_err(internal)?;
    let row = tx
        .query_opt(
            "SELECT automatic_snapshot_id,rollout_id FROM remu_cluster_service_group
        WHERE cluster=$1 AND name=$2 FOR UPDATE",
            &[&controller.0.name, &name],
        )
        .await
        .map_err(internal)?;
    let row = row.ok_or_else(|| missing("service group not found"))?;
    if row.get::<_, Option<String>>(1).is_some() {
        return Err(conflict("service rollout in progress"));
    }
    if tx
        .query_opt(
            "SELECT 1 FROM remu_cluster_forward WHERE cluster=$1
             AND config->'target'->>'type'='service_group'
             AND config->'target'->>'name'=$2",
            &[&controller.0.name, &name],
        )
        .await
        .map_err(internal)?
        .is_some()
    {
        return Err(conflict(
            "remove service group forwards before deleting the group",
        ));
    }
    if tx
        .query_opt(
            "SELECT 1 FROM remu_cluster_ingress WHERE cluster=$1
         AND config#>>'{target,type}'='service_group' AND config#>>'{target,name}'=$2 LIMIT 1",
            &[&controller.0.name, &name],
        )
        .await
        .map_err(internal)?
        .is_some()
    {
        return Err(conflict(
            "remove service group ingress rules before deleting the group",
        ));
    }
    tx.execute("DELETE FROM remu_cluster_service_member WHERE cluster=$1 AND group_name=$2 AND NOT managed",
        &[&controller.0.name, &name]).await.map_err(internal)?;
    let count: i64 = tx
        .query_one(
            "SELECT count(*) FROM remu_cluster_service_member
        WHERE cluster=$1 AND group_name=$2",
            &[&controller.0.name, &name],
        )
        .await
        .map_err(internal)?
        .get(0);
    if count == 0 && row.get::<_, Option<String>>(0).is_none() {
        tx.execute(
            "DELETE FROM remu_cluster_service_group WHERE cluster=$1 AND name=$2",
            &[&controller.0.name, &name],
        )
        .await
        .map_err(internal)?;
        access::release_resource(&tx, &controller.0.name, "service_group", &name)
            .await
            .map_err(internal)?;
        tx.commit().await.map_err(internal)?;
        return Ok(StatusCode::NO_CONTENT);
    }
    tx.execute(
        "UPDATE remu_cluster_service_group SET deleting=true,
        next_attempt=clock_timestamp(),updated_at=clock_timestamp()
        WHERE cluster=$1 AND name=$2",
        &[&controller.0.name, &name],
    )
    .await
    .map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    Ok(StatusCode::ACCEPTED)
}

async fn network_list(
    State(controller): State<Controller>,
    headers: HeaderMap,
) -> Http<Json<Vec<NetworkStatus>>> {
    auth(&controller, &headers)?;
    let slot = controller.read_db().await.map_err(internal)?;
    let rows = slot.client().query(
        "SELECT name,vni,mtu,generation,cidr,kind,nat_enabled,host(gateway_ip),gateway_node FROM remu_cluster_network WHERE cluster=$1 ORDER BY name",
        &[&controller.0.name],
    ).await.map_err(internal)?;
    let mut peers_by_network = HashMap::<String, Vec<_>>::new();
    for peer in slot.client().query(
        "SELECT nn.node,host(n.underlay_ip),nn.applied_generation,nn.ready,nn.error,
            COALESCE(n.observed_at > clock_timestamp()-interval '15 seconds'
                 AND nn.instance=n.sample->>'instance',false),nn.network
         FROM remu_cluster_node_network nn JOIN remu_cluster_node n ON n.cluster=nn.cluster AND n.name=nn.node
         WHERE nn.cluster=$1 ORDER BY nn.network,nn.node",
        &[&controller.0.name],
    ).await.map_err(internal)? {
        peers_by_network.entry(peer.get(6)).or_default().push(peer);
    }
    let mut networks = Vec::with_capacity(rows.len());
    for row in rows {
        let name: String = row.get(0);
        let peers = peers_by_network.remove(&name).unwrap_or_default();
        let owner: Option<String> = row.get(8);
        let generation: i64 = row.get(3);
        let gateway_ready = row.get::<_, bool>(6)
            && owner.as_ref().is_some_and(|owner| {
                peers.iter().any(|peer| {
                    peer.get::<_, String>(0) == *owner
                        && peer.get::<_, i64>(2) == generation
                        && peer.get::<_, bool>(3)
                        && peer.get::<_, bool>(5)
                })
            });
        networks.push(NetworkStatus {
            name,
            vni: row.get::<_, i32>(1) as u32,
            mtu: row.get::<_, i32>(2) as u32,
            desired_generation: row.get(3),
            cidr: row.get(4),
            kind: row.get(5),
            nat: NatConfig {
                enabled: row.get(6),
                gateway_ip: row
                    .get::<_, Option<String>>(7)
                    .map(|ip| ip.parse().expect("validated gateway IP")),
                owner_node: owner,
            },
            gateway_ready,
            nodes: peers
                .into_iter()
                .map(|peer| NetworkNodeStatus {
                    name: peer.get(0),
                    underlay_ip: peer
                        .get::<_, String>(1)
                        .parse()
                        .expect("validated underlay IP"),
                    applied_generation: peer.get(2),
                    ready: peer.get(3),
                    error: peer.get(4),
                })
                .collect(),
        });
    }
    Ok(Json(networks))
}

async fn network_create(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Json(body): Json<CreateNetwork>,
) -> Http<(StatusCode, Json<NetworkStatus>)> {
    auth(&controller, &headers)?;
    if !valid_name(&body.name) || !(576..=9000).contains(&body.mtu) || body.kind != "overlay" {
        return Err(bad("invalid network name, kind or MTU"));
    }
    let (first, _, _) =
        crate::net::network_range(&body.cidr).map_err(|error| bad(error.to_string()))?;
    let nat = body.nat.unwrap_or(NatConfig {
        enabled: false,
        gateway_ip: None,
        owner_node: None,
    });
    if !nat.enabled && (nat.gateway_ip.is_some() || nat.owner_node.is_some()) {
        return Err(bad("disabled NAT cannot have a gateway address or owner"));
    }
    let gateway = if nat.enabled {
        Some(nat.gateway_ip.unwrap_or(first))
    } else {
        None
    };
    if nat.enabled && nat.owner_node.as_ref().is_none_or(|name| !valid_name(name)) {
        return Err(bad("NAT requires an owner node"));
    }
    if gateway.is_some_and(|ip| ip != first) {
        return Err(bad("custom NAT gateway IP is not supported yet"));
    }
    let mut slot = controller.db().await.map_err(internal)?;
    let tx = slot
        .as_mut()
        .unwrap()
        .transaction()
        .await
        .map_err(internal)?;
    controller.lock(&tx).await.map_err(internal)?;
    if tx
        .query_opt(
            "SELECT 1 FROM remu_cluster_network WHERE cluster=$1 AND name=$2",
            &[&controller.0.name, &body.name],
        )
        .await
        .map_err(internal)?
        .is_some()
    {
        return Err(conflict("network name already exists"));
    }
    if let Some(owner) = nat.owner_node.as_ref()
        && tx.query_opt("SELECT 1 FROM remu_cluster_node WHERE cluster=$1 AND name=$2 AND underlay_ip IS NOT NULL", &[&controller.0.name,owner]).await.map_err(internal)?.is_none()
    {
        return Err(bad("NAT owner node is not registered with an underlay IP"));
    }
    let vni: i32 = tx
        .query_one(
            "SELECT COALESCE(MAX(vni),0)+1 FROM remu_cluster_network WHERE cluster=$1",
            &[&controller.0.name],
        )
        .await
        .map_err(internal)?
        .get(0);
    if vni > 16_777_215 {
        return Err(conflict("no VXLAN VNI available"));
    }
    let gateway_text = gateway.map(|ip| ip.to_string());
    tx.execute("INSERT INTO remu_cluster_network(cluster,name,vni,mtu,cidr,nat_enabled,gateway_ip,gateway_node,generation)
                VALUES($1,$2,$3,$4,$5,$6,NULLIF($7,'')::inet,$8,(extract(epoch FROM clock_timestamp())*1000000)::bigint)",
        &[&controller.0.name,&body.name,&vni,&(body.mtu as i32),&body.cidr,&nat.enabled,&gateway_text,&nat.owner_node])
        .await.map_err(internal)?;
    tx.execute("INSERT INTO remu_cluster_node_network(cluster,node,network)
                SELECT cluster,name,$2 FROM remu_cluster_node WHERE cluster=$1 AND underlay_ip IS NOT NULL",
        &[&controller.0.name,&body.name]).await.map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    drop(slot);
    controller.reconcile_networks().await.map_err(internal)?;
    let Json(networks) = network_list(State(controller), headers).await?;
    let network = networks
        .into_iter()
        .find(|network| network.name == body.name)
        .ok_or_else(|| unavailable("created network unavailable"))?;
    Ok((StatusCode::CREATED, Json(network)))
}

async fn network_show(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Http<Json<NetworkStatus>> {
    let Json(networks) = network_list(State(controller), headers).await?;
    networks
        .into_iter()
        .find(|network| network.name == name)
        .map(Json)
        .ok_or_else(|| missing("network not found"))
}

async fn network_delete(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Http<StatusCode> {
    auth(&controller, &headers)?;
    if name == "default" {
        return Err(conflict("default cluster network cannot be deleted"));
    }
    let cluster = &controller.0.name;
    let (nodes, remove) = {
        let mut slot = controller.db().await.map_err(internal)?;
        let tx = slot
            .as_mut()
            .unwrap()
            .transaction()
            .await
            .map_err(internal)?;
        controller.lock(&tx).await.map_err(internal)?;
        let row=tx.query_opt("SELECT vni,generation,deleting FROM remu_cluster_network WHERE cluster=$1 AND name=$2",&[cluster,&name]).await.map_err(internal)?.ok_or_else(||missing("network not found"))?;
        if tx.query_one("SELECT EXISTS(SELECT 1 FROM remu_cluster_network_lease WHERE cluster=$1 AND network=$2) OR EXISTS(SELECT 1 FROM remu_cluster_vm WHERE cluster=$1 AND (request->>'lan'=$2 OR EXISTS(SELECT 1 FROM jsonb_array_elements(COALESCE(request->'lans','[]'::jsonb)) AS l WHERE l->>'name'=$2))) OR EXISTS(SELECT 1 FROM remu_cluster_router WHERE cluster=$1 AND EXISTS(SELECT 1 FROM jsonb_array_elements(config->'interfaces') AS i WHERE i->>'lan'=$2)) OR EXISTS(SELECT 1 FROM remu_cluster_forward WHERE cluster=$1 AND config->'target'->>'lan'=$2) OR EXISTS(SELECT 1 FROM remu_cluster_service_group WHERE cluster=$1 AND config->>'lan'=$2)",&[cluster,&name]).await.map_err(internal)?.get::<_,bool>(0){return Err(conflict("network_in_use"));}
        let generation = if row.get::<_, bool>(2) {
            row.get(1)
        } else {
            tx.query_one("UPDATE remu_cluster_network SET deleting=true,generation=GREATEST(generation+1,(extract(epoch FROM clock_timestamp())*1000000)::bigint) WHERE cluster=$1 AND name=$2 RETURNING generation",&[cluster,&name]).await.map_err(internal)?.get(0)
        };
        let nodes = controller.nodes(&tx).await.map_err(internal)?;
        let remove = NetworkRemove {
            cluster: cluster.clone(),
            name: name.clone(),
            vni: row.get::<_, i32>(0) as u32,
            generation,
        };
        tx.commit().await.map_err(internal)?;
        (nodes, remove)
    };
    for node in nodes
        .into_iter()
        .filter(|node| node.endpoint.underlay_ip.is_some())
    {
        if !node.fresh {
            return Err(unavailable(
                "network cleanup is awaiting an unreachable node",
            ));
        }
        let reply = controller
            .node_request(
                node.endpoint,
                Method::POST,
                "/v1/node/networks/remove".into(),
                Bytes::from(serde_json::to_vec(&remove).map_err(internal)?),
                None,
            )
            .await
            .map_err(internal)?;
        if reply.status != StatusCode::NO_CONTENT {
            return Err(unavailable("network cleanup is incomplete"));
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
    tx.execute("DELETE FROM remu_cluster_network WHERE cluster=$1 AND name=$2 AND deleting AND generation=$3",&[cluster,&name,&remove.generation]).await.map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    Ok(StatusCode::NO_CONTENT)
}

fn endpoint(body: RegisterNode, local_listen: Option<SocketAddr>) -> Http<Endpoint> {
    let url: Uri = body.url.parse().map_err(|_| bad("invalid node URL"))?;
    let loopback = url
        .host()
        .and_then(|host| {
            host.trim_matches(['[', ']'])
                .parse::<std::net::IpAddr>()
                .ok()
        })
        .is_some_and(|ip| ip.is_loopback());
    let local_listener = local_listen.is_some_and(|listen| {
        !listen.ip().is_unspecified()
            && url.authority().and_then(|a| a.as_str().parse().ok()) == Some(listen)
    });
    if !valid_name(&body.name)
        || body.token.is_empty()
        || body.token.len() > 4096
        || !body.token.bytes().all(|byte| byte.is_ascii_graphic())
    {
        return Err(bad("invalid node name or token"));
    }
    if body.underlay_ip.is_some_and(|ip| !ip.is_private()) {
        return Err(bad("underlay IP must be a private IPv4 address"));
    }
    if !matches!(url.scheme_str(), Some("https"))
        && !(url.scheme_str() == Some("http") && (loopback || local_listener))
        || url
            .authority()
            .is_none_or(|authority| authority.as_str().contains('@'))
        || !matches!(url.path(), "" | "/")
        || url.query().is_some()
    {
        return Err(bad(
            "node URL must be an HTTPS origin or loopback HTTP origin",
        ));
    }
    Ok(Endpoint {
        name: body.name,
        url: body.url.trim_end_matches('/').to_owned(),
        token: body.token,
        underlay_ip: body.underlay_ip,
    })
}

async fn register(controller: &Controller, endpoint: Endpoint) -> Http<NodeStatus> {
    let mut slot = controller.db().await.map_err(internal)?;
    let tx = slot
        .as_mut()
        .unwrap()
        .transaction()
        .await
        .map_err(internal)?;
    controller.lock(&tx).await.map_err(internal)?;
    let nodes = controller.nodes(&tx).await.map_err(internal)?;
    if let Some(existing) = nodes
        .iter()
        .find(|n| n.endpoint.name == endpoint.name || n.endpoint.url == endpoint.url)
    {
        if existing.endpoint.name == endpoint.name
            && existing.endpoint.url == endpoint.url
            && existing.endpoint.underlay_ip == endpoint.underlay_ip
            && bool::from(
                existing
                    .endpoint
                    .token
                    .as_bytes()
                    .ct_eq(endpoint.token.as_bytes()),
            )
        {
            let tracked = controller.tracked(&tx).await.map_err(internal)?;
            return Ok(existing.status(&tracked));
        }
        return Err(conflict("node name or URL already registered"));
    }
    let underlay = endpoint
        .underlay_ip
        .map(|ip| ip.to_string())
        .unwrap_or_default();
    tx.execute(
        "INSERT INTO remu_cluster_node(cluster,name,url,token,underlay_ip) VALUES($1,$2,$3,$4,NULLIF($5,'')::inet)",
        &[
            &controller.0.name,
            &endpoint.name,
            &endpoint.url,
            &endpoint.token,
            &underlay,
        ],
    )
    .await
    .map_err(internal)?;
    if endpoint.underlay_ip.is_some() {
        tx.execute(
            "INSERT INTO remu_cluster_node_router(cluster,node,router)
             SELECT cluster,$2,name FROM remu_cluster_router WHERE cluster=$1 AND NOT deleting",
            &[&controller.0.name, &endpoint.name],
        )
        .await
        .map_err(internal)?;
        tx.execute(
            "UPDATE remu_cluster_network SET gateway_node=$2
            WHERE cluster=$1 AND name='default' AND nat_enabled AND gateway_node IS NULL",
            &[&controller.0.name, &endpoint.name],
        )
        .await
        .map_err(internal)?;
        tx.execute(
            "UPDATE remu_cluster_network SET generation=generation+1 WHERE cluster=$1",
            &[&controller.0.name],
        )
        .await
        .map_err(internal)?;
        tx.execute(
            "UPDATE remu_cluster_node_network SET ready=false WHERE cluster=$1",
            &[&controller.0.name],
        )
        .await
        .map_err(internal)?;
        tx.execute(
            "INSERT INTO remu_cluster_node_network(cluster,node,network)
                    SELECT cluster,$2,name FROM remu_cluster_network WHERE cluster=$1",
            &[&controller.0.name, &endpoint.name],
        )
        .await
        .map_err(internal)?;
    }
    tx.commit().await.map_err(internal)?;
    Ok(StoredNode {
        endpoint,
        sample: None,
        fresh: false,
        seen: None,
        network_ready: false,
        ingress_bind_ip: Ipv4Addr::UNSPECIFIED,
    }
    .status(&[]))
}

pub(super) async fn register_local(
    controller: &Controller,
    body: RegisterNode,
    listen: SocketAddr,
) -> Result<()> {
    let endpoint = endpoint(body, Some(listen)).map_err(|error| anyhow::anyhow!(error.1))?;
    register(controller, endpoint)
        .await
        .map_err(|error| anyhow::anyhow!(error.1))?;
    controller.reconcile_networks().await?;
    Ok(())
}

async fn node_add(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Json(body): Json<RegisterNode>,
) -> Http<(StatusCode, Json<NodeStatus>)> {
    auth(&controller, &headers)?;
    let endpoint = endpoint(body, None)?;
    let response = controller
        .node_request(
            endpoint.clone(),
            Method::GET,
            "/v1/node/resources".into(),
            Bytes::new(),
            None,
        )
        .await
        .map_err(|_| unavailable("cannot connect to node"))?;
    if !response.status.is_success()
        || serde_json::from_slice::<NodeSample>(&response.body).is_err()
    {
        return Err(conflict(
            "node rejected the credential or does not support the cluster resource API",
        ));
    }
    let registered = register(&controller, endpoint).await?;
    controller.reconcile_networks().await.map_err(internal)?;
    let (nodes, tracked) = controller.inventory().await.map_err(internal)?;
    let status = nodes
        .iter()
        .find(|node| node.endpoint.name == registered.name)
        .map(|node| node.status(&tracked))
        .ok_or_else(|| unavailable("registered node unavailable"))?;
    Ok((StatusCode::CREATED, Json(status)))
}

async fn node_list(
    State(controller): State<Controller>,
    headers: HeaderMap,
) -> Http<Json<Vec<NodeStatus>>> {
    auth(&controller, &headers)?;
    let (nodes, tracked) = controller.inventory().await.map_err(internal)?;
    Ok(Json(
        nodes.iter().map(|node| node.status(&tracked)).collect(),
    ))
}

async fn node_show(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Http<Json<NodeStatus>> {
    let Json(nodes) = node_list(State(controller), headers).await?;
    nodes
        .into_iter()
        .find(|node| node.name == name)
        .map(Json)
        .ok_or_else(|| missing("node not found"))
}

async fn node_update(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Json(settings): Json<UpdateNode>,
) -> Http<Json<NodeStatus>> {
    auth(&controller, &headers)?;
    if !valid_name(&name)
        || settings.ingress_bind_ip.is_multicast()
        || settings.ingress_bind_ip.is_broadcast()
        || settings.ingress_bind_ip.is_loopback()
    {
        return Err(bad(
            "invalid node bind address; loopback clients cannot be preserved as guest source IPs",
        ));
    }
    let slot = controller.db().await.map_err(internal)?;
    let address = settings.ingress_bind_ip.to_string();
    let changed = slot.as_ref().unwrap().execute(
        "UPDATE remu_cluster_node SET ingress_bind_ip=NULLIF($3,'')::inet WHERE cluster=$1 AND name=$2",
        &[&controller.0.name, &name, &address],
    ).await.map_err(internal)?;
    if changed == 0 {
        return Err(missing("node not found"));
    }
    drop(slot);
    let (nodes, tracked) = controller.inventory().await.map_err(internal)?;
    let node = nodes
        .iter()
        .find(|node| node.endpoint.name == name)
        .ok_or_else(|| missing("node not found"))?;
    Ok(Json(node.status(&tracked)))
}

async fn node_delete(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Http<StatusCode> {
    auth(&controller, &headers)?;
    let (inventory, _) = controller.inventory().await.map_err(internal)?;
    let candidate = inventory
        .iter()
        .find(|node| node.endpoint.name == name)
        .ok_or_else(|| missing("node not found"))?;
    if !candidate.network_only() && candidate.fresh {
        for path in ["/v1/node/storage/raw", "/v1/node/snapshots"] {
            let reply = controller
                .node_request(
                    candidate.endpoint.clone(),
                    Method::GET,
                    path.into(),
                    Bytes::new(),
                    None,
                )
                .await
                .map_err(internal)?;
            if !reply.status.is_success() {
                return Err(unavailable("node storage inventory unavailable"));
            }
            let items: Vec<serde_json::Value> =
                serde_json::from_slice(&reply.body).map_err(internal)?;
            if !items.is_empty() {
                let kind = if path.ends_with("snapshots") {
                    "snapshot"
                } else {
                    "raw"
                };
                let ids: Vec<_> = items
                    .iter()
                    .filter_map(|item| item.get("id").or_else(|| item.get("name")))
                    .collect();
                return Err(Error(
                    StatusCode::CONFLICT,
                    "node_has_resources".into(),
                    Some(serde_json::json!({"node":name,"kind":kind,"resources":ids})),
                ));
            }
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
    let nodes = controller.nodes(&tx).await.map_err(internal)?;
    let tracked = controller.tracked(&tx).await.map_err(internal)?;
    let node = nodes
        .iter()
        .find(|node| node.endpoint.name == name)
        .ok_or_else(|| missing("node not found"))?;
    if node.seen.is_some() && !node.fresh {
        return Err(conflict("cannot remove an unreachable node"));
    }
    let mut vm_ids: std::collections::HashSet<_> = tracked
        .iter()
        .filter(|vm| vm.node == name)
        .map(|vm| vm.guest.id.clone())
        .collect();
    if let Some(sample) = &node.sample {
        vm_ids.extend(sample.guests.iter().map(|guest| guest.id.clone()));
    }
    if !vm_ids.is_empty() {
        let mut ids: Vec<_> = vm_ids.into_iter().collect();
        ids.sort();
        return Err(Error(
            StatusCode::CONFLICT,
            "node_has_resources".into(),
            Some(
                json!({"node":name,"resources":ids.into_iter().map(|id|json!({"kind":"vm","id":id})).collect::<Vec<_>>()}),
            ),
        ));
    }
    let owned=tx.query("SELECT kind,resource_key FROM remu_access_resource WHERE cluster=$1 AND node=$2 ORDER BY kind,resource_key", &[&controller.0.name,&name]).await.map_err(internal)?;
    if !owned.is_empty() {
        let resources: Vec<_> = owned.iter().map(|row|serde_json::json!({"kind":row.get::<_,String>(0),"id":row.get::<_,String>(1)})).collect();
        return Err(Error(
            StatusCode::CONFLICT,
            "node_has_resources".into(),
            Some(serde_json::json!({"node":name,"resources":resources})),
        ));
    }
    let groups: Vec<_> = tx
        .query(
            "SELECT group_id FROM remu_access_node WHERE cluster=$1 AND node=$2 ORDER BY group_id",
            &[&controller.0.name, &name],
        )
        .await
        .map_err(internal)?
        .into_iter()
        .map(|row| json!({"kind":"group","id":row.get::<_,String>(0)}))
        .collect();
    if !groups.is_empty() {
        return Err(Error(
            StatusCode::CONFLICT,
            "node_has_resources".into(),
            Some(json!({"node":name,"resources":groups})),
        ));
    }
    let owns_gateway = tx
        .query_opt(
            "SELECT 1 FROM remu_cluster_network
        WHERE cluster=$1 AND gateway_node=$2 AND nat_enabled",
            &[&controller.0.name, &name],
        )
        .await
        .map_err(internal)?
        .is_some();
    if owns_gateway
        && tx
            .query_opt(
                "SELECT 1 FROM remu_cluster_node
        WHERE cluster=$1 AND name<>$2 AND underlay_ip IS NOT NULL",
                &[&controller.0.name, &name],
            )
            .await
            .map_err(internal)?
            .is_some()
    {
        return Err(conflict("move the node's NAT gateways before removing it"));
    }
    if owns_gateway {
        tx.execute(
            "UPDATE remu_cluster_network SET gateway_node=NULL,generation=generation+1
            WHERE cluster=$1 AND gateway_node=$2",
            &[&controller.0.name, &name],
        )
        .await
        .map_err(internal)?;
    }
    if tx
        .query_opt(
            "SELECT 1 FROM remu_cluster_router WHERE cluster=$1 AND config->>'owner_node'=$2 AND NOT deleting",
            &[&controller.0.name, &name],
        )
        .await
        .map_err(internal)?
        .is_some()
    {
        return Err(conflict("delete or move routers owned by this node first"));
    }
    if tx
        .query_opt(
            "SELECT 1 FROM remu_cluster_service_group
        WHERE cluster=$1 AND source_node=$2",
            &[&controller.0.name, &name],
        )
        .await
        .map_err(internal)?
        .is_some()
    {
        return Err(conflict(
            "remove service groups using this source node before removing it",
        ));
    }
    if tx
        .query_opt(
            "SELECT 1 FROM remu_cluster_network_lease l
             JOIN remu_cluster_vm vm ON vm.cluster=l.cluster AND vm.id=l.vm_id
             WHERE vm.cluster=$1 AND vm.node=$2 AND l.state='held'",
            &[&controller.0.name, &name],
        )
        .await
        .map_err(internal)?
        .is_some()
    {
        return Err(conflict(
            "remove fixed-IP forwards before removing this node",
        ));
    }
    tx.execute(
        "DELETE FROM remu_cluster_vm WHERE cluster=$1 AND node=$2",
        &[&controller.0.name, &name],
    )
    .await
    .map_err(internal)?;
    tx.execute(
        "DELETE FROM remu_cluster_node WHERE cluster=$1 AND name=$2",
        &[&controller.0.name, &name],
    )
    .await
    .map_err(internal)?;
    if node.endpoint.underlay_ip.is_some() {
        tx.execute(
            "UPDATE remu_cluster_network SET generation=generation+1 WHERE cluster=$1",
            &[&controller.0.name],
        )
        .await
        .map_err(internal)?;
        tx.execute(
            "UPDATE remu_cluster_node_network SET ready=false WHERE cluster=$1",
            &[&controller.0.name],
        )
        .await
        .map_err(internal)?;
    }
    tx.commit().await.map_err(internal)?;
    drop(slot);
    controller.reconcile_networks().await.map_err(internal)?;
    Ok(StatusCode::NO_CONTENT)
}

fn guests(nodes: &[StoredNode], tracked: &[TrackedVm]) -> Vec<Guest> {
    let mut guests = Vec::new();
    for node in nodes {
        let name = &node.endpoint.name;
        for vm in tracked.iter().filter(|vm| &vm.node == name) {
            let mut guest = vm.guest.clone();
            guest.node = Some(name.clone());
            guest.unreachable = !node.fresh;
            guests.push(guest);
        }
        if let Some(sample) = &node.sample {
            for guest in sample.guests.iter().filter(|guest| {
                !guest.state.finished() && !tracked.iter().any(|vm| vm.guest.id == guest.id)
            }) {
                let mut guest = guest.clone();
                guest.node = Some(name.clone());
                guest.unreachable = !node.fresh;
                guests.push(guest);
            }
        }
    }
    guests.sort_by(|a, b| (&a.name, &a.id).cmp(&(&b.name, &b.id)));
    guests
}

fn lookup(guests: Vec<Guest>, reference: &str) -> Http<Guest> {
    let mut matches = guests
        .into_iter()
        .filter(|guest| guest.id == reference || guest.name == reference)
        .collect::<Vec<_>>();
    matches.sort_by_key(|guest| (&guest.id != reference, guest.state.finished()));
    match matches.as_slice() {
        [guest] => Ok(guest.clone()),
        [first, ..] if first.id == reference => Ok(first.clone()),
        [first, second, ..] if !first.state.finished() && second.state.finished() => {
            Ok(first.clone())
        }
        [] => Err(missing("VM not found")),
        _ => Err(conflict("ambiguous VM name; use the VM ID")),
    }
}

async fn cluster_status(
    State(controller): State<Controller>,
    headers: HeaderMap,
) -> Http<Json<ClusterStatus>> {
    auth(&controller, &headers)?;
    let (nodes, tracked) = controller.inventory().await.map_err(internal)?;
    let statuses = nodes
        .iter()
        .map(|node| node.status(&tracked))
        .collect::<Vec<_>>();
    let guests = guests(&nodes, &tracked);
    let ceph = match inventory_cache::read(&controller, &headers, "ceph-space").await? {
        Some(sample) => serde_json::from_value(sample).map_err(internal)?,
        None => inventory_cache::ceph_space().await?,
    };
    Ok(Json(ClusterStatus {
        name: controller.0.name.clone(),
        nodes: nodes.len(),
        ready_nodes: nodes.iter().filter(|node| node.fresh).count(),
        vms: guests.len(),
        active_vms: guests
            .iter()
            .filter(|guest| !guest.state.finished())
            .count(),
        available: statuses.iter().fold(Resources::default(), |total, status| {
            total.add(status.available)
        }),
        ceph,
    }))
}

async fn vm_list(
    State(controller): State<Controller>,
    headers: HeaderMap,
) -> Http<Json<Vec<Guest>>> {
    auth(&controller, &headers)?;
    let (nodes, tracked) = controller.inventory().await.map_err(internal)?;
    Ok(Json(guests(&nodes, &tracked)))
}

async fn vm_status(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(vm): Path<String>,
) -> Http<Json<Guest>> {
    auth(&controller, &headers)?;
    let (nodes, tracked) = controller.inventory().await.map_err(internal)?;
    let mut guest = lookup(guests(&nodes, &tracked), &vm)?;
    if !guest.serial_log
        && let Some(node) = nodes
            .into_iter()
            .find(|node| node.fresh && Some(&node.endpoint.name) == guest.node.as_ref())
    {
        guest.serial_log = serial_log_on_node(&controller, node.endpoint, &guest.id)
            .await
            .unwrap_or(false);
    }
    Ok(Json(guest))
}

// An older controller can overwrite the shared inventory without this field.
async fn serial_log_on_node(controller: &Controller, node: Endpoint, vm: &str) -> Http<bool> {
    let reply = controller
        .node_request(
            node,
            Method::GET,
            format!("/v1/vms/{vm}"),
            Bytes::new(),
            None,
        )
        .await
        .map_err(|_| unavailable("node request failed"))?;
    match reply.status {
        StatusCode::OK => Ok(serde_json::from_slice::<Guest>(&reply.body)
            .map_err(internal)?
            .serial_log),
        StatusCode::NOT_FOUND => Ok(false),
        _ => Err(unavailable("node VM lookup failed")),
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct DisplayUpdate {
    vram_mib: u16,
    max_width: u16,
    max_height: u16,
}

async fn vm_display_update(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(vm): Path<String>,
    Json(update): Json<DisplayUpdate>,
) -> Http<Json<Guest>> {
    auth(&controller, &headers)?;
    if !crate::machine::video::valid_display(update.vram_mib, update.max_width, update.max_height) {
        return Err(bad("invalid VRAM and maximum resolution combination"));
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
    let row = tx.query_opt(
        "SELECT request,guest,observed FROM remu_cluster_vm WHERE cluster=$1 AND id=$2 FOR UPDATE",
        &[&controller.0.name, &vm],
    ).await.map_err(internal)?.ok_or_else(|| missing("VM not found"))?;
    let mut request: Request = serde_json::from_value(row.get(0)).map_err(internal)?;
    let mut guest: Guest = serde_json::from_value(row.get(1)).map_err(internal)?;
    if !row.get::<_, bool>(2) || !guest.state.finished() {
        return Err(conflict("stop the VM before changing its display"));
    }
    if tx
        .query_opt(
            "SELECT 1 FROM remu_cluster_service_member WHERE cluster=$1 AND vm_id=$2 AND managed LIMIT 1",
            &[&controller.0.name, &vm],
        )
        .await
        .map_err(internal)?
        .is_some()
    {
        return Err(conflict(
            "service group VM display settings are managed by the group",
        ));
    }
    let boot = request
        .boot
        .as_mut()
        .ok_or_else(|| conflict("snapshot VM has no editable boot settings"))?;
    if !boot.graphics {
        return Err(conflict("VM has no graphical display"));
    }
    boot.vram_mib = update.vram_mib;
    boot.max_width = update.max_width;
    boot.max_height = update.max_height;
    boot::validate(boot).map_err(|error| bad(error.to_string()))?;
    guest.vram_mib = Some(update.vram_mib);
    guest.max_width = Some(update.max_width);
    guest.max_height = Some(update.max_height);
    tx.execute(
        "UPDATE remu_cluster_vm SET request=$3,guest=$4,desired='stopped',request_key=NULL WHERE cluster=$1 AND id=$2",
        &[&controller.0.name, &vm, &serde_json::to_value(&request).map_err(internal)?,
          &serde_json::to_value(&guest).map_err(internal)?],
    ).await.map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    Ok(Json(guest))
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ComputeUpdate {
    cpus: u8,
    memory_mib: u32,
    #[serde(default)]
    memory_stats: Option<bool>,
}

async fn vm_compute_update(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(vm): Path<String>,
    Json(update): Json<ComputeUpdate>,
) -> Http<Json<Guest>> {
    auth(&controller, &headers)?;
    if !(1..=16).contains(&update.cpus) || !(256..=65536).contains(&update.memory_mib) {
        return Err(bad("CPU must be 1–16 and memory must be 256–65536 MiB"));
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
    let row = tx.query_opt(
        "SELECT request,guest,observed FROM remu_cluster_vm WHERE cluster=$1 AND id=$2 FOR UPDATE",
        &[&controller.0.name, &vm],
    ).await.map_err(internal)?.ok_or_else(|| missing("VM not found"))?;
    let mut request: Request = serde_json::from_value(row.get(0)).map_err(internal)?;
    let mut guest: Guest = serde_json::from_value(row.get(1)).map_err(internal)?;
    if !row.get::<_, bool>(2) || !guest.state.finished() {
        return Err(conflict("stop the VM before changing its CPU and memory"));
    }
    if tx
        .query_opt(
            "SELECT 1 FROM remu_cluster_service_member WHERE cluster=$1 AND vm_id=$2 AND managed LIMIT 1",
            &[&controller.0.name, &vm],
        )
        .await
        .map_err(internal)?
        .is_some()
    {
        return Err(conflict(
            "service group VM compute settings are managed by the group",
        ));
    }
    let boot = request
        .boot
        .as_mut()
        .ok_or_else(|| conflict("snapshot VM has no editable boot settings"))?;
    boot.cpus = update.cpus;
    boot.memory_mib = update.memory_mib;
    if let Some(enabled) = update.memory_stats {
        boot.memory_stats = enabled;
    }
    boot::validate(boot).map_err(|error| bad(error.to_string()))?;
    guest.cpus = Some(update.cpus);
    guest.memory_mib = Some(update.memory_mib);
    guest.memory_stats_enabled = boot.memory_stats;
    access::update_vm_usage(&tx, &controller.0.name, &vm, &guest).await?;
    tx.execute(
        "UPDATE remu_cluster_vm SET request=$3,guest=$4,desired='stopped',request_key=NULL WHERE cluster=$1 AND id=$2",
        &[&controller.0.name, &vm, &serde_json::to_value(&request).map_err(internal)?,
          &serde_json::to_value(&guest).map_err(internal)?],
    ).await.map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    Ok(Json(guest))
}

async fn vm_restart(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(vm): Path<String>,
) -> Http<Response> {
    restart_vm(controller, headers, vm, Restart::Cold).await
}

async fn agent_install_check(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(vm): Path<String>,
) -> Http<Response> {
    restart_vm(controller, headers, vm, Restart::CheckAgent).await
}

async fn agent_install(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(vm): Path<String>,
) -> Http<Response> {
    restart_vm(controller, headers, vm, Restart::InstallAgent).await
}

async fn agent_install_serial(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(vm): Path<String>,
) -> Http<Response> {
    auth(&controller, &headers)?;
    let _operation = access::lock_vm_operation(&controller, &vm).await?;
    access::check_resource(&controller, "vm", &vm, "use").await?;
    let slot = controller.db().await.map_err(internal)?;
    let client = slot.as_ref().unwrap();
    access::require_vm_manage(client, &controller.0.name, &vm).await?;
    access::require_vm_control(client, &controller.0.name, &vm).await?;
    let row = client.query_opt(vm_settings::SELECT, &[&controller.0.name, &vm])
        .await.map_err(internal)?.ok_or_else(|| missing("VM not found"))?;
    let request: Request = serde_json::from_value(row.get(0)).map_err(internal)?;
    let guest: Guest = serde_json::from_value(row.get(1)).map_err(internal)?;
    if !row.get::<_, bool>(2) || row.get::<_, bool>(3)
        || guest.state != api::State::Running || request.vm_type == api::VmType::Container
        || !request.boot.is_some_and(|boot| boot.guest_agent && boot.guest_agent_install)
    {
        return Err(conflict("start an individual Linux VM with the Guest Agent installer first"));
    }
    drop(slot);
    // Only the built-in command is sent, and only on explicit request from
    // an administrator who has already logged in on the serial console.
    let script = boot::cloud_init::AGENT_BOOT.replace('\n', "; ").replace("then; ", "then ")
        .replace("else; ", "else ").replace('\'', "'\\''");
    let command = format!("test \"$(id -u)\" = 0 && sh -ec '{script}'\r");
    proxy(&controller, &vm, Method::POST, "console", Bytes::from(command), false).await
}

async fn vm_restore_check(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path((vm, snapshot)): Path<(String, String)>,
) -> Http<Response> {
    restart_vm(controller, headers, vm, Restart::Check(snapshot)).await
}

async fn vm_restore(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path((vm, snapshot)): Path<(String, String)>,
) -> Http<Response> {
    restart_vm(controller, headers, vm, Restart::Restore(snapshot)).await
}

enum Restart {
    Cold,
    CheckAgent,
    InstallAgent,
    Check(String),
    Restore(String),
}

fn check_restart_state(state: api::State, checking: bool) -> Http<()> {
    if state.finished() || (checking && matches!(state, api::State::Running | api::State::Paused)) {
        return Ok(());
    }
    Err(conflict("stop the VM before starting it again"))
}

#[test]
fn restore_check_accepts_live_guests_but_restore_requires_stopped() {
    use api::State::*;
    for state in [Running, Paused, Stopped, Failed, Starting, Stopping, Pausing, Resuming] {
        assert_eq!(check_restart_state(state, false).is_ok(), state.finished());
        assert_eq!(
            check_restart_state(state, true).is_ok(),
            matches!(state, Running | Paused | Stopped | Failed)
        );
    }
}

async fn restart_vm(
    controller: Controller,
    headers: HeaderMap,
    vm: String,
    mode: Restart,
) -> Http<Response> {
    auth(&controller, &headers)?;
    let install = matches!(mode, Restart::CheckAgent | Restart::InstallAgent);
    let checking = matches!(mode, Restart::Check(_) | Restart::CheckAgent);
    let restore = match mode {
        Restart::Cold | Restart::CheckAgent | Restart::InstallAgent => None,
        Restart::Check(id) | Restart::Restore(id) => {
            if !api::valid_snapshot_id(&id) {
                return Err(bad("invalid snapshot ID"));
            }
            Some(id)
        }
    };
    let (nodes, tracked) = controller.inventory().await.map_err(internal)?;
    let guest = lookup(guests(&nodes, &tracked), &vm)?;
    let _operation = access::lock_vm_operation(&controller, &guest.id).await?;
    let _snapshot_operation = if let Some(id) = &restore {
        Some(
            access::operations::try_lock(&controller, "snapshot", id)
                .await
                .map_err(internal)?
                .ok_or_else(|| conflict("snapshot operation in progress"))?,
        )
    } else {
        None
    };
    check_restart_state(guest.state, checking)?;
    if let Some(id) = &restore {
        reject_automatic_snapshot(&controller, id).await?;
    }
    let node = nodes
        .into_iter()
        .find(|node| Some(&node.endpoint.name) == guest.node.as_ref() && node.fresh)
        .ok_or_else(|| unavailable("VM node is unavailable"))?;
    let slot = controller.db().await.map_err(internal)?;
    let row = slot
        .as_ref()
        .unwrap()
        .query_opt(
            "SELECT request,guest,observed FROM remu_cluster_vm WHERE cluster=$1 AND id=$2",
            &[&controller.0.name, &guest.id],
        )
        .await
        .map_err(internal)?
        .ok_or_else(|| missing("VM not found"))?;
    if !row.get::<_, bool>(2) {
        return Err(conflict("VM start has not yet been observed"));
    }
    let old: Guest = serde_json::from_value(row.get(1)).map_err(internal)?;
    check_restart_state(old.state, checking)?;
    if checking && guest.state != old.state {
        return Err(conflict("VM state changed, refresh before checking restore"));
    }
    if slot
        .as_ref()
        .unwrap()
        .query_opt(
            "SELECT 1 FROM remu_cluster_service_member WHERE cluster=$1 AND vm_id=$2 AND managed LIMIT 1",
            &[&controller.0.name, &guest.id],
        )
        .await
        .map_err(internal)?
        .is_some()
    {
        return Err(conflict(
            "service group VM lifecycle is managed by the group",
        ));
    }
    let stored_request: serde_json::Value = row.get(0);
    let mut request: Request = serde_json::from_value(stored_request.clone()).map_err(internal)?;
    if install {
        let client = slot.as_ref().unwrap();
        access::require_vm_manage(client, &controller.0.name, &guest.id).await?;
        access::require_vm_control(client, &controller.0.name, &guest.id).await?;
        if !guest.state.finished() {
            access::require_vm_stop(client, &controller.0.name, &guest.id).await?;
        }
    }
    if let Some(id) = &restore {
        access::require_vm_manage(slot.as_ref().unwrap(), &controller.0.name, &guest.id).await?;
        access::require_vm_control(slot.as_ref().unwrap(), &controller.0.name, &guest.id).await?;
        if !guest.state.finished() {
            access::require_vm_stop(slot.as_ref().unwrap(), &controller.0.name, &guest.id).await?;
        }
        if let Some(item) =
            access::resource(slot.as_ref().unwrap(), &controller.0.name, "snapshot", id)
                .await
                .map_err(internal)?
        {
            if item.pending
                || item.reference.as_deref() != Some(&guest.id)
                || item.node.as_deref() != Some(&node.endpoint.name)
            {
                return Err(conflict(
                    "snapshot does not belong to this VM or is unavailable",
                ));
            }
        }
    }
    drop(slot);
    request.snapshot_id = restore.clone().unwrap_or_default();
    // A clone starts from its source exactly once. Later starts and restores
    // use this VM's own disk and its own snapshots.
    request.snapshot_memory_clone = false;
    request.restore_clock = None;
    let boot = request
        .boot
        .as_mut()
        .ok_or_else(|| conflict("snapshot VM cannot cold start from its saved state"))?;
    if restore.is_some() && !boot.gpu_devices.is_empty() {
        return Err(conflict("GPU assignment does not support memory snapshot restore"));
    }
    if boot.graphics && old.max_height.is_none() {
        boot.max_height = 1200; // preserved limit of VMs created before display settings existed
    }
    boot.create_disk_gib = 0; // never create the original RAW disk twice
    boot.overlay_base.clear();
    boot.overlay_size_bytes = None;
    let prepared = boot.guest_agent_install;
    if install {
        boot.guest_agent = true;
        boot.guest_agent_install = true;
    }
    boot::validate(boot).map_err(|error| bad(error.to_string()))?;
    request.cluster_leases.clear();
    let inspected = controller
        .node_request(
            node.endpoint.clone(),
            Method::POST,
            "/v1/node/inspect".into(),
            Bytes::from(serde_json::to_vec(boot).map_err(internal)?),
            None,
        )
        .await
        .map_err(|_| unavailable("VM boot files could not be inspected"))?;
    if !inspected.status.is_success() {
        if let Ok(error) = serde_json::from_slice::<serde_json::Value>(&inspected.body)
            && let Some(reason) = error.get("error").and_then(serde_json::Value::as_str)
        {
            return Err(conflict(reason));
        }
        return Err(conflict("VM boot disk or ISO is unavailable on its node"));
    }
    if install && checking {
        return Ok(Json(json!({
            "vm_id":guest.id, "node":node.endpoint.name, "needs_stop":!guest.state.finished(),
            "serial_available":prepared && request.vm_type == api::VmType::Vm && guest.state == api::State::Running,
            "method":if request.vm_type == api::VmType::Container { "initramfs" } else { "cloud_init" },
        })).into_response());
    }
    let mut demand: DiskDemand = serde_json::from_slice(&inspected.body).map_err(internal)?;
    if crate::server::artifacts::disk_artifact(&boot.disk).is_some() {
        demand.reserve_bytes = demand.bytes;
    }
    if let Some(id) = &restore {
        let reply = controller
            .node_request(
                node.endpoint.clone(),
                Method::POST,
                format!("/v1/node/snapshots/{id}/restore-info"),
                Bytes::from(
                    serde_json::to_vec(&json!({"vm_id":guest.id,"request":request}))
                        .map_err(internal)?,
                ),
                None,
            )
            .await
            .map_err(|_| unavailable("snapshot node is unavailable"))?;
        if !reply.status.is_success() {
            let message = serde_json::from_slice::<serde_json::Value>(&reply.body)
                .ok()
                .and_then(|body| body["error"].as_str().map(str::to_owned))
                .unwrap_or_else(|| "snapshot cannot be restored".into());
            return Err(conflict(message));
        }
        let info: serde_json::Value = serde_json::from_slice(&reply.body).map_err(internal)?;
        if info["disk_bytes"].as_u64() != Some(demand.bytes) {
            return Err(conflict("snapshot disk size differs from current disk"));
        }
        request.cluster_leases =
            serde_json::from_value(info["leases"].clone()).map_err(internal)?;
        // A check shares the restore validations but never reserves or starts a VM.
        if checking {
            return Ok(Json(json!({
                "vm_id": guest.id, "id": id, "node": node.endpoint.name,
                "state": guest.state, "needs_stop": !guest.state.finished(),
                "disk_bytes": demand.bytes,
            })).into_response());
        }
    }
    let instance = node
        .sample
        .as_ref()
        .map(|sample| sample.instance.clone())
        .unwrap_or_default();
    let candidate = [(node.endpoint.name.clone(), instance, demand)];
    let restarted = match controller
        .reserve(
            request,
            &candidate,
            None,
            Some(&node.endpoint.name),
            None,
            None,
            Some((&guest.id, &stored_request)),
        )
        .await
        .map_err(internal)?
    {
        Reservation::Guest(guest) => guest,
        Reservation::Unavailable => return Err(conflict("VM resources or node are unavailable")),
        Reservation::KeyConflict => return Err(conflict("VM request key conflict")),
        Reservation::InvalidNetwork(message) => return Err(bad(message)),
        Reservation::NetworkUnavailable(message) => return Err(conflict(message)),
        Reservation::DiskInUse(uri) => {
            return Err(conflict(format!("RBD image is already attached: {uri}")));
        }
        Reservation::AccessDenied(error) => return Err(error),
    };
    Ok((StatusCode::ACCEPTED, Json(restarted)).into_response())
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct VmDelete {
    #[serde(default)]
    delete_root_volume: bool,
    #[serde(default)]
    delete_snapshots: bool,
    snapshot_version: Option<String>,
}

async fn deletion_snapshots(controller: &Controller, guest: &Guest) -> Http<Vec<api::Snapshot>> {
    let snapshots = if let Some(node) = guest.node.as_deref() {
        snapshots_on_node(controller, node).await?
    } else {
        all_snapshots(controller).await?
    };
    Ok(snapshots.into_iter().filter(|item| item.vm_id == guest.id).collect())
}

fn deletion_plan(vm: &str, snapshots: &[api::Snapshot]) -> Http<(Vec<String>, String)> {
    use sha2::Digest;
    let mut ids: Vec<_> = snapshots.iter().map(|s| s.id.clone()).collect();
    ids.sort_unstable();
    let bytes = serde_json::to_vec(&(vm, &ids)).map_err(internal)?;
    let version = sha2::Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect();
    Ok((ids, version))
}

async fn vm_delete_plan(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(vm): Path<String>,
) -> Http<Json<serde_json::Value>> {
    auth(&controller, &headers)?;
    let (nodes, tracked) = controller.inventory().await.map_err(internal)?;
    let guest = lookup(guests(&nodes, &tracked), &vm)?;
    access::check_resource(&controller, "vm", &guest.id, "delete").await?;
    let snapshots = deletion_snapshots(&controller, &guest).await?;
    let (ids, version) = deletion_plan(&guest.id, &snapshots)?;
    Ok(Json(json!({"vm_id":guest.id, "snapshots":ids, "snapshot_version":version})))
}

impl VmDelete {
    fn verify_snapshots(&self, vm: &str, snapshots: &[api::Snapshot]) -> Http<()> {
        let (_, version) = deletion_plan(vm, snapshots)?;
        if self.snapshot_version.as_deref() != Some(&version) {
            return Err(conflict("snapshot_set_changed"));
        }
        Ok(())
    }
}

async fn vm_delete(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(vm): Path<String>,
    Query(options): Query<VmDelete>,
) -> Http<StatusCode> {
    auth(&controller, &headers)?;
    let (nodes, tracked) = controller.inventory().await.map_err(internal)?;
    let guest = lookup(guests(&nodes, &tracked), &vm)?;
    let _operation = if access::current().is_some_and(|context| !context.enabled) {
        Some(access::lock_vm_operation(&controller, &guest.id).await?)
    } else { None };
    let owned_vm = {
        let slot = controller.db().await.map_err(internal)?;
        access::resource(slot.as_ref().unwrap(), &controller.0.name, "vm", &guest.id)
            .await
            .map_err(internal)?
    };
    if options.delete_root_volume && guest.state.finished() {
        let root = {
            let slot = controller.db().await.map_err(internal)?;
            slot.as_ref().unwrap().query_opt("SELECT v.node,v.request->'boot'->>'disk' FROM remu_cluster_vm v
                WHERE v.cluster=$1 AND v.id=$2 AND NOT EXISTS(SELECT 1 FROM remu_access_operation o WHERE o.cluster=v.cluster AND o.kind='vm' AND o.resource_key=v.id AND o.detail->>'approved'='true')",
                &[&controller.0.name,&guest.id]).await.map_err(internal)?
        };
        if let Some(row) = root
            && let Some(disk) = row
                .get::<_, Option<String>>(1)
                .filter(|disk| !disk.is_empty())
        {
            if crate::rbd::is_uri(&disk) {
                let (pool, _) =
                    crate::rbd::parse(&disk).map_err(|error| conflict(error.to_string()))?;
                if pool != "remu-vm" {
                    return Err(conflict("only managed RBD root volumes can be deleted"));
                }
            } else {
                let endpoint = raw_node(&controller, &row.get::<_, String>(0)).await?;
                let reply = controller
                    .node_request(
                        endpoint,
                        Method::POST,
                        "/v1/node/storage/vm-root/check".into(),
                        Bytes::from(serde_json::to_vec(&json!({"path":disk})).map_err(internal)?),
                        None,
                    )
                    .await
                    .map_err(|_| unavailable("VM root volume preflight failed"))?;
                if reply.status != StatusCode::NO_CONTENT {
                    let message = serde_json::from_slice::<serde_json::Value>(&reply.body)
                        .ok()
                        .and_then(|body| body["error"].as_str().map(str::to_owned))
                        .unwrap_or_else(|| "VM root volume preflight failed".into());
                    return Err(if reply.status == StatusCode::CONFLICT {
                        conflict(message)
                    } else {
                        unavailable(message)
                    });
                }
            }
        }
    }
    let snapshots = if options.delete_snapshots || owned_vm.is_some() {
        deletion_snapshots(&controller, &guest).await?
    } else {
        Vec::new()
    };
    let mut slot = controller.db().await.map_err(internal)?;
    let tx = slot
        .as_mut()
        .unwrap()
        .transaction()
        .await
        .map_err(internal)?;
    controller.lock(&tx).await.map_err(internal)?;
    let row = tx
        .query_opt(
            "SELECT node,guest,observed,request->'boot'->>'disk' FROM remu_cluster_vm WHERE cluster=$1 AND id=$2 FOR UPDATE",
            &[&controller.0.name, &guest.id],
        )
        .await
        .map_err(internal)?
        .ok_or_else(|| missing("VM not found"))?;
    let node_name: String = row.get(0);
    let current: Guest = serde_json::from_value(row.get(1)).map_err(internal)?;
    if !row.get::<_, bool>(2) || !current.state.finished() {
        return Err(conflict("stop the VM before deleting it"));
    }
    let node = controller
        .nodes(&tx)
        .await
        .map_err(internal)?
        .into_iter()
        .find(|node| node.endpoint.name == node_name)
        .ok_or_else(|| unavailable("VM node is unavailable"))?;
    if !node.fresh {
        return Err(unavailable("VM node is unreachable"));
    }
    if node
        .sample
        .as_ref()
        .and_then(|sample| sample.guests.iter().find(|item| item.id == guest.id))
        .is_some_and(|item| !item.state.finished())
    {
        return Err(conflict("stop the VM before deleting it"));
    }
    if tx
        .query_opt(
            "SELECT 1 FROM remu_cluster_service_member WHERE cluster=$1 AND vm_id=$2
             UNION ALL SELECT 1 FROM remu_cluster_service_group WHERE cluster=$1 AND config->>'source_vm_id'=$2 LIMIT 1",
            &[&controller.0.name, &guest.id],
        )
        .await
        .map_err(internal)?
        .is_some()
    {
        return Err(conflict("remove the service group before deleting its VM"));
    }
    if tx
        .query_opt(
            "SELECT 1 FROM remu_cluster_network_lease WHERE cluster=$1 AND vm_id=$2 AND state='held' LIMIT 1",
            &[&controller.0.name, &guest.id],
        )
        .await
        .map_err(internal)?
        .is_some()
    {
        return Err(conflict("remove fixed-IP forwards before deleting the VM"));
    }
    // Persist the complete deletion plan before the first destructive node call.
    // Retrying the same plan uses idempotent backend deletes, including after a
    // controller restart or a lost response.
    let previous_plan = tx.query_opt(
        "SELECT detail FROM remu_access_operation WHERE cluster=$1 AND kind='vm' AND resource_key=$2 AND operation='delete'",
        &[&controller.0.name, &guest.id],
    ).await.map_err(internal)?.map(|row| row.get::<_, serde_json::Value>(0));
    let approved = previous_plan
        .as_ref()
        .is_some_and(|plan| plan["approved"] == true);
    let root: Option<String> = row.get(3);
    let root = root
        .as_deref()
        .filter(|disk| options.delete_root_volume && !disk.is_empty());
    let rbd = root.is_some_and(crate::rbd::is_uri);
    let root_record = if approved {
        previous_plan
            .as_ref()
            .and_then(|plan| plan["root"].as_array())
            .and_then(|root| {
                Some((
                    root.first()?.as_str()?.to_owned(),
                    root.get(1)?.as_str()?.to_owned(),
                ))
            })
    } else if let Some(disk) = root {
        access::check_root_delete(&tx, &controller.0.name, &node_name, disk, &guest.id)
            .await?
            .map(|record| (record.kind, record.key))
    } else {
        None
    };
    if !approved && let Some(disk) = root {
        let in_use = tx
            .query_opt(
                "SELECT 1 FROM remu_cluster_vm WHERE cluster=$1 AND id<>$2 AND ($3 OR node=$4)
             AND (request->'boot'->>'disk'=$5 OR (request->'boot'->'data_disks') ? $5) LIMIT 1",
                &[&controller.0.name, &guest.id, &rbd, &node_name, &disk],
            )
            .await
            .map_err(internal)?;
        if in_use.is_some() {
            return Err(conflict("root volume is assigned to another VM"));
        }
    }
    if !approved
        && snapshots
            .iter()
            .any(|snapshot| snapshot.state == api::SnapshotState::Saving)
    {
        return Err(conflict("snapshot_in_progress"));
    }
    if !approved && tx.query_opt("SELECT 1 FROM remu_access_resource WHERE cluster=$1 AND kind='snapshot' AND reference=$2 AND pending LIMIT 1", &[&controller.0.name,&guest.id]).await.map_err(internal)?.is_some() {
        return Err(conflict("snapshot_in_progress"));
    }
    let mut snapshot_ids = Vec::new();
    if approved {
        snapshot_ids = serde_json::from_value(previous_plan.as_ref().unwrap()["snapshots"].clone())
            .map_err(internal)?;
    } else if options.delete_snapshots {
        options.verify_snapshots(&guest.id, &snapshots)?;
        for snapshot in &snapshots {
            if let Some(record) =
                access::resource(&tx, &controller.0.name, "snapshot", &snapshot.id)
                    .await
                    .map_err(internal)?
            {
                if access::has_dependents(&tx, &controller.0.name, &record).await? {
                    return Err(conflict("snapshot_in_use"));
                }
            }
            if tx.query_opt("SELECT 1 FROM remu_cluster_service_group WHERE cluster=$1 AND (config->>'snapshot_id'=$2 OR automatic_snapshot_id=$2) LIMIT 1", &[&controller.0.name,&snapshot.id]).await.map_err(internal)?.is_some() || tx.query_opt("SELECT 1 FROM remu_cluster_vm WHERE cluster=$1 AND id<>$3 AND (request->>'snapshot_template_id'=$2 OR source_request->>'snapshot_template_id'=$2) LIMIT 1", &[&controller.0.name,&snapshot.id,&guest.id]).await.map_err(internal)?.is_some() {
                return Err(conflict("snapshot_in_use"));
            }
        }
        let mut remaining = snapshots.clone();
        while !remaining.is_empty() {
            let Some(index) = remaining
                .iter()
                .position(|snapshot| !remaining.iter().any(|child| child.parent == snapshot.id))
            else {
                return Err(conflict("snapshot dependency cycle"));
            };
            let snapshot = remaining.remove(index);
            snapshot_ids.push(snapshot.id);
        }
    }
    if !approved && owned_vm.is_some() {
        if let Some((kind, key)) = &root_record {
            tx.execute("UPDATE remu_access_resource SET pending=true,deleting=true WHERE cluster=$1 AND kind=$2 AND resource_key=$3", &[&controller.0.name,kind,key]).await.map_err(internal)?;
        }
        tx.execute("UPDATE remu_access_resource SET pending=true,deleting=true WHERE cluster=$1 AND kind='snapshot' AND resource_key=ANY($2)", &[&controller.0.name,&snapshot_ids]).await.map_err(internal)?;
        let plan = json!({"approved":true, "root":root_record, "snapshots":snapshot_ids});
        tx.execute("UPDATE remu_access_operation SET detail=detail || $3 WHERE cluster=$1 AND kind='vm' AND resource_key=$2 AND operation='delete'", &[&controller.0.name,&guest.id,&plan]).await.map_err(internal)?;
    }
    tx.commit().await.map_err(internal)?;
    drop(slot);
    let vm_removed = previous_plan
        .as_ref()
        .is_some_and(|plan| plan["node_vm_removed"] == true);
    for snapshot in snapshot_ids.iter().filter(|_| !vm_removed) {
        let reply = controller
            .node_request(
                node.endpoint.clone(),
                Method::DELETE,
                format!("/v1/node/snapshots/{snapshot}"),
                Bytes::new(),
                None,
            )
            .await
            .map_err(|_| unavailable("snapshot deletion failed"))?;
        if !matches!(reply.status, StatusCode::NO_CONTENT | StatusCode::NOT_FOUND) {
            return Err(unavailable(format!(
                "snapshot deletion failed ({})",
                reply.status
            )));
        }
        access::remove_snapshot_record(&controller, snapshot, &guest.id).await?;
    }
    if !vm_removed {
        let reply = controller
            .node_request(
                node.endpoint.clone(),
                Method::DELETE,
                format!("/v1/vms/{}?delete_transfer=true", guest.id),
                Bytes::new(),
                None,
            )
            .await
            .map_err(|_| unavailable("VM node request failed"))?;
        if !matches!(reply.status, StatusCode::NO_CONTENT | StatusCode::NOT_FOUND) {
            if reply.status == StatusCode::CONFLICT {
                let error = serde_json::from_slice::<serde_json::Value>(&reply.body)
                    .ok()
                    .and_then(|body| body["error"].as_str().map(str::to_owned))
                    .unwrap_or_else(|| "VM node rejected deletion".into());
                return Err(conflict(error));
            }
            return Err(unavailable(format!(
                "VM node rejected deletion ({})",
                reply.status
            )));
        }

        if owned_vm.is_some() {
            // Compute is no longer allocated when the node has confirmed
            // removal. Keep the root reservation and deletion journal until
            // the separate storage operation is confirmed.
            let mut slot = controller.db().await.map_err(internal)?;
            let tx = slot
                .as_mut()
                .unwrap()
                .transaction()
                .await
                .map_err(internal)?;
            controller.lock(&tx).await.map_err(internal)?;
            tx.execute("UPDATE remu_access_resource SET cpus=0,memory_mib=0,vms=0 WHERE cluster=$1 AND kind='vm' AND resource_key=$2", &[&controller.0.name,&guest.id]).await.map_err(internal)?;
            tx.execute("UPDATE remu_access_operation SET detail=detail || $3 WHERE cluster=$1 AND kind='vm' AND resource_key=$2 AND operation='delete'", &[&controller.0.name,&guest.id,&json!({"node_vm_removed":true})]).await.map_err(internal)?;
            tx.commit().await.map_err(internal)?;
        }
    }
    if let Some(disk) = root {
        remove_vm_root(&controller, node.endpoint, disk)
            .await
            .map_err(|error| unavailable(error.1))?;
    }
    let mut slot = controller.db().await.map_err(internal)?;
    let tx = slot
        .as_mut()
        .unwrap()
        .transaction()
        .await
        .map_err(internal)?;
    controller.lock(&tx).await.map_err(internal)?;
    tx.execute("DELETE FROM remu_access_dependency WHERE cluster=$1 AND consumer_kind='vm' AND consumer_key=$2", &[&controller.0.name,&guest.id]).await.map_err(internal)?;
    if let Some((kind, key)) = root_record {
        access::release_resource(&tx, &controller.0.name, &kind, &key)
            .await
            .map_err(internal)?;
    }
    tx.execute(
        "DELETE FROM remu_cluster_disk_lease WHERE cluster=$1 AND vm_id=$2",
        &[&controller.0.name, &guest.id],
    )
    .await
    .map_err(internal)?;
    tx.execute(
        "DELETE FROM remu_cluster_network_lease WHERE cluster=$1 AND vm_id=$2",
        &[&controller.0.name, &guest.id],
    )
    .await
    .map_err(internal)?;
    tx.execute(
        "DELETE FROM remu_cluster_vm WHERE cluster=$1 AND id=$2",
        &[&controller.0.name, &guest.id],
    )
    .await
    .map_err(internal)?;
    if owned_vm.is_some() {
        let retained = !options.delete_snapshots && (!snapshots.is_empty() || tx.query_opt(
            "SELECT 1 FROM remu_access_resource WHERE cluster=$1 AND kind='snapshot' AND reference=$2 LIMIT 1",
            &[&controller.0.name,&guest.id],
        ).await.map_err(internal)?.is_some());
        if !retained {
            access::release_resource(&tx, &controller.0.name, "vm", &guest.id)
                .await
                .map_err(internal)?;
        } else {
            tx.execute("UPDATE remu_access_resource SET cpus=0,memory_mib=0,vms=0,pending=false,deleting=false WHERE cluster=$1 AND kind='vm' AND resource_key=$2", &[&controller.0.name,&guest.id]).await.map_err(internal)?;
        }
    }
    tx.commit().await.map_err(internal)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn remove_vm_root(controller: &Controller, node: Endpoint, disk: &str) -> Http<()> {
    if crate::rbd::is_uri(disk) {
        let (pool, name) = crate::rbd::parse(disk).map_err(|error| conflict(error.to_string()))?;
        if pool != "remu-vm" {
            return Err(conflict("only managed RBD root volumes can be deleted"));
        }
        let name = name.to_owned();
        let result = tokio::task::spawn_blocking(move || crate::rbd::remove_managed(&name))
            .await
            .map_err(internal)?;
        return match result {
            Ok(()) => Ok(()),
            Err(error)
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound) =>
            {
                Ok(())
            }
            Err(error) => Err(conflict(error.to_string())),
        };
    }
    let reply = controller
        .node_request(
            node,
            Method::POST,
            "/v1/node/storage/vm-root".into(),
            Bytes::from(serde_json::to_vec(&json!({"path": disk})).map_err(internal)?),
            None,
        )
        .await
        .map_err(|_| unavailable("VM root volume request failed"))?;
    match reply.status {
        StatusCode::NO_CONTENT => Ok(()),
        StatusCode::CONFLICT => {
            let body: serde_json::Value = serde_json::from_slice(&reply.body).map_err(internal)?;
            Err(conflict(
                body["error"]
                    .as_str()
                    .unwrap_or("RAW root volume could not be deleted"),
            ))
        }
        _ => Err(unavailable(format!(
            "VM node rejected root volume deletion ({})",
            reply.status
        ))),
    }
}

async fn vm_start(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Json(mut request): Json<Request>,
) -> Http<(StatusCode, Json<Guest>)> {
    auth(&controller, &headers)?;
    if (request.vm_type == api::VmType::Container || request.image_version.is_some())
        && !container_jobs::internal_job() {
        return Err(bad("container VM creation requires a container job"));
    }
    let template = !request.snapshot_template_id.is_empty();
    if request.service_snapshot_clone {
        return Err(bad("service snapshot cloning is managed by service groups"));
    }
    if request.snapshot_memory_clone && (!template || !request.lan.is_empty() || !request.lans.is_empty() || !request.lan_cidr.is_empty()) {
        return Err(bad("CUDA memory cloning requires a snapshot template without LAN attachments"));
    }
    if template {
        reject_automatic_snapshot(&controller, &request.snapshot_template_id).await?;
        if request.boot.is_some()
            || !api::valid_snapshot_id(&request.snapshot_template_id)
            || request.source_node.is_empty()
        {
            return Err(bad(
                "snapshot template requires a valid ID, source_node and no boot settings",
            ));
        }
    } else if request.boot.is_none() {
        return Err(bad(
            "cluster snapshot restore is outside this phase; provide boot settings",
        ));
    }
    if !request.snapshot_id.is_empty()
        || request.restore_clock.is_some()
        || (!request.source_node.is_empty() && !valid_name(&request.source_node))
        || request.name.len() > 128
        || request.name.chars().any(char::is_control)
    {
        return Err(bad("invalid cluster VM request"));
    }
    if !matches!(request.network.as_str(), "" | "lan")
        || request.lan_nat
        || request.lans.iter().any(|lan| lan.nat)
        || !request.hostfwd.is_empty()
        || !request.cluster_leases.is_empty()
        || request.template_disk
    {
        return Err(bad(
            "cluster LAN policy is inherited; VM-specific NAT, bridge, lease and host forwarding are unsupported",
        ));
    }
    if let Some(boot) = &request.boot {
        boot::validate(boot).map_err(|error| bad(error.to_string()))?;
        crate::net::validate(&request, boot.no_network).map_err(|error| bad(error.to_string()))?;
    }
    let target = headers
        .get("x-remu-target-node")
        .map(|value| value.to_str().map_err(|_| bad("invalid node name")))
        .transpose()?;
    if target.is_some_and(|name| !valid_name(name)) {
        return Err(bad("invalid node name"));
    }
    if request.boot.as_ref().is_some_and(|boot| !boot.gpu_devices.is_empty() || boot.dxg_proxy) && target.is_none() {
        return Err(bad("GPU devices are node-local; select a target node"));
    }
    let original = request.clone();
    let requested_target = target;
    let clone_node = request.snapshot_memory_clone.then(|| request.source_node.clone());
    if clone_node.as_deref().is_some_and(|source| target.is_some_and(|target| target != source)) {
        return Err(bad("CUDA memory clones must run on the snapshot's source node"));
    }
    let target = clone_node.as_deref().or(target);
    let request_key = headers
        .get("idempotency-key")
        .map(|value| value.to_str().map_err(|_| bad("invalid request ID")))
        .transpose()?;
    if request_key.is_some_and(|key| !valid_name(key)) {
        return Err(bad("invalid request ID"));
    }
    if let Some(key) = request_key {
        let slot = controller.db().await.map_err(internal)?;
        if let Some(row)=slot.as_ref().unwrap().query_opt("SELECT COALESCE(source_request,request),requested_node,guest,node FROM remu_cluster_vm WHERE cluster=$1 AND request_key=$2",&[&controller.0.name,&key]).await.map_err(internal)? {
            if row.get::<_,serde_json::Value>(0)!=serde_json::to_value(&original).map_err(internal)?||row.get::<_,Option<&str>>(1)!=requested_target {return Err(conflict("request ID is already used by a different VM request"));}
            let mut guest:Guest=serde_json::from_value(row.get(2)).map_err(internal)?;guest.node=Some(row.get(3));
            return Ok((StatusCode::ACCEPTED,Json(guest)));
        }
    }
    let allowed_nodes = access::validate_vm_request(&controller, &mut request, target).await?;
    if request.image_version.is_some() && !original.source_node.is_empty() {
        // Validate the registered RAW before using its immutable boot artifact.
        let source = image_versions::boot_source(&controller, &original).await?;
        request.source_node = original.source_node.clone();
        request.boot.as_mut().unwrap().disk = source.path;
    }
    let managed_target =
        access::prepare_inline_volume(&controller, &mut request, target, allowed_nodes.as_ref())
            .await?;
    let target = managed_target.as_deref().or(target);
    if template {
        access::preflight_snapshot_capacity(&controller, &request).await?;
    }
    if request
        .boot
        .as_ref()
        .is_some_and(|boot| !boot.overlay_base.is_empty())
        && (target.is_none() || !request.source_node.is_empty())
    {
        return Err(bad(
            "overlay creation requires the base's target node and no separate source node",
        ));
    }
    let (nodes, _) = controller.inventory().await.map_err(internal)?;
    if !request.source_node.is_empty() {
        let source_node = nodes
            .iter()
            .find(|node| node.endpoint.name == request.source_node && node.ready_for_storage())
            .ok_or_else(|| conflict("boot source node is unavailable"))?;
        let source = &source_node.endpoint;
        if request.snapshot_memory_clone {
            let demand = controller.snapshot_demand(source, &request.snapshot_template_id).await
                .map_err(|error| conflict(format!("CUDA snapshot information unavailable: {error:#}")))?;
            if !demand.cuda_memory_clone_available {
                return Err(conflict("snapshot does not support CUDA memory cloning on its source node"));
            }
        }
        let target = target.or_else(|| {
            let boot = request.boot.as_ref()?;
            source_node.sample.as_ref()?.raw_boot_targets.get(&boot.architecture).map(String::as_str)
        });
        let mut targets: Vec<_> = nodes
            .iter()
            .filter(|node| {
                node.ready_for_vms()
                    && request.boot.as_ref().is_none_or(|boot| {
                        node.sample.as_ref().is_some_and(|sample| sample.architecture == boot.architecture)
                    })
                    && target.is_none_or(|name| name == node.endpoint.name)
                    && allowed_nodes
                        .as_ref()
                        .is_none_or(|allowed| allowed.contains(&node.endpoint.name))
            })
            .collect();
        if targets.is_empty() && let Some(name) = target {
            return Err(conflict(format!("VM target {name} is unavailable for this architecture or group")));
        }
        targets.sort_by_key(|node| {
            let available = node.status(&[]).available;
            std::cmp::Reverse((available.cpus, available.memory_mib, available.disk_bytes))
        });
        let mut last_error = None;
        for node in targets {
            let copied = if template {
                controller
                    .prepare_snapshot_boot(source, &node.endpoint, &request.snapshot_template_id, None)
                    .await
            } else {
                controller
                    .copy_boot(
                        source,
                        &node.endpoint,
                        request.boot.as_ref().unwrap().clone(),
                    )
                    .await
            };
            let mut copied = match copied {
                Ok(boot) => boot,
                Err(error) => {
                    last_error = Some(format!("boot copy to {}: {error:#}", node.endpoint.name));
                    continue;
                }
            };
            if !template && (source_node.vm_disabled() || request.image_version.is_some())
                && let Err(error) = controller.prepare_arm64_runtime(source, &node.endpoint, &mut copied).await
            {
                last_error = Some(format!("ARM64 runtime to {}: {error:#}", node.endpoint.name));
                continue;
            }
            let inspected = controller
                .node_request(
                    node.endpoint.clone(),
                    Method::POST,
                    "/v1/node/inspect".into(),
                    Bytes::from(serde_json::to_vec(&copied).map_err(internal)?),
                    None,
                )
                .await;
            let mut demand: DiskDemand = match inspected {
                Ok(reply) if reply.status.is_success() => {
                    serde_json::from_slice(&reply.body).map_err(internal)?
                }
                Ok(reply) => {
                    last_error = Some(format!(
                        "{} rejected boot files: {}",
                        node.endpoint.name, reply.status
                    ));
                    continue;
                }
                Err(error) => {
                    last_error = Some(format!("{} inspect failed: {error:#}", node.endpoint.name));
                    continue;
                }
            };
            if crate::server::artifacts::disk_artifact(&copied.disk).is_some() {
                demand.reserve_bytes = demand.bytes;
            }
            let mut prepared = request.clone();
            prepared.boot = Some(copied);
            if prepared.snapshot_memory_clone {
                prepared.snapshot_id = prepared.snapshot_template_id.clone();
            }
            prepared.snapshot_template_id.clear();
            let boot = prepared.boot.as_ref().unwrap();
            if let Err(error) =
                boot::validate(boot).and_then(|_| crate::net::validate(&prepared, boot.no_network))
            {
                last_error = Some(format!("{} boot validation: {error:#}", node.endpoint.name));
                continue;
            }
            let instance = node
                .sample
                .as_ref()
                .map(|sample| sample.instance.clone())
                .unwrap_or_default();
            let candidates = vec![(node.endpoint.name.clone(), instance, demand)];
            match controller
                .reserve(
                    prepared,
                    &candidates,
                    request_key,
                    requested_target,
                    None,
                    Some(&original),
                    None,
                )
                .await
                .map_err(internal)?
            {
                Reservation::Guest(guest) => return Ok((StatusCode::ACCEPTED, Json(guest))),
                Reservation::Unavailable => continue,
                Reservation::KeyConflict => {
                    return Err(conflict(
                        "request ID is already used by a different VM request",
                    ));
                }
                Reservation::InvalidNetwork(message) => return Err(bad(message)),
                Reservation::NetworkUnavailable(message) => return Err(conflict(message)),
                Reservation::DiskInUse(uri) => {
                    return Err(conflict(format!("RBD image is already attached: {uri}")));
                }
                Reservation::AccessDenied(error) => return Err(error),
            }
        }
        return Err(conflict(last_error.unwrap_or_else(|| {
            "no ready node has the required boot files and available CPU, memory and storage".into()
        })));
    }
    let boot = request.boot.as_ref().unwrap();
    let body = Bytes::from(serde_json::to_vec(boot).map_err(internal)?);
    let mut tasks = tokio::task::JoinSet::new();
    for node in nodes.into_iter().filter(|node| {
        node.ready_for_vms()
            && target.is_none_or(|name| name == node.endpoint.name)
            && allowed_nodes
                .as_ref()
                .is_none_or(|allowed| allowed.contains(&node.endpoint.name))
    }) {
        let controller = controller.clone();
        let body = body.clone();
        let instance = node
            .sample
            .as_ref()
            .map(|sample| sample.instance.clone())
            .unwrap_or_default();
        tasks.spawn(async move {
            let name = node.endpoint.name.clone();
            let reply = controller
                .node_request(
                    node.endpoint,
                    Method::POST,
                    "/v1/node/inspect".into(),
                    body,
                    None,
                )
                .await
                .ok()?;
            if !reply.status.is_success() {
                return None;
            }
            Some((
                name,
                instance,
                serde_json::from_slice::<DiskDemand>(&reply.body).ok()?,
            ))
        });
    }
    let mut candidates = Vec::new();
    while let Some(result) = tasks.join_next().await {
        if let Some(candidate) = result.map_err(internal)? {
            candidates.push(candidate);
        }
    }
    let guest = match controller
        .reserve(
            request,
            &candidates,
            request_key,
            requested_target,
            None,
            Some(&original),
            None,
        )
        .await
        .map_err(internal)?
    {
        Reservation::Guest(guest) => guest,
        Reservation::Unavailable => {
            return Err(conflict(
                "no ready node has the required boot files and available CPU, memory and storage",
            ));
        }
        Reservation::KeyConflict => {
            return Err(conflict(
                "request ID is already used by a different VM request",
            ));
        }
        Reservation::InvalidNetwork(message) => return Err(bad(message)),
        Reservation::NetworkUnavailable(message) => return Err(conflict(message)),
        Reservation::DiskInUse(uri) => {
            return Err(conflict(format!("RBD image is already attached: {uri}")));
        }
        Reservation::AccessDenied(error) => return Err(error),
    };
    Ok((StatusCode::ACCEPTED, Json(guest)))
}

async fn proxy_action(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path((vm, action)): Path<(String, String)>,
    method: Method,
    uri: Uri,
    body: Bytes,
) -> Http<Response> {
    auth(&controller, &headers)?;
    if !matches!(
        (&method, action.as_str()),
        (
            &Method::POST,
            "pause" | "resume" | "stop" | "reboot" | "snapshots" | "console" | "input"
        ) | (
            &Method::GET,
            "console" | "screen" | "snapshots" | "agent" | "hotplug" | "processes" | "system-logs"
        )
    ) {
        return Err(missing("unknown VM action"));
    }
    if action == "snapshots" && method == Method::GET {
        let snapshots: Vec<_> = all_snapshots(&controller)
            .await?
            .into_iter()
            .filter(|snapshot| snapshot.vm_id == vm)
            .collect();
        return Ok(Json(snapshots).into_response());
    }
    let (action, log) = if action == "console" && uri.query().is_some() {
        if method != Method::GET {
            return Err(bad("console input requires the default serial port"));
        }
        let Query(query) = Query::<api::ConsoleRead>::try_from_uri(&uri)
            .map_err(|_| bad("invalid console query"))?;
        match query.port {
            0 => (format!("console?offset={}", query.offset), false),
            1 => (format!("console?offset={}&port=1", query.offset), true),
            _ => return Err(bad("invalid serial port")),
        }
    } else {
        (action, false)
    };
    if action == "snapshots" && method == Method::POST {
        #[derive(Default, serde::Deserialize)]
        #[serde(default, deny_unknown_fields)]
        struct Capture {
            #[serde(rename = "type")]
            kind: api::SnapshotKind,
        }
        let capture: Capture = if body.is_empty() {
            Capture::default()
        } else {
            serde_json::from_slice(&body).map_err(|error| bad(error.to_string()))?
        };
        let key = headers
            .get("idempotency-key")
            .map(|value| value.to_str().map_err(|error| bad(error.to_string())))
            .transpose()?;
        let reservation = access::reserve_snapshot(&controller, &vm, capture.kind, key).await?;
        if let Some(reservation) = reservation {
            let body = Bytes::from(
                serde_json::to_vec(&json!({"type":capture.kind,"id":reservation.id}))
                    .map_err(internal)?,
            );
            let response = proxy(&controller, &vm, method, &action, body, log).await?;
            return access::finish_snapshot(&controller, reservation, response).await;
        }
        return proxy(&controller, &vm, method, &action, body, log).await;
    }
    proxy(&controller, &vm, method, &action, body, log).await
}

async fn proxy_snapshot(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path((vm, id)): Path<(String, String)>,
) -> Http<Response> {
    auth(&controller, &headers)?;
    if !api::valid_snapshot_id(&id) {
        return Err(bad("invalid snapshot ID"));
    }
    proxy(
        &controller,
        &vm,
        Method::GET,
        &format!("snapshots/{id}"),
        Bytes::new(),
        false,
    )
    .await
}

async fn proxy_screen_delta(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(vm): Path<String>,
    body: Bytes,
) -> Http<Response> {
    auth(&controller, &headers)?;
    if body.len() > 10 + 2040 * 8 {
        return Err(bad("screen delta request too large"));
    }
    proxy(&controller, &vm, Method::POST, "screen/delta", body, false).await
}

async fn proxy_screen_ws(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(vm): Path<String>,
    ws: WebSocketUpgrade,
) -> Http<Response> {
    proxy_vm_ws(controller, headers, vm, ws, None).await
}

async fn proxy_console_ws(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(vm): Path<String>,
    Query(cursor): Query<api::ConsoleCursor>,
    ws: WebSocketUpgrade,
) -> Http<Response> {
    proxy_vm_ws(controller, headers, vm, ws, Some(cursor)).await
}

async fn proxy_console_size(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(vm): Path<String>,
    method: Method,
    body: Bytes,
) -> Http<Response> {
    auth(&controller, &headers)?;
    proxy(&controller, &vm, method, "console/size", body, false).await
}

async fn proxy_vm_ws(
    controller: Controller,
    headers: HeaderMap,
    vm: String,
    ws: WebSocketUpgrade,
    cursor: Option<api::ConsoleCursor>,
) -> Http<Response> {
    auth(&controller, &headers)?;
    let console = cursor.is_some();
    let log = cursor.as_ref().is_some_and(|cursor| cursor.port == 1);
    let suffix = match &cursor {
        Some(cursor) if cursor.valid() => format!(
            "console/ws?offset={}&stream={}{}",
            cursor.offset,
            cursor.stream,
            if log { "&port=1" } else { "" }
        ),
        Some(_) => return Err(bad("invalid console cursor")),
        None => "screen/ws".into(),
    };
    let (nodes, tracked) = controller.inventory().await.map_err(internal)?;
    let guest = lookup(guests(&nodes, &tracked), &vm)?;
    let node = nodes
        .into_iter()
        .find(|node| Some(&node.endpoint.name) == guest.node.as_ref())
        .ok_or_else(|| unavailable("node unavailable"))?;
    if !node.fresh {
        return Err(unavailable("node unreachable"));
    }
    if log && !serial_log_on_node(&controller, node.endpoint.clone(), &guest.id).await? {
        return Err(missing("serial log port is disabled"));
    }
    let base = node.endpoint.url.trim_end_matches('/');
    let url = if let Some(rest) = base.strip_prefix("http://") {
        format!("ws://{rest}/v1/vms/{}/{suffix}", guest.id)
    } else if let Some(rest) = base.strip_prefix("https://") {
        format!("wss://{rest}/v1/vms/{}/{suffix}", guest.id)
    } else {
        return Err(unavailable("invalid node WebSocket address"));
    };
    let mut request = url.into_client_request().map_err(internal)?;
    request.headers_mut().insert(
        header::AUTHORIZATION,
        format!("Bearer {}", node.endpoint.token)
            .parse()
            .map_err(internal)?,
    );
    let output_limit = if console {
        api::CONSOLE_FRAME_LIMIT
    } else {
        40 << 20
    };
    let input_limit = if console {
        api::CONSOLE_INPUT_LIMIT
    } else {
        40 << 20
    };
    let config = WebSocketConfig::default()
        .max_frame_size(Some(output_limit))
        .max_message_size(Some(output_limit));
    let connected = tokio::time::timeout(
        Duration::from_secs(5),
        connect_async_with_config(request, Some(config), false),
    )
    .await
    .map_err(|_| unavailable("node WebSocket timeout"))?;
    let (node_socket, node_response) = match connected {
        Ok(connected) => connected,
        Err(NodeWsError::Http(response))
            if console && !log && response.status() == StatusCode::NOT_FOUND =>
        {
            let watch_controller = controller.clone();
            let watch_vm = guest.id.clone();
            let context = access::current();
            let group_mode = context.as_ref().is_some_and(|ctx| ctx.enabled);
            let mut response=ws
                .max_frame_size(input_limit)
                .max_message_size(input_limit)
                .on_upgrade(move |socket| async move {tokio::select! { _=legacy_console(socket,controller,node.endpoint,guest)=>{},_=access::watch_vm(watch_controller,watch_vm,context)=>{} }})
                .into_response();
            if group_mode {
                response
                    .headers_mut()
                    .insert("X-Remu-Use-Granted", "true".parse().unwrap());
            }
            return Ok(response);
        }
        Err(_) => return Err(unavailable("node WebSocket unavailable")),
    };
    let watch_vm = guest.id.clone();
    let context = access::current();
    let group_mode = context.as_ref().is_some_and(|ctx| ctx.enabled);
    let mut response = ws
        .max_frame_size(input_limit)
        .max_message_size(input_limit)
        .on_upgrade(move |browser| async move {tokio::select! { _=relay_vm_ws(browser,node_socket,console)=>{},_=access::watch_vm(controller,watch_vm,context)=>{} }})
        .into_response();
    if group_mode {
        response
            .headers_mut()
            .insert("X-Remu-Use-Granted", "true".parse().unwrap());
    }
    if let Some(wheel) = node_response.headers().get(api::SCREEN_WHEEL_HEADER) {
        response
            .headers_mut()
            .insert(api::SCREEN_WHEEL_HEADER, wheel.clone());
    }
    Ok(response)
}

async fn legacy_console(socket: WebSocket, controller: Controller, node: Endpoint, guest: Guest) {
    let Ok(stream) = api::random_id() else { return };
    let path = format!("/v1/vms/{}/console", guest.id);
    let (mut sender, mut receiver) = socket.split();
    let output = async {
        let mut offset = 0;
        let mut initial = true;
        let mut interval = tokio::time::interval(Duration::from_secs(2));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            let Ok(reply) = controller
                .node_request(
                    node.clone(),
                    Method::GET,
                    format!("{path}?offset={offset}"),
                    Bytes::new(),
                    None,
                )
                .await
            else {
                break;
            };
            if !reply.status.is_success() {
                break;
            }
            let Some(next) = reply
                .headers
                .get(api::CONSOLE_OFFSET)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.parse::<u64>().ok())
            else {
                break;
            };
            let Some(mut start) = next.checked_sub(reply.body.len() as u64) else {
                break;
            };
            if next < offset {
                offset = 0;
                initial = true;
                continue;
            }
            for bytes in reply
                .body
                .chunks(api::CONSOLE_FRAME_LIMIT - 40)
                .chain((initial && reply.body.is_empty()).then_some(&[][..]))
            {
                let mut packet = Vec::with_capacity(40 + bytes.len());
                packet.extend_from_slice(stream.as_bytes());
                packet.extend_from_slice(&start.to_be_bytes());
                packet.extend_from_slice(bytes);
                if sender.send(WsMessage::Binary(packet.into())).await.is_err() {
                    return;
                }
                start += bytes.len() as u64;
            }
            if guest.state.finished() {
                let _ = sender
                    .send(WsMessage::Close(Some(CloseFrame {
                        code: 1000,
                        reason: "VM stopped".into(),
                    })))
                    .await;
                return;
            }
            offset = next;
            initial = false;
        }
    };
    let input = async {
        while let Some(Ok(message)) = receiver.next().await {
            let bytes = match message {
                WsMessage::Binary(bytes) if !bytes.is_empty() => bytes,
                WsMessage::Ping(_) | WsMessage::Pong(_) => continue,
                _ => break,
            };
            let Ok(reply) = controller
                .node_request(node.clone(), Method::POST, path.clone(), bytes, None)
                .await
            else {
                break;
            };
            if !reply.status.is_success() {
                break;
            }
        }
    };
    tokio::select! { _ = output => {}, _ = input => {} }
}

async fn relay_vm_ws(
    browser: WebSocket,
    node: tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    console: bool,
) {
    let (mut browser_tx, mut browser_rx) = browser.split();
    let (mut node_tx, mut node_rx) = node.split();
    let output = async {
        while let Some(Ok(message)) = node_rx.next().await {
            match message {
                NodeMessage::Binary(bytes) => {
                    if browser_tx.send(WsMessage::Binary(bytes)).await.is_err() {
                        break;
                    }
                }
                NodeMessage::Close(frame) => {
                    let frame = frame.map(|frame| CloseFrame {
                        code: frame.code.into(),
                        reason: frame.reason.as_str().into(),
                    });
                    let _ = browser_tx.send(WsMessage::Close(frame)).await;
                    break;
                }
                _ => {}
            }
        }
    };
    let input = async {
        while let Some(Ok(message)) = browser_rx.next().await {
            let message = match message {
                WsMessage::Binary(bytes) if console && bytes.len() <= api::CONSOLE_INPUT_LIMIT => {
                    NodeMessage::Binary(bytes)
                }
                WsMessage::Text(text) if !console && text.len() <= 256 => {
                    NodeMessage::Text(text.as_str().into())
                }
                WsMessage::Ping(_) | WsMessage::Pong(_) => continue,
                _ => break,
            };
            if node_tx.send(message).await.is_err() {
                break;
            }
        }
    };
    tokio::select! { _ = output => {}, _ = input => {} }
}

async fn proxy(
    controller: &Controller,
    vm: &str,
    method: Method,
    path: &str,
    body: Bytes,
    log: bool,
) -> Http<Response> {
    let (nodes, tracked) = controller.inventory().await.map_err(internal)?;
    let guest = lookup(guests(&nodes, &tracked), vm)?;
    let node = nodes
        .into_iter()
        .find(|node| Some(&node.endpoint.name) == guest.node.as_ref())
        .ok_or_else(|| unavailable("node unavailable"))?;
    if !node.fresh {
        return Err(unavailable("node unreachable"));
    }
    if log && !serial_log_on_node(controller, node.endpoint.clone(), &guest.id).await? {
        return Err(missing("serial log port is disabled"));
    }
    if method == Method::POST
        && path == "stop"
        && let Some(vm) = tracked.iter().find(|vm| vm.guest.id == guest.id)
    {
        if guest.state.finished() {
            return Ok(Json(guest).into_response());
        }
        if !vm.observed {
            return Err(conflict("VM start has not yet been confirmed"));
        }
        let mut slot = controller.db().await.map_err(internal)?;
        let tx = slot
            .as_mut()
            .unwrap()
            .transaction()
            .await
            .map_err(internal)?;
        controller.lock(&tx).await.map_err(internal)?;
        access::require_vm_stop(&tx, &controller.0.name, &guest.id).await?;
        tx.execute(
            "UPDATE remu_cluster_vm SET desired='stopped',next_attempt=clock_timestamp()
             WHERE cluster=$1 AND id=$2 AND desired<>'stopped'",
            &[&controller.0.name, &guest.id],
        )
        .await
        .map_err(internal)?;
        tx.commit().await.map_err(internal)?;
        controller.0.dispatch_wake.notify_one();
        return Ok((StatusCode::ACCEPTED, Json(guest)).into_response());
    }
    if method == Method::POST && matches!(path, "pause" | "resume" | "reboot") {
        let mut slot = controller.db().await.map_err(internal)?;
        let tx = slot
            .as_mut()
            .unwrap()
            .transaction()
            .await
            .map_err(internal)?;
        controller.lock(&tx).await.map_err(internal)?;
        access::require_vm_control(&tx, &controller.0.name, &guest.id).await?;
        tx.commit().await.map_err(internal)?;
    }
    let reply = controller
        .node_request(
            node.endpoint,
            method,
            format!("/v1/vms/{}/{path}", guest.id),
            body,
            None,
        )
        .await
        .map_err(|_| unavailable("node request failed"))?;
    let mut response = (reply.status, reply.body).into_response();
    for key in [
        header::CONTENT_TYPE.as_str(),
        header::LOCATION.as_str(),
        api::CONSOLE_OFFSET,
    ] {
        if let Some(value) = reply.headers.get(key) {
            response.headers_mut().insert(key, value.clone());
        }
    }
    Ok(response)
}
