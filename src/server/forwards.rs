use super::{App, Http, bad, conflict, internal};
use crate::{
    cluster::{ForwardApplied, ForwardApply, ForwardDelete, valid_name},
    net::{self, ForwardRule},
};
use anyhow::{Result, ensure};
use axum::{Json, extract::State, http::HeaderMap};
use std::net::SocketAddrV4;

pub(super) async fn apply(
    State(app): State<App>,
    headers: HeaderMap,
    Json(wanted): Json<ForwardApply>,
) -> Http<Json<ForwardApplied>> {
    app.auth(&headers)?;
    if !valid_name(&wanted.cluster)
        || !valid_name(&wanted.name)
        || !valid_name(&wanted.lan)
        || wanted.generation <= 0
        || wanted.external_port == 0
        || !matches!(wanted.protocol.as_str(), "tcp" | "udp")
        || wanted.targets.len() > 128
        || (wanted.protocol == "udp" && wanted.targets.len() != 1)
        || wanted.targets.iter().any(|target| target.port() == 0)
    {
        return Err(bad("invalid cluster forward"));
    }
    let task = app.clone();
    let generation = wanted.generation;
    tokio::task::spawn_blocking(move || -> Result<()> {
        let overlays = task.0.overlays.lock().unwrap();
        let network = overlays
            .get(&(wanted.cluster.clone(), wanted.lan.clone()))
            .ok_or_else(|| anyhow::anyhow!("forward LAN is not applied"))?;
        ensure!(network.nat_enabled, "forward LAN has no NAT gateway");
        let (_, first, end) = net::network_range(&network.cidr)?;
        ensure!(
            wanted.targets.iter().all(|target| {
                (u32::from(first)..u32::from(end)).contains(&u32::from(*target.ip()))
            }),
            "forward target is outside its LAN"
        );
        let mut generations = task.0.forward_generations.lock().unwrap();
        let key = (wanted.cluster, wanted.name.clone());
        ensure!(
            generations.get(&key).is_none_or(|old| *old <= generation),
            "stale forward generation"
        );
        task.0.lans.upsert_forward(
            &wanted.lan,
            ForwardRule {
                name: wanted.name,
                protocol: wanted.protocol,
                bind: SocketAddrV4::new(wanted.bind_ip, wanted.external_port),
                targets: wanted.targets,
                request_timeout_secs: wanted.request_timeout_secs,
            },
        )?;
        generations.insert(key, generation);
        Ok(())
    })
    .await
    .map_err(internal)?
    .map_err(|error| conflict(&format!("{error:#}")))?;
    Ok(Json(ForwardApplied {
        generation,
        ready: true,
    }))
}

pub(super) async fn delete(
    State(app): State<App>,
    headers: HeaderMap,
    Json(wanted): Json<ForwardDelete>,
) -> Http<Json<ForwardApplied>> {
    app.auth(&headers)?;
    if !valid_name(&wanted.cluster)
        || !valid_name(&wanted.name)
        || !valid_name(&wanted.lan)
        || wanted.generation <= 0
    {
        return Err(bad("invalid cluster forward"));
    }
    let task = app.clone();
    let generation = wanted.generation;
    tokio::task::spawn_blocking(move || -> Result<()> {
        let mut generations = task.0.forward_generations.lock().unwrap();
        let key = (wanted.cluster, wanted.name.clone());
        ensure!(
            generations.get(&key).is_none_or(|old| *old <= generation),
            "stale forward generation"
        );
        task.0.lans.delete_forward(&wanted.lan, &wanted.name)?;
        generations.insert(key, generation);
        Ok(())
    })
    .await
    .map_err(internal)?
    .map_err(|error| conflict(&format!("{error:#}")))?;
    Ok(Json(ForwardApplied {
        generation,
        ready: false,
    }))
}
