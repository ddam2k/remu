use super::{App, Http, autoscale, bad, conflict, internal, missing};
use crate::api::{
    self, AutoscaleConfig, ROUTERS_PATH, RouterConfig, RouterServiceConfig, RouterServiceStatus,
};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    routing::get,
};
use std::{
    net::SocketAddr,
    sync::{Arc, atomic::Ordering},
};
use tokio::sync::mpsc;

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route(ROUTERS_PATH, get(list).post(create))
        .route(
            &format!("{ROUTERS_PATH}/{{name}}"),
            get(status).put(update).delete(remove),
        )
        .route(
            "/v1/routers/{name}/services",
            get(list_services).post(create_service),
        )
        .route(
            "/v1/routers/{name}/services/{service}",
            get(service_status).delete(delete_service),
        )
}

async fn list(State(app): State<App>, headers: HeaderMap) -> Http<Json<Vec<RouterConfig>>> {
    app.auth(&headers)?;
    Ok(Json(app.0.lans.list_routers()))
}

async fn status(
    State(app): State<App>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Http<Json<RouterConfig>> {
    app.auth(&headers)?;
    app.0
        .lans
        .router(&name)
        .map(Json)
        .ok_or_else(|| missing("router not found"))
}

async fn create(
    State(app): State<App>,
    headers: HeaderMap,
    body: Bytes,
) -> Http<(StatusCode, Json<RouterConfig>)> {
    app.auth(&headers)?;
    let config = serde_json::from_slice(&body).map_err(bad)?;
    let config = app
        .0
        .lans
        .configure_router(config, false)
        .map_err(bad)?
        .ok_or_else(|| conflict("router already exists"))?;
    Ok((StatusCode::CREATED, Json(config)))
}

async fn update(
    State(app): State<App>,
    headers: HeaderMap,
    Path(name): Path<String>,
    body: Bytes,
) -> Http<Json<RouterConfig>> {
    app.auth(&headers)?;
    let config: RouterConfig = serde_json::from_slice(&body).map_err(bad)?;
    if config.name != name {
        return Err(bad("router name must match the request path"));
    }
    app.0
        .lans
        .configure_router(config, true)
        .map_err(bad)?
        .map(Json)
        .ok_or_else(|| missing("router not found"))
}

async fn remove(
    State(app): State<App>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Http<StatusCode> {
    app.auth(&headers)?;
    if !app.0.lans.remove_router(&name).map_err(bad)? {
        return Err(missing("router not found"));
    }
    Ok(StatusCode::NO_CONTENT)
}

pub(super) struct ManagedService {
    config: RouterServiceConfig,
    group: Arc<autoscale::Group>,
}

impl ManagedService {
    fn view(&self) -> RouterServiceStatus {
        let status = self.group.view();
        RouterServiceStatus {
            config: self.config.clone(),
            connections_last_second: status.connections_last_second,
            connections_total: status.connections_total,
            queued: status.queued,
            active: status.active,
            instances: status.instances,
            error: status.error,
        }
    }
}

async fn list_services(
    State(app): State<App>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Http<Json<Vec<RouterServiceStatus>>> {
    app.auth(&headers)?;
    app.0
        .lans
        .router(&name)
        .ok_or_else(|| missing("router not found"))?;
    let mut services: Vec<_> = app
        .0
        .router_services
        .lock()
        .unwrap()
        .iter()
        .filter(|((router, _), _)| router == &name)
        .map(|(_, service)| service.view())
        .collect();
    services.sort_by(|a, b| a.config.name.cmp(&b.config.name));
    Ok(Json(services))
}

async fn service_status(
    State(app): State<App>,
    headers: HeaderMap,
    Path(key): Path<(String, String)>,
) -> Http<Json<RouterServiceStatus>> {
    app.auth(&headers)?;
    app.0
        .router_services
        .lock()
        .unwrap()
        .get(&key)
        .map(|service| Json(service.view()))
        .ok_or_else(|| missing("router service not found"))
}

async fn create_service(
    State(app): State<App>,
    headers: HeaderMap,
    Path(name): Path<String>,
    body: Bytes,
) -> Http<(StatusCode, Json<RouterServiceStatus>)> {
    app.auth(&headers)?;
    if app.0.network_only {
        return Err(conflict("VM hosting is disabled on this networkonly node"));
    }
    let config: RouterServiceConfig = serde_json::from_slice(&body).map_err(bad)?;
    if !(1..=128).contains(&config.max_pending)
        || !(1..=120).contains(&config.request_timeout_secs)
        || config.idle_timeout_secs == 0
    {
        return Err(bad(
            "require max_pending 1–128, request_timeout_secs 1–120 and positive idle_timeout_secs",
        ));
    }
    let inner = app.0.clone();
    let snapshot = config.snapshot_id.clone();
    let manifest = tokio::task::spawn_blocking(move || inner.store.manifest(&snapshot))
        .await
        .map_err(internal)?
        .map_err(bad)?;
    let backend = match (manifest.network.as_str(), manifest.lan_leases()) {
        ("lan", [lease]) if lease.nat => None,
        ("lan", [lease]) => Some(lease),
        _ => {
            return Err(bad("router services require a single-LAN snapshot"));
        }
    };
    if manifest.boot.no_network {
        return Err(bad("router service snapshot requires networking"));
    }
    let id = api::random_id().map_err(internal)?;
    let mut services = app.0.router_services.lock().unwrap();
    if app.0.shutdown.load(Ordering::Acquire) {
        return Err(conflict("server is shutting down"));
    }
    let key = (name, config.name.clone());
    if services.contains_key(&key) {
        return Err(conflict("router service already exists"));
    }
    let listener = app
        .0
        .lans
        .register_service(&key.0, &config, backend, &id)
        .map_err(bad)?;
    let (accept, clients) = mpsc::channel(config.max_pending);
    let group = autoscale::start_lan_service(
        app.clone(),
        AutoscaleConfig {
            name: config.name.clone(),
            listen: SocketAddr::from((config.address, config.port)),
            guest_port: config.guest_port,
            max: 1,
            idle_timeout_secs: config.idle_timeout_secs,
            request_timeout_secs: config.request_timeout_secs,
            max_pending: config.max_pending,
            snapshot_id: config.snapshot_id.clone(),
            ..AutoscaleConfig::default()
        },
        id,
        clients,
    );
    tokio::spawn(listener.run(accept));
    let service = Arc::new(ManagedService { config, group });
    let status = service.view();
    services.insert(key, service);
    Ok((StatusCode::CREATED, Json(status)))
}

async fn delete_service(
    State(app): State<App>,
    headers: HeaderMap,
    Path(key): Path<(String, String)>,
) -> Http<StatusCode> {
    app.auth(&headers)?;
    let service = {
        let services = app.0.router_services.lock().unwrap();
        let service = services
            .get(&key)
            .cloned()
            .ok_or_else(|| missing("router service not found"))?;
        app.0.lans.unregister_service(&key.0, &key.1);
        service
    };
    service.group.stop().await;
    let mut services = app.0.router_services.lock().unwrap();
    if services
        .get(&key)
        .is_some_and(|current| Arc::ptr_eq(current, &service))
    {
        services.remove(&key);
    }
    Ok(StatusCode::NO_CONTENT)
}
