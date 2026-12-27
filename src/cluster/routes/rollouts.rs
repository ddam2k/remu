use super::*;
use axum::{
    body::{Body, to_bytes},
    extract::Request as HttpRequest,
};
use serde_json::Value;
use sha2::{Digest, Sha256};

pub(super) async fn prepare_group(
    controller: &Controller,
    ctx: &access::Context,
    request: HttpRequest,
) -> Http<HttpRequest> {
    let (mut head, body) = request.into_parts();
    let bytes = to_bytes(body, 1 << 20)
        .await
        .map_err(|_| bad("request too large"))?;
    let mut value: Value =
        serde_json::from_slice(&bytes).map_err(|_| bad("invalid service group"))?;
    let Some(id) = value.get("image_version_id").and_then(Value::as_str) else {
        return Ok(HttpRequest::from_parts(head, Body::from(bytes)));
    };
    let source = image_versions::for_use(controller, ctx, id).await?;
    if [
        "boot",
        "snapshot_id",
        "vm_ids",
        "source_vm_id",
        "source_node",
    ]
    .iter()
    .any(|key| value.get(key).is_some())
    {
        return Err(bad("image_version_id requires a single image source"));
    }
    let map = value
        .as_object_mut()
        .ok_or_else(|| bad("invalid service group"))?;
    let cpus = map.remove("cpus").ok_or_else(|| bad("cpus required"))?;
    let memory = map
        .remove("memory_mib")
        .ok_or_else(|| bad("memory_mib required"))?;
    let mut boot = json!({
        "disk":source.raw_path, "cpus":cpus, "memory_mib":memory,
        "firmware":"uefi","disk_controller":"virtio-blk","nic":"virtio-net",
        "serial_log":true,"memory_stats":true
    });
    for key in ["autostart", "container_env"] {
        if let Some(setting) = map.remove(key) {
            boot[key] = setting;
        }
    }
    map.insert("boot".into(), boot);
    map.insert("source_node".into(), json!(source.node));
    head.headers.remove(header::CONTENT_LENGTH);
    Ok(HttpRequest::from_parts(
        head,
        Body::from(serde_json::to_vec(&value).map_err(internal)?),
    ))
}

