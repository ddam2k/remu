use super::{App, Http, conflict, internal, missing};
use crate::api::{self, Snapshot, SnapshotState};
use axum::{
    Json, Router,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    routing::get,
};
use std::collections::HashMap;

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/v1/node/snapshots", get(list))
        .route("/v1/node/snapshots/{id}", axum::routing::delete(remove))
        .route(
            "/v1/node/snapshots/{id}/restore-info",
            axum::routing::post(restore_info),
        )
}

#[derive(serde::Deserialize)]
struct RestoreInfo {
    vm_id: String,
    request: api::Request,
}

async fn restore_info(
    State(app): State<App>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(info): Json<RestoreInfo>,
) -> Http<Json<serde_json::Value>> {
    app.auth(&headers)?;
    tokio::task::spawn_blocking(move || {
        let store = &app.0.store;
        let _management = store.management.lock().unwrap();
        let manifest = store
            .restore_manifest(&id, &info.vm_id, &info.request)
            .map_err(|error| conflict(&format!("{error:#}")))?;
        let disk_bytes = store
            .template_disk_size(&id, &manifest)
            .map_err(|error| conflict(&format!("{error:#}")))?;
        Ok(Json(
            serde_json::json!({"leases":manifest.lan_leases(), "disk_bytes":disk_bytes}),
        ))
    })
    .await
    .map_err(internal)?
}

async fn list(State(app): State<App>, headers: HeaderMap) -> Http<Json<Vec<Snapshot>>> {
    app.auth(&headers)?;
    let snapshots = tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<Snapshot>> {
        let mut all: HashMap<String, Snapshot> = app
            .0
            .store
            .list_saved()?
            .into_iter()
            .map(|item| (item.id.clone(), item))
            .collect();
        for entry in app.0.guests.lock().unwrap().values() {
            for job in entry.state.lock().unwrap().snapshots.values() {
                all.insert(job.id.clone(), job.clone());
            }
        }
        let mut all: Vec<_> = all.into_values().collect();
        all.sort_by(|a, b| {
            b.created_at_unix_ms
                .cmp(&a.created_at_unix_ms)
                .then_with(|| b.id.cmp(&a.id))
        });
        Ok(all)
    })
    .await
    .map_err(internal)?
    .map_err(internal)?;
    Ok(Json(snapshots))
}

async fn remove(
    State(app): State<App>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Http<StatusCode> {
    app.auth(&headers)?;
    if !api::valid_snapshot_id(&id) {
        return Err(super::bad("invalid snapshot ID"));
    }
    tokio::task::spawn_blocking(move || {
        let store = &app.0.store;
        let _management = store.management.lock().unwrap();
        let saved = store.list_saved().map_err(internal)?;
        if saved.iter().any(|item| item.parent == id) {
            return Err(conflict("snapshot has dependent incremental snapshots"));
        }
        if store.image_in_use(&id) {
            return Err(conflict("snapshot image is in use"));
        }
        let guests = app.0.guests.lock().unwrap();
        for entry in guests.values() {
            let state = entry.state.lock().unwrap();
            if state.pending.as_deref() == Some(&id)
                || (!state.info.state.finished() && state.info.snapshot_base == id)
                || state
                    .snapshots
                    .values()
                    .any(|job| job.state == SnapshotState::Saving && job.parent == id)
            {
                return Err(conflict("snapshot is in use by a VM or capture"));
            }
        }
        let staged = store.delete_staged(&id).map_err(internal)?;
        if saved.iter().any(|item| item.id == id) {
            store.delete_saved(&id).map_err(internal)?;
        } else if !staged
            && !guests.values().any(|entry| {
                entry
                    .state
                    .lock()
                    .unwrap()
                    .snapshots
                    .get(&id)
                    .is_some_and(|job| job.state == SnapshotState::Failed)
            })
        {
            return Err(missing("snapshot not found"));
        }
        for entry in guests.values() {
            entry.state.lock().unwrap().snapshots.remove(&id);
        }
        Ok(StatusCode::NO_CONTENT)
    })
    .await
    .map_err(internal)?
}
