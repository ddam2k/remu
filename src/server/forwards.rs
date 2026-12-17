use super::{App, Http, bad, conflict, internal};
use crate::{
    cluster::{ForwardApplied, ForwardApply, ForwardDelete, ORDERED_FORWARD_HEADER, valid_name},
    net::{self, ForwardRule},
};
use anyhow::{Result, ensure};
use axum::{Json, extract::State, http::HeaderMap};
use std::{collections::HashMap, net::SocketAddrV4};

#[derive(Default)]
pub(super) struct Generations {
    active: HashMap<(String, String), i64>,
    // One request order per cluster fences late requests even after a rule is deleted.
    last_ordered: HashMap<String, i64>,
}

impl Generations {
    fn check(&self, key: &(String, String), generation: i64, ordered: bool) -> Result<()> {
        ensure!(
            self.active.get(key).is_none_or(|old| *old <= generation)
                && (!ordered
                    || self
                        .last_ordered
                        .get(&key.0)
                        .is_none_or(|old| *old < generation)),
            "stale forward generation"
        );
        Ok(())
    }

    fn record(&mut self, key: (String, String), generation: i64, ordered: bool, deleted: bool) {
        if ordered {
            self.last_ordered.insert(key.0.clone(), generation);
        }
        if deleted {
            self.active.remove(&key);
        } else {
            self.active.insert(key, generation);
        }
    }
}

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
    let ordered = headers.contains_key(ORDERED_FORWARD_HEADER);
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
        generations.check(&key, generation, ordered)?;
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
        generations.record(key, generation, ordered, false);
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
    let ordered = headers.contains_key(ORDERED_FORWARD_HEADER);
    tokio::task::spawn_blocking(move || -> Result<()> {
        let mut generations = task.0.forward_generations.lock().unwrap();
        let key = (wanted.cluster, wanted.name.clone());
        generations.check(&key, generation, ordered)?;
        task.0.lans.delete_forward(&wanted.lan, &wanted.name)?;
        generations.record(key, generation, ordered, true);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deleting_a_forward_forgets_its_legacy_generation() -> Result<()> {
        let key = ("test".into(), "nginx".into());
        let mut generations = Generations::default();
        generations.record(key.clone(), 2, false, false);
        assert!(generations.check(&key, 1, false).is_err());

        generations.check(&key, 3, false)?;
        generations.record(key.clone(), 3, false, true);
        assert!(!generations.active.contains_key(&key));
        generations.check(&key, 1, false)?;
        Ok(())
    }

    #[test]
    fn ordered_requests_cannot_revive_or_delete_a_recreated_forward() -> Result<()> {
        let key = ("test".into(), "nginx".into());
        let mut generations = Generations::default();
        generations.record(key.clone(), 6, true, false);

        generations.check(&key, 8, true)?;
        generations.record(key.clone(), 8, true, true);
        assert!(!generations.active.contains_key(&key));
        assert!(generations.check(&key, 7, true).is_err());

        generations.check(&key, 10, true)?;
        generations.record(key.clone(), 10, true, false);
        assert!(generations.check(&key, 9, true).is_err());
        Ok(())
    }
}
