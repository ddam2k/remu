use super::*;
use crate::server::artifacts::Artifact;
use axum::body::Body;
use serde_json::Value;
use tower::ServiceExt;

pub(in crate::cluster) struct Source {
    pub version: api::ImageVersion,
    pub node: String,
    pub raw_path: String,
    pub artifact: Artifact,
    vm_count: i64,
    active_jobs: i64,
    pub name: String,
    owner: String,
    pub group: Option<String>,
}

impl Source {
    fn from_row(row: &tokio_postgres::Row) -> Http<Self> {
        Ok(Self {
            version: api::ImageVersion {
                image_version_id: row.get(0),
                resolved_image: serde_json::from_value(row.get(1)).map_err(internal)?,
            },
            node: row.get(2),
            name: row.get(3),
            raw_path: row.get(4),
            artifact: serde_json::from_value(row.get(5)).map_err(internal)?,
            owner: row.get(6),
            group: row.get(7),
            vm_count: row.get(8),
            active_jobs: row.get(9),
        })
    }

    pub(super) fn key(&self) -> String {
        format!("{}/{}", self.node, self.name)
    }

    fn visible(&self, ctx: &access::Context) -> bool {
        if !ctx.enabled {
            return ctx.actor.admin || ctx.actor.id == self.owner;
        }
        let Some(group) = &self.group else {
            return ctx.actor.admin && ctx.view_group.is_none();
        };
        ctx.view_group.as_ref().is_none_or(|view| view == group)
            && (ctx.actor.admin || ctx.members.contains_key(group))
    }
}

