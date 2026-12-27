use super::*;
use axum::body::{Body, to_bytes};
use serde_json::Value;
use tower::ServiceExt;

tokio::task_local! { static EXECUTION: (); }
tokio::task_local! { static IMPORT_VERSION: api::ImageVersion; }

pub(super) fn import_version() -> Option<api::ImageVersion> {
    IMPORT_VERSION.try_with(Clone::clone).ok()
}

pub(super) fn internal_job() -> bool {
    EXECUTION.try_with(|_| ()).is_ok()
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Spec {
    Raw {
        node: String,
        name: String,
        image: api::CreateDockerRaw,
    },
    Deployment {
        node: String,
        name: String,
        image: api::CreateDockerRaw,
        expected_generation: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        readiness: Option<GroupReadiness>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        autostart: Option<api::Autostart>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        container_env: Option<api::ContainerEnv>,
    },
    Vm {
        node: String,
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        image: Option<api::CreateDockerRaw>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        image_version_id: Option<String>,
        cpus: u8,
        memory_mib: u32,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        gpu_devices: Vec<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        dxg_proxy: bool,
        #[serde(default, skip_serializing_if = "is_zero_vram")]
        dxg_vram_max_mib: u32,
        #[serde(default, skip_serializing_if = "is_zero_vram")]
        dxg_vram_fixed_mib: u32,
        #[serde(default)]
        file_transfer: bool,
        #[serde(default)]
        lan: String,
        #[serde(default)]
        env: Option<api::ContainerEnv>,
        #[serde(default)]
        autostart: Option<api::Autostart>,
        #[serde(default)]
        ports: Vec<Port>,
        #[serde(default)]
        volume: Option<Volume>,
    },
}
#[derive(Clone, Deserialize, Serialize)]
pub(super) struct Port {
    protocol: String,
    external_port: u16,
    guest_port: u16,
}
#[derive(Clone, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Volume {
    Existing {
        export: String,
        mount_path: String,
    },
    New {
        quota_bytes: u64,
        mount_path: String,
    },
}
fn is_zero_vram(value: &u32) -> bool {
    *value == 0
}