pub(super) fn validate_template(config: &ServiceGroupConfig) -> Http<()> {
    let boot = config
        .boot
        .as_ref()
        .ok_or_else(|| bad("image boot settings required"))?;
    if config.vm_ids.is_some()
        || config.source_vm_id.is_some()
        || config.live_snapshot
        || !config.snapshot_id.is_empty()
        || boot.architecture != api::Architecture::X86_64
        || !boot.data_disks.is_empty()
        || !boot.shared_folder.is_empty()
        || boot.file_transfer
        || !boot.gpu_devices.is_empty()
        || boot.dxg_proxy
        || boot.no_network
        || config
            .readiness
            .as_ref()
            .is_none_or(|p| p.kind != "http_get" || p.port == 0 || !api::valid_health_path(&p.path))
    {
        return Err(conflict(
            "rollouts require an amd64 stateless HTTP service with a readiness path",
        ));
    }
    boot::validate(boot).map_err(|error| bad(error.to_string()))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Deploy {
    expected_generation: i64,
    image_version_id: String,
    #[serde(default)]
    readiness: Option<GroupReadiness>,
    #[serde(default)]
    max_surge: Option<u16>,
    #[serde(default)]
    max_unavailable: Option<u16>,
    #[serde(default, rename = "autostart")]
    _autostart: Option<Value>,
    #[serde(default, rename = "container_env")]
    _container_env: Option<Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Rollback {
    expected_generation: i64,
    revision: i64,
    #[serde(default)]
    rollout_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Retry {
    expected_generation: i64,
}

pub(super) async fn start(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(group): Path<String>,
    Json(body): Json<Value>,
) -> Http<Response> {
    let deploy: Deploy = serde_json::from_value(body.clone()).map_err(|e| bad(e.to_string()))?;
    if deploy.max_surge.unwrap_or(1) != 1 || deploy.max_unavailable.unwrap_or(0) != 0 {
        return Err(bad("only max_surge=1 and max_unavailable=0 are supported"));
    }
    submit(controller, headers, group, body, Change::Deploy(deploy)).await
}

pub(super) async fn rollback(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(group): Path<String>,
    Json(body): Json<Value>,
) -> Http<Response> {
    let rollback = serde_json::from_value(body.clone()).map_err(|e| bad(e.to_string()))?;
    submit(controller, headers, group, body, Change::Rollback(rollback)).await
}

pub(super) async fn retry(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path((group, id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Http<Response> {
    let retry = serde_json::from_value(body.clone()).map_err(|e| bad(e.to_string()))?;
    submit(controller, headers, group, body, Change::Retry(id, retry)).await
}

enum Change {
    Deploy(Deploy),
    Rollback(Rollback),
    Retry(String, Retry),
}

fn accepted(id: &str) -> Response {
    (StatusCode::ACCEPTED, Json(json!({"rollout_id":id}))).into_response()
}

async fn submit(
    controller: Controller,
    headers: HeaderMap,
    name: String,
    body: Value,
    change: Change,
) -> Http<Response> {
    auth(&controller, &headers)?;
    let ctx = access::current().ok_or_else(|| bad("missing access context"))?;
    let resource = access::check_resource(&controller, "service_group", &name, "manage").await?;
    let key = headers
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .filter(|k| k.len() == 32 && k.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(|| bad("Idempotency-Key must contain 32 hexadecimal characters"))?;
    let (action, expected) = match &change {
        Change::Deploy(input) => ("deploy".to_owned(), input.expected_generation),
        Change::Rollback(input) => ("rollback".to_owned(), input.expected_generation),
        Change::Retry(id, input) => (format!("retry/{id}"), input.expected_generation),
    };
    let hash: String = Sha256::digest(serde_json::to_vec(&(action, &body)).map_err(internal)?)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let cluster = &controller.0.name;
    let _guard = access::operations::lock(&controller, "service_reconcile", &name).await?;
    let row = {
        let slot = controller.db().await.map_err(internal)?;
        let client = slot.as_ref().unwrap();
        if let Some(row) = client
            .query_opt(
                "SELECT actor,request_hash,rollout_id FROM remu_cluster_rollout_request
             WHERE cluster=$1 AND group_name=$2 AND request_key=$3",
                &[cluster, &name, &key],
            )
            .await
            .map_err(internal)?
        {
            if row.get::<_, String>(0) != ctx.actor.id || row.get::<_, String>(1) != hash {
                return Err(conflict("idempotency_key_conflict"));
            }
            return Ok(accepted(&row.get::<_, String>(2)));
        }
        client.query_opt(
            "SELECT config,active_revision,previous_revision,target_revision,rollout_id,policy_generation,
                (SELECT count(*) FROM remu_cluster_service_member m
                 WHERE m.cluster=g.cluster AND m.group_name=g.name AND m.ready AND NOT m.draining)
             FROM remu_cluster_service_group g WHERE cluster=$1 AND name=$2 AND NOT deleting",
            &[cluster,&name],
        ).await.map_err(internal)?.ok_or_else(|| missing("service group not found"))?
    };
    if row.get::<_, i64>(5) != expected {
        return Err(conflict("service_policy_changed"));
    }
    let active = row
        .get::<_, Option<i64>>(1)
        .ok_or_else(|| conflict("group has no verified image revision"))?;
    let pending: Option<String> = row.get(4);
    let mut config: ServiceGroupConfig = serde_json::from_value(row.get(0)).map_err(internal)?;
    if pending.is_none() && row.get::<_, i64>(6) == 0 {
        return Err(conflict("a rollout requires at least one ready replica"));
    }
    let target = match &change {
        Change::Deploy(input) => {
            if pending.is_some() {
                return Err(conflict("service rollout in progress"));
            }
            let source =
                image_versions::for_use(&controller, &ctx, &input.image_version_id).await?;
            if source.version.resolved_image.architecture != api::DockerArchitecture::Amd64 {
                return Err(conflict("unsupported rollout architecture"));
            }
            let original = image_versions::for_use(
                &controller,
                &ctx,
                config
                    .image_version_id
                    .as_deref()
                    .ok_or_else(|| conflict("missing active version"))?,
            )
            .await?;
            image_versions::verify(&controller, &original).await?;
            image_versions::verify(&controller, &source).await?;
            config.source_node = source.node;
            config.image_version_id = Some(input.image_version_id.clone());
            let boot = config
                .boot
                .as_mut()
                .ok_or_else(|| conflict("missing image template"))?;
            boot.disk = source.raw_path;
            if body.get("container_env").is_some() {
                boot.container_env = serde_json::from_value(body["container_env"].clone())
                    .map_err(|e| bad(e.to_string()))?;
            }
            if body.get("autostart").is_some() {
                boot.autostart = serde_json::from_value(body["autostart"].clone())
                    .map_err(|e| bad(e.to_string()))?;
            }
            if let Some(probe) = &input.readiness {
                config.readiness = Some(probe.clone());
            }
            validate_template(&config)?;
            None
        }
        Change::Rollback(input) => {
            if pending != input.rollout_id
                || Some(input.revision)
                    != if pending.is_some() {
                        Some(active)
                    } else {
                        row.get(2)
                    }
            {
                return Err(conflict("invalid rollback revision or rollout"));
            }
            Some(input.revision)
        }
        Change::Retry(id, _) => {
            if pending.as_ref() != Some(id) {
                return Err(conflict("rollout is no longer active"));
            }
            row.get(3)
        }
    };
    if let Some(revision) = target {
        let version = {
            let slot = controller.read_db().await.map_err(internal)?;
            slot.client()
                .query_one(
                    "SELECT image_version_id FROM remu_cluster_service_revision
                 WHERE cluster=$1 AND group_name=$2 AND revision=$3",
                    &[cluster, &name, &revision],
                )
                .await
                .map_err(internal)?
                .get::<_, String>(0)
        };
        let source = image_versions::for_use(&controller, &ctx, &version).await?;
        image_versions::verify(&controller, &source).await?;
    }
    let mut slot = controller.db().await.map_err(internal)?;
    let tx = slot
        .as_mut()
        .unwrap()
        .transaction()
        .await
        .map_err(internal)?;
    controller.lock(&tx).await.map_err(internal)?;
    if tx
        .query_opt(
            "SELECT 1 FROM remu_cluster_service_group WHERE cluster=$1 AND name=$2
         AND policy_generation=$3 AND NOT deleting FOR UPDATE",
            &[cluster, &name, &expected],
        )
        .await
        .map_err(internal)?
        .is_none()
    {
        return Err(conflict("service_policy_changed"));
    }
    let revision = if let Some(target) = target {
        target
    } else {
        let version = config.image_version_id.as_ref().unwrap();
        let number: i64 = tx.query_one(
            "SELECT COALESCE(max(revision),0)+1 FROM remu_cluster_service_revision WHERE cluster=$1 AND group_name=$2",
            &[cluster,&name],
        ).await.map_err(internal)?.get(0);
        tx.execute(
            "INSERT INTO remu_cluster_service_revision(cluster,group_name,revision,image_version_id,config)
             VALUES($1,$2,$3,$4,$5)", &[cluster,&name,&number,&version,&json!(config)],
        ).await.map_err(internal)?;
        number
    };
    let source = tx.query_opt(
        "SELECT v.node,v.raw_key,v.group_id FROM remu_cluster_service_revision r
         JOIN remu_cluster_image_version v ON v.cluster=r.cluster AND v.image_version_id=r.image_version_id
         WHERE r.cluster=$1 AND r.group_name=$2 AND r.revision=$3 AND v.state='ready' FOR UPDATE OF v",
        &[cluster,&name,&revision],
    ).await.map_err(internal)?.ok_or_else(|| conflict("image version unavailable"))?;
    if let Some(resource) = resource {
        let key = format!(
            "{}/{}",
            source.get::<_, String>(0),
            source.get::<_, String>(1)
        );
        let raw = access::resource(&tx, cluster, "raw", &key)
            .await
            .map_err(internal)?
            .ok_or_else(|| conflict("missing image resource"))?;
        access::group_can_use(&tx, cluster, &raw, &resource.group, &ctx).await?;
        tx.execute("INSERT INTO remu_access_dependency(cluster,consumer_kind,consumer_key,target_kind,target_key)
            VALUES($1,'service_group',$2,'raw',$3) ON CONFLICT DO NOTHING",&[cluster,&name,&key])
            .await.map_err(internal)?;
    }
    let generation: i64 = tx
        .query_one("SELECT nextval('remu_service_policy_generation')", &[])
        .await
        .map_err(internal)?
        .get(0);
    let id = if let Change::Retry(id, _) = change {
        let changed = tx.execute("UPDATE remu_cluster_service_rollout SET phase='preparing',error=NULL,generation=$4,
            updated_at=clock_timestamp() WHERE cluster=$1 AND group_name=$2 AND rollout_id=$3 AND phase='paused'",
            &[cluster,&name,&id,&generation]).await.map_err(internal)?;
        if changed != 1 {
            return Err(conflict("rollout is not paused"));
        }
        id
    } else {
        let id = format!("roll-{}", api::random_id().map_err(internal)?);
        let mut count = None;
        if let Some(previous) = pending {
            let previous = tx.query_opt("UPDATE remu_cluster_service_rollout SET phase='superseded',updated_at=clock_timestamp()
                WHERE cluster=$1 AND group_name=$2 AND rollout_id=$3 AND phase='paused' RETURNING target_count",
                &[cluster,&name,&previous]).await.map_err(internal)?.ok_or_else(|| conflict("rollout is not paused"))?;
            count = previous.get::<_, Option<i32>>(0);
        }
        tx.execute("INSERT INTO remu_cluster_service_rollout
            (cluster,group_name,rollout_id,actor,generation,source_revision,target_revision,target_count,phase)
            VALUES($1,$2,$3,$4,$5,$6,$7,$8,'preparing')",
            &[cluster,&name,&id,&ctx.actor.id,&generation,&active,&revision,&count]).await.map_err(internal)?;
        id
    };
    tx.execute("UPDATE remu_cluster_service_group SET policy_generation=$3,rollout_id=$4,target_revision=$5,
        next_attempt=clock_timestamp() WHERE cluster=$1 AND name=$2",
        &[cluster,&name,&generation,&id,&revision]).await.map_err(internal)?;
    tx.execute("INSERT INTO remu_cluster_rollout_request(cluster,group_name,request_key,actor,request_hash,rollout_id)
        VALUES($1,$2,$3,$4,$5,$6)", &[cluster,&name,&key,&ctx.actor.id,&hash,&id]).await.map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    Ok(accepted(&id))
}

pub(super) async fn revisions(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Http<Json<Vec<Value>>> {
    auth(&controller, &headers)?;
    access::check_resource(&controller, "service_group", &name, "view").await?;
    let slot = controller.read_db().await.map_err(internal)?;
    let rows = slot.client().query(
        "SELECT r.revision,r.image_version_id,v.resolved_image,g.active_revision=r.revision,
          g.previous_revision=r.revision,g.target_revision=r.revision,v.state='ready',
          (SELECT count(*) FROM remu_cluster_service_member m WHERE m.cluster=r.cluster
           AND m.group_name=r.group_name AND m.revision=r.revision AND m.ready)
         FROM remu_cluster_service_revision r JOIN remu_cluster_service_group g ON g.cluster=r.cluster AND g.name=r.group_name
         JOIN remu_cluster_image_version v ON v.cluster=r.cluster AND v.image_version_id=r.image_version_id
         WHERE r.cluster=$1 AND r.group_name=$2 ORDER BY r.revision DESC",
        &[&controller.0.name,&name],
    ).await.map_err(internal)?;
    Ok(Json(
        rows.into_iter()
            .map(|row| {
                json!({
                    "revision":row.get::<_,i64>(0),"image_version_id":row.get::<_,String>(1),
                    "resolved_image":row.get::<_,Value>(2),"active":row.get::<_,bool>(3),
                    "previous":row.get::<_,Option<bool>>(4).unwrap_or(false),
                    "target":row.get::<_,Option<bool>>(5).unwrap_or(false),
                    "available":row.get::<_,bool>(6),"ready":row.get::<_,i64>(7)
                })
            })
            .collect(),
    ))
}

pub(super) async fn show(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path((name, id)): Path<(String, String)>,
) -> Http<Json<Value>> {
    auth(&controller, &headers)?;
    access::check_resource(&controller, "service_group", &name, "view").await?;
    let slot = controller.read_db().await.map_err(internal)?;
    let row = slot.client().query_opt(
        "SELECT r.phase,r.error,r.source_revision,r.target_revision,r.target_count,r.generation,r.history,
         (SELECT count(*) FROM remu_cluster_service_member m WHERE m.cluster=r.cluster AND m.group_name=r.group_name
             AND m.ready AND m.revision=r.target_revision),
         (SELECT count(*) FROM remu_cluster_service_member m WHERE m.cluster=r.cluster AND m.group_name=r.group_name
             AND m.draining)
         FROM remu_cluster_service_rollout r WHERE cluster=$1 AND group_name=$2 AND rollout_id=$3",
        &[&controller.0.name,&name,&id],
    ).await.map_err(internal)?.ok_or_else(|| missing("rollout not found"))?;
    Ok(Json(
        json!({"rollout_id":id,"phase":row.get::<_,String>(0),"error":row.get::<_,Option<String>>(1),
        "source_revision":row.get::<_,i64>(2),"target_revision":row.get::<_,i64>(3),
        "target_count":row.get::<_,Option<i32>>(4),"policy_generation":row.get::<_,i64>(5),
        "history":row.get::<_,Value>(6), "ready":row.get::<_,i64>(7),"draining":row.get::<_,i64>(8)}),
    ))
}