const READY: &str =
    "SELECT image_version_id,resolved_image,node,raw_key,raw_path,artifact,owner_id,group_id,
    (SELECT count(*) FROM remu_cluster_vm vm WHERE vm.cluster=v.cluster
        AND vm.request#>>'{image_version,image_version_id}'=v.image_version_id),
    (SELECT count(*) FROM remu_cluster_container_job j WHERE j.cluster=v.cluster
        AND j.data#>>'{version,image_version_id}'=v.image_version_id
        AND j.state IN ('queued','running','deleting','rollback'))
    FROM remu_cluster_image_version v WHERE cluster=$1 AND state='ready'";

pub(in crate::cluster) async fn source(controller: &Controller, id: &str) -> Http<Source> {
    let slot = controller.read_db().await.map_err(internal)?;
    let row = slot
        .client()
        .query_opt(
            &format!("{READY} AND image_version_id=$2"),
            &[&controller.0.name, &id],
        )
        .await
        .map_err(internal)?
        .ok_or_else(|| missing("image version not found"))?;
    Source::from_row(&row)
}

pub(super) async fn for_use(
    controller: &Controller,
    ctx: &access::Context,
    id: &str,
) -> Http<Source> {
    let source = source(controller, id).await?;
    if !source.visible(ctx) || (!ctx.actor.admin && source.group != ctx.group) {
        return Err(missing("image version not found"));
    }
    access::check_resource(controller, "raw", &source.key(), "use").await?;
    Ok(source)
}

pub(super) async fn prepare(
    controller: &Controller,
    node: &str,
    version: &api::ImageVersion,
    raw: &Value,
) -> Http<()> {
    let path = raw["path"]
        .as_str()
        .ok_or_else(|| unavailable("missing RAW path"))?;
    let size = raw["size_bytes"]
        .as_u64()
        .ok_or_else(|| unavailable("missing RAW size"))?;
    let id = &version.image_version_id;
    let name = raw["name"]
        .as_str()
        .ok_or_else(|| unavailable("missing RAW name"))?;
    let _lock = hotplug::lock_volume(controller, &format!("raw:{node}/{name}")).await?;
    {
        let slot = controller.db().await.map_err(internal)?;
        let changed = slot
            .as_ref()
            .unwrap()
            .execute(
                "UPDATE remu_cluster_image_version SET state='verifying'
             WHERE cluster=$1 AND image_version_id=$2 AND raw_path=$3
               AND state IN ('imported','verifying','ready')",
                &[&controller.0.name, &id, &path],
            )
            .await
            .map_err(internal)?;
        if changed != 1 {
            return Err(conflict("image version is unavailable"));
        }
    }
    let endpoint = raw_node(controller, node).await?;
    let artifact = controller
        .copy_artifact(&endpoint, &endpoint, path)
        .await
        .map_err(|error| conflict(format!("prepare OCI boot image: {error:#}")))?;
    if artifact.size != size
        || crate::server::artifacts::disk_artifact(&artifact.path) != Some(artifact.sha256.as_str())
    {
        return Err(conflict(
            "image boot artifact differs from the imported disk",
        ));
    }
    let boot = api::Boot {
        architecture: version.resolved_image.architecture.guest(),
        disk: artifact.path.clone(),
        firmware: "uefi".into(),
        disk_controller: "virtio-blk".into(),
        nic: "virtio-net".into(),
        ..Default::default()
    };
    let reply = controller
        .node_request(
            endpoint,
            Method::POST,
            "/v1/node/inspect".into(),
            Bytes::from(serde_json::to_vec(&boot).map_err(internal)?),
            None,
        )
        .await
        .map_err(internal)?;
    if !reply.status.is_success() {
        return Err(conflict("node rejected the image boot artifact"));
    }
    let slot = controller.db().await.map_err(internal)?;
    let changed = slot
        .as_ref()
        .unwrap()
        .execute(
            "UPDATE remu_cluster_image_version SET artifact=$4,state='ready'
         WHERE cluster=$1 AND image_version_id=$2 AND raw_path=$3
           AND state='verifying' AND (artifact IS NULL OR artifact=$4)",
            &[&controller.0.name, &id, &path, &json!(artifact)],
        )
        .await
        .map_err(internal)?;
    if changed != 1 {
        return Err(conflict("image version changed during preparation"));
    }
    Ok(())
}

pub(super) async fn boot_source(controller: &Controller, request: &Request) -> Http<Artifact> {
    let version = request
        .image_version
        .as_ref()
        .ok_or_else(|| bad("missing image version"))?;
    let context = access::current().ok_or_else(|| bad("missing access context"))?;
    let source = for_use(controller, &context, &version.image_version_id).await?;
    if &source.version != version
        || source.node != request.source_node
        || request
            .boot
            .as_ref()
            .is_none_or(|boot| boot.disk != source.raw_path)
    {
        return Err(conflict(
            "image version does not match the selected boot disk",
        ));
    }
    verify(controller, &source).await?;
    Ok(source.artifact)
}

pub(super) async fn verify(controller: &Controller, source: &Source) -> Http<()> {
    let endpoint = raw_node(controller, &source.node).await?;
    let response = controller
        .node_request(
            endpoint,
            Method::POST,
            format!("/v1/node/artifacts/{}/verify", source.artifact.sha256),
            Bytes::new(),
            None,
        )
        .await
        .map_err(internal)?;
    if !response.status.is_success() {
        return Err(conflict("image boot artifact is unavailable or corrupt"));
    }
    Ok(())
}

fn summary(source: &Source) -> Value {
    json!({
        "image_version_id":source.version.image_version_id,
        "resolved_image":source.version.resolved_image, "node":source.node,
        "raw_name":source.name, "group_id":source.group, "state":"ready",
        "artifact_sha256":source.artifact.sha256, "size_bytes":source.artifact.size,
        "vm_count":source.vm_count, "active_jobs":source.active_jobs
    })
}

pub(super) async fn list(
    State(controller): State<Controller>,
    headers: HeaderMap,
) -> Http<Json<Vec<Value>>> {
    auth(&controller, &headers)?;
    let ctx = access::current().ok_or_else(|| bad("missing access context"))?;
    let rows = {
        let slot = controller.read_db().await.map_err(internal)?;
        slot.client()
            .query(
                &format!("{READY} ORDER BY created_at DESC"),
                &[&controller.0.name],
            )
            .await
            .map_err(internal)?
    };
    let mut result = Vec::new();
    for row in rows {
        let source = Source::from_row(&row)?;
        if source.visible(&ctx)
            && access::check_resource(&controller, "raw", &source.key(), "view")
                .await
                .is_ok()
        {
            result.push(summary(&source));
        }
    }
    Ok(Json(result))
}

pub(super) async fn show(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Http<Json<Value>> {
    auth(&controller, &headers)?;
    let ctx = access::current().ok_or_else(|| bad("missing access context"))?;
    let source = source(&controller, &id).await?;
    if !source.visible(&ctx) {
        return Err(missing("image version not found"));
    }
    access::check_resource(&controller, "raw", &source.key(), "view").await?;
    Ok(Json(summary(&source)))
}

pub(super) async fn delete(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Http<Response> {
    auth(&controller, &headers)?;
    let ctx = access::current().ok_or_else(|| bad("missing access context"))?;
    let source = source(&controller, &id).await?;
    if !source.visible(&ctx) || (!ctx.actor.admin && ctx.actor.id != source.owner) {
        return Err(missing("image version not found"));
    }
    let mut request = axum::http::Request::builder()
        .method(Method::DELETE)
        .uri(format!("/v1/storage/raw/{}", source.key()))
        .body(Body::empty())
        .map_err(internal)?;
    *request.headers_mut() = headers;
    request.headers_mut().remove("idempotency-key");
    request.headers_mut().remove(header::CONTENT_LENGTH);
    request
        .headers_mut()
        .insert("x-remu-image-version", id.parse().map_err(internal)?);
    // Re-enter the RAW admission path with a fresh task. This keeps the
    // original authorization headers and avoids nesting two router stacks.
    tokio::spawn(async move { router(controller).oneshot(request).await.unwrap() })
        .await
        .map_err(internal)
}

pub(super) async fn guard_raw(controller: &Controller, id: &str, method: &Method) -> Http<()> {
    let mut slot = controller.db().await.map_err(internal)?;
    let tx = slot
        .as_mut()
        .unwrap()
        .transaction()
        .await
        .map_err(internal)?;
    controller.lock(&tx).await.map_err(internal)?;
    let row = tx.query_opt(
        "SELECT state FROM remu_cluster_image_version WHERE cluster=$1 AND image_version_id=$2 FOR UPDATE",
        &[&controller.0.name, &id],
    ).await.map_err(internal)?;
    if let Some(row) = row {
        let state: String = row.get(0);
        if state == "verifying" && method != Method::DELETE {
            return Err(conflict("image verification is in progress"));
        }
        if state == "ready" {
            if method != Method::DELETE {
                return Err(conflict("prepared image versions are immutable"));
            }
            let used = tx.query_opt(
                "SELECT 1 FROM remu_cluster_vm WHERE cluster=$1 AND request#>>'{image_version,image_version_id}'=$2
                 UNION ALL SELECT 1 FROM remu_cluster_service_revision r JOIN remu_cluster_service_group g
                   ON g.cluster=r.cluster AND g.name=r.group_name
                   WHERE r.cluster=$1 AND r.image_version_id=$2
                     AND r.revision IN (g.active_revision,g.previous_revision,g.target_revision)
                 UNION ALL SELECT 1 FROM remu_cluster_container_job
                   WHERE cluster=$1 AND data#>>'{version,image_version_id}'=$2
                     AND state IN ('queued','running','deleting','rollback') LIMIT 1",
                &[&controller.0.name, &id],
            ).await.map_err(internal)?;
            if used.is_some() {
                return Err(conflict("image version is in use"));
            }
            tx.execute(
                "UPDATE remu_cluster_image_version SET state='deleting'
                        WHERE cluster=$1 AND image_version_id=$2",
                &[&controller.0.name, &id],
            )
            .await
            .map_err(internal)?;
        }
    }
    tx.commit().await.map_err(internal)?;
    Ok(())
}

pub(super) async fn finish_delete(controller: &Controller, id: &str, deleted: bool) -> Http<()> {
    let slot = controller.db().await.map_err(internal)?;
    slot.as_ref().unwrap().execute(
        "UPDATE remu_cluster_image_version SET state=CASE WHEN $3 THEN 'deleted' ELSE 'ready' END
         WHERE cluster=$1 AND image_version_id=$2 AND ($3 OR state='deleting')",
        &[&controller.0.name, &id, &deleted],
    ).await.map_err(internal)?;
    Ok(())
}
