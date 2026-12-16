use super::{App, Http, bad, conflict, internal};
use crate::{
    api::State as VmState,
    cluster::{INSTANCE_HEADER, valid_vm_id},
    ingress::{TUNNEL, upgraded},
    net::{Delivery, ProxyStream, Receipt, RoutedTcp},
};
use axum::{
    body::Body,
    extract::{Path, State},
    http::{Request, StatusCode, Version, header},
    response::Response,
};
use hyper_util::rt::TokioIo;
use std::{os::unix::net::UnixStream, time::Duration};

struct Pending(Receipt);

impl Drop for Pending {
    fn drop(&mut self) {
        self.0.cancel_pending();
    }
}

pub(super) async fn tunnel(
    State(app): State<App>,
    Path((id, port)): Path<(String, u16)>,
    mut request: Request<Body>,
) -> Http<Response> {
    app.auth(request.headers())?;
    if !valid_vm_id(&id)
        || port == 0
        || request.version() != Version::HTTP_11
        || !upgraded(request.headers(), TUNNEL)
    {
        return Err(bad("invalid node TCP tunnel"));
    }
    if request.headers().get(INSTANCE_HEADER).map(|v| v.as_bytes())
        != Some(app.0.instance.as_bytes())
    {
        return Err(conflict("node instance changed"));
    }
    let entry = app.guest(request.headers(), &id)?;
    let (guest, stream) = UnixStream::pair().map_err(internal)?;
    guest.set_nonblocking(true).map_err(internal)?;
    stream.set_nonblocking(true).map_err(internal)?;
    let mut stream = tokio::net::UnixStream::from_std(stream).map_err(internal)?;
    let (route, receipt) = RoutedTcp::new(ProxyStream::Local(guest), port);
    let pending = Pending(receipt);
    {
        let mut state = entry.state.lock().unwrap();
        if state.info.state != VmState::Running || state.info.lan.is_none() {
            return Err(conflict("VM is not running with a LAN interface"));
        }
        if state.routed.len() >= 128 {
            return Err(conflict("VM TCP connection queue is full"));
        }
        state.routed.push_back(route);
    }
    entry.notify();
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match pending.0.state() {
                Delivery::Connected | Delivery::Closed => return Ok(()),
                Delivery::Retry | Delivery::Cancelled => {
                    return Err(conflict("guest TCP service is unavailable"));
                }
                Delivery::Connecting => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        }
    })
    .await
    .map_err(|_| conflict("guest TCP connection timed out"))??;
    let upgrade = hyper::upgrade::on(&mut request);
    tokio::spawn(async move {
        if let Ok(upgraded) = upgrade.await {
            let _ = tokio::io::copy_bidirectional(&mut TokioIo::new(upgraded), &mut stream).await;
        }
    });
    Ok(Response::builder()
        .status(StatusCode::SWITCHING_PROTOCOLS)
        .header(header::CONNECTION, "upgrade")
        .header(header::UPGRADE, TUNNEL)
        .body(Body::empty())
        .unwrap())
}
