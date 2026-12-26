use super::*;
use axum::body::{Body, Bytes};
use futures_util::{StreamExt, TryStreamExt, stream};
use std::io::{self, Read};
use tokio::sync::mpsc;
use tokio_util::io::{StreamReader, SyncIoBridge};

fn query(uri: &Uri) -> String {
    uri.query()
        .map(|query| format!("?{query}"))
        .unwrap_or_default()
}
pub(super) async fn status(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(vm): Path<String>,
) -> Http<Response> {
    auth(&controller, &headers)?;
    proxy(
        &controller,
        &vm,
        Method::GET,
        "transfer",
        Bytes::new(),
        false,
    )
    .await
}
pub(super) async fn attach(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(vm): Path<String>,
    body: Bytes,
) -> Http<Response> {
    auth(&controller, &headers)?;
    proxy(&controller, &vm, Method::PUT, "transfer", body, false).await
}
pub(super) async fn list(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(vm): Path<String>,
    uri: Uri,
) -> Http<Response> {
    auth(&controller, &headers)?;
    proxy(
        &controller,
        &vm,
        Method::GET,
        &format!("transfer/files{}", query(&uri)),
        Bytes::new(),
        false,
    )
    .await
}
pub(super) async fn mkdir(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(vm): Path<String>,
    body: Bytes,
) -> Http<Response> {
    auth(&controller, &headers)?;
    proxy(
        &controller,
        &vm,
        Method::POST,
        "transfer/files",
        body,
        false,
    )
    .await
}
async fn endpoint(
    controller: &Controller,
    vm: &str,
    uri: &Uri,
) -> Http<(Endpoint, String, String)> {
    let (nodes, tracked) = controller.inventory().await.map_err(internal)?;
    let guest = lookup(guests(&nodes, &tracked), vm)?;
    let node = nodes
        .into_iter()
        .find(|n| Some(&n.endpoint.name) == guest.node.as_ref() && n.fresh)
        .ok_or_else(|| unavailable("VM node unreachable"))?
        .endpoint;
    let url = format!(
        "{}/v1/vms/{}/transfer/file{}",
        node.url,
        guest.id,
        query(uri)
    );
    Ok((node, url, guest.id))
}
pub(super) async fn upload(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(vm): Path<String>,
    uri: Uri,
    body: Body,
) -> Http<Response> {
    auth(&controller, &headers)?;
    let (node, url, id) = endpoint(&controller, &vm, &uri).await?;
    let revoked = access::watch_vm(controller.clone(), id, access::current());
    upload_to(&controller, node, url, headers, body, revoked).await
}

pub(super) async fn upload_to(
    controller: &Controller,
    node: Endpoint,
    url: String,
    headers: HeaderMap,
    body: Body,
    revoked: impl Future<Output = ()> + Send + 'static,
) -> Http<Response> {
    let agent = controller.0.artifact_agent.clone();
    // Close the streaming request on permission revocation, like console streams.
    let length = headers
        .get("x-remu-upload-length")
        .or_else(|| headers.get(header::CONTENT_LENGTH))
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|n| *n <= crate::disk::MAX_DISK)
        .ok_or_else(|| bad("valid file content length required"))?;
    let stream = body
        .into_data_stream()
        .map_err(io::Error::other)
        .take_until(Box::pin(revoked));
    let mut reader = SyncIoBridge::new(StreamReader::new(stream));
    let reply = tokio::task::spawn_blocking(move || {
        let mut request = agent
            .put(url)
            .header(header::AUTHORIZATION, format!("Bearer {}", node.token))
            .header(header::CONTENT_TYPE, "application/octet-stream")
            .header("X-Remu-Upload-Length", length.to_string());
        if let Some(tag) = headers.get(header::IF_MATCH) {
            request = request.header(header::IF_MATCH, tag);
        }
        request
            .config()
            .timeout_global(Some(Duration::from_secs(4 * 3600)))
            .build()
            .send(ureq::SendBody::from_reader(&mut reader))
    })
    .await
    .map_err(internal)?
    .map_err(|_| unavailable("node file upload failed"))?;
    response_bytes(reply).await
}
pub(super) async fn download(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(vm): Path<String>,
    uri: Uri,
) -> Http<Response> {
    auth(&controller, &headers)?;
    let (node, url, id) = endpoint(&controller, &vm, &uri).await?;
    let revoked = access::watch_vm(controller.clone(), id, access::current());
    download_from(&controller, node, url, revoked).await
}

pub(super) async fn download_from(
    controller: &Controller,
    node: Endpoint,
    url: String,
    revoked: impl Future<Output = ()> + Send + 'static,
) -> Http<Response> {
    let agent = controller.0.artifact_agent.clone();
    let reply = tokio::task::spawn_blocking(move || {
        agent
            .get(url)
            .header(header::AUTHORIZATION, format!("Bearer {}", node.token))
            .config()
            .timeout_global(Some(Duration::from_secs(4 * 3600)))
            .build()
            .call()
    })
    .await
    .map_err(internal)?
    .map_err(|_| unavailable("node file download failed"))?;
    if !reply.status().is_success() {
        return response_bytes(reply).await;
    }
    let (head, body) = reply.into_parts();
    let (tx, rx) = mpsc::channel(2);
    tokio::task::spawn_blocking(move || {
        let mut reader = body.into_reader();
        let mut buffer = vec![0; 256 << 10];
        loop {
            match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(n) => {
                    if tx
                        .blocking_send(Ok(Bytes::copy_from_slice(&buffer[..n])))
                        .is_err()
                    {
                        break;
                    }
                }
                Err(e) => {
                    let _ = tx.blocking_send(Err(e));
                    break;
                }
            }
        }
    });
    let stream = stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|chunk| (chunk, rx))
    })
    .take_until(revoked);
    let mut response = (head.status, Body::from_stream(stream)).into_response();
    for key in [
        header::CONTENT_TYPE,
        header::CONTENT_LENGTH,
        header::CONTENT_DISPOSITION,
        header::ETAG,
        header::CACHE_CONTROL,
    ] {
        if let Some(value) = head.headers.get(&key) {
            response.headers_mut().insert(key, value.clone());
        }
    }
    Ok(response)
}

async fn response_bytes(mut reply: axum::http::Response<ureq::Body>) -> Http<Response> {
    tokio::task::spawn_blocking(move || {
        let body = reply
            .body_mut()
            .with_config()
            .limit(64 << 10)
            .read_to_vec()
            .map_err(|_| unavailable("node file transfer response failed"))?;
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