impl Spec {
    fn fields(&self) -> (&str, &str, Option<&api::CreateDockerRaw>) {
        match self {
            Self::Raw { node, name, image } | Self::Deployment { node, name, image, .. } => {
                (node, name, Some(image))
            }
            Self::Vm { node, name, image, .. } => (node, name, image.as_ref()),
        }
    }
    fn version_id(&self) -> Option<&str> {
        match self {
            Self::Vm { image_version_id, .. } => image_version_id.as_deref(),
            Self::Raw { .. } | Self::Deployment { .. } => None,
        }
    }
    fn kind(&self) -> &str {
        match self {
            Self::Raw { .. } => "raw",
            Self::Vm { .. } => "vm",
            Self::Deployment { .. } => "deployment",
        }
    }
    fn validate(&self, architecture: api::DockerArchitecture) -> Http<()> {
        let (node, name, image) = self.fields();
        let name_valid = match self {
            Self::Raw { .. } => super::valid_name(name) && !crate::disk::container::is_base(name),
            Self::Deployment { .. } => super::valid_name(name),
            Self::Vm { .. } => !name.is_empty()
                && name.trim() == name
                && name.len() <= 100
                && !name.chars().any(char::is_control),
        };
        if !super::valid_name(node) || !name_valid
            || image.is_some() == self.version_id().is_some()
            || image.is_some_and(|image| !image.valid() || image.version.is_some()) {
            return Err(bad("invalid name, node, image, disk size or environment"));
        }
        if let Self::Deployment { readiness, autostart, container_env, .. } = self {
            if architecture != api::DockerArchitecture::Amd64
                || readiness.as_ref().is_some_and(|probe| {
                    probe.kind != "http_get" || probe.port == 0 || !api::valid_health_path(&probe.path)
                })
            {
                return Err(bad("deployments require amd64 and HTTP readiness"));
            }
            if let Some(autostart) = autostart {
                autostart.validate().map_err(|e| bad(e.to_string()))?;
                if !autostart.container {
                    return Err(bad("container autostart required"));
                }
            }
            if let Some(env) = container_env {
                env.validate().map_err(|e| bad(e.to_string()))?;
            }
        }
        if let Self::Vm {
            cpus,
            memory_mib,
            gpu_devices,
            dxg_proxy,
            dxg_vram_max_mib,
            dxg_vram_fixed_mib,
            lan,
            env,
            autostart,
            file_transfer,
            ports,
            volume,
            ..
        } = self
        {
            if architecture == api::DockerArchitecture::Arm64 {
                if *cpus > 8 {
                    return Err(bad("ARM64 container VMs require at most 8 vCPUs"));
                }
                if *file_transfer || !gpu_devices.is_empty() || *dxg_proxy || volume.is_some() {
                    return Err(bad("ARM64 container VMs do not support file transfer, GPUs or CephFS"));
                }
                if env.is_some() || autostart.is_some() {
                    return Err(bad("ARM64 container VMs use the image command and image.env"));
                }
            }
            crate::boot::validate_gpu_config(
                gpu_devices, *dxg_proxy, *dxg_vram_max_mib, *dxg_vram_fixed_mib, false,
            ).map_err(|error| bad(error.to_string()))?;
            if !(1..=16).contains(cpus)
                || !(256..=65536).contains(memory_mib)
                || (!lan.is_empty() && !valid_name(lan))
                || ports.len() > 32
                || (!ports.is_empty() && lan.is_empty())
            {
                return Err(bad("invalid CPU, memory, LAN or port forwarding settings"));
            }
            let mut unique = std::collections::HashSet::new();
            for p in ports {
                if !matches!(p.protocol.as_str(), "tcp" | "udp")
                    || p.external_port == 0
                    || p.guest_port == 0
                    || !unique.insert((&p.protocol, p.external_port))
                {
                    return Err(bad("invalid or duplicate forwarding port"));
                }
            }
            if let Some(env) = env {
                env.validate().map_err(|e| bad(e.to_string()))?;
            }
            if let Some(a) = autostart {
                if !a.container {
                    return Err(bad("container autostart required"));
                }
                a.validate().map_err(|e| bad(e.to_string()))?;
            }
            if let Some(v) = volume {
                let path = match v {
                    Volume::Existing { export, mount_path } => {
                        if !crate::cephfs::CephFs::valid_export(export) || export == "remu-share" {
                            return Err(bad("invalid volume export"));
                        }
                        mount_path
                    }
                    Volume::New {
                        quota_bytes,
                        mount_path,
                    } => {
                        if *quota_bytes == 0 || *quota_bytes > i64::MAX as u64 {
                            return Err(bad("volume quota required"));
                        }
                        mount_path
                    }
                };
                if !path.starts_with('/')
                    || path == "/"
                    || path.split('/').any(|p| p == ".." || p == ".")
                {
                    return Err(bad("invalid volume mount path"));
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn docker_platform_defaults_to_amd64_and_survives_job_reload() {
        let mut job = json!({
            "kind": "raw", "node": "node-d", "name": "demo",
            "image": {"image": "nginx:alpine", "size_bytes": 2u64 << 30}
        });
        let existing: Spec = serde_json::from_value(job.clone()).unwrap();
        assert_eq!(existing.fields().2.unwrap().architecture, api::DockerArchitecture::Amd64);
        assert_eq!(serde_json::to_value(&existing).unwrap()["image"].get("architecture"), None);
        job["image"]["architecture"] = json!("arm64");
        let arm: Spec = serde_json::from_value(job.clone()).unwrap();
        assert_eq!(arm.fields().2.unwrap().architecture.guest(), api::Architecture::Aarch64);
        assert_eq!(serde_json::to_value(&arm).unwrap()["image"]["architecture"], "arm64");
        job["image"]["architecture"] = json!("s390x");
        assert!(serde_json::from_value::<Spec>(job).is_err());
    }

    #[test]
    fn container_job_vram_policy_round_trips_and_validates() {
        let mut request = json!({
            "kind": "vm", "node": "node-b", "name": "cuda",
            "image": {"image": "ubuntu:24.04", "size_bytes": 4u64 << 30},
            "cpus": 2, "memory_mib": 2048
        });
        let original: Spec = serde_json::from_value(request.clone()).unwrap();
        assert!(original.validate(api::DockerArchitecture::Amd64).is_ok());
        assert!(serde_json::to_value(&original).unwrap().get("dxg_proxy").is_none());

        request["dxg_vram_max_mib"] = json!(1024);
        request["dxg_vram_fixed_mib"] = json!(512);
        assert!(serde_json::from_value::<Spec>(request.clone()).unwrap().validate(api::DockerArchitecture::Amd64).is_err());
        request["dxg_proxy"] = json!(true);
        let spec: Spec = serde_json::from_value(request.clone()).unwrap();
        assert!(spec.validate(api::DockerArchitecture::Amd64).is_ok());
        let persisted = serde_json::to_value(&spec).unwrap();
        assert_eq!(persisted["dxg_proxy"], true);
        assert_eq!(persisted["dxg_vram_max_mib"], 1024);
        assert_eq!(persisted["dxg_vram_fixed_mib"], 512);

        request["dxg_vram_fixed_mib"] = json!(2048);
        assert!(serde_json::from_value::<Spec>(request.clone()).unwrap().validate(api::DockerArchitecture::Amd64).is_err());
        request["dxg_vram_max_mib"] = json!(0);
        assert!(serde_json::from_value::<Spec>(request.clone()).unwrap().validate(api::DockerArchitecture::Amd64).is_ok());
        request["gpu_devices"] = json!(["0000:01:00.0"]);
        assert!(serde_json::from_value::<Spec>(request).unwrap().validate(api::DockerArchitecture::Amd64).is_err());
    }
}

#[derive(Clone, Default, Deserialize, Serialize)]
struct Resources {
    raw: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rollout_id: Option<String>,
    volume: Option<Value>,
    vm: Option<Value>,
    forwards: Vec<Value>,
}
#[derive(Clone, Deserialize, Serialize)]
pub(super) struct Job {
    id: String,
    actor: String,
    role: Option<String>,
    group: Option<String>,
    visibility: String,
    spec: Spec,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    version: Option<api::ImageVersion>,
    state: String,
    phase: String,
    error: Option<String>,
    resources: Resources,
    retained: Vec<String>,
    delete_snapshots: bool,
    #[serde(default)]
    snapshot_version: Option<String>,
    #[serde(default)]
    deleted_by: Option<String>,
    #[serde(default)]
    cleaned: Vec<String>,
}
impl Job {
    pub(super) fn is_active(&self) -> bool {
        matches!(
            self.state.as_str(),
            "queued" | "running" | "rollback" | "deleting"
        )
    }
    fn is_cleaning(&self) -> bool {
        matches!(self.state.as_str(), "rollback" | "deleting")
    }
    fn summary(&self) -> Value {
        let (node, name, _) = self.spec.fields();
        let mut value = json!({"id":self.id,"kind":self.spec.kind(),"node":node,"name":name,"state":self.state,
            "phase":self.phase,"error":self.error,"vm_id":self.resources.vm.as_ref().and_then(|v|v["id"].as_str()),
            "raw_name":self.resources.raw.as_ref().and_then(|v|v["name"].as_str()),"retained":self.retained});
        if let Some(version) = &self.version {
            value["image_version_id"] = json!(version.image_version_id);
            value["resolved_image"] = json!(version.resolved_image);
        }
        if self.spec.kind() == "deployment" {
            value["deployment_id"] = json!(self.id);
            value["rollout_id"] = json!(self.resources.rollout_id);
            value["group_id"] = json!(self.group);
        }
        value
    }
    fn visible(&self, ctx: &access::Context) -> bool {
        ctx.actor.admin
            || self.deleted_by.as_deref() == Some(&ctx.actor.id)
            || (self.actor == ctx.actor.id
                && self
                    .group
                    .as_ref()
                    .is_none_or(|g| ctx.members.contains_key(g)))
    }
    fn generated(&self, suffix: &str) -> String {
        format!("ct-{}-{suffix}", self.id)
    }
    fn accepted(&self, requested: &Job) -> Http<Response> {
        if self.actor != requested.actor
            || self.group != requested.group
            || self.visibility != requested.visibility
            || serde_json::to_value(&self.spec).map_err(internal)?
                != serde_json::to_value(&requested.spec).map_err(internal)?
        {
            return Err(conflict("job idempotency key already used"));
        }
        Ok((StatusCode::ACCEPTED, Json(self.summary())).into_response())
    }
}
async fn save(controller: &Controller, job: &Job) -> Http<()> {
    let slot = controller.db().await.map_err(internal)?;
    slot.as_ref().unwrap().execute("UPDATE remu_cluster_container_job SET state=$3,data=$4,updated_at=clock_timestamp() WHERE cluster=$1 AND id=$2",
        &[&controller.0.name,&job.id,&job.state,&serde_json::to_value(job).map_err(internal)?]).await.map_err(internal)?;
    Ok(())
}
async fn find_job(controller: &Controller, id: &str) -> Http<Option<Job>> {
    let slot = controller.db().await.map_err(internal)?;
    let row = slot
        .as_ref()
        .unwrap()
        .query_opt(
            "SELECT data FROM remu_cluster_container_job WHERE cluster=$1 AND id=$2",
            &[&controller.0.name, &id],
        )
        .await
        .map_err(internal)?;
    row.map(|row| serde_json::from_value(row.get(0)).map_err(internal)).transpose()
}
async fn load(controller: &Controller, id: &str) -> Http<Job> {
    find_job(controller, id).await?.ok_or_else(|| missing("container job not found"))
}
pub(super) async fn submit(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Json(spec): Json<Spec>,
) -> Http<Response> {
    auth(&controller, &headers)?;
    let ctx = access::current().ok_or_else(|| bad("missing access context"))?;
    access::validate_container_job(&controller, &ctx, spec.fields().0).await?;
    if let Spec::Deployment { name, .. } = &spec {
        if !headers.contains_key("idempotency-key") {
            return Err(bad("deployment requires Idempotency-Key"));
        }
        let group = access::check_resource(&controller, "service_group", name, "manage").await?;
        if let Some(group) = group && ctx.group.as_deref() != Some(group.group.as_str()) {
            return Err(conflict("select the service owner group"));
        }
    }
    let version = if let Some(id) = spec.version_id() {
        Some(image_versions::for_use(&controller, &ctx, id).await?.version)
    } else {
        None
    };
    let architecture = version.as_ref().map(|v| v.resolved_image.architecture)
        .or_else(|| spec.fields().2.map(|image| image.architecture))
        .ok_or_else(|| bad("image or image_version_id required"))?;
    spec.validate(architecture)?;
    let id = headers
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
        .unwrap_or(api::random_id().map_err(internal)?);
    if id.len() != 32 || !id.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err(bad("job id must contain 32 hexadecimal characters"));
    }
    let job = Job {
        id: id.clone(),
        actor: ctx.actor.id,
        role: headers
            .get(access::ROLE_HEADER)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned),
        group: ctx.group,
        visibility: ctx.visibility,
        spec,
        version,
        state: "queued".into(),
        phase: "queued".into(),
        error: None,
        resources: Resources::default(),
        retained: vec![],
        delete_snapshots: false,
        snapshot_version: None,
        deleted_by: None,
        cleaned: Vec::new(),
    };
    if let Spec::Deployment { name, expected_generation, .. } = &job.spec {
        // A replay can arrive after the policy generation advanced or the
        // original image node went offline. Only new requests need preflight.
        if let Some(stored) = find_job(&controller, &id).await? {
            return stored.accepted(&job);
        }
        let slot = controller.read_db().await.map_err(internal)?;
        let row = slot.client().query_opt(
            "SELECT active_revision,policy_generation FROM remu_cluster_service_group
             WHERE cluster=$1 AND name=$2 AND NOT deleting",
            &[&controller.0.name, &name],
        ).await.map_err(internal)?.ok_or_else(|| missing("service group not found"))?;
        if row.get::<_, Option<i64>>(0).is_none() {
            return Err(conflict("group has no verified image revision"));
        }
        if row.get::<_, i64>(1) != *expected_generation {
            return Err(conflict("service_policy_changed"));
        }
    }
    if job.spec.kind() == "vm" {
        container_node(&controller, job.spec.fields().0, architecture).await?;
    } else {
        raw_node(&controller, job.spec.fields().0).await?;
    }
    {
        let mut slot = controller.db().await.map_err(internal)?;
        let tx = slot.as_mut().unwrap().transaction().await.map_err(internal)?;
        if let Some(version_id) = job.spec.version_id() {
            let ready = tx.query_opt("SELECT 1 FROM remu_cluster_image_version
                WHERE cluster=$1 AND image_version_id=$2 AND state='ready' FOR UPDATE",
                &[&controller.0.name, &version_id]).await.map_err(internal)?;
            if ready.is_none() {
                return Err(conflict("image version is no longer available"));
            }
        }
        tx.execute("INSERT INTO remu_cluster_container_job(cluster,id,actor,state,data) VALUES($1,$2,$3,$4,$5) ON CONFLICT DO NOTHING",
            &[&controller.0.name,&id,&job.actor,&job.state,&serde_json::to_value(&job).map_err(internal)?]).await.map_err(internal)?;
        tx.commit().await.map_err(internal)?;
    }
    load(&controller, &id).await?.accepted(&job)
}
pub(super) async fn list(
    State(controller): State<Controller>,
    headers: HeaderMap,
) -> Http<Json<Vec<Value>>> {
    auth(&controller, &headers)?;
    let ctx = access::current().ok_or_else(|| bad("missing access context"))?;
    let slot = controller.db().await.map_err(internal)?;
    let rows=slot.as_ref().unwrap().query("SELECT data FROM remu_cluster_container_job WHERE cluster=$1 AND ($2 OR actor=$3 OR data->>'deleted_by'=$3) ORDER BY (state IN ('queued','running','deleting','rollback')) DESC, updated_at DESC LIMIT 100",&[&controller.0.name,&ctx.actor.admin,&ctx.actor.id]).await.map_err(internal)?;
    let mut jobs = Vec::new();
    for row in rows {
        let job: Job = serde_json::from_value(row.get(0)).map_err(internal)?;
        if job.visible(&ctx) {
            jobs.push(job.summary());
        }
    }
    Ok(Json(jobs))
}
pub(super) async fn show(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Http<Json<Value>> {
    auth(&controller, &headers)?;
    let job = load(&controller, &id).await?;
    if !access::current().is_some_and(|ctx| job.visible(&ctx)) {
        return Err(missing("container job not found"));
    }
    Ok(Json(job.summary()))
}
pub(super) async fn deploy(
    state: State<Controller>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Json(mut body): Json<Value>,
) -> Http<Response> {
    if !body.is_object() || body.get("kind").is_some() || body.get("name").is_some() {
        return Err(bad("expected deployment settings for the named service group"));
    }
    body["kind"] = json!("deployment");
    body["name"] = json!(name);
    let spec = serde_json::from_value(body).map_err(|e| bad(e.to_string()))?;
    submit(state, headers, Json(spec)).await
}

async fn deployment_job(controller: &Controller, group: &str, id: &str) -> Http<Job> {
    access::check_resource(controller, "service_group", group, "view").await?;
    let job = load(controller, id).await?;
    if job.spec.kind() != "deployment" || job.spec.fields().1 != group
        || !access::current().is_some_and(|ctx| job.visible(&ctx))
    {
        return Err(missing("deployment not found"));
    }
    Ok(job)
}

pub(super) async fn deployment(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path((group, id)): Path<(String, String)>,
) -> Http<Json<Value>> {
    auth(&controller, &headers)?;
    let job = deployment_job(&controller, &group, &id).await?;
    let mut status = job.summary();
    status["members"] = json!([]);
    if let Some(rollout_id) = &job.resources.rollout_id {
        let Json(rollout) = rollouts::show(
            State(controller.clone()), headers.clone(), Path((group.clone(), rollout_id.clone())),
        ).await?;
        let Json(service) = service_group_show(State(controller), headers, Path(group)).await?;
        let target = rollout["target_revision"].as_i64();
        let members: Vec<_> = service.members.into_iter()
            .filter(|member| member.revision == target)
            .collect();
        status["members"] = json!(members);
        if job.state == "running" {
            status["phase"] = rollout["phase"].clone();
            if !rollout["error"].is_null() {
                status["error"] = rollout["error"].clone();
            }
        }
        status["rollout"] = rollout;
    }
    Ok(Json(status))
}

pub(super) async fn deployment_log(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path((group, id, vm)): Path<(String, String, String)>,
    Query(query): Query<api::ConsoleRead>,
) -> Http<Response> {
    auth(&controller, &headers)?;
    let job = deployment_job(&controller, &group, &id).await?;
    let rollout = job.resources.rollout_id.ok_or_else(|| missing("no deployed replicas yet"))?;
    let member = {
        let slot = controller.read_db().await.map_err(internal)?;
        slot.client().query_opt(
            "SELECT 1 FROM remu_cluster_service_member m
             JOIN remu_cluster_service_rollout r ON r.cluster=m.cluster AND r.group_name=m.group_name
             WHERE m.cluster=$1 AND m.group_name=$2 AND r.rollout_id=$3
               AND m.vm_id=$4 AND m.revision=r.target_revision",
            &[&controller.0.name, &group, &rollout, &vm],
        ).await.map_err(internal)?
    };
    if member.is_none() {
        return Err(missing("replica not found for this deployment"));
    }
    access::check_resource(&controller, "vm", &vm, "use").await?;
    proxy(&controller, &vm, Method::GET, &format!("console?offset={}&port=1", query.offset),
        Bytes::new(), true).await
}

async fn container_node(
    controller: &Controller,
    node: &str,
    arch: api::DockerArchitecture,
) -> Http<()> {
    let (nodes, _) = controller.inventory().await.map_err(internal)?;
    let target = nodes
        .iter()
        .find(|n| n.endpoint.name == node)
        .ok_or_else(|| missing("node not found"))?;
    if !target.fresh {
        return Err(unavailable("container node is unreachable"));
    }
    if !target.ready_for_vms() || !target.container_vms() {
        return Err(conflict("node does not support container VM creation"));
    }
    if !target.sample.as_ref().is_some_and(|sample| sample.architecture == arch.guest()) {
        return Err(conflict("Docker architecture does not match the target VM node"));
    }
    Ok(())
}

pub(super) async fn image_settings(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(node): Path<String>,
    Json(body): Json<api::DockerImageReference>,
) -> Http<Response> {
    auth(&controller, &headers)?;
    let ctx = access::current().ok_or_else(|| bad("missing access context"))?;
    access::validate_container_job(&controller, &ctx, &node).await?;
    if !api::CreateDockerRaw::valid_image(&body.image) {
        return Err(bad("invalid Docker image reference"));
    }
    Ok(storage_response(inspect_image(&controller, &node, &body).await?))
}

async fn inspect_image(
    controller: &Controller,
    node: &str,
    body: &api::DockerImageReference,
) -> Http<NodeReply> {
    controller.node_request(
        raw_node(controller, node).await?,
        Method::POST,
        "/v1/node/storage/docker-config".into(),
        Bytes::from(serde_json::to_vec(body).map_err(internal)?),
        None,
    ).await.map_err(internal)
}

async fn pin_image(controller: &Controller, job: &mut Job) -> Http<()> {
    let (node, _, image) = job.spec.fields();
    let image = image.ok_or_else(|| bad("image required"))?;
    let reply = inspect_image(controller, node, &api::DockerImageReference {
        image: image.image.clone(),
        architecture: image.architecture,
    }).await?;
    if !reply.status.is_success() {
        let error = serde_json::from_slice::<Value>(&reply.body).ok()
            .and_then(|v| v["error"].as_str().map(str::to_owned))
            .unwrap_or_else(|| "image resolution failed".into());
        return Err(Error(reply.status, error, None));
    }
    let settings: api::DockerImageSettings = serde_json::from_slice(&reply.body)
        .map_err(|_| conflict("node did not return a resolved OCI manifest"))?;
    let version = api::ImageVersion {
        image_version_id: format!("img-{}", api::random_id().map_err(internal)?),
        resolved_image: settings.resolved_image,
    };
    let mut pinned = job.clone();
    pinned.version = Some(version.clone());
    let mut slot = controller.db().await.map_err(internal)?;
    let tx = slot.as_mut().unwrap().transaction().await.map_err(internal)?;
    tx.execute(
        "INSERT INTO remu_cluster_image_version
         (cluster,image_version_id,job_id,owner_id,group_id,node,resolved_image,state)
         VALUES($1,$2,$3,$4,$5,$6,$7,'resolved')",
        &[&controller.0.name, &version.image_version_id, &job.id, &job.actor,
          &job.group, &node, &json!(version.resolved_image)],
    ).await.map_err(internal)?;
    tx.execute(
        "UPDATE remu_cluster_container_job SET data=$3,updated_at=clock_timestamp()
         WHERE cluster=$1 AND id=$2",
        &[&controller.0.name, &job.id, &json!(pinned)],
    ).await.map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    *job = pinned;
    Ok(())
}

pub(super) async fn record_import(
    controller: &Controller,
    node: &str,
    name: &str,
    reply: &NodeReply,
) -> Http<()> {
    let raw: Value = serde_json::from_slice(&reply.body).map_err(internal)?;
    let path = raw["path"].as_str().ok_or_else(|| unavailable("node returned no RAW path"))?;
    let version: api::ImageVersion = serde_json::from_value(raw.clone())
        .map_err(|_| conflict("node did not return OCI image provenance"))?;
    if import_version().is_some_and(|expected| expected != version) {
        return Err(conflict("imported disk does not match the pinned image"));
    }
    let context = access::current().ok_or_else(|| bad("missing access context"))?;
    let slot = controller.db().await.map_err(internal)?;
    let changed = slot.as_ref().unwrap().execute(
        "INSERT INTO remu_cluster_image_version
         (cluster,image_version_id,owner_id,group_id,node,resolved_image,raw_key,state,raw_path)
         VALUES($1,$2,$3,$4,$5,$6,$7,'imported',$8)
         ON CONFLICT (cluster,image_version_id) DO UPDATE SET raw_key=EXCLUDED.raw_key,state='imported',raw_path=EXCLUDED.raw_path
         WHERE remu_cluster_image_version.node=EXCLUDED.node
           AND remu_cluster_image_version.owner_id=EXCLUDED.owner_id
           AND remu_cluster_image_version.group_id IS NOT DISTINCT FROM EXCLUDED.group_id
           AND remu_cluster_image_version.resolved_image=EXCLUDED.resolved_image
           AND (remu_cluster_image_version.raw_key IS NULL OR remu_cluster_image_version.raw_key=EXCLUDED.raw_key)",
        &[&controller.0.name, &version.image_version_id, &context.actor.id,
          &context.group, &node, &json!(version.resolved_image), &name,
          &path],
    ).await.map_err(internal)?;
    if changed != 1 {
        return Err(conflict("image version is already associated with a different disk"));
    }
    Ok(())
}
pub(super) async fn for_vm(controller: &Controller, vm: &str) -> Http<Option<Job>> {
    let slot = controller.db().await.map_err(internal)?;
    slot.as_ref().unwrap().query_opt("SELECT data FROM remu_cluster_container_job WHERE cluster=$1 AND data->'resources'->'vm'->>'id'=$2 AND state NOT IN ('deleted','failed')",&[&controller.0.name,&vm]).await.map_err(internal)?.map(|row|serde_json::from_value(row.get(0)).map_err(internal)).transpose()
}
pub(super) async fn enqueue_delete(
    controller: &Controller,
    mut job: Job,
    options: VmDelete,
) -> Http<Response> {
    if job.state == "deleting" {
        return Ok((StatusCode::ACCEPTED, Json(job.summary())).into_response());
    }
    let _lock = access::operations::try_lock(controller, "container_job", &job.id)
        .await
        .map_err(internal)?
        .ok_or_else(|| conflict("container job in progress"))?;
    job = load(controller, &job.id).await?;
    if !matches!(job.state.as_str(), "complete" | "delete_failed") {
        return Err(conflict("container job in progress"));
    }
    let vm = job
        .resources
        .vm
        .as_ref()
        .and_then(|v| v["id"].as_str())
        .ok_or_else(|| missing("VM not found"))?;
    {
        let slot = controller.db().await.map_err(internal)?;
        let row=slot.as_ref().unwrap().query_opt("SELECT observed AND guest->>'state' IN ('stopped','failed') FROM remu_cluster_vm WHERE cluster=$1 AND id=$2",&[&controller.0.name,&vm]).await.map_err(internal)?;
        if row.is_some_and(|r| !r.get::<_, bool>(0)) {
            return Err(conflict("stop VM before deleting"));
        }
    }
    if options.delete_snapshots {
        let (nodes, tracked) = controller.inventory().await.map_err(internal)?;
        let guest = lookup(guests(&nodes, &tracked), vm)?;
        options.verify_snapshots(vm, &deletion_snapshots(controller, &guest).await?)?;
    }
    job.state = "deleting".into();
    job.phase = "cleanup".into();
    job.error = None;
    job.delete_snapshots = options.delete_snapshots;
    job.snapshot_version = options.snapshot_version;
    job.deleted_by = access::current().map(|ctx| ctx.actor.id);
    save(controller, &job).await?;
    Ok((StatusCode::ACCEPTED, Json(job.summary())).into_response())
}

pub(in crate::cluster) async fn reconcile(controller: &Controller) -> anyhow::Result<()> {
    let ids = {
        let slot = controller.db().await?;
        slot.as_ref().unwrap().query("SELECT id FROM remu_cluster_container_job WHERE cluster=$1 AND state IN ('queued','running','rollback','deleting') AND (state='queued' OR updated_at<clock_timestamp()-interval '3 seconds') ORDER BY updated_at LIMIT 16",&[&controller.0.name]).await?
    };
    for row in ids {
        let id: String = row.get(0);
        if let Some(lock) = access::operations::try_lock(controller, "container_job", &id).await? {
            let controller = controller.clone();
            tokio::spawn(async move {
                let _lock = lock;
                EXECUTION
                    .scope((), async {
                        if let Err(e) = run(&controller, &id).await {
                            eprintln!("container job {id}: {}", e.1);
                        }
                    })
                    .await;
            });
        }
    }
    Ok(())
}
async fn call(
    controller: &Controller,
    job: &Job,
    system: bool,
    method: Method,
    path: &str,
    body: Value,
    key: &str,
) -> Http<Value> {
    let mut req = axum::http::Request::builder()
        .method(method)
        .uri(path)
        .header(
            header::AUTHORIZATION,
            format!("Bearer {}", controller.0.token),
        )
        .header(header::CONTENT_TYPE, "application/json");
    if !system {
        if let Some(role) = &job.role {
            req = req
                .header(access::ACTOR_HEADER, &job.actor)
                .header(access::ROLE_HEADER, role);
        }
        if let Some(group) = &job.group {
            req = req
                .header(access::GROUP_HEADER, group)
                .header(access::VISIBILITY_HEADER, &job.visibility);
        }
        if key == "rollout" {
            req = req.header("idempotency-key", &job.id);
        } else if !key.is_empty() {
            req = req.header("idempotency-key", format!("{}-{key}", job.id));
        }
        req = req.header("x-remu-target-node", job.spec.fields().0);
    }
    let response = router(controller.clone())
        .oneshot(
            req.body(Body::from(if body.is_null() {
                vec![]
            } else {
                serde_json::to_vec(&body).map_err(internal)?
            }))
            .map_err(internal)?,
        )
        .await
        .unwrap();
    let status = response.status();
    let data = to_bytes(response.into_body(), 2 * 1024 * 1024)
        .await
        .map_err(internal)?;
    let value: Value = serde_json::from_slice(&data).unwrap_or(Value::Null);
    if status.is_success() {
        Ok(value)
    } else {
        Err(Error(
            status,
            value["error"]
                .as_str()
                .unwrap_or(status.canonical_reason().unwrap_or("request failed"))
                .to_owned(),
            None,
        ))
    }
}
async fn phase(controller: &Controller, job: &mut Job, name: &str) -> Http<bool> {
    let retry = job.phase == name;
    job.phase = name.into();
    job.error = None;
    save(controller, job).await?;
    Ok(retry)
}
async fn create_named(
    controller: &Controller,
    job: &Job,
    retry: bool,
    path: &str,
    lookup: &str,
    body: Value,
    key: &str,
) -> Http<Value> {
    // Group admission already has durable idempotency. For unmanaged resources,
    // recover the deterministic name if the controller stopped after creation.
    if retry && job.group.is_none() {
        match call(controller, job, false, Method::GET, lookup, Value::Null, "").await {
            Ok(v) => return Ok(v),
            Err(e) if e.0 == StatusCode::NOT_FOUND => {}
            Err(e) => return Err(e),
        }
    }
    call(controller, job, false, Method::POST, path, body, key).await
}
async fn create(controller: &Controller, job: &mut Job) -> Http<()> {
    let spec = job.spec.clone();
    let (node, name, image) = spec.fields();
    let architecture = job.version.as_ref().map(|version| version.resolved_image.architecture)
        .or_else(|| image.map(|image| image.architecture))
        .ok_or_else(|| bad("missing image architecture"))?;
    if spec.kind() == "vm" && job.resources.vm.is_none() {
        container_node(controller, node, architecture).await?;
    }
    if job.resources.raw.is_none() && let Some(image) = image {
        if let Spec::Vm { gpu_devices, dxg_proxy, .. } = &spec && (!gpu_devices.is_empty() || *dxg_proxy) {
            let (nodes, tracked) = controller.inventory().await.map_err(internal)?;
            let status = nodes.iter().find(|candidate| candidate.endpoint.name == node)
                .ok_or_else(|| missing("container node not found"))?.status(&tracked);
            if *dxg_proxy && !status.dxg_proxy_available {
                return Err(conflict(&format!("DXG proxy is unavailable on node {node}")));
            }
            let mut groups = std::collections::BTreeSet::new();
            for address in gpu_devices {
                let device = status.gpu_devices.iter().find(|device| device.address == *address && device.available)
                    .ok_or_else(|| conflict(&format!("GPU {address} is unavailable on node {node}")))?;
                if !groups.insert(device.iommu_group.clone()) {
                    return Err(bad("select at most one GPU per IOMMU group"));
                }
            }
        }
        let name = if spec.kind() != "raw" {
            job.generated("root")
        } else {
            name.into()
        };
        let lookup = format!("/v1/storage/raw/{node}/{name}");
        // A user-selected RAW name must be absent before the job claims it.
        if job.phase != "raw"
            && job.group.is_none()
            && lookup_resource(controller, job, &lookup).await?.is_some()
        {
            return Err(conflict("RAW image name already exists"));
        }
        if job.version.is_none() {
            if job.phase == "raw" {
                return Err(conflict("legacy import has no pinned image version"));
            }
            phase(controller, job, "resolve").await?;
            pin_image(controller, job).await?;
        }
        let version = job.version.clone().ok_or_else(|| internal("missing image version"))?;
        let mut pinned = image.clone();
        pinned.image = version.resolved_image.reference.clone();
        let retry = phase(controller, job, "raw").await?;
        let endpoint = format!("{lookup}/docker");
        let raw = IMPORT_VERSION.scope(version.clone(), create_named(
            controller, job, retry, &endpoint, &lookup, json!(pinned), "raw",
        )).await?;
        if raw["image_version_id"] != version.image_version_id
            || raw["resolved_image"] != json!(version.resolved_image)
        {
            return Err(conflict("RAW image does not belong to this import"));
        }
        job.resources.raw = Some(raw);
        save(controller, job).await?;
    }
    let Spec::Vm {
        image_version_id,
        cpus,
        memory_mib,
        gpu_devices,
        dxg_proxy,
        dxg_vram_max_mib,
        dxg_vram_fixed_mib,
        file_transfer,
        lan,
        env,
        autostart,
        ports,
        volume,
        ..
    } = spec else {
        if job.phase != "rollout" && let (Some(version), Some(raw)) = (&job.version, &job.resources.raw) {
            let version = version.clone();
            let raw = raw.clone();
            phase(controller, job, "verify").await?;
            image_versions::prepare(controller, node, &version, &raw).await?;
        }
        if let Spec::Deployment { name, expected_generation, readiness, autostart, container_env, .. } = spec {
            let mut request = json!({
                "expected_generation":expected_generation,
                "image_version_id":job.version.as_ref().ok_or_else(|| internal("missing prepared image"))?.image_version_id
            });
            if let Some(probe) = readiness {
                request["readiness"] = json!(probe);
            }
            if let Some(command) = autostart {
                request["autostart"] = json!(command);
            }
            if let Some(env) = container_env {
                request["container_env"] = json!(env);
            }
            phase(controller, job, "rollout").await?;
            let result = call(controller, job, false, Method::POST,
                &format!("/v1/service-groups/{name}/rollouts"), request, "rollout").await?;
            job.resources.rollout_id = Some(result["rollout_id"].as_str()
                .ok_or_else(|| unavailable("rollout ID missing"))?.to_owned());
        }
        return Ok(());
    };
    let (disk, source_node) = if let Some(id) = image_version_id {
        let source = image_versions::source(controller, &id).await?;
        (source.raw_path, source.node)
    } else {
        let path = job.resources.raw.as_ref().and_then(|raw| raw["path"].as_str())
            .ok_or_else(|| unavailable("RAW path missing"))?;
        (path.to_owned(), String::new())
    };
    let mut boot = api::Boot {
        architecture: architecture.guest(),
        disk,
        cpus,
        memory_mib,
        gpu_devices,
        dxg_proxy,
        dxg_vram_max_mib,
        dxg_vram_fixed_mib,
        file_transfer,
        autostart,
        container_env: env,
        firmware: "uefi".into(),
        disk_controller: "virtio-blk".into(),
        nic: "virtio-net".into(),
        no_network: lan.is_empty(),
        serial_log: architecture == api::DockerArchitecture::Amd64,
        memory_stats: architecture == api::DockerArchitecture::Amd64,
        ..Default::default()
    };
    match volume {
        Some(Volume::Existing { export, mount_path }) => {
            boot.shared_folder = export;
            boot.shared_mount_path = mount_path;
        }
        Some(Volume::New {
            quota_bytes,
            mount_path,
        }) => {
            if job.resources.volume.is_none() {
                let retry = phase(controller, job, "volume").await?;
                let name = job.generated("volume");
                job.resources.volume = Some(
                    create_named(
                        controller,
                        job,
                        retry,
                        "/v1/storage/cephfs",
                        &format!("/v1/storage/cephfs/{name}"),
                        json!({"name":name,"quota_bytes":quota_bytes}),
                        "volume",
                    )
                    .await?,
                );
                save(controller, job).await?;
            }
            let v = job.resources.volume.as_ref().unwrap();
            boot.shared_folder = v["export"].as_str().map(str::to_owned).unwrap_or_else(|| {
                format!("remu-share/{}", v["name"].as_str().unwrap_or_default())
            });
            boot.shared_mount_path = mount_path;
        }
        None => {}
    }
    if job.resources.vm.is_none() {
        phase(controller, job, "vm").await?;
        let request = api::Request {
            name: job.spec.fields().1.into(),
            vm_type: api::VmType::Container,
            image_version: job.version.clone(),
            source_node,
            boot: Some(boot),
            network: if lan.is_empty() {
                String::new()
            } else {
                "lan".into()
            },
            lan,
            ..Default::default()
        };
        job.resources.vm = Some(
            call(
                controller,
                job,
                false,
                Method::POST,
                "/v1/vms",
                serde_json::to_value(request).map_err(internal)?,
                "vm",
            )
            .await?,
        );
        save(controller, job).await?;
    }
    let vm = job.resources.vm.as_ref().unwrap().clone();
    let vm_id = vm["id"]
        .as_str()
        .ok_or_else(|| unavailable("VM id missing"))?;
    if !job.phase.starts_with("port-") {
        phase(controller, job, "boot").await?;
    }
    let current = call(
        controller,
        job,
        false,
        Method::GET,
        &format!("/v1/vms/{vm_id}"),
        Value::Null,
        "",
    )
    .await?;
    match current["state"].as_str() {
        Some("running") => {}
        Some("failed" | "stopped") => {
            return Err(conflict(format!(
                "VM boot failed: {}",
                current["error"].as_str().unwrap_or("VM stopped")
            )));
        }
        _ => return Err(unavailable("waiting for VM to boot")),
    }
    for (i, p) in ports.iter().enumerate().skip(job.resources.forwards.len()) {
        let retry = phase(controller, job, &format!("port-{i}")).await?;
        let key = format!("p{i}");
        let name = job.generated(&key);
        let lease = current["lan"]
            .as_object()
            .ok_or_else(|| bad("VM has no LAN address"))?;
        let value=create_named(controller,job,retry,"/v1/network-forwards",&format!("/v1/network-forwards/{name}"),json!({"name":name,"protocol":p.protocol,"external_port":p.external_port,"target":{"type":"lan_ip","lan":lease.get("name"),"ip":lease.get("address"),"port":p.guest_port}}),&key).await?;
        job.resources.forwards.push(value);
        save(controller, job).await?;
    }
    Ok(())
}
async fn remove(controller: &Controller, job: &Job, path: &str) -> Http<()> {
    match call(controller, job, true, Method::DELETE, path, Value::Null, "").await {
        Ok(_) => Ok(()),
        Err(e) if e.0 == StatusCode::NOT_FOUND => Ok(()),
        Err(e) => Err(e),
    }
}
async fn lookup_resource(controller: &Controller, job: &Job, path: &str) -> Http<Option<Value>> {
    match call(controller, job, true, Method::GET, path, Value::Null, "").await {
        Ok(v) => Ok(Some(v)),
        Err(e) if e.0 == StatusCode::NOT_FOUND => Ok(None),
        Err(e) => Err(e),
    }
}
fn ownership_changed(original: &Value, current: &Value) -> bool {
    ["group_id", "owner_id"]
        .iter()
        .any(|key| original[*key].is_string() && original[*key] != current[*key])
}
async fn cleanup(controller: &Controller, job: &mut Job) -> Http<()> {
    // Forward rules must release their LAN lease before the VM is removed.
    for forward in job.resources.forwards.clone() {
        let name = forward["name"]
            .as_str()
            .ok_or_else(|| bad("forward name missing"))?;
        let path = format!("/v1/network-forwards/{name}");
        if job.cleaned.contains(&path) {
            continue;
        }
        if let Some(current) = lookup_resource(controller, job, &path).await? {
            if current["target"] != forward["target"] || ownership_changed(&forward, &current) {
                let reason = format!("forward {name}: target or ownership changed");
                if !job.retained.contains(&reason) {
                    job.retained.push(reason);
                }
                job.cleaned.push(path);
                save(controller, job).await?;
                continue;
            }
            if current["deleting"] != true {
                remove(controller, job, &path).await?;
            }
            return Err(unavailable("waiting for port forwarding deletion"));
        }
        job.cleaned.push(path);
        save(controller, job).await?;
    }
    if let Some(vm) = &job.resources.vm {
        let id = vm["id"].as_str().ok_or_else(|| bad("VM id missing"))?;
        let path = format!("/v1/vms/{id}");
        if let Some(current) = lookup_resource(controller, job, &path).await? {
            if !matches!(current["state"].as_str(), Some("stopped" | "failed")) {
                if job.state == "rollback" {
                    call(
                        controller,
                        job,
                        true,
                        Method::POST,
                        &format!("{path}/stop"),
                        Value::Null,
                        "",
                    )
                    .await?;
                    return Err(unavailable("waiting for VM to stop"));
                }
                return Err(conflict("stop VM before deleting"));
            }
            let mut target = if job.delete_snapshots {
                let version = job.snapshot_version.as_deref().ok_or_else(|| conflict("snapshot_set_changed"))?;
                format!("{path}?delete_snapshots=true&snapshot_version={version}")
            } else {
                path
            };
            if job.spec.version_id().is_some() {
                let separator = if target.contains('?') { '&' } else { '?' };
                target.push_str(&format!("{separator}delete_root_volume=true"));
            }
            remove(controller, job, &target).await?;
        }
    }
    let node = job.spec.fields().0.to_owned();
    for (kind, item) in [
        ("raw", job.resources.raw.clone()),
        ("volume", job.resources.volume.clone()),
    ] {
        let Some(item) = item else { continue };
        let name = item["name"]
            .as_str()
            .ok_or_else(|| bad("resource name missing"))?;
        let path = if kind == "raw" {
            format!("/v1/storage/raw/{node}/{name}")
        } else {
            format!("/v1/storage/cephfs/{name}")
        };
        if job.cleaned.contains(&path) {
            continue;
        }
        let Some(current) = lookup_resource(controller, job, &path).await? else {
            job.cleaned.push(path);
            save(controller, job).await?;
            continue;
        };
        if kind == "raw" && current["image_version_id"] != item["image_version_id"] {
            job.retained.push(format!("raw {name}: image version changed"));
            job.cleaned.push(path);
            save(controller, job).await?;
            continue;
        }
        let reference = if kind == "raw" {
            item["path"].as_str().unwrap_or_default().into()
        } else {
            item["export"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| format!("remu-share/{name}"))
        };
        let assigned = {
            let slot = controller.db().await.map_err(internal)?;
            slot.as_ref().unwrap().query_opt("SELECT 1 FROM remu_cluster_vm WHERE cluster=$1 AND (CASE WHEN $2='raw' THEN (node=$3 AND (request->'boot'->>'disk'=$4 OR (request->'boot'->'data_disks') ? $4)) ELSE request->'boot'->>'shared_folder'=$4 END) LIMIT 1",&[&controller.0.name,&kind,&node,&reference]).await.map_err(internal)?.is_some()
        };
        let reason = if ownership_changed(&item, &current) {
            Some("ownership changed".into())
        } else if assigned {
            Some("assigned to another VM".into())
        } else {
            match remove(controller, job, &path).await {
                Ok(()) => None,
                Err(e)
                    if e.0 == StatusCode::CONFLICT
                        && !e.1.contains("in progress")
                        && !e.1.contains("pending") =>
                {
                    Some(e.1)
                }
                Err(e) => return Err(e),
            }
        };
        if let Some(reason) = reason {
            let note = format!("{kind} {name}: {reason}");
            if !job.retained.contains(&note) {
                job.retained.push(note);
            }
        }
        job.cleaned.push(path);
        save(controller, job).await?;
    }
    Ok(())
}
async fn run(controller: &Controller, id: &str) -> Http<()> {
    let mut job = load(controller, id).await?;
    if !matches!(
        job.state.as_str(),
        "queued" | "running" | "deleting" | "rollback"
    ) {
        return Ok(());
    }
    if job.state == "queued" {
        job.state = "running".into();
        save(controller, &job).await?;
    }
    let cleaning = job.is_cleaning();
    let tracking = job.resources.rollout_id.is_some();
    let result = if let Some(rollout) = &job.resources.rollout_id {
        let name = job.spec.fields().1;
        let state = call(controller, &job, false, Method::GET,
            &format!("/v1/service-groups/{name}/rollouts/{rollout}"), Value::Null, "").await;
        match state {
            Ok(state) if state["phase"] == "complete" => Ok(()),
            Ok(state) if state["phase"] == "superseded" => Err(conflict("deployment was rolled back")),
            Ok(state) => {
                job.error = state["error"].as_str().map(str::to_owned);
                return save(controller, &job).await;
            }
            Err(e) => Err(e),
        }
    } else if cleaning {
        cleanup(controller, &mut job).await
    } else {
        create(controller, &mut job).await
    };
    match result {
        // Persist the handoff before polling the rollout on the next pass.
        Ok(()) if !tracking && job.resources.rollout_id.is_some() => {}
        Ok(()) => {
            job.state = match job.state.as_str() {
                "deleting" => "deleted",
                "rollback" => "failed",
                _ => "complete",
            }
            .into();
            job.phase = job.state.clone();
            if job.state != "failed" {
                job.error = None;
            }
        }
        Err(e)
            if e.0.is_server_error()
                || (e.0 == StatusCode::CONFLICT
                    && (e.1.contains("in progress") || e.1.contains("pending"))) =>
        {
            if job.state != "rollback" {
                job.error = Some(e.1);
            }
        }
        Err(e) => {
            job.error = Some(e.1);
            job.state = if cleaning {
                if job.state == "rollback" && job.resources.vm.is_none() {
                    "failed"
                } else {
                    "delete_failed"
                }
            } else if job.resources.rollout_id.is_some() {
                "failed"
            } else if job.spec.kind() == "vm" || job.resources.raw.is_some() {
                "rollback"
            } else {
                "failed"
            }
            .into();
            if job.state == "rollback" {
                job.phase = "cleanup".into();
            }
        }
    }
    save(controller, &job).await
}
