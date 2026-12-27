use super::*;
use axum::{body::Body, extract::Request};

pub(super) fn is_route(parts: &[&str]) -> bool {
    matches!(
        parts,
        ["storage", "raw", _, _, "volumes" | "files" | "file"]
            | ["storage", "rbd", _, "volumes" | "files" | "file"]
    )
}

pub(super) async fn raw(
    State(controller): State<Controller>,
    Path((node, name)): Path<(String, String)>,
    request: Request,
) -> Http<Response> {
    let (head, body) = request.into_parts();
    auth(&controller, &head.headers)?;
    if !valid_name(&name) || !valid_name(&node) {
        return Err(bad("invalid managed RAW image"));
    }
    crate::volume_files::Operation::parse(&head.method, &head.uri, &head.headers)
        .map_err(|e| bad(e.to_string()))?;
    let key = format!("{node}/{name}");
    let volume = format!("raw:{key}");
    let guard = hotplug::lock_volume(&controller, &volume).await?;
    if hotplug::reserved(&controller, &volume).await? {
        return Err(conflict("RAW image is reserved for hotplug"));
    }
    if head.method != Method::GET {
        let slot = controller.read_db().await.map_err(internal)?;
        if slot.client().query_opt(
            "SELECT 1 FROM remu_cluster_image_version WHERE cluster=$1 AND node=$2 AND raw_key=$3
             AND state IN ('verifying','ready','deleting')",
            &[&controller.0.name,&node,&name],
        ).await.map_err(internal)?.is_some() {
            return Err(conflict("prepared image versions are immutable"));
        }
    }
    let target = raw_node(&controller, &node).await?;
    let resource = head.uri.path().rsplit('/').next().unwrap();
    let mut path = format!("/v1/node/storage/raw/{name}/{resource}");
    if let Some(query) = head.uri.query() {
        path.push('?');
        path.push_str(query);
    }
    if resource == "file" && head.method != Method::DELETE {
        let url = format!("{}{path}", target.url);
        let revoked = access::watch_export(controller.clone(), key, access::current());
        if head.method == Method::PUT {
            return transfer::upload_to(&controller, target, url, head.headers, body, revoked)
                .await;
        }
        return transfer::download_from(&controller, target, url, async move {
            let _guard = guard;
            revoked.await;
        })
        .await;
    }
    let reply = controller
        .node_request(target, head.method, path, Bytes::new(), None)
        .await
        .map_err(internal)?;
    let mut response = storage_response(reply);
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    Ok(response)
}

pub(super) async fn rbd(
    State(controller): State<Controller>,
    Path(name): Path<String>,
    request: Request,
) -> Http<Response> {
    let (head, body) = request.into_parts();
    auth(&controller, &head.headers)?;
    let action = crate::volume_files::Operation::parse(&head.method, &head.uri, &head.headers)
        .map_err(|e| bad(e.to_string()))?;
    let uri = managed_rbd_name(&name)?;
    let guard = hotplug::lock_volume(&controller, &uri).await?;
    if rbd_in_use(&controller, &uri).await? || hotplug::reserved(&controller, &uri).await? {
        return Err(conflict("RBD image is assigned to an active VM"));
    }
    let disk = tokio::task::spawn_blocking(move || crate::disk::Disk::open_rbd(&uri))
        .await
        .map_err(internal)?
        .map_err(|e| conflict(e.to_string()))?;
    let watch = || access::watch_rbd(controller.clone(), name.clone(), access::current());
    let body = Body::from_stream(body.into_data_stream().take_until(watch()));
    let response = action.serve(disk, guard, body).await;
    if head.method == Method::GET && head.uri.path().ends_with("/file") {
        return Ok(
            response.map(|body| Body::from_stream(body.into_data_stream().take_until(watch())))
        );
    }
    Ok(response)
}
