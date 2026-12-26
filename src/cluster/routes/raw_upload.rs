use super::*;
use axum::body::Body;

pub(super) fn length(headers: &HeaderMap, kind: &str) -> Http<u64> {
    let limit = match kind {
        "disk" => crate::disk::MAX_DISK,
        "kernel" | "initrd" => 512 << 20,
        _ => return Err(bad("invalid RAW upload type")),
    };
    let bytes = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok()?.parse::<u64>().ok())
        .filter(|size| *size > 0 && *size <= limit)
        .ok_or_else(|| bad("invalid RAW upload size"))?;
    if kind == "disk" && bytes % 512 != 0 {
        return Err(bad("RAW disk size must be a multiple of 512 bytes"));
    }
    Ok(bytes)
}

pub(super) async fn upload(
    State(controller): State<Controller>,
    Path((node, name, kind)): Path<(String, String, String)>,
    headers: HeaderMap,
    body: Body,
) -> Http<Response> {
    auth(&controller, &headers)?;
    if !valid_name(&name) || !valid_name(&node) {
        return Err(bad("invalid RAW name or node"));
    }
    let bytes = length(&headers, &kind)?;
    if kind == "disk" {
        return disk(&controller, &node, &name, headers, body).await;
    }
    access::raw_boot::upload(&controller, &node, &name, &kind, bytes, headers, body).await
}

pub(super) async fn disk(
    controller: &Controller,
    node: &str,
    name: &str,
    headers: HeaderMap,
    body: Body,
) -> Http<Response> {
    length(&headers, "disk")?;
    let _guard = hotplug::lock_volume(controller, &format!("raw:{node}/{name}")).await?;
    let target = raw_node(controller, node).await?;
    send(controller, target, name, "disk", headers, body).await
}

pub(super) async fn send(
    controller: &Controller,
    target: Endpoint,
    name: &str,
    kind: &str,
    mut headers: HeaderMap,
    body: Body,
) -> Http<Response> {
    let url = format!("{}/v1/node/storage/raw/{name}/upload/{kind}", target.url);
    // The gateway's Content-Length is authoritative for quota and framing.
    headers.remove("x-remu-upload-length");
    headers.remove(header::IF_MATCH);
    transfer::upload_to(
        controller,
        target,
        url,
        headers,
        body,
        std::future::pending(),
    )
    .await
}
