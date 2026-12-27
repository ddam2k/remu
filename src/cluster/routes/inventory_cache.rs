use super::*;
use serde_json::Value;

const CACHE_HEADER: &str = "x-remu-inventory-cache";

// Only presentation requests opt into the sampled inventory. Operations and
// regular cluster API callers continue to use the authoritative live catalogs.
pub(super) async fn read(
    controller: &Controller,
    headers: &HeaderMap,
    resource: &str,
) -> Http<Option<Value>> {
    if headers
        .get(CACHE_HEADER)
        .is_none_or(|value| value != "true")
    {
        return Ok(None);
    }
    let slot = controller.read_db().await.map_err(internal)?;
    Ok(slot
        .client()
        .query_opt(
            "SELECT sample FROM remu_cluster_inventory_cache WHERE cluster=$1 AND resource=$2
         AND observed_at > clock_timestamp() - interval '30 seconds'",
            &[&controller.0.name, &resource],
        )
        .await
        .map_err(internal)?
        .map(|row| row.get(0)))
}

pub(super) async fn ceph_space() -> Http<Option<CephSpace>> {
    static SLOT: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
    let Ok(permit) = SLOT.try_acquire() else {
        return Ok(None);
    };
    let probe = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let pool = crate::rbd::Pool::open("remu-vm").ok()?;
        let (total_bytes, available_bytes) = pool.space().ok()?;
        Some(CephSpace {
            total_bytes,
            available_bytes,
        })
    });
    match tokio::time::timeout(Duration::from_secs(2), probe).await {
        Ok(result) => result.map_err(internal),
        Err(_) => Ok(None),
    }
}

pub(super) async fn store(
    controller: &Controller,
    resource: &str,
    sample: Value,
    started_at: f64,
) -> Http<()> {
    let slot = controller.db().await.map_err(internal)?;
    slot.as_ref()
        .unwrap()
        .execute(
            "INSERT INTO remu_cluster_inventory_cache(cluster, resource, sample, observed_at)
         VALUES($1,$2,$3,to_timestamp($4)) ON CONFLICT(cluster,resource) DO UPDATE
         SET sample=EXCLUDED.sample, observed_at=EXCLUDED.observed_at
         WHERE remu_cluster_inventory_cache.observed_at < EXCLUDED.observed_at",
            &[&controller.0.name, &resource, &sample, &started_at],
        )
        .await
        .map_err(internal)?;
    Ok(())
}

pub(super) async fn started_at(controller: &Controller) -> Http<f64> {
    let slot = controller.read_db().await.map_err(internal)?;
    Ok(slot
        .client()
        .query_one(
            "SELECT extract(epoch FROM clock_timestamp())::double precision",
            &[],
        )
        .await
        .map_err(internal)?
        .get(0))
}

async fn list_response(response: Response) -> Http<Value> {
    if !response.status().is_success() {
        return Err(unavailable("storage inventory unavailable"));
    }
    let bytes = axum::body::to_bytes(response.into_body(), 16 << 20)
        .await
        .map_err(internal)?;
    let sample: Value = serde_json::from_slice(&bytes).map_err(internal)?;
    if !sample.is_array() {
        return Err(internal("storage inventory is not a list"));
    }
    Ok(sample)
}

async fn refresh(controller: &Controller, resource: &str) -> Http<()> {
    let started = started_at(controller).await?;
    let sample = match resource {
        "snapshots" => serde_json::to_value(all_snapshots(controller).await?).map_err(internal)?,
        "storage/rbd" => serde_json::to_value(
            tokio::task::spawn_blocking(crate::rbd::list_managed)
                .await
                .map_err(internal)?
                .map_err(internal)?,
        )
        .map_err(internal)?,
        "storage/cephfs" => {
            list_response(cephfs_proxy(controller, None, Method::GET, Bytes::new()).await?).await?
        }
        "storage/iso" => {
            list_response(iso_proxy(controller, None, "", Method::GET, Bytes::new()).await?).await?
        }
        "ceph-space" => serde_json::to_value(ceph_space().await?).map_err(internal)?,
        "storage/raw" => {
            let (nodes, _) = controller.inventory().await.map_err(internal)?;
            let requests =
                nodes
                    .into_iter()
                    .filter(StoredNode::ready_for_storage)
                    .map(|node| async move {
                        let name = &node.endpoint.name;
                        let reply = controller
                            .node_request(
                                node.endpoint.clone(),
                                Method::GET,
                                "/v1/node/storage/raw".into(),
                                Bytes::new(),
                                None,
                            )
                            .await
                            .map_err(internal)?;
                        let sample = list_response(storage_response(reply)).await?;
                        store(controller, &format!("storage/raw/{name}"), sample, started).await
                    });
            futures_util::future::join_all(requests).await;
            return Ok(());
        }
        _ => return Err(internal("unknown inventory resource")),
    };
    store(controller, resource, sample, started).await
}

pub(in crate::cluster) async fn refresh_loop(controller: Controller) {
    let mut tasks = tokio::task::JoinSet::new();
    for resource in [
        "snapshots",
        "storage/rbd",
        "storage/cephfs",
        "storage/iso",
        "ceph-space",
        "storage/raw",
    ] {
        let controller = controller.clone();
        tasks.spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(10));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                interval.tick().await;
                // A failed observation will expire without replacing a complete sample.
                let _ = refresh(&controller, resource).await;
            }
        });
    }
    while tasks.join_next().await.is_some() {}
}
