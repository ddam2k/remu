use super::{
    Controller, Endpoint, Error, Http, auth, bad, internal, raw_node, unavailable, valid_name,
};
use axum::{
    Json,
    body::{Body, Bytes},
    extract::{Path, State},
    http::{HeaderMap, Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use futures_util::{StreamExt, TryStreamExt, stream};
use std::{
    io::{self, Read},
    time::Duration,
};
use tokio::sync::mpsc;
use tokio_util::io::{StreamReader, SyncIoBridge};

const TRANSFER_TIMEOUT: Duration = Duration::from_secs(4 * 60 * 60);

pub(super) async fn capabilities(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(node): Path<String>,
) -> Http<Json<serde_json::Value>> {
    auth(&controller, &headers)?;
    let node = raw_node(&controller, &node).await?;
    let supported = supports_qcow2(&controller, &node).await?;
    Ok(Json(serde_json::json!({ "supported": supported })))
}

async fn supports_qcow2(controller: &Controller, node: &Endpoint) -> Http<bool> {
    // Axum advertises the route's methods without opening an image. A worker
    // from before QCOW2 support instead returns 404 for the same request.
    let reply = controller
        .node_request(
            node.clone(),
            Method::OPTIONS,
            "/v1/node/storage/raw/qcow2-probe/qcow2".into(),
            Bytes::new(),
            None,
        )
        .await
        .map_err(|_| unavailable("node QCOW2 capabilities unavailable"))?;
    match reply.status {
        StatusCode::NOT_FOUND => Ok(false),
        StatusCode::METHOD_NOT_ALLOWED => {
            Ok(reply.headers.get_all(header::ALLOW).iter().any(|value| {
                value
                    .to_str()
                    .is_ok_and(|methods| methods.split(',').any(|method| method.trim() == "POST"))
            }))
        }
        _ => Err(unavailable("node QCOW2 capabilities unavailable")),
    }
}

async fn check_qcow2(controller: &Controller, node: &Endpoint) -> Http<()> {
    if supports_qcow2(controller, node).await? {
        Ok(())
    } else {
        Err(Error(
            StatusCode::NOT_IMPLEMENTED,
            "selected RAW storage node does not support QCOW2 transfers".into(),
            None,
        ))
    }
}

fn node_url(node: &Endpoint, name: &str) -> Http<String> {
    if !valid_name(name) {
        return Err(bad("invalid RAW image name"));
    }
    Ok(format!("{}/v1/node/storage/raw/{name}/qcow2", node.url))
}

pub(super) async fn import(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path((node, name)): Path<(String, String)>,
    body: Body,
) -> Http<Response> {
    auth(&controller, &headers)?;
    let _volume = super::hotplug::lock_volume(&controller, &format!("raw:{node}/{name}")).await?;
    let node = raw_node(&controller, &node).await?;
    let url = node_url(&node, &name)?;
    check_qcow2(&controller, &node).await?;
    let agent = controller.0.artifact_agent.clone();
    let digest = headers
        .get("x-remu-content-sha256")
        .map(|value| {
            value
                .to_str()
                .map(str::to_owned)
                .map_err(|_| bad("invalid upload digest"))
        })
        .transpose()?;
    let stream = body.into_data_stream().map_err(io::Error::other);
    let mut upload = SyncIoBridge::new(StreamReader::new(stream));
    let reply = tokio::task::spawn_blocking(move || {
        let mut request = agent
            .post(url)
            .header(header::AUTHORIZATION, format!("Bearer {}", node.token))
            .header(header::CONTENT_TYPE, "application/octet-stream");
        if let Some(digest) = digest {
            request = request.header("X-Remu-Content-SHA256", digest);
        }
        request
            .config()
            .timeout_connect(Some(Duration::from_secs(3)))
            .timeout_global(Some(TRANSFER_TIMEOUT))
            .build()
            .send(ureq::SendBody::from_reader(&mut upload))
    })
    .await
    .map_err(internal)?
    .map_err(|_| unavailable("node QCOW2 upload failed"))?;
    read_result(reply).await
}

pub(super) async fn export(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path((node, name)): Path<(String, String)>,
) -> Http<Response> {
    auth(&controller, &headers)?;
    let key = format!("{node}/{name}");
    let node = raw_node(&controller, &node).await?;
    let url = node_url(&node, &name)?;
    check_qcow2(&controller, &node).await?;
    let agent = controller.0.artifact_agent.clone();
    let reply = tokio::task::spawn_blocking(move || {
        agent
            .get(url)
            .header(header::AUTHORIZATION, format!("Bearer {}", node.token))
            .config()
            .timeout_connect(Some(Duration::from_secs(3)))
            .timeout_global(Some(TRANSFER_TIMEOUT))
            .build()
            .call()
    })
    .await
    .map_err(internal)?
    .map_err(|_| unavailable("node QCOW2 download failed"))?;
    if !reply.status().is_success() {
        return read_result(reply).await;
    }

    let (head, body) = reply.into_parts();
    let (sender, receiver) = mpsc::channel(2);
    tokio::task::spawn_blocking(move || {
        let mut reader = body.into_reader();
        let mut buffer = vec![0; 256 << 10];
        loop {
            match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(size) => {
                    if sender
                        .blocking_send(Ok(Bytes::copy_from_slice(&buffer[..size])))
                        .is_err()
                    {
                        break;
                    }
                }
                Err(error) => {
                    let _ = sender.blocking_send(Err(error));
                    break;
                }
            }
        }
    });
    let stream = stream::unfold(receiver, |mut receiver| async move {
        receiver.recv().await.map(|chunk| (chunk, receiver))
    });
    let stream = stream.take_until(super::access::watch_export(
        controller,
        key,
        super::access::current(),
    ));
    let mut response = (head.status, Body::from_stream(stream)).into_response();
    for key in [
        header::CONTENT_TYPE,
        header::CONTENT_LENGTH,
        header::CONTENT_DISPOSITION,
        header::CACHE_CONTROL,
    ] {
        if let Some(value) = head.headers.get(&key) {
            response.headers_mut().insert(key, value.clone());
        }
    }
    Ok(response)
}

async fn read_result(mut reply: axum::http::Response<ureq::Body>) -> Http<Response> {
    tokio::task::spawn_blocking(move || {
        let body = reply
            .body_mut()
            .with_config()
            .limit(64 << 10)
            .read_to_vec()
            .map_err(|_| unavailable("node QCOW2 response failed"))?;
        let mut response = (reply.status(), body).into_response();
        if let Some(value) = reply.headers().get(header::CONTENT_TYPE) {
            response
                .headers_mut()
                .insert(header::CONTENT_TYPE, value.clone());
        }
        Ok(response)
    })
    .await
    .map_err(internal)?
}
