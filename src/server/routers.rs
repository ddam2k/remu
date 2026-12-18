use super::{App, Http, bad, conflict, missing};
use crate::api::{ROUTERS_PATH, RouterConfig};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    routing::get,
};
pub(super) fn routes() -> Router<App> {
    Router::new()
        .route(ROUTERS_PATH, get(list).post(create))
        .route(
            &format!("{ROUTERS_PATH}/{{name}}"),
            get(status).put(update).delete(remove),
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
