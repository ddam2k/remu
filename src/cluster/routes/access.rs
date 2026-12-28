use super::*;
use axum::body::{Body, to_bytes};
use axum::{
    extract::Request as HttpRequest,
    middleware::Next,
    routing::{patch, put},
};
use serde_json::Value;
use sha2::Digest;
use std::collections::{HashMap, HashSet};
use tokio_postgres::GenericClient;

mod idempotency;
pub(super) mod raw_boot;
pub(in crate::cluster) mod operations;

pub(in crate::cluster) async fn reconcile_operations(
    controller: &Controller,
) -> anyhow::Result<()> {
    operations::reconcile(controller).await
}

pub const ACTOR_HEADER: &str = "x-remu-actor";
pub const ROLE_HEADER: &str = "x-remu-role";
pub const GROUP_HEADER: &str = "x-remu-group";
pub const VIEW_GROUP_HEADER: &str = "x-remu-view-group";
pub const VISIBILITY_HEADER: &str = "x-remu-visibility";

#[derive(Clone, Debug)]
pub(super) struct Actor {
    pub id: String,
    pub admin: bool,
    viewer: bool,
}

#[derive(Clone, Debug)]
pub(super) struct Context {
    pub actor: Actor,
    pub enabled: bool,
    pub group: Option<String>,
    pub view_group: Option<String>,
    pub visibility: String,
    pub members: HashMap<String, String>,
    pub display_name: Option<String>,
    pub disk_name: Option<String>,
}

tokio::task_local! { static CONTEXT: Context; }
tokio::task_local! { static AUDIT_REQUEST_ID: String; }

pub(in crate::cluster) async fn set_audit_context(
    tx: &tokio_postgres::Transaction<'_>,
) -> anyhow::Result<()> {
    let actor = current()
        .map(|ctx| ctx.actor.id)
        .unwrap_or_else(|| "system".into());
    let request_id = AUDIT_REQUEST_ID.try_with(Clone::clone).unwrap_or_default();
    tx.query_one(
        "SELECT set_config('remu.actor',$1,true),set_config('remu.request_id',$2,true)",
        &[&actor, &request_id],
    )
    .await?;
    Ok(())
}

pub(super) fn current() -> Option<Context> {
    CONTEXT.try_with(Clone::clone).ok()
}

fn internal_name(group: &str, kind: &str, name: &str) -> String {
    let hash: String = sha2::Sha256::digest(format!("{group}/{kind}/{name}"))
        .iter()
        .take(16)
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("g-{hash}")
}

fn new_backend_name() -> Http<String> {
    Ok(format!("g-{}", api::random_id().map_err(internal)?))
}

fn forbidden(message: impl Into<String>) -> Error {
    Error(StatusCode::FORBIDDEN, message.into(), None)
}

fn header_value(headers: &HeaderMap, key: &str) -> Http<Option<String>> {
    headers
        .get(key)
        .map(|v| {
            let value = v.to_str().map_err(|_| bad("invalid access header"))?;
            if value.len() > 128 || value.is_empty() || value.chars().any(char::is_control) {
                return Err(bad("invalid access header"));
            }
            Ok(value.to_owned())
        })
        .transpose()
}

impl Actor {
    fn from_headers(headers: &HeaderMap) -> Http<Self> {
        match header_value(headers, ACTOR_HEADER)? {
            Some(id) => {
                let role =
                    header_value(headers, ROLE_HEADER)?.ok_or_else(|| bad("missing actor role"))?;
                if !matches!(role.as_str(), "admin" | "operator" | "viewer" | "user") {
                    return Err(bad("invalid actor role"));
                }
                Ok(Self {
                    id,
                    admin: role == "admin",
                    viewer: role == "viewer",
                })
            }
            None if headers.contains_key(ROLE_HEADER) => Err(bad("missing actor identity")),
            None => Ok(Self {
                id: "system".into(),
                admin: true,
                viewer: false,
            }),
        }
    }
}

async fn memberships(
    client: &impl GenericClient,
    cluster: &str,
    actor: &Actor,
) -> anyhow::Result<HashMap<String, String>> {
    Ok(client
        .query(
            "SELECT group_id,role FROM remu_access_member WHERE cluster=$1 AND user_id=$2",
            &[&cluster, &actor.id],
        )
        .await?
        .into_iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect())
}

pub(super) async fn middleware(
    State(controller): State<Controller>,
    request: HttpRequest,
    next: Next,
) -> Response {
    let request_id = api::random_id().unwrap_or_else(|_| "unavailable".into());
    let mut response = AUDIT_REQUEST_ID
        .scope(request_id.clone(), async {
            match context(&controller, request.headers()).await {
                Ok(ctx) => {
                    CONTEXT
                        .scope(ctx.clone(), async move {
                            let audit = if request.method() != Method::GET {
                                audit_target(
                                    &controller,
                                    &ctx,
                                    request.method(),
                                    request.uri().path(),
                                )
                                .await
                                .ok()
                            } else {
                                None
                            };
                            let response =
                                match idempotency::invoke(&controller, &ctx, request, next).await {
                                    Ok(response) => response,
                                    Err(error) => error.into_response(),
                                };
                            if let Some(audit) = audit {
                                if let Err(error) =
                                    record_audit(&controller, &ctx, audit, response.status()).await
                                {
                                    eprintln!("access audit: {error}");
                                }
                            }
                            response
                        })
                        .await
                }
                Err(error) => {
                    // The gateway-authenticated actor may be denied before a
                    // group context is established. Do not trust a rejected
                    // group header as the event's owner.
                    if auth(&controller,request.headers()).is_ok() && let Ok(actor)=Actor::from_headers(request.headers()) {
                        if let Ok(slot)=controller.db().await {
                            let _=slot.as_ref().unwrap().execute("INSERT INTO remu_access_audit(cluster,actor_id,action,resource,result,request_id) VALUES($1,$2,$3,$4,$5,$6)",&[&controller.0.name,&actor.id,&request.method().as_str(),&request.uri().path(),&i32::from(error.0.as_u16()),&request_id]).await;
                        }
                    }
                    error.into_response()
                },
            }
        })
        .await;
    if let Ok(value) = request_id.parse() {
        response.headers_mut().insert("x-remu-request-id", value);
    }
    response
}

async fn context(controller: &Controller, headers: &HeaderMap) -> Http<Context> {
    auth(controller, headers)?;
    let actor = Actor::from_headers(headers)?;
    let group = header_value(headers, GROUP_HEADER)?;
    let view_group = header_value(headers, VIEW_GROUP_HEADER)?;
    let visibility = header_value(headers, VISIBILITY_HEADER)?.unwrap_or_else(|| "private".into());
    if !matches!(visibility.as_str(), "private" | "group" | "public") {
        return Err(bad("invalid visibility"));
    }
    let slot = controller.read_db().await.map_err(internal)?;
    let client = slot.client();
    let enabled = client
        .query_opt(
            "SELECT 1 FROM remu_access_enabled WHERE cluster=$1",
            &[&controller.0.name],
        )
        .await
        .map_err(internal)?
        .is_some();
    let members = if actor.admin {
        HashMap::new()
    } else {
        memberships(client, &controller.0.name, &actor)
            .await
            .map_err(internal)?
    };
    for selected in [&group, &view_group].into_iter().flatten() {
        if !actor.admin && !members.contains_key(selected) {
            return Err(forbidden("group membership required"));
        }
        if client
            .query_opt(
                "SELECT 1 FROM remu_access_group WHERE cluster=$1 AND id=$2",
                &[&controller.0.name, selected],
            )
            .await
            .map_err(internal)?
            .is_none()
        {
            return Err(missing("group not found"));
        }
    }
    Ok(Context {
        actor,
        enabled,
        group,
        view_group,
        visibility,
        members,
        display_name: None,
        disk_name: None,
    })
}

impl Context {
    fn member(&self, group: &str) -> bool {
        self.members.contains_key(group)
    }
    fn group_admin(&self, group: &str) -> bool {
        self.members
            .get(group)
            .is_some_and(|role| role == "group_admin")
    }
    fn require_admin(&self) -> Http<()> {
        if self.actor.admin {
            Ok(())
        } else {
            Err(forbidden("administrator required"))
        }
    }
    fn require_group(&self, group: &str) -> Http<()> {
        if self.actor.admin || self.member(group) {
            Ok(())
        } else {
            Err(missing("group not found"))
        }
    }
    fn require_group_admin(&self, group: &str) -> Http<()> {
        self.require_group(group)?;
        if self.actor.admin || self.group_admin(group) {
            Ok(())
        } else {
            Err(forbidden("group administrator required"))
        }
    }
}

fn ctx() -> Http<Context> {
    current().ok_or_else(|| forbidden("missing access context"))
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(in crate::cluster) struct Amount {
    pub cpus: i64,
    pub memory_mib: i64,
    pub disk_bytes: i64,
    pub vms: i64,
}

impl Amount {
    fn values(self) -> [i64; 4] {
        [self.cpus, self.memory_mib, self.disk_bytes, self.vms]
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Limits {
    cpus: Option<i64>,
    memory_mib: Option<i64>,
    disk_bytes: Option<i64>,
    vms: Option<i64>,
}

impl Limits {
    fn values(self) -> [Option<i64>; 4] {
        [self.cpus, self.memory_mib, self.disk_bytes, self.vms]
    }
    fn validate(self) -> Http<()> {
        if self.values().into_iter().flatten().any(|value| value < 0) {
            return Err(bad("quota limits must be nonnegative or null"));
        }
        Ok(())
    }
    fn permits(self, used: Amount, reserved: Amount, delta: Amount) -> bool {
        self.values()
            .into_iter()
            .zip(used.values())
            .zip(reserved.values())
            .zip(delta.values())
            .all(|(((limit, allocated), pending), change)| {
                limit.is_none_or(|limit| {
                    i128::from(allocated) + i128::from(pending) + i128::from(change)
                        <= i128::from(limit)
                })
            })
    }
    fn check(self, used: Amount, reserved: Amount, delta: Amount) -> Http<()> {
        if self.permits(used, reserved, delta) {
            return Ok(());
        }
        let mut fields = serde_json::Map::new();
        for ((((name, limit), allocated), pending), change) in
            ["cpus", "memory_mib", "disk_bytes", "vms"]
                .into_iter()
                .zip(self.values())
                .zip(used.values())
                .zip(reserved.values())
                .zip(delta.values())
        {
            if limit.is_some_and(|limit| {
                i128::from(allocated) + i128::from(pending) + i128::from(change) > i128::from(limit)
            }) {
                fields.insert(name.into(), json!({"limit":limit,"allocated":allocated,"reserved":pending,"requested_delta":change,"available":limit.map(|limit|limit.saturating_sub(allocated).saturating_sub(pending).max(0))}));
            }
        }
        Err(Error(
            StatusCode::CONFLICT,
            "quota_exceeded".into(),
            Some(Value::Object(fields)),
        ))
    }
}

#[derive(Serialize, Deserialize)]
struct Group {
    id: String,
    name: String,
    role: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewGroup {
    name: String,
    limits: Limits,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GroupName {
    name: String,
}

fn group_name(name: &str) -> Http<()> {
    if name.trim() != name
        || name.is_empty()
        || name.len() > 100
        || name.chars().any(char::is_control)
    {
        return Err(bad("invalid group name"));
    }
    Ok(())
}

pub(super) fn routes(router: Router<Controller>) -> Router<Controller> {
    router
        .route("/v1/groups", get(groups).post(group_create))
        .route(
            "/v1/groups/{group}",
            get(group_show).patch(group_update).delete(group_delete),
        )
        .route("/v1/groups/{group}/members", get(member_list))
        .route(
            "/v1/groups/{group}/members/{user}",
            put(member_put).delete(member_delete),
        )
        .route(
            "/v1/groups/{group}/quota",
            get(quota_show).put(quota_update),
        )
        .route(
            "/v1/groups/{group}/nodes",
            get(node_policy_show).put(node_policy_update),
        )
        .route(
            "/v1/groups/{group}/network-policy",
            get(network_policy_show).put(network_policy_update),
        )
        .route("/v1/groups/{group}/resources", get(group_resources))
        .route(
            "/v1/groups/{group}/deletion-blockers",
            get(group_deletion_blockers),
        )
        .route(
            "/v1/resources/{kind}/{id}/visibility",
            patch(visibility_update),
        )
        .route(
            "/v1/resources/{kind}/{id}/adopt",
            axum::routing::post(adopt_resource),
        )
        .route(
            "/v1/resources/transfer",
            axum::routing::post(transfer_resources),
        )
        .route(
            "/v1/resources/artifacts",
            get(artifact_list).post(artifact_register),
        )
        .route(
            "/v1/resources/artifacts/{id}",
            get(artifact_show).delete(artifact_unregister),
        )
        .route("/v1/resources/{kind}/{id}/shares", get(shares))
        .route(
            "/v1/resources/{kind}/{id}/shares/targets",
            get(share_targets),
        )
        .route(
            "/v1/resources/{kind}/{id}/shares/{group}",
            put(share_put).delete(share_delete),
        )
        .route("/v1/catalog/resources", get(catalog))
        .route("/v1/access-audit", get(audit_list))
        .route("/v1/operations", get(pending_operations))
        .route("/v1/operations/retry", axum::routing::post(retry_operation))
        .route(
            "/v1/storage/iso/uploads",
            axum::routing::post(begin_iso_upload),
        )
}

async fn pending_operations(State(controller): State<Controller>) -> Http<Json<Value>> {
    ctx()?.require_admin()?;
    let slot = controller.db().await.map_err(internal)?;
    let rows = slot.as_ref().unwrap().query("SELECT r.kind,r.resource_key,r.group_id,r.display_name,r.node,r.deleting,o.operation,o.started_at::text,o.next_attempt::text,o.attempts,o.last_error,o.kind,o.resource_key
        FROM remu_access_resource r LEFT JOIN LATERAL (
            SELECT o.* FROM remu_access_operation o WHERE o.cluster=r.cluster AND
            ((o.kind=r.kind AND o.resource_key=r.resource_key) OR
               (o.kind='vm' AND o.operation='delete' AND o.detail->>'approved'='true' AND
                ((o.detail->'root'->>0=r.kind AND o.detail->'root'->>1=r.resource_key) OR
                 (r.kind='snapshot' AND (o.detail->'snapshots') ? r.resource_key))))
            ORDER BY (o.kind=r.kind AND o.resource_key=r.resource_key) DESC LIMIT 1
        ) o ON true WHERE r.cluster=$1 AND r.pending ORDER BY o.started_at NULLS LAST,r.kind,r.resource_key", &[&controller.0.name]).await.map_err(internal)?;
    Ok(Json(json!(rows.into_iter().map(|row| json!({"kind":row.get::<_,String>(0),"id":row.get::<_,String>(1),"group_id":row.get::<_,String>(2),"name":row.get::<_,String>(3),"node":row.get::<_,Option<String>>(4),"deleting":row.get::<_,bool>(5),"operation":row.get::<_,Option<String>>(6),"started_at":row.get::<_,Option<String>>(7),"next_attempt":row.get::<_,Option<String>>(8),"attempts":row.get::<_,Option<i32>>(9),"last_error":row.get::<_,Option<String>>(10),"operation_kind":row.get::<_,Option<String>>(11),"operation_id":row.get::<_,Option<String>>(12)})).collect::<Vec<_>>())))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RetryOperation {
    kind: String,
    id: String,
}

async fn retry_operation(
    State(controller): State<Controller>,
    Json(body): Json<RetryOperation>,
) -> Http<StatusCode> {
    ctx()?.require_admin()?;
    let (kind, id) = {
        let slot = controller.db().await.map_err(internal)?;
        let row = slot.as_ref().unwrap().query_opt(
            "SELECT kind,resource_key FROM remu_access_operation WHERE cluster=$1 AND ((kind=$2 AND resource_key=$3) OR
             (kind='vm' AND operation='delete' AND detail->>'approved'='true' AND ((detail->'root'->>0=$2 AND detail->'root'->>1=$3) OR ($2='snapshot' AND (detail->'snapshots') ? $3))))
             ORDER BY (kind=$2 AND resource_key=$3) DESC LIMIT 1",
            &[&controller.0.name,&body.kind,&body.id],
        ).await.map_err(internal)?.ok_or_else(|| conflict("operation intent unavailable; inspect the original resource"))?;
        (row.get::<_, String>(0), row.get::<_, String>(1))
    };
    let _guard = operations::lock(&controller, &kind, &id).await?;
    let slot = controller.db().await.map_err(internal)?;
    let changed = slot.as_ref().unwrap().execute("UPDATE remu_access_operation SET next_attempt=clock_timestamp(),started_at=LEAST(started_at,clock_timestamp()-interval '11 seconds') WHERE cluster=$1 AND kind=$2 AND resource_key=$3", &[&controller.0.name,&kind,&id]).await.map_err(internal)?;
    if changed == 0 {
        return Err(conflict(
            "operation intent unavailable; inspect the original resource",
        ));
    }
    Ok(StatusCode::ACCEPTED)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RegisterArtifact {
    name: String,
    node: String,
    path: String,
    size_bytes: i64,
    group_id: String,
    owner_id: String,
    #[serde(default)]
    visibility: Option<String>,
}

async fn artifact_register(
    State(controller): State<Controller>,
    Json(body): Json<RegisterArtifact>,
) -> Http<(StatusCode, Json<Value>)> {
    ctx()?.require_admin()?;
    group_name(&body.name)?;
    let visibility = body.visibility.unwrap_or_else(|| "private".into());
    if !matches!(visibility.as_str(), "private" | "group" | "public") {
        return Err(bad("invalid visibility"));
    }
    if !valid_name(&body.node)
        || !std::path::Path::new(&body.path).is_absolute()
        || body.size_bytes <= 0
    {
        return Err(bad("invalid boot artifact registration"));
    }
    raw_node(&controller, &body.node).await?;
    let key = new_backend_name()?;
    let _operation = operations::lock(&controller, "artifact", &key).await?;
    let mut slot = controller.db().await.map_err(internal)?;
    let tx = slot
        .as_mut()
        .unwrap()
        .transaction()
        .await
        .map_err(internal)?;
    controller.lock(&tx).await.map_err(internal)?;
    ensure_owner(&tx, &controller.0.name, &body.group_id, &body.owner_id).await?;
    let mut item = Resource {
        kind: "artifact".into(),
        key,
        group: body.group_id,
        owner: body.owner_id,
        visibility,
        public_use: false,
        description: String::new(),
        name: body.name,
        node: Some(body.node),
        reference: None,
        amount: Amount {
            disk_bytes: body.size_bytes,
            ..Default::default()
        },
        pending: true,
    };
    reserve_resource(&tx, &controller.0.name, &item).await?;
    operations::begin(
        &tx,
        &controller.0.name,
        &item,
        "create",
        &json!({"path":body.path}),
    )
    .await?;
    tx.commit().await.map_err(internal)?;
    drop(slot);
    import_artifact(&controller, &mut item, &body.path).await?;
    let mut result = json!({"id":item.key,"name":item.key,"path":item.reference,"node":item.node,"size_bytes":body.size_bytes});
    decorate(&mut result, &item, Rights::admin(), false);
    Ok((StatusCode::CREATED, Json(result)))
}

async fn import_artifact(controller: &Controller, item: &mut Resource, path: &str) -> Http<()> {
    let endpoint = raw_node(
        controller,
        item.node
            .as_deref()
            .ok_or_else(|| bad("artifact node required"))?,
    )
    .await?;
    let reply = controller
        .node_request(
            endpoint,
            Method::POST,
            "/v1/node/artifacts/import".into(),
            Bytes::from(
                serde_json::to_vec(&json!({"path":path,"expected_size":item.amount.disk_bytes}))
                    .map_err(internal)?,
            ),
            None,
        )
        .await
        .map_err(internal)?;
    if reply.status.is_client_error() {
        abandon_artifact(controller, item).await?;
        return Err(conflict("boot artifact import failed"));
    }
    if !reply.status.is_success() {
        return Err(unavailable("boot artifact import outcome pending"));
    }
    let artifact: crate::server::artifacts::Artifact =
        serde_json::from_slice(&reply.body).map_err(internal)?;
    if artifact.size != item.amount.disk_bytes as u64 {
        abandon_artifact(controller, item).await?;
        return Err(conflict("boot artifact size differs from reservation"));
    }
    let mut slot = controller.db().await.map_err(internal)?;
    let tx = slot
        .as_mut()
        .unwrap()
        .transaction()
        .await
        .map_err(internal)?;
    controller.lock(&tx).await.map_err(internal)?;
    if tx.query_opt("SELECT 1 FROM remu_access_resource WHERE cluster=$1 AND kind='artifact' AND node=$2 AND reference=$3 AND NOT pending AND resource_key<>$4", &[&controller.0.name,&item.node,&artifact.path,&item.key]).await.map_err(internal)?.is_some() {
        release_resource(&tx, &controller.0.name, "artifact", &item.key).await.map_err(internal)?;
        tx.commit().await.map_err(internal)?;
        return Err(conflict("artifact already registered; share the existing artifact"));
    }
    tx.execute("UPDATE remu_access_resource SET reference=$3,pending=false WHERE cluster=$1 AND kind='artifact' AND resource_key=$2", &[&controller.0.name,&item.key,&artifact.path]).await.map_err(internal)?;
    operations::finish(&tx, &controller.0.name, "artifact", &item.key)
        .await
        .map_err(internal)?;
    item.reference = Some(artifact.path);
    item.pending = false;
    tx.commit().await.map_err(internal)?;
    Ok(())
}

async fn abandon_artifact(controller: &Controller, item: &Resource) -> Http<()> {
    let mut slot = controller.db().await.map_err(internal)?;
    let tx = slot
        .as_mut()
        .unwrap()
        .transaction()
        .await
        .map_err(internal)?;
    controller.lock(&tx).await.map_err(internal)?;
    release_resource(&tx, &controller.0.name, "artifact", &item.key)
        .await
        .map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    Ok(())
}

async fn artifact_list(State(controller): State<Controller>) -> Http<Json<Value>> {
    let context = ctx()?;
    let slot = controller.read_db().await.map_err(internal)?;
    let client = slot.client();
    let records: Vec<_> = client.query(&format!("{RECORD} WHERE cluster=$1 AND kind='artifact' AND NOT pending ORDER BY display_name"), &[&controller.0.name]).await.map_err(internal)?.into_iter().map(Resource::from_row).collect();
    let access = ListAccess::load(client, &controller.0.name, &context, &records).await?;
    let mut items = Vec::new();
    for item in records {
        let permission = access.rights(&item);
        if permission.view && access.visible(&item) {
            let mut value = json!({"id":item.key,"name":item.key,"path":item.reference,"node":item.node,"size_bytes":item.amount.disk_bytes});
            decorate(&mut value, &item, permission, !context.actor.admin);
            if let Some(group) = &context.view_group {
                value["group_use"] = json!(access.group_use(&item, group, permission));
            }
            items.push(value);
        }
    }
    Ok(Json(json!(items)))
}

async fn artifact_show(
    State(controller): State<Controller>,
    Path(id): Path<String>,
) -> Http<Json<Value>> {
    let context = ctx()?;
    let slot = controller.db().await.map_err(internal)?;
    let client = slot.as_ref().unwrap();
    let item = resource(client, &controller.0.name, "artifact", &id)
        .await
        .map_err(internal)?
        .filter(|item| !item.pending)
        .ok_or_else(|| missing("boot artifact not found"))?;
    let permission = rights(client, &controller.0.name, &context, &item)
        .await
        .map_err(internal)?;
    require(permission, Action::View)?;
    let mut value = json!({"id":item.key,"name":item.key,"path":item.reference,"node":item.node,"size_bytes":item.amount.disk_bytes});
    decorate(&mut value, &item, permission, !context.actor.admin);
    Ok(Json(value))
}

async fn artifact_unregister(
    State(controller): State<Controller>,
    Path(id): Path<String>,
) -> Http<StatusCode> {
    unregister_boot(&controller, &id, None).await
}

async fn unregister_boot(controller: &Controller, id: &str, node: Option<&str>) -> Http<StatusCode> {
    let context = ctx()?;
    let mut slot = controller.db().await.map_err(internal)?;
    let tx = slot
        .as_mut()
        .unwrap()
        .transaction()
        .await
        .map_err(internal)?;
    controller.lock(&tx).await.map_err(internal)?;
    let item = resource(&tx, &controller.0.name, "artifact", &id)
        .await
        .map_err(internal)?
        .ok_or_else(|| missing("boot artifact not found"))?;
    if node.is_some() && node != item.node.as_deref() {
        return Err(missing("RAW boot file not found"));
    }
    require(
        rights(&tx, &controller.0.name, &context, &item)
            .await
            .map_err(internal)?,
        Action::Delete,
    )?;
    // Older VMs and captured service templates may predate dependency tracking.
    if has_dependents(&tx, &controller.0.name, &item).await?
        || raw_boot::referenced(&tx, &controller.0.name, item.node.as_deref(), item.reference.as_deref()).await?
    {
        return Err(conflict("resource_in_use"));
    }
    if item.pending {
        return Err(conflict("resource operation pending"));
    }
    idempotency::link(&tx, &controller.0.name, "artifact", &id).await?;
    // Content-addressed node files are also used by the controller boot-file cache.
    release_resource(&tx, &controller.0.name, "artifact", &id)
        .await
        .map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IsoUpload {
    name: String,
    size_bytes: i64,
}

async fn begin_iso_upload(
    State(controller): State<Controller>,
    Json(body): Json<IsoUpload>,
) -> Http<(StatusCode, Json<Value>)> {
    let context = ctx()?;
    if !valid_name(&body.name)
        || !(34816..=16i64 << 30).contains(&body.size_bytes)
        || body.size_bytes % 2048 != 0
    {
        return Err(bad("invalid ISO name or size"));
    }
    let group = context
        .group
        .as_deref()
        .ok_or_else(|| bad("group_id required"))?;
    // Serialize resumable uploads by their current group's display name.
    let logical_name = internal_name(group, "iso", &body.name);
    let _upload = operations::lock(&controller, "iso-name", &logical_name).await?;
    let name = {
        let slot = controller.db().await.map_err(internal)?;
        slot.as_ref().unwrap().query_opt(
            "SELECT resource_key FROM remu_access_resource WHERE cluster=$1 AND kind='iso' AND group_id=$2 AND display_name=$3",
            &[&controller.0.name, &group, &body.name],
        ).await.map_err(internal)?.map(|row| row.get::<_, String>(0))
    }.unwrap_or(new_backend_name()?);
    let _operation = operations::lock(&controller, "iso", &name).await?;
    let item = resource_from(
        &context,
        "iso",
        name.clone(),
        body.name.clone(),
        None,
        Amount {
            disk_bytes: body.size_bytes,
            ..Amount::default()
        },
        true,
    )?;
    {
        let mut slot = controller.db().await.map_err(internal)?;
        let tx = slot
            .as_mut()
            .unwrap()
            .transaction()
            .await
            .map_err(internal)?;
        controller.lock(&tx).await.map_err(internal)?;
        validate_create(&tx, &controller.0.name, &context, group).await?;
        if let Some(existing) = resource(&tx, &controller.0.name, "iso", &name)
            .await
            .map_err(internal)?
        {
            if !existing.pending
                || existing.group != group
                || existing.owner != context.actor.id
                || existing.amount.disk_bytes != body.size_bytes
            {
                return Err(conflict("ISO name already exists"));
            }
        } else {
            reserve_resource(&tx, &controller.0.name, &item).await?;
        }
        idempotency::link(&tx, &controller.0.name, "iso", &name).await?;
        tx.commit().await.map_err(internal)?;
    }
    Ok((
        StatusCode::CREATED,
        Json(json!({"name":name,"display_name":body.name})),
    ))
}

struct AuditTarget {
    group: Option<String>,
    target: Option<String>,
    method: String,
    path: String,
}

async fn audit_target(
    controller: &Controller,
    context: &Context,
    method: &Method,
    path: &str,
) -> anyhow::Result<AuditTarget> {
    let parts: Vec<_> = path.trim_start_matches("/v1/").split('/').collect();
    let mut group = context.group.clone();
    let mut target = None;
    if parts.first() == Some(&"groups") {
        group = parts.get(1).map(|s| (*s).to_owned());
    } else {
        let resource_key = if parts.first() == Some(&"resources") && parts.len() >= 3 {
            if parts.get(3) == Some(&"shares") {
                target = parts.get(4).map(|s| (*s).to_owned());
            }
            route_key(parts[1], parts[2])
                .ok()
                .map(|key| (parts[1], key))
        } else {
            resource_route(&parts).and_then(|(kind, key, _)| key.map(|key| (kind, key)))
        };
        if let Some((kind, key)) = resource_key {
            let slot = controller.db().await?;
            if let Some(item) =
                resource(slot.as_ref().unwrap(), &controller.0.name, kind, &key).await?
            {
                group = Some(item.group);
            }
        }
    }
    Ok(AuditTarget {
        group,
        target,
        method: method.to_string(),
        path: path.to_owned(),
    })
}

async fn record_audit(
    controller: &Controller,
    context: &Context,
    target: AuditTarget,
    status: StatusCode,
) -> anyhow::Result<()> {
    let slot = controller.db().await?;
    let request_id = AUDIT_REQUEST_ID.try_with(Clone::clone).ok();
    slot.as_ref().unwrap().execute("INSERT INTO remu_access_audit(cluster,actor_id,group_id,target_group_id,action,resource,result,request_id) VALUES($1,$2,$3,$4,$5,$6,$7,$8)",&[&controller.0.name,&context.actor.id,&target.group,&target.target,&target.method,&target.path,&i32::from(status.as_u16()),&request_id]).await?;
    Ok(())
}

async fn audit_list(State(controller): State<Controller>) -> Http<Json<Value>> {
    let context = ctx()?;
    let admins: Vec<String> = context
        .members
        .iter()
        .filter(|(_, role)| *role == "group_admin")
        .map(|(group, _)| group.clone())
        .collect();
    let slot = controller.read_db().await.map_err(internal)?;
    let rows=slot.client().query("SELECT id,at::text,actor_id,group_id,target_group_id,action,resource,result,request_id,before_value,after_value,previous_group_id,service_id FROM remu_access_audit WHERE cluster=$1 AND ($2 OR actor_id=$3 OR group_id=ANY($4) OR target_group_id=ANY($4) OR previous_group_id=ANY($4)) ORDER BY id DESC LIMIT 300",&[&controller.0.name,&context.actor.admin,&context.actor.id,&admins]).await.map_err(internal)?;
    let records = rows.into_iter().map(|row| {
        let actor: String = row.get(2);
        let group: Option<String> = row.get(3);
        let target: Option<String> = row.get(4);
        let previous: Option<String> = row.get(11);
        let own = context.actor.admin || actor == context.actor.id || group.as_ref().is_some_and(|id| admins.contains(id));
        let sanitize = |data: Option<Value>| data.map(|mut data| {
            if !context.actor.admin && data["visibility"] == "private" && data["owner_id"].as_str() != Some(context.actor.id.as_str()) {
                if let Some(fields)=data.as_object_mut() { fields.remove("node"); }
            }
            data
        });
        let before = sanitize(row.get::<_, Option<Value>>(9));
        let after = sanitize(row.get::<_, Option<Value>>(10));
        // Recipient and former group administrators see the event, but do not
        // receive another owning group's configuration or ownership payloads.
        json!({"id":row.get::<_,i64>(0),"at":row.get::<_,String>(1),"username":actor,"group_id":group,"target_group_id":target,"action":row.get::<_,String>(5),"resource":row.get::<_,String>(6),"result":row.get::<_,i32>(7).to_string(),"request_id":row.get::<_,Option<String>>(8),"before":if own {before} else {None},"after":if own {after} else {None},"previous_group_id":previous,"service_id":if own {row.get::<_,Option<String>>(12)} else {None}})
    }).collect::<Vec<_>>();
    Ok(Json(json!(records)))
}

async fn groups(State(controller): State<Controller>) -> Http<Json<Value>> {
    let context = ctx()?;
    let slot = controller.read_db().await.map_err(internal)?;
    let rows = slot
        .client()
        .query(
            "SELECT id,name FROM remu_access_group WHERE cluster=$1 ORDER BY name,id",
            &[&controller.0.name],
        )
        .await
        .map_err(internal)?;
    let groups: Vec<Group> = rows
        .into_iter()
        .filter_map(|row| {
            let id: String = row.get(0);
            let role = if context.actor.admin {
                "admin".into()
            } else {
                context.members.get(&id)?.clone()
            };
            Some(Group {
                id,
                name: row.get(1),
                role,
            })
        })
        .collect();
    Ok(Json(json!({"enabled": context.enabled, "groups": groups})))
}

async fn group_create(
    State(controller): State<Controller>,
    Json(body): Json<NewGroup>,
) -> Http<(StatusCode, Json<Group>)> {
    ctx()?.require_admin()?;
    group_name(&body.name)?;
    body.limits.validate()?;
    let id = format!("group-{}", api::random_id().map_err(internal)?);
    let mut slot = controller.db().await.map_err(internal)?;
    let tx = slot
        .as_mut()
        .unwrap()
        .transaction()
        .await
        .map_err(internal)?;
    controller.lock(&tx).await.map_err(internal)?;
    if tx.query_opt("SELECT 1 FROM remu_cluster_vm WHERE cluster=$1 AND request->'boot'->>'shared_folder'='remu-share' LIMIT 1",&[&controller.0.name]).await.map_err(internal)?.is_some() {
        return Err(conflict("detach the common CephFS root from existing VMs before enabling groups"));
    }
    let n = tx.execute("INSERT INTO remu_access_group(cluster,id,name,cpus,memory_mib,disk_bytes,vms) VALUES($1,$2,$3,$4,$5,$6,$7) ON CONFLICT DO NOTHING",
        &[&controller.0.name, &id, &body.name, &body.limits.cpus, &body.limits.memory_mib, &body.limits.disk_bytes, &body.limits.vms]).await.map_err(internal)?;
    if n == 0 {
        return Err(conflict("group name already exists"));
    }
    tx.execute(
        "INSERT INTO remu_access_enabled(cluster) VALUES($1) ON CONFLICT DO NOTHING",
        &[&controller.0.name],
    )
    .await
    .map_err(internal)?;
    idempotency::link(&tx, &controller.0.name, "group", &id).await?;
    tx.commit().await.map_err(internal)?;
    Ok((
        StatusCode::CREATED,
        Json(Group {
            id,
            name: body.name,
            role: "admin".into(),
        }),
    ))
}

async fn group_show(
    State(controller): State<Controller>,
    Path(group): Path<String>,
) -> Http<Json<Group>> {
    let context = ctx()?;
    context.require_group(&group)?;
    let slot = controller.read_db().await.map_err(internal)?;
    let row = slot
        .client()
        .query_opt(
            "SELECT name FROM remu_access_group WHERE cluster=$1 AND id=$2",
            &[&controller.0.name, &group],
        )
        .await
        .map_err(internal)?
        .ok_or_else(|| missing("group not found"))?;
    let role = context
        .members
        .get(&group)
        .cloned()
        .unwrap_or_else(|| "admin".into());
    Ok(Json(Group {
        id: group,
        name: row.get(0),
        role,
    }))
}

async fn group_resources(
    State(controller): State<Controller>,
    Path(group): Path<String>,
) -> Http<Json<Value>> {
    let context = ctx()?;
    context.require_group_admin(&group)?;
    let slot = controller.read_db().await.map_err(internal)?;
    let client = slot.client();
    let items: Vec<_> = client
        .query(
            &format!("{RECORD} WHERE cluster=$1 AND group_id=$2 ORDER BY kind,display_name"),
            &[&controller.0.name, &group],
        )
        .await
        .map_err(internal)?
        .into_iter()
        .map(Resource::from_row)
        .collect();
    let parent_keys: Vec<_> = items
        .iter()
        .filter(|item| item.kind == "snapshot")
        .filter_map(|item| item.reference.clone())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let parents: HashMap<_, _> = client
        .query(
            &format!("{RECORD} WHERE cluster=$1 AND kind='vm' AND resource_key=ANY($2)"),
            &[&controller.0.name, &parent_keys],
        )
        .await
        .map_err(internal)?
        .into_iter()
        .map(Resource::from_row)
        .map(|item| (item.key.clone(), item))
        .collect();
    let access = ListAccess::load(
        client,
        &controller.0.name,
        &context,
        items.iter().chain(parents.values()),
    )
    .await?;
    let allowed = allowed_nodes(client, &controller.0.name, &group).await?;
    let mut result = vec![];
    for mut item in items {
        let parent = if item.kind == "snapshot" {
            parents.get(item.reference.as_deref().unwrap_or_default())
        } else {
            None
        };
        if let Some(parent) = &parent {
            item.visibility = parent.visibility.clone();
            item.description = parent.description.clone();
        } else if item.kind == "snapshot" && !context.actor.admin {
            continue;
        }
        let permission = access.rights(parent.unwrap_or(&item));
        let Some(row) = client.query_opt("SELECT deleting FROM remu_access_resource WHERE cluster=$1 AND kind=$2 AND resource_key=$3", &[&controller.0.name,&item.kind,&item.key]).await.map_err(internal)? else { continue };
        let deleting: bool = row.get(0);
        let state = if deleting {
            "deleting".into()
        } else if item.kind == "vm" {
            client
                .query_opt(
                    "SELECT guest->>'state' FROM remu_cluster_vm WHERE cluster=$1 AND id=$2",
                    &[&controller.0.name, &item.key],
                )
                .await
                .map_err(internal)?
                .map(|row| row.get::<_, String>(0))
                .unwrap_or_else(|| "retained".into())
        } else if item.pending {
            "pending".into()
        } else {
            "allocated".into()
        };
        let id = if item.kind == "raw" {
            item.key.replace('/', ":")
        } else {
            item.key.clone()
        };
        let dependent = has_dependents(client, &controller.0.name, &item).await?;
        let dependencies: Vec<_> = if context.actor.admin {
            client.query("SELECT consumer_kind,consumer_key,target_kind,target_key FROM remu_access_dependency WHERE cluster=$1 AND ((consumer_kind=$2 AND consumer_key=$3) OR (target_kind=$2 AND target_key=$3))", &[&controller.0.name,&item.kind,&item.key]).await.map_err(internal)?.into_iter().map(|row| {
                let consumer_kind:String = row.get(0);
                let consumer_key:String = row.get(1);
                let target_kind:String = row.get(2);
                let target_key:String = row.get(3);
                let id = |kind: &str, key: String| if kind == "raw" { key.replace('/',":") } else { key };
                json!({"consumer_kind":consumer_kind,"consumer_id":id(&consumer_kind,consumer_key),"target_kind":target_kind,"target_id":id(&target_kind,target_key)})
            }).collect()
        } else {
            vec![]
        };
        let snapshot_count = if item.kind == "vm" {
            Some(client.query_one("SELECT count(*) FROM remu_access_resource WHERE cluster=$1 AND kind='snapshot' AND reference=$2", &[&controller.0.name,&item.key]).await.map_err(internal)?.get::<_,i64>(0))
        } else {
            None
        };
        let placement_allowed = match &item.node {
            Some(node) => allowed.as_ref().is_none_or(|nodes| nodes.contains(node)),
            None => true,
        };
        let parent_vm = if item.kind == "snapshot" && context.actor.admin {
            item.reference.clone()
        } else {
            None
        };
        let service_group = if item.kind == "vm" && context.actor.admin {
            client.query_opt("SELECT group_name FROM remu_cluster_service_member WHERE cluster=$1 AND vm_id=$2 AND managed", &[&controller.0.name,&item.key]).await.map_err(internal)?.map(|row|row.get::<_,String>(0))
        } else {
            None
        };
        result.push(json!({"id":id,"kind":item.kind,"name":if permission.view{Some(item.name)}else{None},"group_id":item.group,"owner_id":if permission.view{Some(item.owner)}else{None},"state":state,"permissions":permission,"dependent":dependent,"dependencies":dependencies,"snapshot_count":snapshot_count,"placement_allowed":placement_allowed,"node":if permission.view{item.node}else{None},"visibility":if permission.view{Some(item.visibility)}else{None},"public_use":permission.view && item.public_use,"description":if permission.view{Some(item.description)}else{None},"parent_vm":parent_vm,"service_group":service_group,"amount":item.amount}));
    }
    Ok(Json(json!(result)))
}

async fn group_update(
    State(controller): State<Controller>,
    Path(group): Path<String>,
    Json(body): Json<GroupName>,
) -> Http<Json<Group>> {
    ctx()?.require_admin()?;
    group_name(&body.name)?;
    let mut slot = controller.db().await.map_err(internal)?;
    let tx = slot
        .as_mut()
        .unwrap()
        .transaction()
        .await
        .map_err(internal)?;
    controller.lock(&tx).await.map_err(internal)?;
    let n = tx
        .execute(
            "UPDATE remu_access_group SET name=$3 WHERE cluster=$1 AND id=$2",
            &[&controller.0.name, &group, &body.name],
        )
        .await
        .map_err(|e| conflict(e.to_string()))?;
    if n == 0 {
        return Err(missing("group not found"));
    }
    tx.commit().await.map_err(internal)?;
    Ok(Json(Group {
        id: group,
        name: body.name,
        role: "admin".into(),
    }))
}

async fn deletion_blockers(client: &impl GenericClient, cluster: &str, group: &str) -> Http<Value> {
    let resources: Vec<_> = client.query("SELECT kind,resource_key,display_name,pending FROM remu_access_resource WHERE cluster=$1 AND group_id=$2 ORDER BY kind,resource_key", &[&cluster,&group]).await.map_err(internal)?.into_iter().map(|row| {
        let kind:String=row.get(0);
        let key:String=row.get(1);
        json!({"kind":kind,"id":if kind=="raw"{key.replace('/',":")}else{key},"name":row.get::<_,String>(2),"pending":row.get::<_,bool>(3)})
    }).collect();
    let members: Vec<String> = client.query("SELECT user_id FROM remu_access_member WHERE cluster=$1 AND group_id=$2 ORDER BY user_id", &[&cluster,&group]).await.map_err(internal)?.into_iter().map(|row|row.get(0)).collect();
    let shares: Vec<_> = client.query("SELECT s.kind,s.resource_key,r.display_name,s.permission,r.group_id FROM remu_access_share s JOIN remu_access_resource r ON r.cluster=s.cluster AND r.kind=s.kind AND r.resource_key=s.resource_key WHERE s.cluster=$1 AND s.recipient_group_id=$2 ORDER BY s.kind,s.resource_key", &[&cluster,&group]).await.map_err(internal)?.into_iter().map(|row| {
        let kind:String=row.get(0);
        let key:String=row.get(1);
        json!({"kind":kind,"id":if kind=="raw"{key.replace('/',":")}else{key},"name":row.get::<_,String>(2),"permission":row.get::<_,String>(3),"group_id":row.get::<_,String>(4)})
    }).collect();
    Ok(
        json!({"can_delete":resources.is_empty()&&members.is_empty()&&shares.is_empty(),"resources":resources,"members":members,"incoming_shares":shares}),
    )
}

async fn group_deletion_blockers(
    State(controller): State<Controller>,
    Path(group): Path<String>,
) -> Http<Json<Value>> {
    ctx()?.require_admin()?;
    let slot = controller.read_db().await.map_err(internal)?;
    let client = slot.client();
    if client
        .query_opt(
            "SELECT 1 FROM remu_access_group WHERE cluster=$1 AND id=$2",
            &[&controller.0.name, &group],
        )
        .await
        .map_err(internal)?
        .is_none()
    {
        return Err(missing("group not found"));
    }
    Ok(Json(
        deletion_blockers(client, &controller.0.name, &group).await?,
    ))
}

async fn group_delete(
    State(controller): State<Controller>,
    Path(group): Path<String>,
) -> Http<StatusCode> {
    ctx()?.require_admin()?;
    let mut slot = controller.db().await.map_err(internal)?;
    let tx = slot
        .as_mut()
        .unwrap()
        .transaction()
        .await
        .map_err(internal)?;
    controller.lock(&tx).await.map_err(internal)?;
    let blockers = deletion_blockers(&tx, &controller.0.name, &group).await?;
    if blockers["can_delete"] != true {
        return Err(Error(
            StatusCode::CONFLICT,
            "group_has_dependencies".into(),
            Some(blockers),
        ));
    }
    let n = tx
        .execute(
            "DELETE FROM remu_access_group WHERE cluster=$1 AND id=$2",
            &[&controller.0.name, &group],
        )
        .await
        .map_err(internal)?;
    if n == 0 {
        return Err(missing("group not found"));
    }
    idempotency::link(&tx, &controller.0.name, "group", &group).await?;
    tx.commit().await.map_err(internal)?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Membership {
    role: String,
}

async fn member_list(
    State(controller): State<Controller>,
    Path(group): Path<String>,
) -> Http<Json<Value>> {
    ctx()?.require_group_admin(&group)?;
    let slot = controller.read_db().await.map_err(internal)?;
    let rows = slot.client().query("SELECT user_id,role FROM remu_access_member WHERE cluster=$1 AND group_id=$2 ORDER BY user_id", &[&controller.0.name, &group]).await.map_err(internal)?;
    Ok(Json(json!(
        rows.into_iter()
            .map(|r| json!({"user_id": r.get::<_,String>(0), "role": r.get::<_,String>(1)}))
            .collect::<Vec<_>>()
    )))
}

async fn member_put(
    State(controller): State<Controller>,
    Path((group, user)): Path<(String, String)>,
    Json(body): Json<Membership>,
) -> Http<StatusCode> {
    let context = ctx()?;
    context.require_group_admin(&group)?;
    if !matches!(body.role.as_str(), "member" | "group_admin")
        || user.is_empty()
        || user.len() > 128
    {
        return Err(bad("invalid membership"));
    }
    let mut slot = controller.db().await.map_err(internal)?;
    let tx = slot
        .as_mut()
        .unwrap()
        .transaction()
        .await
        .map_err(internal)?;
    controller.lock(&tx).await.map_err(internal)?;
    if !context.actor.admin {
        let roles = memberships(&tx, &controller.0.name, &context.actor)
            .await
            .map_err(internal)?;
        if roles.get(&group).is_none_or(|role| role != "group_admin") || body.role != "member" || tx.query_opt("SELECT 1 FROM remu_access_member WHERE cluster=$1 AND group_id=$2 AND user_id=$3 AND role='group_admin'", &[&controller.0.name,&group,&user]).await.map_err(internal)?.is_some() {
            return Err(forbidden("only administrators may manage group administrators"));
        }
    }
    if tx
        .query_opt(
            "SELECT 1 FROM remu_access_group WHERE cluster=$1 AND id=$2",
            &[&controller.0.name, &group],
        )
        .await
        .map_err(internal)?
        .is_none()
    {
        return Err(missing("group not found"));
    }
    tx.execute("INSERT INTO remu_access_member(cluster,group_id,user_id,role) VALUES($1,$2,$3,$4) ON CONFLICT(cluster,group_id,user_id) DO UPDATE SET role=excluded.role", &[&controller.0.name,&group,&user,&body.role]).await.map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn member_delete(
    State(controller): State<Controller>,
    Path((group, user)): Path<(String, String)>,
) -> Http<StatusCode> {
    let context = ctx()?;
    context.require_group_admin(&group)?;
    let mut slot = controller.db().await.map_err(internal)?;
    let tx = slot
        .as_mut()
        .unwrap()
        .transaction()
        .await
        .map_err(internal)?;
    controller.lock(&tx).await.map_err(internal)?;
    if !context.actor.admin {
        let roles = memberships(&tx, &controller.0.name, &context.actor)
            .await
            .map_err(internal)?;
        if roles.get(&group).is_none_or(|role| role != "group_admin") || tx.query_opt("SELECT 1 FROM remu_access_member WHERE cluster=$1 AND group_id=$2 AND user_id=$3 AND role='group_admin'", &[&controller.0.name,&group,&user]).await.map_err(internal)?.is_some() {
            return Err(forbidden("only administrators may manage group administrators"));
        }
    }
    tx.execute(
        "DELETE FROM remu_access_member WHERE cluster=$1 AND group_id=$2 AND user_id=$3",
        &[&controller.0.name, &group, &user],
    )
    .await
    .map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn quota(
    client: &impl GenericClient,
    cluster: &str,
    group: &str,
) -> Http<(Limits, Amount, Amount)> {
    let row = client.query_opt("SELECT cpus,memory_mib,disk_bytes,vms FROM remu_access_group WHERE cluster=$1 AND id=$2", &[&cluster,&group]).await.map_err(internal)?.ok_or_else(|| missing("group not found"))?;
    let limits = Limits {
        cpus: row.get(0),
        memory_mib: row.get(1),
        disk_bytes: row.get(2),
        vms: row.get(3),
    };
    let row = client.query_one("SELECT COALESCE(sum(cpus) FILTER(WHERE NOT pending),0)::bigint, COALESCE(sum(memory_mib) FILTER(WHERE NOT pending),0)::bigint, COALESCE(sum(disk_bytes) FILTER(WHERE NOT pending),0)::bigint, COALESCE(sum(vms) FILTER(WHERE NOT pending),0)::bigint, COALESCE(sum(cpus) FILTER(WHERE pending),0)::bigint, COALESCE(sum(memory_mib) FILTER(WHERE pending),0)::bigint, COALESCE(sum(disk_bytes) FILTER(WHERE pending),0)::bigint, COALESCE(sum(vms) FILTER(WHERE pending),0)::bigint FROM remu_access_resource WHERE cluster=$1 AND group_id=$2", &[&cluster,&group]).await.map_err(internal)?;
    Ok((
        limits,
        Amount {
            cpus: row.get(0),
            memory_mib: row.get(1),
            disk_bytes: row.get(2),
            vms: row.get(3),
        },
        Amount {
            cpus: row.get(4),
            memory_mib: row.get(5),
            disk_bytes: row.get(6),
            vms: row.get(7),
        },
    ))
}

fn quota_response((limits, used, pending): (Limits, Amount, Amount)) -> Value {
    let field = |limit: Option<i64>, allocated: i64, reserved: i64| json!({"limit":limit,"allocated":allocated,"reserved":reserved,"available":limit.map(|limit| limit.saturating_sub(allocated).saturating_sub(reserved).max(0))});
    json!({"cpus":field(limits.cpus,used.cpus,pending.cpus),"memory_mib":field(limits.memory_mib,used.memory_mib,pending.memory_mib),"disk_bytes":field(limits.disk_bytes,used.disk_bytes,pending.disk_bytes),"vms":field(limits.vms,used.vms,pending.vms)})
}

async fn quota_show(
    State(controller): State<Controller>,
    Path(group): Path<String>,
) -> Http<Json<Value>> {
    ctx()?.require_group(&group)?;
    let slot = controller.read_db().await.map_err(internal)?;
    Ok(Json(quota_response(
        quota(slot.client(), &controller.0.name, &group).await?,
    )))
}

async fn quota_update(
    State(controller): State<Controller>,
    Path(group): Path<String>,
    Json(limits): Json<Limits>,
) -> Http<Json<Value>> {
    ctx()?.require_admin()?;
    limits.validate()?;
    let mut slot = controller.db().await.map_err(internal)?;
    let tx = slot
        .as_mut()
        .unwrap()
        .transaction()
        .await
        .map_err(internal)?;
    controller.lock(&tx).await.map_err(internal)?;
    let (_, used, pending) = quota(&tx, &controller.0.name, &group).await?;
    limits.check(used, pending, Amount::default())?;
    tx.execute("UPDATE remu_access_group SET cpus=$3,memory_mib=$4,disk_bytes=$5,vms=$6 WHERE cluster=$1 AND id=$2", &[&controller.0.name,&group,&limits.cpus,&limits.memory_mib,&limits.disk_bytes,&limits.vms]).await.map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    Ok(Json(quota_response((limits, used, pending))))
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct NodePolicy {
    mode: String,
    node_ids: Vec<String>,
}

pub(in crate::cluster) async fn allowed_nodes(
    client: &impl GenericClient,
    cluster: &str,
    group: &str,
) -> Http<Option<HashSet<String>>> {
    let row = client
        .query_opt(
            "SELECT all_nodes FROM remu_access_group WHERE cluster=$1 AND id=$2",
            &[&cluster, &group],
        )
        .await
        .map_err(internal)?
        .ok_or_else(|| missing("group not found"))?;
    if row.get::<_, bool>(0) {
        return Ok(None);
    }
    Ok(Some(
        client
            .query(
                "SELECT node FROM remu_access_node WHERE cluster=$1 AND group_id=$2",
                &[&cluster, &group],
            )
            .await
            .map_err(internal)?
            .into_iter()
            .map(|r| r.get(0))
            .collect(),
    ))
}

async fn node_policy_show(
    State(controller): State<Controller>,
    Path(group): Path<String>,
) -> Http<Json<NodePolicy>> {
    ctx()?.require_group(&group)?;
    let slot = controller.read_db().await.map_err(internal)?;
    Ok(Json(
        match allowed_nodes(slot.client(), &controller.0.name, &group).await? {
            None => NodePolicy {
                mode: "all".into(),
                node_ids: vec![],
            },
            Some(nodes) => {
                let mut node_ids: Vec<_> = nodes.into_iter().collect();
                node_ids.sort();
                NodePolicy {
                    mode: "selected".into(),
                    node_ids,
                }
            }
        },
    ))
}

async fn node_policy_update(
    State(controller): State<Controller>,
    Path(group): Path<String>,
    Json(body): Json<NodePolicy>,
) -> Http<Json<NodePolicy>> {
    ctx()?.require_admin()?;
    let all = match body.mode.as_str() {
        "all" if body.node_ids.is_empty() => true,
        "selected" if !body.node_ids.is_empty() => false,
        _ => return Err(bad("invalid node assignment mode")),
    };
    let mut slot = controller.db().await.map_err(internal)?;
    let tx = slot
        .as_mut()
        .unwrap()
        .transaction()
        .await
        .map_err(internal)?;
    controller.lock(&tx).await.map_err(internal)?;
    let mut seen = HashSet::new();
    for node in &body.node_ids {
        if !seen.insert(node)
            || tx
                .query_opt(
                    "SELECT 1 FROM remu_cluster_node WHERE cluster=$1 AND name=$2",
                    &[&controller.0.name, node],
                )
                .await
                .map_err(internal)?
                .is_none()
        {
            return Err(bad("unknown or duplicate node"));
        }
    }
    if !all && tx.query_opt("SELECT 1 FROM remu_access_resource WHERE cluster=$1 AND group_id=$2 AND pending AND node IS NOT NULL AND NOT(node=ANY($3))", &[&controller.0.name,&group,&body.node_ids]).await.map_err(internal)?.is_some() { return Err(conflict("node_has_pending_creation")); }
    let n = tx
        .execute(
            "UPDATE remu_access_group SET all_nodes=$3 WHERE cluster=$1 AND id=$2",
            &[&controller.0.name, &group, &all],
        )
        .await
        .map_err(internal)?;
    if n == 0 {
        return Err(missing("group not found"));
    }
    tx.execute(
        "DELETE FROM remu_access_node WHERE cluster=$1 AND group_id=$2",
        &[&controller.0.name, &group],
    )
    .await
    .map_err(internal)?;
    for node in &body.node_ids {
        tx.execute(
            "INSERT INTO remu_access_node(cluster,group_id,node) VALUES($1,$2,$3)",
            &[&controller.0.name, &group, node],
        )
        .await
        .map_err(internal)?;
    }
    tx.commit().await.map_err(internal)?;
    Ok(Json(body))
}

#[derive(Clone, Debug)]
pub(in crate::cluster) struct Resource {
    pub kind: String,
    pub key: String,
    pub group: String,
    pub owner: String,
    pub visibility: String,
    pub public_use: bool,
    pub name: String,
    pub description: String,
    pub node: Option<String>,
    pub reference: Option<String>,
    pub amount: Amount,
    pub pending: bool,
}

const RECORD: &str = "SELECT kind,resource_key,group_id,owner_id,visibility,display_name,node,reference,cpus,memory_mib,disk_bytes,vms,pending,description,public_use FROM remu_access_resource";

impl Resource {
    fn from_row(r: tokio_postgres::Row) -> Self {
        Self {
            kind: r.get(0),
            key: r.get(1),
            group: r.get(2),
            owner: r.get(3),
            visibility: r.get(4),
            public_use: r.get(14),
            name: r.get(5),
            node: r.get(6),
            reference: r.get(7),
            amount: Amount {
                cpus: r.get(8),
                memory_mib: r.get(9),
                disk_bytes: r.get(10),
                vms: r.get(11),
            },
            pending: r.get(12),
            description: r.get(13),
        }
    }

    fn supports_public_use(&self) -> bool {
        self.kind == "raw" || (self.kind == "network" && self.key == "default")
    }
}

pub(in crate::cluster) async fn resource(
    client: &impl GenericClient,
    cluster: &str,
    kind: &str,
    key: &str,
) -> anyhow::Result<Option<Resource>> {
    Ok(client
        .query_opt(
            &format!("{RECORD} WHERE cluster=$1 AND kind=$2 AND resource_key=$3"),
            &[&cluster, &kind, &key],
        )
        .await?
        .map(Resource::from_row))
}

#[derive(Clone, Copy, Debug, Default, Serialize)]
pub(super) struct Rights {
    pub view: bool,
    pub use_resource: bool,
    pub manage: bool,
    pub delete: bool,
    pub control: bool,
    pub stop: bool,
    pub share: bool,
}

impl Rights {
    fn admin() -> Self {
        Self {
            view: true,
            use_resource: true,
            manage: true,
            delete: true,
            control: true,
            stop: true,
            share: true,
        }
    }
}

async fn rights(
    client: &impl GenericClient,
    cluster: &str,
    context: &Context,
    item: &Resource,
) -> anyhow::Result<Rights> {
    if context.actor.admin {
        return Ok(Rights::admin());
    }
    let members = memberships(client, cluster, &context.actor).await?;
    let shares = if item.visibility != "private" {
        client.query("SELECT recipient_group_id,permission FROM remu_access_share WHERE cluster=$1 AND kind=$2 AND resource_key=$3", &[&cluster,&item.kind,&item.key]).await?
            .into_iter().map(|row| (row.get(0), row.get(1))).collect()
    } else {
        Vec::new()
    };
    Ok(resource_rights(context, item, &members, &shares))
}

fn resource_rights(
    context: &Context,
    item: &Resource,
    members: &HashMap<String, String>,
    shares: &[(String, String)],
) -> Rights {
    if context.actor.admin {
        return Rights::admin();
    }
    let member = members.contains_key(&item.group);
    let owner = context.actor.id == item.owner
        && member
        && !(item.kind == "network" && item.key == "default");
    let group_admin = members
        .get(&item.group)
        .is_some_and(|role| role == "group_admin");
    let shared = item.visibility != "private";
    let mut view = item.public_use || owner || (shared && member);
    let mut use_resource = item.public_use || owner;
    if shared {
        for (group, permission) in shares {
            if members.contains_key(group) {
                view = true;
                use_resource |= permission == "use";
            }
        }
    }
    if item.kind == "network" && item.key == "default" {
        return Rights {
            view,
            use_resource: use_resource && shared,
            manage: false,
            delete: false,
            control: false,
            stop: false,
            share: false,
        };
    }
    Rights {
        view,
        use_resource,
        manage: owner,
        delete: owner || group_admin,
        control: use_resource || (shared && group_admin),
        stop: use_resource || group_admin,
        share: shared && (owner || group_admin),
    }
}

#[derive(Clone, Copy)]
enum Action {
    View,
    Use,
    Manage,
    Delete,
    Control,
    Stop,
    Share,
}

fn permits(rights: Rights, action: Action) -> bool {
    match action {
        Action::View => rights.view,
        Action::Use => rights.use_resource,
        Action::Manage => rights.manage,
        Action::Delete => rights.delete,
        Action::Control => rights.control,
        Action::Stop => rights.stop,
        Action::Share => rights.share,
    }
}

fn require(rights: Rights, action: Action) -> Http<()> {
    if permits(rights, action) {
        Ok(())
    } else if !rights.view {
        Err(missing("resource not found"))
    } else {
        Err(forbidden("resource operation is not permitted"))
    }
}

pub(super) async fn check_resource(
    controller: &Controller,
    kind: &str,
    key: &str,
    action: &str,
) -> Http<Option<Resource>> {
    let context = ctx()?;
    let slot = controller.db().await.map_err(internal)?;
    let client = slot.as_ref().unwrap();
    let item = resource(client, &controller.0.name, kind, key)
        .await
        .map_err(internal)?;
    if !context.enabled || context.actor.admin {
        return Ok(item);
    }
    let Some(item) = item else {
        return Err(missing("resource not found"));
    };
    let allowed = match action {
        "use" => Action::Use,
        "manage" => Action::Manage,
        "delete" => Action::Delete,
        "stop" => Action::Stop,
        "control" => Action::Control,
        "share" => Action::Share,
        _ => Action::View,
    };
    require(
        rights(client, &controller.0.name, &context, &item)
            .await
            .map_err(internal)?,
        allowed,
    )?;
    Ok(Some(item))
}

pub(super) async fn watch_vm(controller: Controller, vm: String, context: Option<Context>) {
    watch_resource(controller, "vm", vm, context, Action::Use).await;
}

pub(super) async fn watch_export(controller: Controller, key: String, context: Option<Context>) {
    watch_resource(controller, "raw", key, context, Action::Manage).await;
}

pub(super) async fn watch_rbd(controller: Controller, key: String, context: Option<Context>) {
    watch_resource(controller, "rbd", key, context, Action::Manage).await;
}

async fn watch_resource(
    controller: Controller,
    kind: &str,
    key: String,
    context: Option<Context>,
    action: Action,
) {
    let Some(mut context) = context else {
        std::future::pending::<()>().await;
        return;
    };
    if context.actor.admin {
        std::future::pending::<()>().await;
        return;
    }
    loop {
        tokio::time::sleep(Duration::from_secs(2)).await;
        let result = async {
            let slot = controller.db().await?;
            let client = slot.as_ref().unwrap();
            context.enabled = client
                .query_opt(
                    "SELECT 1 FROM remu_access_enabled WHERE cluster=$1",
                    &[&controller.0.name],
                )
                .await?
                .is_some();
            if !context.enabled {
                return Ok::<bool, anyhow::Error>(true);
            }
            context.members = memberships(client, &controller.0.name, &context.actor).await?;
            let Some(item) = resource(client, &controller.0.name, kind, &key).await? else {
                return Ok(false);
            };
            Ok(permits(
                rights(client, &controller.0.name, &context, &item).await?,
                action,
            ))
        };
        if !tokio::time::timeout(Duration::from_secs(2), result)
            .await
            .is_ok_and(|result| result.unwrap_or(false))
        {
            return;
        }
    }
}

pub(in crate::cluster) async fn reserve_resource(
    client: &impl GenericClient,
    cluster: &str,
    item: &Resource,
) -> Http<()> {
    let (limits, allocated, pending) = quota(client, cluster, &item.group).await?;
    limits.check(allocated, pending, item.amount)?;
    let n = client.execute("INSERT INTO remu_access_resource(cluster,kind,resource_key,group_id,owner_id,visibility,display_name,node,reference,cpus,memory_mib,disk_bytes,vms,pending,public_use) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15) ON CONFLICT DO NOTHING", &[&cluster,&item.kind,&item.key,&item.group,&item.owner,&item.visibility,&item.name,&item.node,&item.reference,&item.amount.cpus,&item.amount.memory_mib,&item.amount.disk_bytes,&item.amount.vms,&item.pending,&item.public_use]).await.map_err(internal)?;
    if n == 0 {
        return Err(conflict("resource name already exists"));
    }
    Ok(())
}

pub(in crate::cluster) async fn release_resource(
    client: &impl GenericClient,
    cluster: &str,
    kind: &str,
    key: &str,
) -> anyhow::Result<()> {
    if kind == "artifact" {
        client.execute(
            "DELETE FROM remu_cluster_raw_boot WHERE cluster=$1 AND id=$2 AND grouped",
            &[&cluster, &key],
        ).await?;
    }
    client
        .execute(
            "DELETE FROM remu_access_resource WHERE cluster=$1 AND kind=$2 AND resource_key=$3",
            &[&cluster, &kind, &key],
        )
        .await?;
    Ok(())
}

pub(super) async fn adjustment(
    client: &impl GenericClient,
    cluster: &str,
    item: &Resource,
    amount: Amount,
) -> Http<()> {
    let (limits, allocated, pending) = quota(client, cluster, &item.group).await?;
    let difference = Amount {
        cpus: amount.cpus - item.amount.cpus,
        memory_mib: amount.memory_mib - item.amount.memory_mib,
        disk_bytes: amount.disk_bytes - item.amount.disk_bytes,
        vms: amount.vms - item.amount.vms,
    };
    limits.check(allocated, pending, difference)?;
    client.execute("UPDATE remu_access_resource SET cpus=$4,memory_mib=$5,disk_bytes=$6,vms=$7 WHERE cluster=$1 AND kind=$2 AND resource_key=$3", &[&cluster,&item.kind,&item.key,&amount.cpus,&amount.memory_mib,&amount.disk_bytes,&amount.vms]).await.map_err(internal)?;
    Ok(())
}

pub(super) async fn validate_create(
    client: &impl GenericClient,
    cluster: &str,
    context: &Context,
    group: &str,
) -> Http<()> {
    if !context.actor.admin
        && !memberships(client, cluster, &context.actor)
            .await
            .map_err(internal)?
            .contains_key(group)
    {
        return Err(forbidden("group membership required"));
    }
    Ok(())
}

fn resource_from(
    context: &Context,
    kind: &str,
    key: String,
    name: String,
    node: Option<String>,
    amount: Amount,
    pending: bool,
) -> Http<Resource> {
    Ok(Resource {
        kind: kind.into(),
        key,
        group: context
            .group
            .clone()
            .ok_or_else(|| bad("group_id required"))?,
        owner: context.actor.id.clone(),
        visibility: context.visibility.clone(),
        public_use: false,
        description: String::new(),
        name,
        node,
        reference: None,
        amount,
        pending,
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Visibility {
    visibility: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    public_use: Option<bool>,
}

fn route_key(kind: &str, id: &str) -> Http<String> {
    if kind == "raw" {
        return id
            .split_once(':')
            .map(|(node, name)| format!("{node}/{name}"))
            .ok_or_else(|| bad("RAW ID must contain the node"));
    }
    Ok(id.to_owned())
}

async fn visibility_update(
    State(controller): State<Controller>,
    Path((kind, id)): Path<(String, String)>,
    Json(body): Json<Visibility>,
) -> Http<StatusCode> {
    if kind == "snapshot" {
        return Err(bad("snapshot visibility follows its VM"));
    }
    let context = ctx()?;
    if !matches!(body.visibility.as_str(), "private" | "group" | "public")
        || body.description.len() > 4096
    {
        return Err(bad("invalid visibility settings"));
    }
    let key = route_key(&kind, &id)?;
    let mut slot = controller.db().await.map_err(internal)?;
    let tx = slot
        .as_mut()
        .unwrap()
        .transaction()
        .await
        .map_err(internal)?;
    controller.lock(&tx).await.map_err(internal)?;
    let item = resource(&tx, &controller.0.name, &kind, &key)
        .await
        .map_err(internal)?
        .ok_or_else(|| missing("resource not found"))?;
    require(
        rights(&tx, &controller.0.name, &context, &item)
            .await
            .map_err(internal)?,
        Action::Manage,
    )?;
    if item.pending {
        return Err(conflict("resource operation pending"));
    }
    if body.public_use == Some(true) && (body.visibility != "public" || !item.supports_public_use())
    {
        return Err(bad(
            "public use requires a public RAW image or default network",
        ));
    }
    let public_use = body.visibility == "public" && body.public_use.unwrap_or(item.public_use);
    if body.visibility == "private" {
        if shared_dependencies(&tx, &controller.0.name, &item, None).await?
            || (item.public_use
                && item.kind == "network"
                && item.key == "default"
                && has_dependents(&tx, &controller.0.name, &item).await?)
        {
            return Err(conflict("share_in_use"));
        }
        tx.execute(
            "DELETE FROM remu_access_share WHERE cluster=$1 AND kind=$2 AND resource_key=$3",
            &[&controller.0.name, &kind, &key],
        )
        .await
        .map_err(internal)?;
    } else if item.public_use
        && !public_use
        && public_dependencies_without_share(&tx, &controller.0.name, &item).await?
    {
        return Err(conflict("share_in_use"));
    }
    tx.execute("UPDATE remu_access_resource SET visibility=$4,description=$5,public_use=$6 WHERE cluster=$1 AND kind=$2 AND resource_key=$3", &[&controller.0.name,&kind,&key,&body.visibility,&body.description,&public_use]).await.map_err(internal)?;
    if kind == "vm" {
        tx.execute("UPDATE remu_access_resource SET visibility=$3,description=$4 WHERE cluster=$1 AND kind='snapshot' AND reference=$2", &[&controller.0.name,&key,&body.visibility,&body.description]).await.map_err(internal)?;
    }
    tx.commit().await.map_err(internal)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn shares(
    State(controller): State<Controller>,
    Path((kind, id)): Path<(String, String)>,
) -> Http<Json<Value>> {
    if kind == "snapshot" {
        return Err(bad("snapshot sharing follows its VM"));
    }
    let context = ctx()?;
    let key = route_key(&kind, &id)?;
    let slot = controller.db().await.map_err(internal)?;
    let client = slot.as_ref().unwrap();
    let item = resource(client, &controller.0.name, &kind, &key)
        .await
        .map_err(internal)?
        .ok_or_else(|| missing("resource not found"))?;
    require(
        rights(client, &controller.0.name, &context, &item)
            .await
            .map_err(internal)?,
        Action::Share,
    )?;
    let rows = client.query("SELECT s.recipient_group_id,s.permission,g.name FROM remu_access_share s JOIN remu_access_group g ON g.cluster=s.cluster AND g.id=s.recipient_group_id WHERE s.cluster=$1 AND s.kind=$2 AND s.resource_key=$3", &[&controller.0.name,&kind,&key]).await.map_err(internal)?;
    Ok(Json(json!(rows.into_iter().map(|r| json!({"group_id":r.get::<_,String>(0),"permission":r.get::<_,String>(1),"name":r.get::<_,String>(2)})).collect::<Vec<_>>())))
}

async fn share_targets(
    State(controller): State<Controller>,
    Path((kind, id)): Path<(String, String)>,
) -> Http<Json<Value>> {
    if kind == "snapshot" {
        return Err(bad("snapshot sharing follows its VM"));
    }
    let context = ctx()?;
    let key = route_key(&kind, &id)?;
    let slot = controller.db().await.map_err(internal)?;
    let client = slot.as_ref().unwrap();
    let item = resource(client, &controller.0.name, &kind, &key)
        .await
        .map_err(internal)?
        .ok_or_else(|| missing("resource not found"))?;
    require(
        rights(client, &controller.0.name, &context, &item)
            .await
            .map_err(internal)?,
        Action::Share,
    )?;
    let rows = client
        .query(
            "SELECT id,name FROM remu_access_group WHERE cluster=$1 ORDER BY name",
            &[&controller.0.name],
        )
        .await
        .map_err(internal)?;
    Ok(Json(json!(
        rows.into_iter()
            .map(|row| json!({"id":row.get::<_,String>(0),"name":row.get::<_,String>(1)}))
            .collect::<Vec<_>>()
    )))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Share {
    permission: String,
}

async fn share_put(
    State(controller): State<Controller>,
    Path((kind, id, group)): Path<(String, String, String)>,
    Json(body): Json<Share>,
) -> Http<StatusCode> {
    if !matches!(body.permission.as_str(), "view" | "use") {
        return Err(bad("invalid share permission"));
    }
    change_share(&controller, &kind, &id, &group, Some(&body.permission)).await
}

async fn share_delete(
    State(controller): State<Controller>,
    Path((kind, id, group)): Path<(String, String, String)>,
) -> Http<StatusCode> {
    change_share(&controller, &kind, &id, &group, None).await
}

async fn change_share(
    controller: &Controller,
    kind: &str,
    id: &str,
    group: &str,
    permission: Option<&str>,
) -> Http<StatusCode> {
    if kind == "snapshot" {
        return Err(bad("snapshot sharing follows its VM"));
    }
    let context = ctx()?;
    let key = route_key(kind, id)?;
    let mut slot = controller.db().await.map_err(internal)?;
    let tx = slot
        .as_mut()
        .unwrap()
        .transaction()
        .await
        .map_err(internal)?;
    controller.lock(&tx).await.map_err(internal)?;
    let item = resource(&tx, &controller.0.name, kind, &key)
        .await
        .map_err(internal)?
        .ok_or_else(|| missing("resource not found"))?;
    require(
        rights(&tx, &controller.0.name, &context, &item)
            .await
            .map_err(internal)?,
        Action::Share,
    )?;
    if item.pending {
        return Err(conflict("resource operation pending"));
    }
    if item.visibility == "private" {
        return Err(conflict("change visibility before sharing"));
    }
    if !item.public_use
        && permission != Some("use")
        && shared_dependencies(&tx, &controller.0.name, &item, Some(group)).await?
    {
        return Err(conflict("share_in_use"));
    }
    if let Some(permission) = permission {
        if tx
            .query_opt(
                "SELECT 1 FROM remu_access_group WHERE cluster=$1 AND id=$2",
                &[&controller.0.name, &group],
            )
            .await
            .map_err(internal)?
            .is_none()
        {
            return Err(missing("group not found"));
        }
        tx.execute("INSERT INTO remu_access_share(cluster,kind,resource_key,recipient_group_id,permission) VALUES($1,$2,$3,$4,$5) ON CONFLICT(cluster,kind,resource_key,recipient_group_id) DO UPDATE SET permission=excluded.permission", &[&controller.0.name,&kind,&key,&group,&permission]).await.map_err(internal)?;
    } else {
        tx.execute("DELETE FROM remu_access_share WHERE cluster=$1 AND kind=$2 AND resource_key=$3 AND recipient_group_id=$4", &[&controller.0.name,&kind,&key,&group]).await.map_err(internal)?;
    }
    tx.commit().await.map_err(internal)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn shared_dependencies(
    client: &impl GenericClient,
    cluster: &str,
    item: &Resource,
    recipient: Option<&str>,
) -> Http<bool> {
    Ok(client.query_opt("SELECT 1 FROM remu_access_dependency d JOIN remu_access_resource r ON r.cluster=d.cluster AND r.kind=d.consumer_kind AND r.resource_key=d.consumer_key WHERE d.cluster=$1 AND ((d.target_kind=$2 AND d.target_key=$3) OR ($2='vm' AND d.target_kind='snapshot' AND EXISTS(SELECT 1 FROM remu_access_resource s WHERE s.cluster=d.cluster AND s.kind='snapshot' AND s.resource_key=d.target_key AND s.reference=$3))) AND ($4::text IS NULL OR r.group_id=$4) AND (r.group_id<>$5 OR r.owner_id<>$6) LIMIT 1",&[&cluster,&item.kind,&item.key,&recipient,&item.group,&item.owner]).await.map_err(internal)?.is_some())
}

// Revoking public use may leave existing consumers authorized by their owner
// relationship or an explicit use share. Reject only revocations that would
// invalidate a recorded dependency.
async fn public_dependencies_without_share(
    client: &impl GenericClient,
    cluster: &str,
    item: &Resource,
) -> Http<bool> {
    let default_network = item.kind == "network" && item.key == "default";
    Ok(client
        .query_opt(
            "SELECT 1 FROM remu_access_dependency d JOIN remu_access_resource r
         ON r.cluster=d.cluster AND r.kind=d.consumer_kind AND r.resource_key=d.consumer_key
         WHERE d.cluster=$1 AND d.target_kind=$2 AND d.target_key=$3
           AND ($4 OR r.group_id<>$5 OR r.owner_id<>$6)
           AND NOT EXISTS (SELECT 1 FROM remu_access_share s
               WHERE s.cluster=d.cluster AND s.kind=d.target_kind AND s.resource_key=d.target_key
                 AND s.recipient_group_id=r.group_id AND s.permission='use') LIMIT 1",
            &[
                &cluster,
                &item.kind,
                &item.key,
                &default_network,
                &item.group,
                &item.owner,
            ],
        )
        .await
        .map_err(internal)?
        .is_some())
}

pub(super) async fn has_dependents(
    client: &impl GenericClient,
    cluster: &str,
    item: &Resource,
) -> Http<bool> {
    Ok(client.query_opt("SELECT 1 FROM remu_access_dependency WHERE cluster=$1 AND target_kind=$2 AND target_key=$3 LIMIT 1",&[&cluster,&item.kind,&item.key]).await.map_err(internal)?.is_some())
}

async fn set_dependencies(
    client: &impl GenericClient,
    cluster: &str,
    kind: &str,
    key: &str,
    references: &[(String, String)],
) -> Http<()> {
    client.execute("DELETE FROM remu_access_dependency WHERE cluster=$1 AND consumer_kind=$2 AND consumer_key=$3",&[&cluster,&kind,&key]).await.map_err(internal)?;
    for (target_kind, target_key) in references {
        client.execute("INSERT INTO remu_access_dependency(cluster,consumer_kind,consumer_key,target_kind,target_key) VALUES($1,$2,$3,$4,$5) ON CONFLICT DO NOTHING",&[&cluster,&kind,&key,target_kind,target_key]).await.map_err(internal)?;
    }
    Ok(())
}

async fn catalog(State(controller): State<Controller>) -> Http<Json<Value>> {
    let context = ctx()?;
    let slot = controller.read_db().await.map_err(internal)?;
    let client = slot.client();
    let items: Vec<_> = client.query(&format!("{RECORD} WHERE cluster=$1 AND visibility='public' AND NOT pending AND (kind<>'vm' OR vms>0) AND kind<>'snapshot' ORDER BY display_name"), &[&controller.0.name]).await.map_err(internal)?.into_iter().map(Resource::from_row).collect();
    let access = ListAccess::load(client, &controller.0.name, &context, &items).await?;
    let mut records = Vec::new();
    for item in items {
        let mut value = json!({"kind":item.kind,"name":item.name,"description":item.description,"public_use":item.public_use});
        if access.rights(&item).view {
            let page = match item.kind.as_str() {
                "vm" => Some("vms"),
                "network" => Some("networks"),
                "router" => Some("routers"),
                "forward" => Some("network-forwards"),
                "service_group" => Some("service-groups"),
                _ => None,
            };
            if let Some(page) = page {
                value["detail_url"] = json!(format!("/{page}/{}", item.key));
            } else if matches!(
                item.kind.as_str(),
                "raw" | "rbd" | "cephfs" | "iso" | "artifact"
            ) {
                value["detail_url"] = json!(format!(
                    "/storage?kind={}&resource={}&node={}",
                    item.kind,
                    item.key,
                    item.node.as_deref().unwrap_or_default()
                ));
            } else if matches!(item.kind.as_str(), "ingress" | "certificate") {
                value["detail_url"] = json!(format!(
                    "/ingresses?kind={}&resource={}",
                    item.kind, item.key
                ));
            }
        }
        records.push(value);
    }
    Ok(Json(json!(records)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Adoption {
    group_id: String,
    owner_id: String,
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    quota_bytes: Option<i64>,
}

async fn ensure_owner(
    client: &impl GenericClient,
    cluster: &str,
    group: &str,
    owner: &str,
) -> Http<()> {
    if client
        .query_opt(
            "SELECT 1 FROM remu_access_member WHERE cluster=$1 AND group_id=$2 AND user_id=$3",
            &[&cluster, &group, &owner],
        )
        .await
        .map_err(internal)?
        .is_none()
    {
        return Err(bad("target owner must be a member of the target group"));
    }
    Ok(())
}

async fn adopt_resource(
    State(controller): State<Controller>,
    Path((kind, id)): Path<(String, String)>,
    Json(body): Json<Adoption>,
) -> Http<StatusCode> {
    ctx()?.require_admin()?;
    let key = route_key(&kind, &id)?;
    if kind == "snapshot" {
        return adopt_legacy_snapshots(&controller, &id, body).await;
    }
    let _operation = operations::lock(&controller, &kind, &key).await?;
    let mut item = Resource {
        kind: kind.clone(),
        key: key.clone(),
        group: body.group_id.clone(),
        owner: body.owner_id.clone(),
        visibility: "private".into(),
        public_use: false,
        description: String::new(),
        name: body.display_name.unwrap_or_else(|| id.clone()),
        node: None,
        reference: None,
        amount: Amount::default(),
        pending: false,
    };
    let mut snapshots = Vec::new();
    let mut vm_request = None;
    let mut raw_base = None;
    let mut service_snapshot = None;
    match kind.as_str() {
        "vm" => {
            let slot = controller.db().await.map_err(internal)?;
            let row=slot.as_ref().unwrap().query_opt("SELECT guest,node,name,request FROM remu_cluster_vm WHERE cluster=$1 AND id=$2",&[&controller.0.name,&id]).await.map_err(internal)?.ok_or_else(||missing("VM not found"))?;
            let guest: Guest = serde_json::from_value(row.get(0)).map_err(internal)?;
            item.node = Some(row.get(1));
            if item.name == id {
                item.name = row.get(2);
            }
            item.amount = Amount {
                cpus: i64::from(guest.cpus.unwrap_or(0)),
                memory_mib: i64::from(guest.memory_mib.unwrap_or(0)),
                vms: 1,
                ..Amount::default()
            };
            vm_request =
                Some(serde_json::from_value::<crate::api::Request>(row.get(3)).map_err(internal)?);
            drop(slot);
            snapshots = all_snapshots(&controller)
                .await?
                .into_iter()
                .filter(|snapshot| snapshot.vm_id == id)
                .collect();
            if snapshots
                .iter()
                .any(|snapshot| snapshot.state == api::SnapshotState::Saving)
            {
                return Err(conflict("snapshot capture is pending"));
            }
        }
        "raw" => {
            let (node, name) = key
                .split_once('/')
                .ok_or_else(|| bad("RAW identifier required"))?;
            if !valid_name(node) || !valid_name(name) {
                return Err(bad("invalid RAW identifier"));
            }
            let endpoint = raw_node(&controller, node).await?;
            let result = controller
                .node_request(
                    endpoint,
                    Method::GET,
                    format!("/v1/node/storage/raw/{name}"),
                    Bytes::new(),
                    None,
                )
                .await
                .map_err(internal)?;
            if !result.status.is_success() {
                return Err(missing("RAW volume not found"));
            }
            let value: Value = serde_json::from_slice(&result.body).map_err(internal)?;
            item.node = Some(node.into());
            if item.name == id {
                item.name = name.into();
            }
            item.amount.disk_bytes = value["size_bytes"]
                .as_i64()
                .ok_or_else(|| internal("missing disk size"))?;
            item.reference = value["path"].as_str().map(str::to_owned);
            if let Some(base) = value["overlay_base"]
                .as_str()
                .filter(|base| !base.is_empty())
            {
                raw_base = Some(if value["snapshot_base"] == true {
                    ("snapshot".to_owned(), base.to_owned())
                } else {
                    ("raw".to_owned(), format!("{node}/{base}"))
                });
            }
        }
        "rbd" => {
            let name = id.clone();
            let image = tokio::task::spawn_blocking(move || crate::rbd::managed_image(&name))
                .await
                .map_err(internal)?
                .map_err(internal)?;
            let value = serde_json::to_value(image).map_err(internal)?;
            item.amount.disk_bytes = value["size_bytes"]
                .as_i64()
                .ok_or_else(|| internal("missing disk size"))?;
            item.reference = value["uri"].as_str().map(str::to_owned);
        }
        "iso" | "cephfs" => {
            let response = if kind == "iso" {
                iso_proxy(&controller, Some(&id), "", Method::GET, Bytes::new()).await?
            } else {
                cephfs_proxy(&controller, Some(&id), Method::GET, Bytes::new()).await?
            };
            if !response.status().is_success() {
                return Err(missing("storage resource not found"));
            }
            let value: Value = serde_json::from_slice(
                &to_bytes(response.into_body(), 1 << 20)
                    .await
                    .map_err(internal)?,
            )
            .map_err(internal)?;
            if kind == "iso" {
                item.amount.disk_bytes = value["size_bytes"]
                    .as_i64()
                    .ok_or_else(|| internal("missing ISO size"))?;
                item.reference = value["path"].as_str().map(str::to_owned);
            } else {
                item.amount.disk_bytes = body
                    .quota_bytes
                    .filter(|bytes| *bytes > 0)
                    .ok_or_else(|| bad("CephFS quota_bytes is required"))?;
                item.reference = value["export"].as_str().map(str::to_owned);
            }
        }
        "network" | "router" | "forward" | "ingress" | "certificate" | "service_group" => {
            let table = match kind.as_str() {
                "network" => "remu_cluster_network",
                "router" => "remu_cluster_router",
                "forward" => "remu_cluster_forward",
                "ingress" => "remu_cluster_ingress",
                "certificate" => "remu_cluster_ingress_certificate",
                _ => "remu_cluster_service_group",
            };
            let slot = controller.db().await.map_err(internal)?;
            if kind == "service_group" {
                let row = slot.as_ref().unwrap().query_opt("SELECT config FROM remu_cluster_service_group WHERE cluster=$1 AND name=$2", &[&controller.0.name,&id]).await.map_err(internal)?.ok_or_else(|| missing("resource not found"))?;
                let config: Value = row.get(0);
                let service: ServiceGroupConfig =
                    serde_json::from_value(config.clone()).map_err(internal)?;
                drop(slot);
                let demand = if service.snapshot_id.is_empty() {
                    None
                } else {
                    let source = raw_node(&controller, &service.source_node).await?;
                    Some(
                        controller
                            .snapshot_demand(&source, &service.snapshot_id)
                            .await
                            .map_err(internal)?,
                    )
                };
                service_snapshot = Some((config, demand));
            } else if slot
                .as_ref()
                .unwrap()
                .query_opt(
                    &format!("SELECT 1 FROM {table} WHERE cluster=$1 AND name=$2"),
                    &[&controller.0.name, &id],
                )
                .await
                .map_err(internal)?
                .is_none()
            {
                return Err(missing("resource not found"));
            }
        }
        _ => return Err(bad("resource type requires a storage-specific migration")),
    }
    group_name(&item.name)?;
    let mut slot = controller.db().await.map_err(internal)?;
    let tx = slot
        .as_mut()
        .unwrap()
        .transaction()
        .await
        .map_err(internal)?;
    controller.lock(&tx).await.map_err(internal)?;
    if item.kind == "network" && item.key == "default" {
        item.owner = "system".into();
    } else {
        ensure_owner(&tx, &controller.0.name, &item.group, &item.owner).await?;
    }
    if let Some(node) = &item.node {
        if allowed_nodes(&tx, &controller.0.name, &item.group)
            .await?
            .is_some_and(|nodes| !nodes.contains(node))
        {
            return Err(forbidden("node_not_allowed"));
        }
    }
    let mut context = ctx()?;
    context.group = Some(item.group.clone());
    let references = if let Some(request) = vm_request {
        vm_references(
            &tx,
            &controller.0.name,
            &context,
            &item.group,
            &request,
            item.node.as_deref(),
        )
        .await?
    } else if matches!(
        kind.as_str(),
        "router" | "forward" | "ingress" | "service_group"
    ) {
        let table = match kind.as_str() {
            "router" => "remu_cluster_router",
            "forward" => "remu_cluster_forward",
            "ingress" => "remu_cluster_ingress",
            _ => "remu_cluster_service_group",
        };
        let row = tx
            .query_opt(
                &format!("SELECT config FROM {table} WHERE cluster=$1 AND name=$2"),
                &[&controller.0.name, &id],
            )
            .await
            .map_err(internal)?
            .ok_or_else(|| missing("resource not found"))?;
        let mut config: Value = row.get(0);
        let mut demand = None;
        if kind == "service_group" {
            if tx.query_opt("SELECT 1 FROM remu_cluster_service_member m LEFT JOIN remu_access_resource r ON r.cluster=m.cluster AND r.kind='vm' AND r.resource_key=m.vm_id WHERE m.cluster=$1 AND m.group_name=$2 AND m.managed AND (r.group_id IS DISTINCT FROM $3 OR r.owner_id IS DISTINCT FROM $4) LIMIT 1",&[&controller.0.name,&id,&item.group,&item.owner]).await.map_err(internal)?.is_some() {
                return Err(conflict("adopt service members into the same group and owner first"));
            }
            // Existing members already carry compute and disk allocations.
            // New members will pass the normal service admission check.
            let (inspected, inspected_demand) = service_snapshot
                .ok_or_else(|| unavailable("service template inspection unavailable"))?;
            if config != inspected {
                return Err(conflict("service group changed during adoption"));
            }
            config["autoscale"]["min"] = json!(0);
            demand = inspected_demand;
        }
        validate_named_references(
            &tx,
            &controller.0.name,
            &context,
            &item.group,
            &item.kind,
            &config,
            demand,
        )
        .await?
    } else if let Some((kind, key)) = raw_base {
        let target = resource(&tx, &controller.0.name, &kind, &key)
            .await
            .map_err(internal)?
            .ok_or_else(|| conflict("adopt RAW overlay base first"))?;
        if target.pending || target.node != item.node {
            return Err(conflict("RAW overlay base is unavailable on this node"));
        }
        let permission_target = if kind == "snapshot" {
            resource(
                &tx,
                &controller.0.name,
                "vm",
                target.reference.as_deref().unwrap_or_default(),
            )
            .await
            .map_err(internal)?
            .ok_or_else(|| conflict("snapshot owner is unknown"))?
        } else {
            target
        };
        group_can_use(
            &tx,
            &controller.0.name,
            &permission_target,
            &item.group,
            &context,
        )
        .await?;
        vec![(kind, key)]
    } else {
        vec![]
    };
    if kind == "cephfs" {
        item.pending = true;
    }
    reserve_resource(&tx, &controller.0.name, &item).await?;
    set_dependencies(&tx, &controller.0.name, &item.kind, &item.key, &references).await?;
    if kind == "vm" && tx.query_opt(
        "SELECT 1 FROM remu_cluster_service_member WHERE cluster=$1 AND vm_id=$2 AND NOT managed
         UNION ALL SELECT 1 FROM remu_cluster_service_group WHERE cluster=$1 AND config->>'source_vm_id'=$2 LIMIT 1",
        &[&controller.0.name, &item.key],
    ).await.map_err(internal)?.is_some() {
        return Err(conflict("detach this VM from service groups before assigning ownership"));
    }
    if kind == "vm"
        && let Some(row) = tx.query_opt("SELECT m.group_name FROM remu_cluster_service_member m
            JOIN remu_access_resource s ON s.cluster=m.cluster AND s.kind='service_group' AND s.resource_key=m.group_name
            WHERE m.cluster=$1 AND m.vm_id=$2 AND m.managed", &[&controller.0.name, &item.key]).await.map_err(internal)?
        && !service_members_match(&tx, &controller.0.name, &row.get::<_, String>(0)).await.map_err(internal)? {
        return Err(conflict("service member ownership must match the service group"));
    }
    if kind == "cephfs" {
        operations::begin(
            &tx,
            &controller.0.name,
            &item,
            "update",
            &json!({"cephfs_adopt":true}),
        )
        .await?;
    }
    for snapshot in snapshots {
        reserve_resource(
            &tx,
            &controller.0.name,
            &Resource {
                kind: "snapshot".into(),
                key: snapshot.id.clone(),
                group: item.group.clone(),
                owner: item.owner.clone(),
                visibility: item.visibility.clone(),
                public_use: false,
                description: String::new(),
                name: snapshot.id,
                node: Some(snapshot.node),
                reference: Some(id.clone()),
                amount: Amount {
                    disk_bytes: i64::try_from(snapshot.stored_bytes).map_err(internal)?,
                    ..Amount::default()
                },
                pending: false,
            },
        )
        .await?;
    }
    tx.commit().await.map_err(internal)?;
    drop(slot);
    if kind == "cephfs" {
        operations::adopt_cephfs_quota(&controller, &item).await?;
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn adopt_legacy_snapshots(
    controller: &Controller,
    id: &str,
    body: Adoption,
) -> Http<StatusCode> {
    let snapshots = all_snapshots(controller).await?;
    let selected = snapshots
        .iter()
        .find(|snapshot| snapshot.id == id)
        .ok_or_else(|| missing("snapshot not found"))?;
    if selected.vm_id.is_empty() || !valid_name(&selected.vm_id) {
        return Err(conflict(
            "snapshot has no verifiable originating VM identity",
        ));
    }
    let vm = &selected.vm_id;
    let _vm_operation = operations::lock(controller, "vm", vm).await?;
    let mut snapshot_locks = Vec::new();
    let mut ids: Vec<_> = snapshots
        .iter()
        .filter(|snapshot| &snapshot.vm_id == vm)
        .map(|snapshot| snapshot.id.as_str())
        .collect();
    ids.sort_unstable();
    for id in ids {
        snapshot_locks.push(operations::lock(controller, "snapshot", id).await?);
    }
    // Read the authoritative catalog again after locking the ownership units.
    let confirmed = all_snapshots(controller).await?;
    if !confirmed
        .iter()
        .any(|snapshot| snapshot.id == selected.id && &snapshot.vm_id == vm)
    {
        return Err(conflict("snapshot changed during adoption"));
    }
    let cluster = &controller.0.name;
    let mut slot = controller.db().await.map_err(internal)?;
    let tx = slot
        .as_mut()
        .unwrap()
        .transaction()
        .await
        .map_err(internal)?;
    controller.lock(&tx).await.map_err(internal)?;
    ensure_owner(&tx, cluster, &body.group_id, &body.owner_id).await?;
    let parent = if let Some(parent) = resource(&tx, cluster, "vm", vm).await.map_err(internal)? {
        if parent.pending || parent.group != body.group_id || parent.owner != body.owner_id {
            return Err(conflict("snapshot must inherit the existing VM ownership"));
        }
        parent
    } else {
        if tx
            .query_opt(
                "SELECT 1 FROM remu_cluster_vm WHERE cluster=$1 AND id=$2",
                &[cluster, vm],
            )
            .await
            .map_err(internal)?
            .is_some()
        {
            return Err(conflict("adopt the originating VM first"));
        }
        let name = body.display_name.unwrap_or_else(|| {
            if selected.vm_name.is_empty() {
                vm.clone()
            } else {
                selected.vm_name.clone()
            }
        });
        group_name(&name)?;
        let parent = Resource {
            kind: "vm".into(),
            key: vm.clone(),
            group: body.group_id,
            owner: body.owner_id,
            visibility: "private".into(),
            public_use: false,
            description: String::new(),
            name,
            node: Some(selected.node.clone()),
            reference: None,
            amount: Amount::default(),
            pending: false,
        };
        reserve_resource(&tx, cluster, &parent).await?;
        parent
    };
    let allowed = allowed_nodes(&tx, cluster, &parent.group).await?;
    for snapshot in confirmed.iter().filter(|snapshot| &snapshot.vm_id == vm) {
        if snapshot.state == api::SnapshotState::Saving
            || allowed
                .as_ref()
                .is_some_and(|nodes| !nodes.contains(&snapshot.node))
        {
            return Err(conflict("snapshot is pending or outside the group's nodes"));
        }
        if let Some(existing) = resource(&tx, cluster, "snapshot", &snapshot.id)
            .await
            .map_err(internal)?
        {
            if existing.reference.as_deref() != Some(vm)
                || existing.group != parent.group
                || existing.owner != parent.owner
            {
                return Err(conflict("existing snapshot ownership differs from its VM"));
            }
            continue;
        }
        reserve_resource(
            &tx,
            cluster,
            &Resource {
                kind: "snapshot".into(),
                key: snapshot.id.clone(),
                group: parent.group.clone(),
                owner: parent.owner.clone(),
                visibility: parent.visibility.clone(),
                public_use: false,
                description: parent.description.clone(),
                name: snapshot.id.clone(),
                node: Some(snapshot.node.clone()),
                reference: Some(vm.clone()),
                amount: Amount {
                    disk_bytes: i64::try_from(snapshot.stored_bytes).map_err(internal)?,
                    ..Amount::default()
                },
                pending: false,
            },
        )
        .await?;
    }
    tx.commit().await.map_err(internal)?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TransferId {
    kind: String,
    id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Transfer {
    resource_ids: Vec<TransferId>,
    target_group_id: String,
    target_owner_id: String,
}

async fn transfer_resources(
    State(controller): State<Controller>,
    Json(body): Json<Transfer>,
) -> Http<StatusCode> {
    ctx()?.require_admin()?;
    if body.resource_ids.is_empty() || body.resource_ids.len() > 100 {
        return Err(bad("select 1–100 resources"));
    }
    let mut slot = controller.db().await.map_err(internal)?;
    let tx = slot
        .as_mut()
        .unwrap()
        .transaction()
        .await
        .map_err(internal)?;
    controller.lock(&tx).await.map_err(internal)?;
    let cluster = &controller.0.name;
    let allowed = allowed_nodes(&tx, cluster, &body.target_group_id).await?;
    let mut items = HashMap::new();
    for selected in body.resource_ids {
        if selected.kind == "snapshot" {
            return Err(bad("transfer the originating VM instead"));
        }
        let key = route_key(&selected.kind, &selected.id)?;
        let item = resource(&tx, cluster, &selected.kind, &key)
            .await
            .map_err(internal)?
            .ok_or_else(|| missing("resource not found"))?;
        if item.kind == "service_group" {
            if tx
                .query_opt(
                    "SELECT 1 FROM remu_cluster_service_member m LEFT JOIN remu_access_resource r
                ON r.cluster=m.cluster AND r.kind='vm' AND r.resource_key=m.vm_id
                WHERE m.cluster=$1 AND m.group_name=$2 AND m.managed AND r.resource_key IS NULL LIMIT 1",
                    &[cluster, &key],
                )
                .await
                .map_err(internal)?
                .is_some()
            {
                return Err(conflict("register all service members before transfer"));
            }
            let members = tx.query(&format!("{RECORD} WHERE cluster=$1 AND kind='vm' AND resource_key IN (SELECT vm_id FROM remu_cluster_service_member WHERE cluster=$1 AND group_name=$2 AND managed)"),&[cluster,&key]).await.map_err(internal)?;
            for row in members {
                let member = Resource::from_row(row);
                for row in tx
                    .query(
                        &format!("{RECORD} WHERE cluster=$1 AND kind='snapshot' AND reference=$2"),
                        &[cluster, &member.key],
                    )
                    .await
                    .map_err(internal)?
                {
                    let snapshot = Resource::from_row(row);
                    items.insert((snapshot.kind.clone(), snapshot.key.clone()), snapshot);
                }
                items.insert((member.kind.clone(), member.key.clone()), member);
            }
        }
        if item.kind == "vm" {
            for row in tx
                .query(
                    &format!("{RECORD} WHERE cluster=$1 AND kind='snapshot' AND reference=$2"),
                    &[cluster, &key],
                )
                .await
                .map_err(internal)?
            {
                let snapshot = Resource::from_row(row);
                items.insert((snapshot.kind.clone(), snapshot.key.clone()), snapshot);
            }
        }
        items.insert((item.kind.clone(), item.key.clone()), item);
    }
    if items
        .values()
        .any(|item| item.kind != "network" || item.key != "default")
    {
        ensure_owner(&tx, cluster, &body.target_group_id, &body.target_owner_id).await?;
    }
    for item in items.values() {
        if item.pending {
            return Err(conflict("resource operation pending"));
        }
        if matches!(item.kind.as_str(), "vm" | "raw")
            && item
                .node
                .as_ref()
                .is_some_and(|node| allowed.as_ref().is_some_and(|nodes| !nodes.contains(node)))
        {
            return Err(forbidden("node_not_allowed"));
        }
        if item.kind == "network" && item.key == "default" {
            continue; // Infrastructure grants remain explicit and unchanged.
        }
        if item.kind == "vm" {
            if let Some(row) = tx.query_opt(
                "SELECT group_name FROM remu_cluster_service_member WHERE cluster=$1 AND vm_id=$2 AND managed",
                &[cluster, &item.key],
            ).await.map_err(internal)? {
                let service: String = row.get(0);
                if !items.contains_key(&("service_group".into(), service)) {
                    return Err(conflict("transfer the owning service group instead"));
                }
            }
        }
        // Validate the permissions of every attachment after the proposed transfer.
        if item.group != body.target_group_id || item.owner != body.target_owner_id {
            let rows=tx.query("SELECT consumer_kind,consumer_key,target_kind,target_key FROM remu_access_dependency WHERE cluster=$1 AND ((consumer_kind=$2 AND consumer_key=$3) OR (target_kind=$2 AND target_key=$3))",&[cluster,&item.kind,&item.key]).await.map_err(internal)?;
            for row in rows {
                let consumer = (row.get::<_, String>(0), row.get::<_, String>(1));
                let target = (row.get::<_, String>(2), row.get::<_, String>(3));
                let current_consumer = resource(&tx, cluster, &consumer.0, &consumer.1)
                    .await
                    .map_err(internal)?
                    .ok_or_else(|| conflict("attachment consumer unavailable"))?;
                let mut current_target = resource(&tx, cluster, &target.0, &target.1)
                    .await
                    .map_err(internal)?
                    .ok_or_else(|| conflict("attachment target unavailable"))?;
                if current_target.kind == "snapshot" {
                    current_target = resource(
                        &tx,
                        cluster,
                        "vm",
                        current_target.reference.as_deref().unwrap_or_default(),
                    )
                    .await
                    .map_err(internal)?
                    .ok_or_else(|| conflict("snapshot owner unavailable"))?;
                }
                let consumer_moved = items.contains_key(&consumer);
                let target_moved =
                    items.contains_key(&(current_target.kind.clone(), current_target.key.clone()));
                let (consumer_group, consumer_owner) = if consumer_moved {
                    (&body.target_group_id, &body.target_owner_id)
                } else {
                    (&current_consumer.group, &current_consumer.owner)
                };
                let (target_group, target_owner) = if target_moved {
                    (&body.target_group_id, &body.target_owner_id)
                } else {
                    (&current_target.group, &current_target.owner)
                };
                if consumer_group == target_group && consumer_owner == target_owner {
                    continue;
                }
                let shared = current_target.public_use || current_target.visibility != "private"
                    && tx.query_opt("SELECT 1 FROM remu_access_share WHERE cluster=$1 AND kind=$2 AND resource_key=$3 AND recipient_group_id=$4 AND permission='use'",&[cluster,&current_target.kind,&current_target.key,consumer_group]).await.map_err(internal)?.is_some();
                if !shared || current_consumer.pending || current_target.pending {
                    return Err(conflict(
                        "transfer connected resources together or grant the destination group use permission",
                    ));
                }
            }
        }
    }
    let (limits, allocated, reserved) = quota(&tx, cluster, &body.target_group_id).await?;
    let total = items
        .values()
        .filter(|item| item.group != body.target_group_id)
        .try_fold(Amount::default(), |sum, item| {
            Some(Amount {
                cpus: sum.cpus.checked_add(item.amount.cpus)?,
                memory_mib: sum.memory_mib.checked_add(item.amount.memory_mib)?,
                disk_bytes: sum.disk_bytes.checked_add(item.amount.disk_bytes)?,
                vms: sum.vms.checked_add(item.amount.vms)?,
            })
        })
        .ok_or_else(|| conflict("quota_exceeded"))?;
    limits.check(allocated, reserved, total)?;
    for item in items.values() {
        if item.kind == "network" && item.key == "default" {
            tx.execute("UPDATE remu_access_resource SET group_id=$3,owner_id='system' WHERE cluster=$1 AND kind='network' AND resource_key=$2", &[cluster,&item.key,&body.target_group_id]).await.map_err(internal)?;
            continue;
        }
        tx.execute("UPDATE remu_access_resource SET group_id=$4,owner_id=$5 WHERE cluster=$1 AND kind=$2 AND resource_key=$3",&[cluster,&item.kind,&item.key,&body.target_group_id,&body.target_owner_id]).await.map_err(|_|conflict("resource name already exists in target group"))?;
    }
    tx.commit().await.map_err(internal)?;
    Ok(StatusCode::NO_CONTENT)
}

pub(in crate::cluster) async fn service_members_match(
    client: &impl GenericClient,
    cluster: &str,
    service: &str,
) -> anyhow::Result<bool> {
    Ok(client.query_opt("SELECT 1 FROM remu_cluster_service_member m
        LEFT JOIN remu_access_resource v ON v.cluster=m.cluster AND v.kind='vm' AND v.resource_key=m.vm_id
        LEFT JOIN remu_access_resource s ON s.cluster=m.cluster AND s.kind='service_group' AND s.resource_key=m.group_name
        WHERE m.cluster=$1 AND m.group_name=$2 AND m.managed
          AND (v.group_id IS DISTINCT FROM s.group_id OR v.owner_id IS DISTINCT FROM s.owner_id) LIMIT 1",
        &[&cluster, &service]).await?.is_none())
}

fn decorate(value: &mut Value, item: &Resource, rights: Rights, restricted: bool) {
    if let Some(object) = value.as_object_mut() {
        if restricted && !rights.use_resource && !rights.manage {
            object.retain(|key, _| {
                matches!(
                    key.as_str(),
                    "id" | "name" | "format"
                        | "state"
                        | "cpus"
                        | "memory_mib"
                        | "disk_bytes"
                        | "size_bytes"
                        | "kind"
                        | "ready"
                        | "vm_type"
                        | "vm_id"
                )
            });
        }
        object.insert("display_name".into(), json!(item.name));
        if item.kind == "vm" && object.contains_key("name") {
            object.insert("name".into(), json!(item.name));
        }
        object.insert("group_id".into(), json!(item.group));
        object.insert("owner_id".into(), json!(item.owner));
        object.insert("visibility".into(), json!(item.visibility));
        object.insert("public_use".into(), json!(item.public_use));
        object.insert("description".into(), json!(item.description));
        object.insert("permissions".into(), json!(rights));
    }
}

fn decorate_snapshot(value: &mut Value, parent: &Resource, permission: Rights, restricted: bool) {
    if restricted && !permission.use_resource && !permission.manage {
        if let Some(fields) = value.as_object_mut() {
            fields.retain(|key, _| {
                matches!(
                    key.as_str(),
                    "id" | "vm_id" | "state" | "type" | "stored_bytes" | "created_at_unix_ms"
                )
            });
        }
    }
    if let Some(fields) = value.as_object_mut() {
        fields.insert("vm_name".into(), json!(parent.name));
        fields.insert("group_id".into(), json!(parent.group));
        fields.insert("owner_id".into(), json!(parent.owner));
        fields.insert("visibility".into(), json!(parent.visibility));
        fields.insert("permissions".into(), json!(permission));
    }
}

fn restrict_vm_control_response(value: &mut Value, permission: Rights) {
    if permission.use_resource || permission.manage {
        return;
    }
    if let Some(fields) = value.as_object_mut() {
        fields.retain(|key, _| {
            matches!(key.as_str(), "id" | "state")
                || (permission.view
                    && matches!(key.as_str(), "name" | "cpus" | "memory_mib" | "disk_bytes"))
        });
    }
}

async fn rewrite_response(
    response: Response,
    operation: impl AsyncFnOnce(&mut Value) -> Http<()>,
) -> Http<Response> {
    if !response.status().is_success() || response.status() == StatusCode::NO_CONTENT {
        return Ok(response);
    }
    let (mut parts, body) = response.into_parts();
    if !parts
        .headers
        .get(header::CONTENT_TYPE)
        .is_some_and(|value| value.as_bytes().starts_with(b"application/json"))
    {
        return Ok(Response::from_parts(parts, body));
    }
    let bytes = to_bytes(body, 64 << 20).await.map_err(internal)?;
    let mut value: Value = serde_json::from_slice(&bytes).map_err(internal)?;
    operation(&mut value).await?;
    parts.headers.remove(header::CONTENT_LENGTH);
    Ok(Response::from_parts(
        parts,
        Body::from(serde_json::to_vec(&value).map_err(internal)?),
    ))
}

async fn filter_list(
    controller: &Controller,
    context: &Context,
    kind: &str,
    node: Option<&str>,
    value: &mut Value,
) -> Http<()> {
    let Some(items) = value.as_array_mut() else {
        return Err(internal("expected a resource list"));
    };
    let key_for = |entry: &Value| {
        if kind == "snapshot" {
            return entry
                .get("vm_id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
        }
        let id = entry
            .get("id")
            .or_else(|| entry.get("name"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        if kind == "raw" {
            format!("{}/{id}", node.unwrap_or_default())
        } else {
            id.to_owned()
        }
    };
    let keys: Vec<_> = items
        .iter()
        .map(key_for)
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let lookup_kind = if kind == "snapshot" { "vm" } else { kind };
    let slot = controller.read_db().await.map_err(internal)?;
    let client = slot.client();
    let cluster = &controller.0.name;
    let records = client
        .query(
            &format!("{RECORD} WHERE cluster=$1 AND kind=$2 AND resource_key=ANY($3)"),
            &[cluster, &lookup_kind, &keys],
        )
        .await
        .map_err(internal)?
        .into_iter()
        .map(Resource::from_row)
        .map(|item| (item.key.clone(), item))
        .collect::<HashMap<_, _>>();
    let access = ListAccess::load(client, cluster, context, records.values()).await?;
    let mut filtered = Vec::new();
    for mut entry in items.drain(..) {
        let key = key_for(&entry);
        if let Some(item) = records.get(&key) {
            let rights = access.rights(item);
            if rights.view && access.visible(item) {
                if kind == "snapshot" {
                    decorate_snapshot(&mut entry, item, rights, !context.actor.admin);
                } else {
                    decorate(&mut entry, item, rights, !context.actor.admin);
                }
                if let Some(group) = &context.view_group {
                    entry["group_use"] = json!(access.group_use(item, group, rights));
                }
                filtered.push(entry);
            }
        } else if context.actor.admin && context.view_group.is_none() {
            filtered.push(entry);
        }
    }
    *items = filtered;
    Ok(())
}

struct ListAccess<'a> {
    context: &'a Context,
    members: HashMap<String, String>,
    shares: HashMap<String, HashMap<String, Vec<(String, String)>>>,
}

impl<'a> ListAccess<'a> {
    async fn load<'b>(
        client: &impl GenericClient,
        cluster: &str,
        context: &'a Context,
        items: impl IntoIterator<Item = &'b Resource>,
    ) -> Http<Self> {
        let members = if context.actor.admin {
            HashMap::new()
        } else {
            memberships(client, cluster, &context.actor)
                .await
                .map_err(internal)?
        };
        let mut shares: HashMap<String, HashMap<String, Vec<(String, String)>>> = HashMap::new();
        if !context.actor.admin || context.view_group.is_some() {
            let (kinds, keys): (Vec<_>, Vec<_>) = items
                .into_iter()
                .map(|item| (item.kind.clone(), item.key.clone()))
                .unzip();
            for row in client.query("SELECT kind,resource_key,recipient_group_id,permission FROM remu_access_share
                WHERE cluster=$1 AND (kind,resource_key) IN (SELECT * FROM unnest($2::text[],$3::text[]))", &[&cluster,&kinds,&keys]).await.map_err(internal)? {
                shares.entry(row.get(0)).or_default().entry(row.get(1)).or_default().push((row.get(2),row.get(3)));
            }
        }
        Ok(Self {
            context,
            members,
            shares,
        })
    }

    fn shares(&self, item: &Resource) -> &[(String, String)] {
        self.shares
            .get(&item.kind)
            .and_then(|shares| shares.get(&item.key))
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    fn rights(&self, item: &Resource) -> Rights {
        resource_rights(self.context, item, &self.members, self.shares(item))
    }

    fn visible(&self, item: &Resource) -> bool {
        self.context.view_group.as_ref().is_none_or(|group| {
            item.public_use
                || item.group == *group
                || (item.visibility != "private"
                    && self
                        .shares(item)
                        .iter()
                        .any(|(recipient, _)| recipient == group))
        })
    }

    fn group_use(&self, item: &Resource, group: &str, rights: Rights) -> bool {
        let own_group = !(item.kind == "network" && item.key == "default")
            && item.group == group
            && (self.context.actor.admin || self.context.actor.id == item.owner);
        let share = item.visibility != "private"
            && self
                .shares(item)
                .iter()
                .any(|(recipient, permission)| recipient == group && permission == "use");
        !item.pending && rights.use_resource && (item.public_use || own_group || share)
    }
}

fn resource_route(parts: &[&str]) -> Option<(&'static str, Option<String>, bool)> {
    let kind = match parts.first().copied()? {
        "vms" => "vm",
        "snapshots" => "snapshot",
        "networks" => "network",
        "routers" => "router",
        "network-forwards" => "forward",
        "ingresses" => "ingress",
        "ingress-certificates" => "certificate",
        "service-groups" => "service_group",
        "storage" => match parts.get(1).copied()? {
            "raw" => "raw",
            "rbd" => "rbd",
            "cephfs" => "cephfs",
            "iso" => "iso",
            _ => return None,
        },
        _ => return None,
    };
    let index = if kind == "raw" {
        3
    } else if parts[0] == "storage" {
        2
    } else {
        1
    };
    let key = parts.get(index).map(|name| {
        if kind == "raw" {
            format!("{}/{name}", parts[2])
        } else {
            (*name).into()
        }
    });
    Some((kind, key, parts.len() > index + 1))
}

fn action_for(kind: &str, parts: &[&str], method: &Method, nested: bool) -> Action {
    if kind == "service_group" && nested && method == Method::GET
        && matches!(parts.get(2), Some(&"rollouts" | &"revisions" | &"deployments")) {
        return Action::View;
    }
    if kind == "vm" && nested {
        return match (parts[2], method) {
            ("start" | "pause" | "resume" | "reboot", &Method::POST) => Action::Control,
            ("stop", &Method::POST) => Action::Stop,
            ("console" | "screen" | "input" | "transfer", _) => Action::Use,
            ("delete-plan", &Method::GET) => Action::Delete,
            ("snapshots", &Method::GET) if parts.last() == Some(&"restore-check") => Action::Manage,
            ("snapshots", &Method::GET) => Action::View,
            _ => Action::Manage,
        };
    }
    match method {
        &Method::GET if !nested => Action::View,
        &Method::DELETE if !nested => Action::Delete,
        _ => Action::Manage,
    }
}

async fn guard(
    controller: &Controller,
    context: &Context,
    mut request: HttpRequest,
    next: Next,
) -> Http<Response> {
    let path = request.uri().path().trim_start_matches("/v1/").to_owned();
    let parts: Vec<_> = path.split('/').collect();
    if path == "service-groups" && request.method() == Method::POST {
        request = rollouts::prepare_group(controller, context, request).await?;
    }
    if parts.first() == Some(&"archives") || (parts.first() == Some(&"vms") && parts.get(2) == Some(&"archive")) {
        if context.actor.viewer && !context.enabled { return Err(forbidden("operator required")); }
        return Ok(next.run(request).await);
    }
    if request.method() != Method::GET && parts.first() == Some(&"vms") && parts.len() >= 2 {
        let slot = controller.db().await.map_err(internal)?;
        if slot.as_ref().unwrap().query_opt("SELECT 1 FROM remu_cluster_archive a WHERE a.cluster=$1 AND a.phase IN ('backing_up','cleanup','restoring') AND (a.vm_id=$2 OR EXISTS(SELECT 1 FROM remu_cluster_vm v WHERE v.cluster=a.cluster AND v.id=a.vm_id AND v.name=$2)) LIMIT 1", &[&controller.0.name,&parts[1]]).await.map_err(internal)?.is_some() {
            return Err(conflict("VM archive operation pending"));
        }
    }

    if request.method() != Method::GET && parts.first() == Some(&"snapshots") && parts.len() >= 2 {
        let slot = controller.db().await.map_err(internal)?;
        if slot.as_ref().unwrap().query_opt("SELECT 1 FROM remu_cluster_archive WHERE cluster=$1 AND phase IN ('backing_up','cleanup','restoring') AND (plan->'snapshots') ? $2 LIMIT 1", &[&controller.0.name,&parts[1]]).await.map_err(internal)?.is_some() {
            return Err(conflict("snapshot archive operation pending"));
        }
    }
    if parts.first() == Some(&"vms")
        && parts.len() >= 2
        && request.method() != Method::GET
        && !container_jobs::internal_job()
        && let Some(job) = container_jobs::for_vm(controller, parts[1]).await?
    {
        if request.method() == Method::DELETE && parts.len() == 2 {
            if !context.enabled && context.actor.viewer {
                return Err(forbidden("operator required"));
            }
            if context.enabled {
                let slot = controller.db().await.map_err(internal)?;
                let client = slot.as_ref().unwrap();
                if let Some(item) = resource(client, &controller.0.name, "vm", parts[1])
                    .await
                    .map_err(internal)?
                {
                    require(
                        rights(client, &controller.0.name, context, &item)
                            .await
                            .map_err(internal)?,
                        Action::Delete,
                    )?;
                } else if !context.actor.admin {
                    return Err(missing("VM not found"));
                }
            }
            let options = Query::<VmDelete>::try_from_uri(request.uri())
                .map_err(|_| bad("invalid VM delete options"))?
                .0;
            return container_jobs::enqueue_delete(controller, job, options).await;
        }
        if job.is_active() {
            return Err(conflict("container VM creation or cleanup in progress"));
        }
    }
    if matches!(
        parts.first(),
        Some(
            &"groups"
                | &"resources"
                | &"catalog"
                | &"access-audit"
                | &"operations"
                | &"container-jobs"
                | &"container-images"
        )
    ) || path == "storage/iso/uploads"
    {
        return Ok(next.run(request).await);
    }
    if !context.enabled && context.actor.viewer
            && (request.method() != Method::GET
                || (path.ends_with("/boot") && parts.get(0..2) == Some(&["storage", "raw"]))
                || path.ends_with("/restore-check")
                || path.ends_with("/delete-plan")
                || path.ends_with("/qcow2")
                || volume_files::is_route(&parts)
                || path.ends_with("/container-env")
                || path.ends_with("/autostart")
                || (parts.first() == Some(&"vms") && matches!(parts.get(2), Some(&"processes" | &"system-logs" | &"agent")))
                || parts.get(2) == Some(&"transfer"))
    {
        return Err(forbidden("operator required"));
    }
    let method = request.method().clone();
    if let ["storage", "raw", node] = parts.as_slice()
        && method == Method::GET
    {
        return raw_boot::collection(controller, context, node, next.run(request).await).await;
    }
    if !context.enabled || matches!(parts.as_slice(), ["storage", "raw", _, _, "boot"] | ["storage", "raw", _, _, "upload", "kernel" | "initrd"]) {
        return Ok(next.run(request).await);
    }
    if parts[0] == "nodes" && method == Method::GET {
        let allowed = eligible_for_context(controller, context).await?;
        let mut visible = allowed.clone();
        if let Some(visible) = visible.as_mut() {
            let slot = controller.read_db().await.map_err(internal)?;
            let client = slot.client();
            let items: Vec<_> = client
                .query(
                    &format!("{RECORD} WHERE cluster=$1 AND node IS NOT NULL"),
                    &[&controller.0.name],
                )
                .await
                .map_err(internal)?
                .into_iter()
                .map(Resource::from_row)
                .collect();
            let access = ListAccess::load(client, &controller.0.name, context, &items).await?;
            for item in items {
                let permission = access.rights(&item);
                if permission.use_resource && access.visible(&item) {
                    if let Some(group) = &context.view_group
                        && !access.group_use(&item, group, permission)
                    {
                        continue;
                    }
                    if let Some(node) = item.node {
                        visible.insert(node);
                    }
                }
            }
        }
        if let Some(name) = parts.get(1) {
            if visible.as_ref().is_some_and(|nodes| !nodes.contains(*name)) {
                return Err(missing("node not found"));
            }
        }
        let response = next.run(request).await;
        if let (Some(allowed), Some(visible)) = (allowed, visible) {
            return rewrite_response(response, async |v| {
                if let Some(items) = v.as_array_mut() {
                    items.retain(|n| {
                        n["name"]
                            .as_str()
                            .is_some_and(|name| visible.contains(name))
                    });
                    for n in items {
                        if !context.actor.admin {
                            redact_node(n);
                            if !n["name"]
                                .as_str()
                                .is_some_and(|name| allowed.contains(name))
                            {
                                redact_unassigned_node(n);
                            }
                        }
                        n["placement_allowed"] = json!(
                            n["name"]
                                .as_str()
                                .is_some_and(|name| allowed.contains(name))
                        );
                    }
                } else {
                    if !context.actor.admin {
                        redact_node(v);
                        if !v["name"]
                            .as_str()
                            .is_some_and(|name| allowed.contains(name))
                        {
                            redact_unassigned_node(v);
                        }
                    }
                    v["placement_allowed"] = json!(
                        v["name"]
                            .as_str()
                            .is_some_and(|name| allowed.contains(name))
                    );
                }
                Ok(())
            })
            .await;
        }
        if !context.actor.admin {
            return rewrite_response(response, async |v| {
                if let Some(items) = v.as_array_mut() {
                    for n in items {
                        redact_node(n);
                    }
                } else {
                    redact_node(v);
                }
                Ok(())
            })
            .await;
        }
        return Ok(response);
    }
    if path == "cluster/status"
        && method == Method::GET
        && (!context.actor.admin || context.view_group.is_some())
    {
        let (all_nodes, tracked) = controller.inventory().await.map_err(internal)?;
        let eligible = eligible_for_context(controller, context).await?;
        let nodes = all_nodes
            .iter()
            .filter(|node| {
                eligible
                    .as_ref()
                    .is_none_or(|allowed| allowed.contains(&node.endpoint.name))
            })
            .collect::<Vec<_>>();
        let mut visible = serde_json::to_value(guests(&all_nodes, &tracked)).map_err(internal)?;
        filter_list(controller, context, "vm", None, &mut visible).await?;
        let vms = visible.as_array().unwrap();
        let available = nodes.iter().fold(Resources::default(), |total, node| {
            total.add(node.status(&tracked).available)
        });
        return Ok(Json(json!({"name":controller.0.name,"nodes":nodes.len(),"ready_nodes":nodes.iter().filter(|node|node.fresh).count(),"vms":vms.len(),"active_vms":vms.iter().filter(|vm|!matches!(vm["state"].as_str(),Some("stopped"|"failed"))).count(),"available":available})).into_response());
    }
    if path == "storage/attachments"
        && method == Method::GET
        && (!context.actor.admin || context.view_group.is_some())
    {
        return rewrite_response(next.run(request).await, async |value| {
            let slot = controller.read_db().await.map_err(internal)?;
            let client = slot.client();
            let entries = value
                .as_array_mut()
                .ok_or_else(|| internal("expected attachments"))?;
            let keys: Vec<_> = entries
                .iter()
                .filter_map(|entry| entry["vm_id"].as_str().map(str::to_owned))
                .collect::<HashSet<_>>()
                .into_iter()
                .collect();
            let records: HashMap<_, _> = client
                .query(
                    &format!("{RECORD} WHERE cluster=$1 AND kind='vm' AND resource_key=ANY($2)"),
                    &[&controller.0.name, &keys],
                )
                .await
                .map_err(internal)?
                .into_iter()
                .map(Resource::from_row)
                .map(|item| (item.key.clone(), item))
                .collect();
            let access =
                ListAccess::load(client, &controller.0.name, context, records.values()).await?;
            let mut visible = Vec::new();
            for mut entry in entries.drain(..) {
                let Some(item) = records.get(entry["vm_id"].as_str().unwrap_or_default()) else {
                    continue;
                };
                let permission = access.rights(item);
                if permission.use_resource && access.visible(item) {
                    entry["vm_name"] = json!(item.name);
                    visible.push(entry);
                }
            }
            *value = json!(visible);
            Ok(())
        })
        .await;
    }
    if parts.first() == Some(&"storage")
        && matches!(parts.get(1), Some(&"container-env" | &"autostart"))
        && method == Method::POST
        && !context.actor.admin
    {
        let node = parts.get(2).copied().ok_or_else(|| bad("node required"))?;
        let (parts, body) = request.into_parts();
        let bytes = to_bytes(body, 1 << 20)
            .await
            .map_err(|_| bad("request too large"))?;
        let payload: Value =
            serde_json::from_slice(&bytes).map_err(|_| bad("invalid disk request"))?;
        let slot = controller.db().await.map_err(internal)?;
        let client = slot.as_ref().unwrap();
        let item = reference_resource(
            client,
            &controller.0.name,
            &["raw"],
            payload["disk"]
                .as_str()
                .ok_or_else(|| bad("disk required"))?,
            Some(node),
        )
        .await?;
        require(
            rights(client, &controller.0.name, context, &item)
                .await
                .map_err(internal)?,
            Action::Use,
        )?;
        drop(slot);
        return Ok(next
            .run(HttpRequest::from_parts(parts, Body::from(bytes)))
            .await);
    }
    if parts.get(0..2) == Some(&["storage", "raw"])
        && parts.get(3..5) == Some(&["qcow2", "capabilities"])
        && method == Method::GET
    {
        if eligible_for_context(controller, context)
            .await?
            .is_some_and(|allowed| !allowed.contains(parts[2]))
        {
            return Err(missing("node not found"));
        }
        return Ok(next.run(request).await);
    }
    let Some((kind, key, nested)) = resource_route(&parts) else {
        if context.actor.admin {
            return Ok(next.run(request).await);
        }
        return Err(forbidden("operation requires administrator access"));
    };
    if method == Method::GET && key.is_none() {
        let response = next.run(request).await;
        let node = if kind == "raw" {
            parts.get(2).copied()
        } else {
            None
        };
        return rewrite_response(response, async |v| {
            filter_list(controller, context, kind, node, v).await
        })
        .await;
    }
    if kind == "snapshot" {
        if method == Method::GET {
            if parts.get(2) == Some(&"template-demand") {
                return Ok(next.run(request).await);
            }
            return rewrite_response(next.run(request).await, async |value| {
                let vm = value["vm_id"].as_str().unwrap_or_default();
                let slot = controller.db().await.map_err(internal)?;
                let client = slot.as_ref().unwrap();
                if let Some(item) = resource(client, &controller.0.name, "vm", vm)
                    .await
                    .map_err(internal)?
                {
                    let permission = rights(client, &controller.0.name, context, &item)
                        .await
                        .map_err(internal)?;
                    require(permission, Action::View)?;
                    decorate_snapshot(value, &item, permission, !context.actor.admin);
                } else if !context.actor.admin {
                    return Err(missing("snapshot not found"));
                }
                Ok(())
            })
            .await;
        }
        if method == Method::DELETE {
            if let Some(id) = key.as_deref() {
                let _operation = operations::lock(controller, "snapshot", id).await?;
                let item = {
                    let mut slot = controller.db().await.map_err(internal)?;
                    let tx = slot
                        .as_mut()
                        .unwrap()
                        .transaction()
                        .await
                        .map_err(internal)?;
                    controller.lock(&tx).await.map_err(internal)?;
                    let item = resource(&tx, &controller.0.name, "snapshot", id)
                        .await
                        .map_err(internal)?;
                    if let Some(item) = &item {
                        let parent = resource(
                            &tx,
                            &controller.0.name,
                            "vm",
                            item.reference.as_deref().unwrap_or_default(),
                        )
                        .await
                        .map_err(internal)?
                        .ok_or_else(|| missing("snapshot not found"))?;
                        require(
                            rights(&tx, &controller.0.name, context, &parent)
                                .await
                                .map_err(internal)?,
                            Action::Delete,
                        )?;
                        if parent.pending {
                            return Err(conflict("parent VM operation pending"));
                        }
                        if has_dependents(&tx, &controller.0.name, item).await? {
                            return Err(conflict("snapshot_in_use"));
                        }
                        let changed=tx.execute("UPDATE remu_access_resource SET pending=true,deleting=true WHERE cluster=$1 AND kind='snapshot' AND resource_key=$2 AND (NOT pending OR deleting)",&[&controller.0.name,&id]).await.map_err(internal)?;
                        if changed == 0 {
                            return Err(conflict("snapshot operation pending"));
                        }
                        operations::begin(
                            &tx,
                            &controller.0.name,
                            item,
                            "delete",
                            &json!({"actor":context.actor.id,"admin":context.actor.admin}),
                        )
                        .await?;
                    }
                    tx.commit().await.map_err(internal)?;
                    item
                };
                let response = next.run(request).await;
                if let Some(item) = item
                    && response.status().is_client_error()
                {
                    if matches!(
                        operations::probe(controller, &item).await,
                        Ok(operations::Backend::Absent)
                    ) {
                        remove_snapshot_record(
                            controller,
                            id,
                            item.reference.as_deref().unwrap_or_default(),
                        )
                        .await?;
                        return Ok(StatusCode::NO_CONTENT.into_response());
                    }
                    let mut slot = controller.db().await.map_err(internal)?;
                    let tx = slot
                        .as_mut()
                        .unwrap()
                        .transaction()
                        .await
                        .map_err(internal)?;
                    controller.lock(&tx).await.map_err(internal)?;
                    tx.execute("UPDATE remu_access_resource SET pending=false,deleting=false WHERE cluster=$1 AND kind='snapshot' AND resource_key=$2",&[&controller.0.name,&id]).await.map_err(internal)?;
                    operations::finish(&tx, &controller.0.name, "snapshot", id)
                        .await
                        .map_err(internal)?;
                    tx.commit().await.map_err(internal)?;
                }
                return Ok(response);
            }
        }
        return Ok(next.run(request).await);
    }
    if kind == "raw"
        && method == Method::POST
        && nested
        && (matches!(parts.last(), Some(&"overlay" | &"docker" | &"qcow2"))
            || parts.get(4..) == Some(&["upload", "disk"]))
    {
        if context.group.is_none() && context.actor.id == "system" {
            return Ok(next.run(request).await);
        }
        return create_raw_variant(controller, context, &parts, request).await;
    }
    if method == Method::POST && key.is_none() {
        if context.group.is_none() {
            if context.actor.id == "system" {
                return Ok(next.run(request).await);
            }
            return Err(bad("group_id required"));
        }
        if kind == "vm" {
            let (mut parts, body) = request.into_parts();
            let bytes = to_bytes(body, 1 << 20)
                .await
                .map_err(|_| bad("request too large"))?;
            let mut payload: Value =
                serde_json::from_slice(&bytes).map_err(|_| bad("invalid VM request"))?;
            let name = payload["name"]
                .as_str()
                .ok_or_else(|| bad("VM name required"))?
                .to_owned();
            group_name(&name)?;
            let group = context.group.as_deref().unwrap();
            let mut backend = new_backend_name()?;
            if let Some(key) = parts.headers.get("idempotency-key") {
                let key = key.to_str().map_err(|_| bad("invalid request key"))?;
                if !valid_name(key) {
                    return Err(bad("invalid request key"));
                }
                let key = internal_name(group, &context.actor.id, key);
                // Preserve the original backend name for retries of existing VMs.
                let slot = controller.db().await.map_err(internal)?;
                if let Some(row) = slot.as_ref().unwrap().query_opt(
                    "SELECT COALESCE(source_request,request)->>'name' FROM remu_cluster_vm WHERE cluster=$1 AND request_key=$2",
                    &[&controller.0.name, &key],
                ).await.map_err(internal)? {
                    backend = row.get(0);
                }
                parts
                    .headers
                    .insert("idempotency-key", key.parse().map_err(internal)?);
            }
            payload["name"] = json!(backend);
            let mut creation = context.clone();
            creation.display_name = Some(name);
            if payload["boot"]["create_disk_gib"].as_u64().unwrap_or(0) > 0
                || payload["boot"]["overlay_base"]
                    .as_str()
                    .is_some_and(|value| !value.is_empty())
            {
                creation.disk_name = payload["boot"]["disk"]
                    .as_str()
                    .and_then(|value| std::path::Path::new(value).file_stem())
                    .and_then(|name| name.to_str())
                    .map(str::to_owned);
            }
            request = HttpRequest::from_parts(
                parts,
                Body::from(serde_json::to_vec(&payload).map_err(internal)?),
            );
            let response = CONTEXT.scope(creation, next.run(request)).await;
            return rewrite_response(response, async |value| {
                if let Some(id) = value["id"].as_str() {
                    let slot = controller.db().await.map_err(internal)?;
                    if let Some(item) =
                        resource(slot.as_ref().unwrap(), &controller.0.name, "vm", id)
                            .await
                            .map_err(internal)?
                    {
                        let permission =
                            rights(slot.as_ref().unwrap(), &controller.0.name, context, &item)
                                .await
                                .map_err(internal)?;
                        require(permission, Action::Manage)?;
                        decorate(value, &item, permission, !context.actor.admin);
                    }
                }
                Ok(())
            })
            .await;
        }
        return create_named(controller, context, kind, &parts, request, next).await;
    }
    let Some(key) = key else {
        return Err(forbidden("unsupported resource operation"));
    };
    let action = action_for(kind, &parts, &method, nested);
    let (item, permission) = {
        let slot = controller.db().await.map_err(internal)?;
        let client = slot.as_ref().unwrap();
        let item = resource(client, &controller.0.name, kind, &key)
            .await
            .map_err(internal)?;
        match item {
            Some(item) => {
                let permission = rights(client, &controller.0.name, context, &item)
                    .await
                    .map_err(internal)?;
                require(permission, action)?;
                (Some(item), permission)
            }
            None if context.actor.admin => (None, Rights::admin()),
            None => return Err(missing("resource not found")),
        }
    };
    let Some(item) = item else {
        return Ok(next.run(request).await);
    };
    if kind == "iso" && nested && matches!(parts.get(3), Some(&"chunks" | &"complete" | &"upload"))
    {
        return iso_upload_request(controller, &item, &parts, request, next).await;
    }
    if item.pending
        && (volume_files::is_route(&parts)
            || (method != Method::GET && !(method == Method::DELETE && !nested)))
    {
        return Err(conflict("resource operation pending"));
    }
    if kind == "service_group" && nested
        && matches!(parts.get(2), Some(&"rollouts" | &"revisions" | &"rollback" | &"deployments"))
    {
        return Ok(next.run(request).await);
    }
    let _deletion = if method == Method::DELETE && !nested {
        let operation = operations::lock(controller, kind, &key).await?;
        let mut slot = controller.db().await.map_err(internal)?;
        let tx = slot
            .as_mut()
            .unwrap()
            .transaction()
            .await
            .map_err(internal)?;
        controller.lock(&tx).await.map_err(internal)?;
        let current = resource(&tx, &controller.0.name, kind, &key)
            .await
            .map_err(internal)?
            .ok_or_else(|| missing("resource not found"))?;
        require(
            rights(&tx, &controller.0.name, context, &current)
                .await
                .map_err(internal)?,
            Action::Delete,
        )?;
        if kind == "service_group"
            && !service_members_match(&tx, &controller.0.name, &key)
                .await
                .map_err(internal)?
        {
            return Err(conflict(
                "service member ownership must match the service group",
            ));
        }
        let dependents = tx.query(&format!("{RECORD} WHERE cluster=$1 AND (kind,resource_key) IN (SELECT consumer_kind,consumer_key FROM remu_access_dependency WHERE cluster=$1 AND target_kind=$2 AND target_key=$3)"), &[&controller.0.name,&current.kind,&current.key]).await.map_err(internal)?;
        if !dependents.is_empty() {
            let count = dependents.len();
            let mut visible = Vec::new();
            for row in dependents {
                let dependent = Resource::from_row(row);
                if rights(&tx, &controller.0.name, context, &dependent)
                    .await
                    .map_err(internal)?
                    .view
                {
                    let id = if dependent.kind == "raw" {
                        dependent.key.replace('/', ":")
                    } else {
                        dependent.key
                    };
                    visible.push(json!({"kind":dependent.kind,"id":id,"name":dependent.name}));
                }
            }
            return Err(Error(
                StatusCode::CONFLICT,
                if kind == "network" {
                    "network_in_use"
                } else {
                    "resource_in_use"
                }
                .into(),
                Some(json!({"count":count,"resources":visible})),
            ));
        }
        let mut detail = json!({"actor":context.actor.id,"admin":context.actor.admin});
        if kind == "vm" {
            let options = Query::<VmDelete>::try_from_uri(request.uri())
                .map_err(|_| bad("invalid VM delete options"))?
                .0;
            if let Some(row) = tx.query_opt("SELECT detail FROM remu_access_operation WHERE cluster=$1 AND kind='vm' AND resource_key=$2 AND operation='delete'", &[&controller.0.name,&key]).await.map_err(internal)? {
                let saved: Value = row.get(0);
                if saved["approved"] == true {
                    if saved["delete_root_volume"] != options.delete_root_volume || saved["delete_snapshots"] != options.delete_snapshots {
                        return Err(conflict("VM deletion is already in progress with different options"));
                    }
                    detail = saved;
                }
            }
            if detail["approved"] != true && options.delete_root_volume {
                let row=tx.query_opt("SELECT node,request->'boot'->>'disk' FROM remu_cluster_vm WHERE cluster=$1 AND id=$2",&[&controller.0.name,&key]).await.map_err(internal)?.ok_or_else(||missing("VM not found"))?;
                if let Some(disk) = row
                    .get::<_, Option<String>>(1)
                    .filter(|disk| !disk.is_empty())
                {
                    check_root_delete(
                        &tx,
                        &controller.0.name,
                        &row.get::<_, String>(0),
                        &disk,
                        &key,
                    )
                    .await?;
                }
            }
            detail["delete_root_volume"] = json!(options.delete_root_volume);
            detail["delete_snapshots"] = json!(options.delete_snapshots);
            if detail["approved"] != true {
                detail["snapshot_version"] = json!(options.snapshot_version);
            }
        }
        let changed=tx.execute("UPDATE remu_access_resource SET pending=true,deleting=true WHERE cluster=$1 AND kind=$2 AND resource_key=$3 AND (NOT pending OR deleting)", &[&controller.0.name,&item.kind,&item.key]).await.map_err(internal)?;
        if changed == 0 {
            return Err(conflict("resource operation pending"));
        }
        if detail["approved"] != true {
            operations::begin(&tx, &controller.0.name, &item, "delete", &detail).await?;
        }
        tx.commit().await.map_err(internal)?;
        Some(operation)
    } else {
        None
    };
    if method == Method::PUT && !nested && matches!(kind, "raw" | "rbd") {
        return resize_volume(controller, &item, request, next).await;
    }
    if method == Method::PUT && !nested && matches!(kind, "router" | "forward" | "ingress" | "service_group") {
        return update_named(controller, context, &item, request, next).await;
    }
    let response = next.run(request).await;
    if method == Method::DELETE && !nested && response.status().is_client_error() {
        if matches!(
            operations::probe(controller, &item).await,
            Ok(operations::Backend::Absent)
        ) && kind != "vm"
        {
            let slot = controller.db().await.map_err(internal)?;
            release_resource(slot.as_ref().unwrap(), &controller.0.name, kind, &key)
                .await
                .map_err(internal)?;
            return Ok(StatusCode::NO_CONTENT.into_response());
        }
        let mut slot = controller.db().await.map_err(internal)?;
        let tx = slot
            .as_mut()
            .unwrap()
            .transaction()
            .await
            .map_err(internal)?;
        controller.lock(&tx).await.map_err(internal)?;
        if kind == "vm" && tx.query_opt("SELECT 1 FROM remu_access_operation WHERE cluster=$1 AND kind='vm' AND resource_key=$2 AND detail->>'approved'='true'", &[&controller.0.name,&key]).await.map_err(internal)?.is_some() {
            return Err(unavailable("VM deletion is awaiting recovery"));
        }
        tx.execute("UPDATE remu_access_resource SET pending=false,deleting=false WHERE cluster=$1 AND kind=$2 AND resource_key=$3 AND deleting",&[&controller.0.name,&kind,&key]).await.map_err(internal)?;
        operations::finish(&tx, &controller.0.name, kind, &key)
            .await
            .map_err(internal)?;
        tx.commit().await.map_err(internal)?;
    }
    if method == Method::DELETE
        && !nested
        && response.status() == StatusCode::NO_CONTENT
        && !matches!(kind, "vm" | "service_group")
    {
        let mut slot = controller.db().await.map_err(internal)?;
        let tx = slot
            .as_mut()
            .unwrap()
            .transaction()
            .await
            .map_err(internal)?;
        controller.lock(&tx).await.map_err(internal)?;
        release_resource(&tx, &controller.0.name, kind, &key)
            .await
            .map_err(internal)?;
        tx.commit().await.map_err(internal)?;
    }
    if method == Method::DELETE
        && !nested
        && response.status() == StatusCode::NO_CONTENT
        && kind == "vm"
    {
        let slot = controller.db().await.map_err(internal)?;
        operations::finish(slot.as_ref().unwrap(), &controller.0.name, kind, &key)
            .await
            .map_err(internal)?;
    }
    if method == Method::GET && !nested {
        return rewrite_response(response, async |v| {
            decorate(v, &item, permission, !context.actor.admin);
            Ok(())
        })
        .await;
    }
    if kind == "vm" && nested && method == Method::GET && parts.get(2) == Some(&"snapshots") {
        return rewrite_response(response, async |value| {
            if let Some(items) = value.as_array_mut() {
                for snapshot in items {
                    decorate_snapshot(snapshot, &item, permission, !context.actor.admin);
                }
            } else {
                if value["vm_id"].as_str() != Some(item.key.as_str()) {
                    return Err(missing("snapshot not found"));
                }
                decorate_snapshot(value, &item, permission, !context.actor.admin);
            }
            Ok(())
        })
        .await;
    }
    if kind == "vm" && nested && matches!(action, Action::Control | Action::Stop) {
        return rewrite_response(response, async |value| {
            restrict_vm_control_response(value, permission);
            Ok(())
        })
        .await;
    }
    Ok(response)
}

pub(super) async fn validate_container_job(
    controller: &Controller,
    context: &Context,
    node: &str,
) -> Http<()> {
    if !context.enabled {
        if context.actor.viewer {
            return Err(forbidden("operator required"));
        }
        return Ok(());
    }
    let Some(group) = context.group.as_deref() else {
        return if context.actor.id == "system" {
            Ok(())
        } else {
            Err(bad("group_id required"))
        };
    };
    let slot = controller.db().await.map_err(internal)?;
    let client = slot.as_ref().unwrap();
    validate_create(client, &controller.0.name, context, group).await?;
    if allowed_nodes(client, &controller.0.name, group)
        .await?
        .is_some_and(|nodes| !nodes.contains(node))
    {
        return Err(forbidden("node_not_allowed"));
    }
    Ok(())
}

async fn iso_upload_request(
    controller: &Controller,
    item: &Resource,
    parts: &[&str],
    request: HttpRequest,
    next: Next,
) -> Http<Response> {
    let _operation = operations::lock(controller, "iso", &item.key).await?;
    if !item.pending {
        return Err(conflict("ISO is already registered"));
    }
    let method = request.method().clone();
    let (mut request_parts, body) = request.into_parts();
    let bytes = to_bytes(body, 8 << 20)
        .await
        .map_err(|_| bad("ISO chunk too large"))?;
    match (parts[3], &method) {
        ("chunks", &Method::PUT) if parts.len() == 5 => {
            let offset = parts[4]
                .parse::<i64>()
                .map_err(|_| bad("invalid ISO offset"))?;
            if offset < 0
                || offset
                    .checked_add(bytes.len() as i64)
                    .is_none_or(|end| end > item.amount.disk_bytes)
            {
                return Err(conflict("ISO upload exceeds reserved quota"));
            }
        }
        ("complete", &Method::POST) => {
            let body: Value =
                serde_json::from_slice(&bytes).map_err(|_| bad("invalid ISO size"))?;
            if body["size_bytes"].as_i64() != Some(item.amount.disk_bytes) {
                return Err(conflict("ISO size differs from reserved quota"));
            }
        }
        ("upload", &Method::DELETE) => {}
        _ => return Err(bad("invalid ISO upload operation")),
    }
    request_parts.headers.remove(header::CONTENT_LENGTH);
    if method == Method::POST || method == Method::DELETE {
        let mut slot = controller.db().await.map_err(internal)?;
        let tx = slot
            .as_mut()
            .unwrap()
            .transaction()
            .await
            .map_err(internal)?;
        controller.lock(&tx).await.map_err(internal)?;
        operations::begin(
            &tx,
            &controller.0.name,
            item,
            if method == Method::DELETE {
                "delete"
            } else {
                "create"
            },
            &json!({"upload":true}),
        )
        .await?;
        tx.commit().await.map_err(internal)?;
    }
    let response = next
        .run(HttpRequest::from_parts(request_parts, Body::from(bytes)))
        .await;
    if response.status().is_success() && method == Method::DELETE {
        let mut slot = controller.db().await.map_err(internal)?;
        let tx = slot
            .as_mut()
            .unwrap()
            .transaction()
            .await
            .map_err(internal)?;
        controller.lock(&tx).await.map_err(internal)?;
        release_resource(&tx, &controller.0.name, "iso", &item.key)
            .await
            .map_err(internal)?;
        tx.commit().await.map_err(internal)?;
    } else if response.status().is_success() && method == Method::POST {
        return complete_created(controller, item.clone(), response).await;
    }
    Ok(response)
}

async fn complete_created(
    controller: &Controller,
    mut item: Resource,
    response: Response,
) -> Http<Response> {
    if response.status().is_success() {
        return rewrite_response(response, async |value| {
            item.reference = value
                .get("path")
                .or_else(|| value.get("uri"))
                .or_else(|| value.get("export"))
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or(item.reference.take());
            if matches!(item.kind.as_str(), "raw" | "rbd") {
                if let Some(size) = value["size_bytes"].as_i64() {
                    if size > item.amount.disk_bytes {
                        return Err(conflict("created volume exceeds reserved quota"));
                    }
                    item.amount.disk_bytes = size;
                }
            }
            operations::settle_created(controller, &item, value).await?;
            decorate(value, &item, Rights::admin(), false);
            Ok(())
        })
        .await;
    }
    if response.status().is_client_error() {
        // Even a rejected node call may have created an image (e.g. the
        // response was lost and a retry found it). Confirm its state first.
        match operations::probe(controller, &item).await {
            Ok(operations::Backend::Absent) if item.kind != "iso" => {
                let mut slot = controller.db().await.map_err(internal)?;
                let tx = slot
                    .as_mut()
                    .unwrap()
                    .transaction()
                    .await
                    .map_err(internal)?;
                controller.lock(&tx).await.map_err(internal)?;
                release_resource(&tx, &controller.0.name, &item.kind, &item.key)
                    .await
                    .map_err(internal)?;
                tx.commit().await.map_err(internal)?;
            }
            Ok(operations::Backend::Present(value)) => {
                operations::settle_created(controller, &item, &value).await?;
            }
            _ => {}
        }
    }
    Ok(response)
}

async fn create_raw_variant(
    controller: &Controller,
    context: &Context,
    parts: &[&str],
    request: HttpRequest,
) -> Http<Response> {
    let node = parts[2].to_owned();
    let name = parts[3].to_owned();
    if !valid_name(&node) || !valid_name(&name) {
        return Err(bad("invalid RAW name or node"));
    }
    let group = context
        .group
        .as_deref()
        .ok_or_else(|| bad("group_id required"))?;
    let backend = new_backend_name()?;
    let key = format!("{node}/{backend}");
    let (request_parts, body) = request.into_parts();
    let action = parts[4];
    let mut dependencies = vec![];
    let (size, payload, stream) = if action == "upload" {
        let size = raw_upload::length(&request_parts.headers, "disk")?;
        (size as i64, None, Some(body))
    } else if action == "qcow2" {
        let length = request_parts
            .headers
            .get(header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<i64>().ok())
            .filter(|size| *size >= 32 && *size <= 129i64 << 30)
            .ok_or_else(|| bad("QCOW2 upload length required"))?;
        let mut stream = body.into_data_stream();
        let mut chunks = Vec::new();
        let mut prefix = Vec::new();
        while prefix.len() < 32 {
            let chunk = stream
                .next()
                .await
                .ok_or_else(|| bad("incomplete QCOW2 header"))?
                .map_err(internal)?;
            prefix.extend_from_slice(&chunk[..chunk.len().min(32 - prefix.len())]);
            chunks.push(Ok::<_, axum::Error>(chunk));
        }
        if &prefix[..4] != b"QFI\xfb" {
            return Err(bad("invalid QCOW2 header"));
        }
        let virtual_size = u64::from_be_bytes(prefix[24..32].try_into().unwrap());
        if !(512..=128u64 << 30).contains(&virtual_size) || virtual_size % 512 != 0 {
            return Err(bad("invalid QCOW2 virtual size"));
        }
        let stream = futures_util::stream::iter(chunks).chain(stream);
        (
            length + i64::try_from(virtual_size).map_err(internal)?,
            None,
            Some(Body::from_stream(stream)),
        )
    } else {
        let value: Value =
            serde_json::from_slice(&to_bytes(body, 1 << 20).await.map_err(internal)?)
                .map_err(|_| bad("invalid RAW operation"))?;
        let mut size = value["size_bytes"].as_i64();
        if action == "overlay" {
            let slot = controller.db().await.map_err(internal)?;
            let client = slot.as_ref().unwrap();
            if value["source"]["type"] == "raw" {
                let source = value["source"]["name"]
                    .as_str()
                    .ok_or_else(|| bad("missing base volume"))?;
                let item = resource(
                    client,
                    &controller.0.name,
                    "raw",
                    &format!("{node}/{source}"),
                )
                .await
                .map_err(internal)?
                .ok_or_else(|| forbidden("registered RAW base required"))?;
                group_can_use(client, &controller.0.name, &item, group, context).await?;
                size = size.or(Some(item.amount.disk_bytes));
                dependencies.push((item.kind, item.key));
            } else {
                let id = value["source"]["id"]
                    .as_str()
                    .ok_or_else(|| bad("missing snapshot ID"))?;
                let snapshot = resource(client, &controller.0.name, "snapshot", id)
                    .await
                    .map_err(internal)?
                    .ok_or_else(|| forbidden("registered snapshot required"))?;
                let parent = resource(
                    client,
                    &controller.0.name,
                    "vm",
                    snapshot.reference.as_deref().unwrap_or_default(),
                )
                .await
                .map_err(internal)?
                .ok_or_else(|| forbidden("snapshot owner is unknown"))?;
                group_can_use(client, &controller.0.name, &parent, group, context).await?;
                if snapshot.pending || snapshot.node.as_deref() != Some(node.as_str()) {
                    return Err(conflict(
                        "snapshot must be available on the RAW target node",
                    ));
                }
                dependencies.push((snapshot.kind, snapshot.key));
                drop(slot);
                if size.is_none() {
                    let endpoint = raw_node(controller, &node).await?;
                    let demand = controller
                        .snapshot_demand(&endpoint, id)
                        .await
                        .map_err(|error| unavailable(error.to_string()))?;
                    size = Some(i64::try_from(demand.disk_bytes).map_err(internal)?);
                }
            }
        }
        (
            size.filter(|bytes| (512..=128i64 << 30).contains(bytes) && bytes % 512 == 0)
                .ok_or_else(|| bad("RAW virtual size is required"))?,
            Some(value),
            None,
        )
    };
    let item = resource_from(
        context,
        "raw",
        key,
        name,
        Some(node.clone()),
        Amount {
            disk_bytes: size,
            ..Amount::default()
        },
        true,
    )?;
    let _operation = operations::lock(controller, &item.kind, &item.key).await?;
    {
        let mut slot = controller.db().await.map_err(internal)?;
        let tx = slot
            .as_mut()
            .unwrap()
            .transaction()
            .await
            .map_err(internal)?;
        controller.lock(&tx).await.map_err(internal)?;
        validate_create(&tx, &controller.0.name, context, group).await?;
        if allowed_nodes(&tx, &controller.0.name, group)
            .await?
            .is_some_and(|nodes| !nodes.contains(&node))
        {
            return Err(forbidden("node_not_allowed"));
        }
        for (kind, key) in &dependencies {
            let target = resource(&tx, &controller.0.name, kind, key)
                .await
                .map_err(internal)?
                .ok_or_else(|| forbidden("registered RAW source required"))?;
            if kind == "snapshot" {
                if target.pending {
                    return Err(conflict("snapshot operation pending"));
                }
                let parent = resource(
                    &tx,
                    &controller.0.name,
                    "vm",
                    target.reference.as_deref().unwrap_or_default(),
                )
                .await
                .map_err(internal)?
                .ok_or_else(|| forbidden("snapshot owner is unknown"))?;
                group_can_use(&tx, &controller.0.name, &parent, group, context).await?;
            } else {
                group_can_use(&tx, &controller.0.name, &target, group, context).await?;
            }
        }
        reserve_resource(&tx, &controller.0.name, &item).await?;
        idempotency::link(&tx, &controller.0.name, "raw", &item.key).await?;
        set_dependencies(&tx, &controller.0.name, "raw", &item.key, &dependencies).await?;
        operations::begin(
            &tx,
            &controller.0.name,
            &item,
            "create",
            &json!({"variant":action}),
        )
        .await?;
        tx.commit().await.map_err(internal)?;
    }
    let result = match action {
        "overlay" => {
            raw_overlay_create(
                State(controller.clone()),
                request_parts.headers,
                Path((node, backend)),
                Json(serde_json::from_value(payload.unwrap()).map_err(|e| bad(e.to_string()))?),
            )
            .await
        }
        "docker" => {
            raw_docker_create(
                State(controller.clone()),
                request_parts.headers,
                Path((node, backend)),
                Json(serde_json::from_value(payload.unwrap()).map_err(|e| bad(e.to_string()))?),
            )
            .await
        }
        "upload" => raw_upload::disk(controller, &node, &backend, request_parts.headers, stream.unwrap()).await,
        "qcow2" => {
            raw_qcow2::import(
                State(controller.clone()),
                request_parts.headers,
                Path((node, backend)),
                stream.unwrap(),
            )
            .await
        }
        _ => unreachable!(),
    };
    complete_created(
        controller,
        item,
        result.unwrap_or_else(IntoResponse::into_response),
    )
    .await
}

async fn resize_volume(
    controller: &Controller,
    item: &Resource,
    request: HttpRequest,
    next: Next,
) -> Http<Response> {
    let _operation = operations::lock(controller, &item.kind, &item.key).await?;
    let (mut parts, body) = request.into_parts();
    let bytes = to_bytes(body, 64 << 10).await.map_err(internal)?;
    let value: Value = serde_json::from_slice(&bytes).map_err(|_| bad("invalid volume size"))?;
    let size = value["size_gib"]
        .as_i64()
        .filter(|n| (1..=128).contains(n))
        .ok_or_else(|| bad("invalid volume size"))?
        << 30;
    if size < item.amount.disk_bytes {
        return Err(conflict("disk cannot be shrunk"));
    }
    {
        let mut slot = controller.db().await.map_err(internal)?;
        let tx = slot
            .as_mut()
            .unwrap()
            .transaction()
            .await
            .map_err(internal)?;
        controller.lock(&tx).await.map_err(internal)?;
        let current = resource(&tx, &controller.0.name, &item.kind, &item.key)
            .await
            .map_err(internal)?
            .ok_or_else(|| missing("volume not found"))?;
        if current.pending || current.amount.disk_bytes != item.amount.disk_bytes {
            return Err(conflict("volume operation pending"));
        }
        require(
            rights(&tx, &controller.0.name, &ctx()?, &current)
                .await
                .map_err(internal)?,
            Action::Manage,
        )?;
        adjustment(
            &tx,
            &controller.0.name,
            &current,
            Amount {
                disk_bytes: size,
                ..current.amount
            },
        )
        .await?;
        tx.execute("UPDATE remu_access_resource SET pending=true WHERE cluster=$1 AND kind=$2 AND resource_key=$3",&[&controller.0.name,&item.kind,&item.key]).await.map_err(internal)?;
        operations::begin(
            &tx,
            &controller.0.name,
            &item,
            "resize",
            &json!({"old_size":item.amount.disk_bytes,"new_size":size}),
        )
        .await?;
        tx.commit().await.map_err(internal)?;
    }
    parts.headers.remove(header::CONTENT_LENGTH);
    let response = next
        .run(HttpRequest::from_parts(parts, Body::from(bytes)))
        .await;
    if response.status().is_success() || response.status().is_client_error() {
        if let Ok(operations::Backend::Present(value)) = operations::probe(controller, item).await {
            if let Some(actual) = value["size_bytes"].as_i64() {
                let mut reserved = item.clone();
                reserved.amount.disk_bytes = size;
                if actual >= item.amount.disk_bytes && actual <= size {
                    operations::settle_created(controller, &reserved, &value).await?;
                    return Ok(response);
                }
            }
        }
        // A failed response with no authoritative backend size retains the
        // larger reservation for reconciliation.
        if response.status().is_client_error() {
            return Ok(response);
        }
        let mut slot = controller.db().await.map_err(internal)?;
        let tx = slot
            .as_mut()
            .unwrap()
            .transaction()
            .await
            .map_err(internal)?;
        controller.lock(&tx).await.map_err(internal)?;
        let size = if response.status().is_success() {
            size
        } else {
            item.amount.disk_bytes
        };
        tx.execute("UPDATE remu_access_resource SET pending=false,disk_bytes=$4 WHERE cluster=$1 AND kind=$2 AND resource_key=$3",&[&controller.0.name,&item.kind,&item.key,&size]).await.map_err(internal)?;
        operations::finish(&tx, &controller.0.name, &item.kind, &item.key)
            .await
            .map_err(internal)?;
        tx.commit().await.map_err(internal)?;
    }
    Ok(response)
}

fn redact_unassigned_node(value: &mut Value) {
    if let Some(fields) = value.as_object_mut() {
        fields.retain(|key, _| matches!(key.as_str(), "name" | "state" | "architecture"));
    }
}

fn redact_node(value: &mut Value) {
    if let Some(object) = value.as_object_mut() {
        object.retain(|key, _| {
            matches!(
                key.as_str(),
                "name"
                    | "state"
                    | "architecture"
                    | "total"
                    | "available"
                    | "status"
                    | "network_ready"
                    | "network_only"
                    | "vm_disabled"
                    | "raw_boot_targets"
                    | "storage_free_bytes"
                    | "container_vms"
                    | "gpu_devices"
                    | "dxg_proxy_available"
                    | "gpu_proxy"
            )
        });
    }
}

async fn eligible_for_context(
    controller: &Controller,
    context: &Context,
) -> Http<Option<HashSet<String>>> {
    if context.actor.admin && context.view_group.is_none() {
        return Ok(None);
    }
    let slot = controller.read_db().await.map_err(internal)?;
    let client = slot.client();
    let groups: Vec<_> = context
        .view_group
        .iter()
        .chain(
            if context.view_group.is_none() {
                Some(context.members.keys())
            } else {
                None
            }
            .into_iter()
            .flatten(),
        )
        .collect();
    let mut nodes = HashSet::new();
    for group in groups {
        match allowed_nodes(client, &controller.0.name, group).await? {
            None => return Ok(None),
            Some(eligible) => nodes.extend(eligible),
        }
    }
    Ok(Some(nodes))
}

async fn create_named(
    controller: &Controller,
    context: &Context,
    kind: &str,
    parts: &[&str],
    request: HttpRequest,
    next: Next,
) -> Http<Response> {
    let (request_parts, body) = request.into_parts();
    let bytes = to_bytes(body, 1 << 20)
        .await
        .map_err(|_| bad("request too large"))?;
    let mut payload: Value =
        serde_json::from_slice(&bytes).map_err(|_| bad("invalid resource request"))?;
    let name = payload["name"]
        .as_str()
        .ok_or_else(|| bad("resource name required"))?
        .to_owned();
    if !valid_name(&name) {
        return Err(bad("invalid resource name"));
    }
    let group = context.group.as_deref().unwrap();
    let real_name = new_backend_name()?;
    let node = if kind == "raw" {
        parts.get(2).map(|n| (*n).to_owned())
    } else {
        None
    };
    let key = if let Some(node) = &node {
        format!("{node}/{real_name}")
    } else {
        real_name.clone()
    };
    let mut amount = Amount::default();
    if matches!(kind, "raw" | "rbd") {
        let gib = payload["size_gib"]
            .as_u64()
            .filter(|n| (1..=128).contains(n))
            .ok_or_else(|| bad("invalid disk size"))?;
        amount.disk_bytes = (gib << 30) as i64;
    } else if kind == "cephfs" {
        amount.disk_bytes = payload["quota_bytes"]
            .as_i64()
            .filter(|bytes| *bytes > 0)
            .ok_or_else(|| bad("CephFS quota_bytes is required"))?;
    } else if !matches!(
        kind,
        "network" | "router" | "forward" | "ingress" | "certificate" | "service_group"
    ) {
        return Err(forbidden(
            "group resource creation is not available for this resource type",
        ));
    }
    let item = resource_from(context, kind, key, name, node, amount, true)?;
    let _operation = operations::lock(controller, &item.kind, &item.key).await?;
    let snapshot_demand = if kind == "service_group" {
        let config: ServiceGroupConfig =
            serde_json::from_value(payload.clone()).map_err(|error| bad(error.to_string()))?;
        if !config.snapshot_id.is_empty() {
            {
                let slot = controller.db().await.map_err(internal)?;
                snapshot_use(
                    slot.as_ref().unwrap(),
                    &controller.0.name,
                    context,
                    group,
                    &config.snapshot_id,
                    &config.source_node,
                )
                .await?;
            }
            let source = raw_node(controller, &config.source_node).await?;
            Some(
                controller
                    .snapshot_demand(&source, &config.snapshot_id)
                    .await
                    .map_err(|error| unavailable(error.to_string()))?,
            )
        } else {
            None
        }
    } else {
        None
    };
    {
        let mut slot = controller.db().await.map_err(internal)?;
        let tx = slot
            .as_mut()
            .unwrap()
            .transaction()
            .await
            .map_err(internal)?;
        controller.lock(&tx).await.map_err(internal)?;
        validate_create(&tx, &controller.0.name, context, &item.group).await?;
        if let Some(node) = &item.node {
            if allowed_nodes(&tx, &controller.0.name, &item.group)
                .await?
                .is_some_and(|nodes| !nodes.contains(node))
            {
                return Err(forbidden("node_not_allowed"));
            }
        }
        let dependencies = validate_named_references(
            &tx,
            &controller.0.name,
            context,
            &item.group,
            kind,
            &payload,
            snapshot_demand,
        )
        .await?;
        reserve_resource(&tx, &controller.0.name, &item).await?;
        set_dependencies(
            &tx,
            &controller.0.name,
            &item.kind,
            &item.key,
            &dependencies,
        )
        .await?;
        let detail = if matches!(kind, "rbd" | "cephfs") {
            let mut storage = payload.clone();
            storage["name"] = json!(real_name);
            json!({"storage":storage})
        } else {
            json!({})
        };
        operations::begin(&tx, &controller.0.name, &item, "create", &detail).await?;
        tx.commit().await.map_err(internal)?;
    }
    payload["name"] = json!(real_name);
    let request = HttpRequest::from_parts(
        request_parts,
        Body::from(serde_json::to_vec(&payload).map_err(internal)?),
    );
    complete_created(controller, item, next.run(request).await).await
}

async fn update_named(
    controller: &Controller,
    context: &Context,
    item: &Resource,
    request: HttpRequest,
    next: Next,
) -> Http<Response> {
    let _operation = operations::lock(controller, &item.kind, &item.key).await?;
    let (mut parts, body) = request.into_parts();
    let bytes = to_bytes(body, 1 << 20).await.map_err(internal)?;
    let payload: Value =
        serde_json::from_slice(&bytes).map_err(|_| bad("invalid resource update"))?;
    let (old, new, before_hash) = {
        let mut slot = controller.db().await.map_err(internal)?;
        let tx = slot
            .as_mut()
            .unwrap()
            .transaction()
            .await
            .map_err(internal)?;
        controller.lock(&tx).await.map_err(internal)?;
        let current = resource(&tx, &controller.0.name, &item.kind, &item.key)
            .await
            .map_err(internal)?
            .ok_or_else(|| missing("resource not found"))?;
        if current.pending {
            return Err(conflict("resource operation pending"));
        }
        require(
            rights(&tx, &controller.0.name, context, &current)
                .await
                .map_err(internal)?,
            Action::Manage,
        )?;
        let old:Vec<(String,String)>=tx.query("SELECT target_kind,target_key FROM remu_access_dependency WHERE cluster=$1 AND consumer_kind=$2 AND consumer_key=$3",&[&controller.0.name,&item.kind,&item.key]).await.map_err(internal)?.into_iter().map(|row|(row.get(0),row.get(1))).collect();
        let before_hash = operations::config_hash(&tx, &controller.0.name, &item.kind, &item.key)
            .await
            .map_err(internal)?;
        let new = validate_named_references(
            &tx,
            &controller.0.name,
            context,
            &item.group,
            &item.kind,
            &payload,
            None,
        )
        .await?;
        let mut combined = old.clone();
        combined.extend(new.clone());
        set_dependencies(&tx, &controller.0.name, &item.kind, &item.key, &combined).await?;
        tx.execute("UPDATE remu_access_resource SET pending=true WHERE cluster=$1 AND kind=$2 AND resource_key=$3",&[&controller.0.name,&item.kind,&item.key]).await.map_err(internal)?;
        operations::begin(
            &tx,
            &controller.0.name,
            &item,
            "update",
            &json!({"old":old,"new":new,"before_hash":before_hash}),
        )
        .await?;
        tx.commit().await.map_err(internal)?;
        (old, new, before_hash)
    };
    parts.headers.remove(header::CONTENT_LENGTH);
    let response = next
        .run(HttpRequest::from_parts(parts, Body::from(bytes)))
        .await;
    if response.status().is_success() || response.status().is_client_error() {
        let mut slot = controller.db().await.map_err(internal)?;
        let tx = slot
            .as_mut()
            .unwrap()
            .transaction()
            .await
            .map_err(internal)?;
        controller.lock(&tx).await.map_err(internal)?;
        let current_hash = operations::config_hash(&tx, &controller.0.name, &item.kind, &item.key)
            .await
            .map_err(internal)?;
        if current_hash.is_none() {
            return Ok(response);
        }
        set_dependencies(
            &tx,
            &controller.0.name,
            &item.kind,
            &item.key,
            if current_hash != before_hash {
                &new
            } else {
                &old
            },
        )
        .await?;
        tx.execute("UPDATE remu_access_resource SET pending=false WHERE cluster=$1 AND kind=$2 AND resource_key=$3",&[&controller.0.name,&item.kind,&item.key]).await.map_err(internal)?;
        operations::finish(&tx, &controller.0.name, &item.kind, &item.key)
            .await
            .map_err(internal)?;
        tx.commit().await.map_err(internal)?;
    }
    Ok(response)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct GroupNetworkPolicy {
    nat_allowed: bool,
    external_ports: Vec<i32>,
    ingress_domains: Vec<String>,
}

async fn network_policy(
    client: &impl GenericClient,
    cluster: &str,
    group: &str,
) -> Http<GroupNetworkPolicy> {
    let row=client.query_opt("SELECT nat_allowed,external_ports,ingress_domains FROM remu_access_group WHERE cluster=$1 AND id=$2",&[&cluster,&group]).await.map_err(internal)?.ok_or_else(||missing("group not found"))?;
    Ok(GroupNetworkPolicy {
        nat_allowed: row.get(0),
        external_ports: row.get(1),
        ingress_domains: row.get(2),
    })
}
async fn network_policy_show(
    State(controller): State<Controller>,
    Path(group): Path<String>,
) -> Http<Json<GroupNetworkPolicy>> {
    ctx()?.require_group(&group)?;
    let slot = controller.read_db().await.map_err(internal)?;
    Ok(Json(
        network_policy(slot.client(), &controller.0.name, &group).await?,
    ))
}
async fn network_policy_update(
    State(controller): State<Controller>,
    Path(group): Path<String>,
    Json(mut body): Json<GroupNetworkPolicy>,
) -> Http<Json<GroupNetworkPolicy>> {
    ctx()?.require_admin()?;
    if body.external_ports.len() > 4096
        || body
            .external_ports
            .iter()
            .any(|port| !(1..=65535).contains(port))
    {
        return Err(bad("invalid external ports"));
    }
    if body.ingress_domains.len() > 1024 {
        return Err(bad("too many ingress domains"));
    }
    body.ingress_domains = body
        .ingress_domains
        .iter()
        .map(|domain| {
            crate::cluster::ingress::normalize_domain(domain)
                .ok_or_else(|| bad("invalid ingress domain"))
        })
        .collect::<Http<_>>()?;
    body.external_ports.sort_unstable();
    body.external_ports.dedup();
    body.ingress_domains.sort();
    body.ingress_domains.dedup();
    let mut slot = controller.db().await.map_err(internal)?;
    let tx = slot
        .as_mut()
        .unwrap()
        .transaction()
        .await
        .map_err(internal)?;
    controller.lock(&tx).await.map_err(internal)?;
    let count=tx.execute("UPDATE remu_access_group SET nat_allowed=$3,external_ports=$4,ingress_domains=$5 WHERE cluster=$1 AND id=$2",&[&controller.0.name,&group,&body.nat_allowed,&body.external_ports,&body.ingress_domains]).await.map_err(internal)?;
    if count == 0 {
        return Err(missing("group not found"));
    }
    tx.commit().await.map_err(internal)?;
    Ok(Json(body))
}

async fn use_dependency(
    client: &impl GenericClient,
    cluster: &str,
    context: &Context,
    group: &str,
    kind: &str,
    key: &str,
) -> Http<(String, String)> {
    let item = resource(client, cluster, kind, key)
        .await
        .map_err(internal)?
        .filter(|item| !item.pending)
        .ok_or_else(|| forbidden("registered resource required"))?;
    group_can_use(client, cluster, &item, group, context).await?;
    Ok((item.kind, item.key))
}

async fn validate_named_references(
    client: &impl GenericClient,
    cluster: &str,
    context: &Context,
    group: &str,
    kind: &str,
    payload: &Value,
    snapshot_demand: Option<crate::server::artifacts::SnapshotDemand>,
) -> Http<Vec<(String, String)>> {
    let mut refs = Vec::new();
    let policy = network_policy(client, cluster, group).await?;
    match kind {
        "rbd" => {
            if let Some(source) = payload["clone_from"].as_str() {
                refs.push(
                    use_dependency(client, cluster, context, group, "rbd", source).await?,
                );
            }
        }
        "network" => {
            if payload["nat"]["enabled"].as_bool() == Some(true)
                && !context.actor.admin
                && !policy.nat_allowed
            {
                return Err(forbidden("NAT is not enabled for this group"));
            }
        }
        "router" => {
            if let Some(node) = payload["owner_node"].as_str() {
                if allowed_nodes(client, cluster, group)
                    .await?
                    .is_some_and(|nodes| !nodes.contains(node))
                {
                    return Err(forbidden("node_not_allowed"));
                }
            }
            for interface in payload["interfaces"]
                .as_array()
                .ok_or_else(|| bad("router interfaces required"))?
            {
                let lan = interface["lan"]
                    .as_str()
                    .ok_or_else(|| bad("LAN is required"))?;
                refs.push(use_dependency(client, cluster, context, group, "network", lan).await?);
            }
        }
        "forward" | "ingress" => {
            let port = payload["external_port"]
                .as_i64()
                .and_then(|value| i32::try_from(value).ok())
                .ok_or_else(|| bad("external port required"))?;
            if !context.actor.admin && !policy.external_ports.contains(&port) {
                return Err(forbidden("external port is not allowed for this group"));
            }
            if kind == "ingress" {
                let domain = payload["domain"]
                    .as_str()
                    .and_then(crate::cluster::ingress::normalize_domain)
                    .ok_or_else(|| bad("invalid domain"))?;
                if !context.actor.admin && !policy.ingress_domains.contains(&domain) {
                    return Err(forbidden("domain is not allowed for this group"));
                }
                if let Some(cert) = payload["certificate"].as_str() {
                    refs.push(
                        use_dependency(client, cluster, context, group, "certificate", cert)
                            .await?,
                    );
                }
            }
            match payload["target"]["type"].as_str() {
                Some("vm") => refs.push(
                    use_dependency(
                        client,
                        cluster,
                        context,
                        group,
                        "vm",
                        payload["target"]["id"]
                            .as_str()
                            .ok_or_else(|| bad("VM target required"))?,
                    )
                    .await?,
                ),
                Some("service_group") => refs.push(
                    use_dependency(
                        client,
                        cluster,
                        context,
                        group,
                        "service_group",
                        payload["target"]["name"]
                            .as_str()
                            .ok_or_else(|| bad("service target required"))?,
                    )
                    .await?,
                ),
                Some("lan_ip") => {
                    let lan = payload["target"]["lan"]
                        .as_str()
                        .ok_or_else(|| bad("LAN target required"))?;
                    let ip = payload["target"]["ip"]
                        .as_str()
                        .ok_or_else(|| bad("IP target required"))?;
                    refs.push(
                        use_dependency(client, cluster, context, group, "network", lan).await?,
                    );
                    if let Some(row)=client.query_opt("SELECT vm_id FROM remu_cluster_network_lease WHERE cluster=$1 AND network=$2 AND host(address)=$3",&[&cluster,&lan,&ip]).await.map_err(internal)? {
                        refs.push(use_dependency(client,cluster,context,group,"vm",&row.get::<_,String>(0)).await?);
                    }else if !context.actor.admin{return Err(forbidden("forward target must be an authorized VM"));}
                }
                _ => return Err(bad("invalid service target")),
            }
        }
        "service_group" => {
            let config: ServiceGroupConfig =
                serde_json::from_value(payload.clone()).map_err(|error| bad(error.to_string()))?;
            if let Some(ids) = config.vm_ids.as_deref().or_else(|| config.source_vm_id.as_ref().map(std::slice::from_ref)) {
                if ids.is_empty() || ids.len() > 128 {
                    return Err(bad("select 1 to 128 distinct VMs"));
                }
                refs.push(use_dependency(client, cluster, context, group, "network", &config.lan).await?);
                for id in ids {
                    // Legacy VMs have no access record. Only a cluster admin can attach one.
                    // The service member FK protects it from deletion without assigning ownership.
                    let source = resource(client, cluster, "vm", id).await.map_err(internal)?;
                    if config.source_vm_id.is_some() {
                        let row = client.query_one(
                            "SELECT node,request FROM remu_cluster_vm WHERE cluster=$1 AND id=$2",
                            &[&cluster, &id],
                        ).await.map_err(internal)?;
                        let node: String = row.get(0);
                        let request: crate::api::Request = serde_json::from_value(row.get(1)).map_err(internal)?;
                        if let Some(boot) = request.boot {
                            for path in boot_artifacts(&boot) {
                                let artifact = authorized_reference(
                                    client, cluster, &["artifact"], path, Some(&node), group, context,
                                ).await?;
                                refs.push((artifact.kind, artifact.key));
                            }
                        }
                    }
                    if context.actor.admin && source.is_none() {
                        continue;
                    }
                    if config.source_vm_id.is_some() {
                        let vm = source.as_ref().ok_or_else(|| forbidden("registered source VM required"))?;
                        require(rights(client, cluster, context, vm).await.map_err(internal)?, Action::Manage)?;
                        if vm.group != group {
                            return Err(forbidden("the source VM must belong to the selected group"));
                        }
                    }
                    refs.push(use_dependency(client, cluster, context, group, "vm", id).await?);
                }
                return Ok(refs);
            }
            let mut amount = Amount::default();
            if let Some(boot) = config.boot {
                let request = crate::api::Request {
                    name: config.name.clone(),
                    boot: Some(boot.clone()),
                    network: "lan".into(),
                    lan: config.lan.clone(),
                    ..Default::default()
                };
                refs = vm_references(
                    client,
                    cluster,
                    context,
                    group,
                    &request,
                    Some(&config.source_node),
                )
                .await?;
                let min = i64::from(config.autoscale.min);
                amount.cpus = i64::from(boot.cpus) * min;
                amount.memory_mib = i64::from(boot.memory_mib) * min;
                amount.vms = min;
                if !boot.disk.is_empty() {
                    let volume = reference_resource(
                        client,
                        cluster,
                        &["raw", "rbd"],
                        &boot.disk,
                        Some(&config.source_node),
                    )
                    .await?;
                    amount.disk_bytes = volume.amount.disk_bytes.saturating_mul(min);
                }
            } else {
                let snapshot = snapshot_use(
                    client,
                    cluster,
                    context,
                    group,
                    &config.snapshot_id,
                    &config.source_node,
                )
                .await?;
                refs.push((snapshot.kind, snapshot.key));
                refs.push(
                    use_dependency(client, cluster, context, group, "network", &config.lan).await?,
                );
                let demand = snapshot_demand
                    .ok_or_else(|| unavailable("snapshot template information unavailable"))?;
                let min = i64::from(config.autoscale.min);
                amount.vms = min;
                amount.cpus = i64::from(demand.cpus) * min;
                amount.memory_mib = i64::from(demand.memory_mib) * min;
                amount.disk_bytes = i64::try_from(demand.disk_bytes)
                    .map_err(internal)?
                    .saturating_mul(min);
            }
            let (limits, allocated, pending) = quota(client, cluster, group).await?;
            limits.check(allocated, pending, amount)?;
        }
        _ => {}
    }
    Ok(refs)
}

pub(in crate::cluster) struct VmAdmission {
    pub group: String,
    pub owner: String,
    pub display_name: String,
    pub visibility: String,
    pub dependencies: Vec<(String, String)>,
    pub disk_name: Option<String>,
}

pub(in crate::cluster) async fn vm_placement_nodes(
    client: &impl GenericClient,
    cluster: &str,
    service: Option<&str>,
) -> Http<Option<HashSet<String>>> {
    let group = if let Some(service) = service {
        resource(client, cluster, "service_group", service)
            .await
            .map_err(internal)?
            .map(|item| item.group)
    } else {
        current().and_then(|context| context.group)
    };
    match group {
        Some(group) => allowed_nodes(client, cluster, &group).await,
        None => Ok(None),
    }
}

pub(in crate::cluster) async fn vm_admission(
    client: &impl GenericClient,
    cluster: &str,
    service: Option<&str>,
    request: &crate::api::Request,
    original: Option<&crate::api::Request>,
    target: &str,
) -> Http<Option<VmAdmission>> {
    let (group, owner, display_name, visibility, dependencies, disk_name) = if let Some(service) =
        service
    {
        let Some(parent) = resource(client, cluster, "service_group", service)
            .await
            .map_err(internal)?
        else {
            return Ok(None);
        };
        if parent.pending {
            return Err(conflict("service group operation pending"));
        }
        let dependencies=client.query("SELECT target_kind,target_key FROM remu_access_dependency WHERE cluster=$1 AND consumer_kind='service_group' AND consumer_key=$2",&[&cluster,&service]).await.map_err(internal)?.into_iter().map(|r|(r.get(0),r.get(1))).collect();
        (
            parent.group,
            parent.owner,
            request.name.clone(),
            parent.visibility,
            dependencies,
            None,
        )
    } else if let Some(context) = current() {
        let Some(group) = context.group.clone() else {
            return Ok(None);
        };
        validate_create(client, cluster, &context, &group).await?;
        let source = original.unwrap_or(request);
        let display_name = context
            .display_name
            .clone()
            .unwrap_or_else(|| request.name.clone());
        let mut dependencies = if !source.snapshot_template_id.is_empty() {
            let snapshot = snapshot_use(
                client,
                cluster,
                &context,
                &group,
                &source.snapshot_template_id,
                &source.source_node,
            )
            .await?;
            let mut refs = vec![(snapshot.kind, snapshot.key)];
            if let Some(boot) = &request.boot {
                for path in boot_artifacts(boot) {
                    let item = authorized_reference(
                        client, cluster, &["artifact"], path, Some(&source.source_node), &group, &context,
                    ).await?;
                    refs.push((item.kind, item.key));
                }
            }
            if !request.boot.as_ref().is_some_and(|b| b.no_network) {
                for lan in crate::net::lan_requests(request).map_err(|e| bad(e.to_string()))? {
                    let item = resource(client, cluster, "network", &lan.name)
                        .await
                        .map_err(internal)?
                        .ok_or_else(|| forbidden("registered LAN required"))?;
                    group_can_use(client, cluster, &item, &group, &context).await?;
                    refs.push((item.kind, item.key));
                }
            }
            refs
        } else {
            let source_node = if source.source_node.is_empty() {
                target
            } else {
                source.source_node.as_str()
            };
            vm_references(client, cluster, &context, &group, source, Some(source_node)).await?
        };
        dependencies.dedup();
        let disk_name = if !source.snapshot_template_id.is_empty()
            || (!source.source_node.is_empty()
                && crate::server::artifacts::disk_artifact(&request.boot.as_ref().unwrap().disk)
                    .is_some())
        {
            Some(format!("{display_name}-root"))
        } else {
            context.disk_name
        };
        (
            group,
            context.actor.id,
            display_name,
            context.visibility,
            dependencies,
            disk_name,
        )
    } else {
        return Ok(None);
    };
    Ok(Some(VmAdmission {
        group,
        owner,
        display_name,
        visibility,
        dependencies,
        disk_name,
    }))
}

pub(super) async fn snapshot_template_demand(
    State(controller): State<Controller>,
    Path(id): Path<String>,
) -> Http<Json<crate::server::artifacts::SnapshotDemand>> {
    let context = ctx()?;
    let group = context
        .group
        .as_ref()
        .or(context.view_group.as_ref())
        .ok_or_else(|| bad("group_id required"))?;
    let source = {
        let slot = controller.db().await.map_err(internal)?;
        let client = slot.as_ref().unwrap();
        validate_create(client, &controller.0.name, &context, group).await?;
        let item = resource(client, &controller.0.name, "snapshot", &id)
            .await
            .map_err(internal)?
            .ok_or_else(|| missing("snapshot not found"))?;
        let node = item
            .node
            .ok_or_else(|| missing("snapshot node not found"))?;
        snapshot_use(client, &controller.0.name, &context, group, &id, &node).await?;
        node
    };
    let endpoint = raw_node(&controller, &source).await?;
    let demand = controller
        .snapshot_demand(&endpoint, &id)
        .await
        .map_err(|error| conflict(error.to_string()))?;
    Ok(Json(demand))
}

async fn snapshot_use(
    client: &impl GenericClient,
    cluster: &str,
    context: &Context,
    group: &str,
    id: &str,
    node: &str,
) -> Http<Resource> {
    let snapshot = resource(client, cluster, "snapshot", id)
        .await
        .map_err(internal)?
        .filter(|item| !item.pending)
        .ok_or_else(|| forbidden("completed registered snapshot required"))?;
    if snapshot.node.as_deref() != Some(node) {
        return Err(bad("snapshot source node does not match"));
    }
    let parent = resource(
        client,
        cluster,
        "vm",
        snapshot.reference.as_deref().unwrap_or_default(),
    )
    .await
    .map_err(internal)?
    .ok_or_else(|| forbidden("snapshot owner is unknown"))?;
    group_can_use(client, cluster, &parent, group, context).await?;
    Ok(snapshot)
}

fn boot_artifacts(boot: &crate::api::Boot) -> impl Iterator<Item = &str> {
    [&boot.kernel, &boot.initrd, &boot.seed, &boot.bios]
        .into_iter()
        .map(String::as_str)
        .filter(|path| !path.is_empty())
}

// A cached copy is usable only through the registration that authorized it.
// Legacy VMs have no owner record, so require an exact node and path match.
pub(in crate::cluster) async fn check_boot_artifacts(
    client: &impl GenericClient,
    cluster: &str,
    boot: &crate::api::Boot,
    node: Option<&str>,
    consumer: Option<(&str, &str)>,
) -> Http<()> {
    let mut paths: Vec<_> = boot_artifacts(boot).collect();
    if let Some(("vm", id)) = consumer
        && boot.architecture == crate::api::Architecture::Aarch64
        && !boot.kernel.is_empty() && !boot.initrd.is_empty()
        && client.query_opt(
            "SELECT 1 FROM remu_cluster_vm WHERE cluster=$1 AND id=$2 AND node=$3
             AND container_runtime=ARRAY[$4::text, $5::text]",
            &[&cluster, &id, &node, &boot.kernel, &boot.initrd],
        ).await.map_err(internal)?.is_some()
    {
        // The pair belongs to this VM only, including on subsequent cold starts.
        paths.retain(|path| *path != boot.kernel && *path != boot.initrd);
    }
    if paths.is_empty() {
        return Ok(());
    }
    if client.query_opt(
        "SELECT 1 FROM remu_access_enabled WHERE cluster=$1", &[&cluster],
    ).await.map_err(internal)?.is_none() {
        return Ok(());
    }
    let (kind, key) = consumer.unwrap_or(("", ""));
    let rows = client.query(
        "SELECT a.node, a.reference, d.target_key IS NOT NULL
         FROM remu_access_resource a
         LEFT JOIN remu_access_resource c ON c.cluster=a.cluster AND c.kind=$2 AND c.resource_key=$3
         LEFT JOIN remu_access_dependency d ON d.cluster=a.cluster AND d.consumer_kind=$2
            AND d.consumer_key=$3 AND d.target_kind=a.kind AND d.target_key=a.resource_key
         WHERE a.cluster=$1 AND a.kind='artifact' AND NOT a.pending
           AND (a.reference=ANY($4) OR d.target_key IS NOT NULL)
           AND (c.resource_key IS NULL OR d.target_key IS NOT NULL OR a.public_use
                OR (a.group_id=c.group_id AND a.owner_id=c.owner_id))",
        &[&cluster, &kind, &key, &paths],
    ).await.map_err(internal)?;
    for path in paths {
        let registered = rows.iter().any(|row| {
            let source: Option<&str> = row.get(0);
            let Some(reference) = row.get::<_, Option<&str>>(1) else { return false };
            let linked: bool = row.get(2);
            (node.is_none_or(|node| source == Some(node)) && reference == path)
                || (linked && crate::server::artifacts::disk_artifact(path)
                    .is_some_and(|hash| crate::server::artifacts::disk_artifact(reference) == Some(hash)))
        });
        if !registered {
            return Err(forbidden("registered boot artifact required on the VM node"));
        }
    }
    Ok(())
}

async fn vm_references(
    client: &impl GenericClient,
    cluster: &str,
    context: &Context,
    group: &str,
    request: &crate::api::Request,
    node: Option<&str>,
) -> Http<Vec<(String, String)>> {
    let boot = request
        .boot
        .as_ref()
        .ok_or_else(|| bad("boot settings required"))?;
    let mut references = Vec::new();
    for (value, kinds) in [
        (&boot.disk, &["raw", "rbd"][..]),
        (&boot.cdrom, &["iso"][..]),
        (&boot.shared_folder, &["cephfs"][..]),
        (&boot.kernel, &["artifact"][..]),
        (&boot.initrd, &["artifact"][..]),
        (&boot.seed, &["artifact"][..]),
        (&boot.bios, &["artifact"][..]),
    ] {
        if value.is_empty()
            || (std::ptr::eq(value, &boot.disk)
                && (boot.create_disk_gib != 0 || !boot.overlay_base.is_empty()))
        {
            continue;
        }
        let item =
            authorized_reference(client, cluster, kinds, value, node, group, context).await?;
        references.push((item.kind, item.key));
    }
    for disk in &boot.data_disks {
        let item = reference_resource(client, cluster, &["rbd"], disk, None).await?;
        group_can_use(client, cluster, &item, group, context).await?;
        references.push((item.kind, item.key));
    }
    if !boot.overlay_base.is_empty() {
        let node = node.unwrap_or_default();
        let rows=client.query(&format!("{RECORD} WHERE cluster=$1 AND kind='raw' AND split_part(resource_key,'/',2)=$2 AND ($3='' OR node=$3)"),&[&cluster,&boot.overlay_base,&node]).await.map_err(internal)?;
        if rows.len() != 1 {
            return Err(forbidden("registered overlay base required"));
        }
        let item = Resource::from_row(rows.into_iter().next().unwrap());
        group_can_use(client, cluster, &item, group, context).await?;
        references.push((item.kind, item.key));
    }
    for lan in if boot.no_network {
        vec![]
    } else {
        crate::net::lan_requests(request).map_err(|e| bad(e.to_string()))?
    } {
        let item = resource(client, cluster, "network", &lan.name)
            .await
            .map_err(internal)?
            .ok_or_else(|| forbidden("LAN requires group use permission"))?;
        group_can_use(client, cluster, &item, group, context).await?;
        references.push((item.kind, item.key));
    }
    Ok(references)
}

pub(super) async fn group_can_use(
    client: &impl GenericClient,
    cluster: &str,
    item: &Resource,
    group: &str,
    context: &Context,
) -> Http<()> {
    if item.pending {
        return Err(conflict("resource operation pending"));
    }
    let actor_rights = rights(client, cluster, context, item)
        .await
        .map_err(internal)?;
    if item.public_use && actor_rights.use_resource {
        return Ok(());
    }
    if !(item.kind == "network" && item.key == "default")
        && item.group == group
        && actor_rights.use_resource
        && (context.actor.admin || context.actor.id == item.owner)
    {
        return Ok(());
    }
    if item.visibility!="private" && client.query_opt("SELECT 1 FROM remu_access_share WHERE cluster=$1 AND kind=$2 AND resource_key=$3 AND recipient_group_id=$4 AND permission='use'", &[&cluster,&item.kind,&item.key,&group]).await.map_err(internal)?.is_some() && actor_rights.use_resource {return Ok(());}
    Err(forbidden(
        "resource use permission is required for the selected group",
    ))
}

async fn authorized_reference(
    client: &impl GenericClient,
    cluster: &str,
    kinds: &[&str],
    reference: &str,
    node: Option<&str>,
    group: &str,
    context: &Context,
) -> Http<Resource> {
    // Several independent artifact registrations may point at the same
    // content-addressed node file. Prefer the selected group's authorized
    // registration and record its identity instead of rejecting the path.
    let rows = client.query(&format!("{RECORD} WHERE cluster=$1 AND kind=ANY($2) AND reference=$3 AND NOT pending AND (node IS NULL OR $4::text IS NULL OR node=$4) ORDER BY (group_id=$5) DESC,(owner_id=$6) DESC,resource_key"),
        &[&cluster,&kinds,&reference,&node,&group,&context.actor.id]).await.map_err(internal)?;
    for row in rows {
        let item = Resource::from_row(row);
        match group_can_use(client, cluster, &item, group, context).await {
            Ok(()) => return Ok(item),
            Err(error) if error.0 == StatusCode::FORBIDDEN => {}
            Err(error) => return Err(error),
        }
    }
    Err(forbidden(
        "a registered resource with group use permission is required",
    ))
}

async fn reference_resource(
    client: &impl GenericClient,
    cluster: &str,
    kinds: &[&str],
    reference: &str,
    node: Option<&str>,
) -> Http<Resource> {
    let rows=client.query(&format!("{RECORD} WHERE cluster=$1 AND kind=ANY($2) AND reference=$3 AND NOT pending AND (node IS NULL OR $4::text IS NULL OR node=$4)"), &[&cluster,&kinds,&reference,&node]).await.map_err(internal)?;
    if rows.len() != 1 {
        return Err(forbidden("a registered resource is required"));
    }
    Ok(Resource::from_row(rows.into_iter().next().unwrap()))
}

pub(super) async fn validate_vm_request(
    controller: &Controller,
    request: &mut crate::api::Request,
    target: Option<&str>,
) -> Http<Option<HashSet<String>>> {
    let Some(context) = current() else {
        return Ok(None);
    };
    if context.enabled
        && request
            .boot
            .as_ref()
            .is_some_and(|boot| boot.shared_folder == "remu-share")
    {
        return Err(forbidden(
            "the common CephFS root is unavailable in group mode",
        ));
    }
    let Some(group) = context.group.as_deref() else {
        if context.enabled && let Some(boot) = &request.boot {
            let source = if request.source_node.is_empty() {
                target
            } else {
                Some(request.source_node.as_str())
            };
            let slot = controller.read_db().await.map_err(internal)?;
            check_boot_artifacts(slot.client(), &controller.0.name, boot, source, None).await?;
        }
        return Ok(None);
    };
    let slot = controller.db().await.map_err(internal)?;
    let client = slot.as_ref().unwrap();
    validate_create(client, &controller.0.name, &context, group).await?;
    let mut allowed = allowed_nodes(client, &controller.0.name, group).await?;
    if let Some(node) = target {
        if allowed.as_ref().is_some_and(|nodes| !nodes.contains(node)) {
            return Err(forbidden("node_not_allowed"));
        }
    }
    if !request.snapshot_template_id.is_empty() {
        snapshot_use(
            client,
            &controller.0.name,
            &context,
            group,
            &request.snapshot_template_id,
            &request.source_node,
        )
        .await?;
        return Ok(allowed);
    }
    if request.source_node.is_empty() && target.is_none() {
        if request
            .boot
            .as_ref()
            .is_some_and(|boot| !boot.overlay_base.is_empty())
        {
            return Err(bad("overlay creation requires a node"));
        }
        let mut candidates = HashSet::new();
        let mut rejected = None;
        for node in controller.nodes(client).await.map_err(internal)? {
            let name = &node.endpoint.name;
            if allowed
                .as_ref()
                .is_some_and(|allowed| !allowed.contains(name))
            {
                continue;
            }
            match vm_references(
                client,
                &controller.0.name,
                &context,
                group,
                request,
                Some(name),
            )
            .await
            {
                Ok(_) => {
                    candidates.insert(name.clone());
                }
                Err(error) => {
                    rejected = Some(error);
                }
            }
        }
        if candidates.is_empty() {
            return Err(rejected.unwrap_or_else(|| conflict("no_eligible_node")));
        }
        return Ok(Some(candidates));
    }
    let mut require_node = |node: &str| -> Http<()> {
        if target.is_some_and(|target| target != node)
            || allowed.as_ref().is_some_and(|nodes| !nodes.contains(node))
        {
            return Err(forbidden("node_not_allowed"));
        }
        allowed = Some(HashSet::from([node.to_owned()]));
        Ok(())
    };
    let boot = request
        .boot
        .as_mut()
        .ok_or_else(|| bad("boot settings required"))?;
    if !request.source_node.is_empty() {
        if target == Some(request.source_node.as_str()) {
            request.source_node.clear();
        }
    }
    for (reference, kinds) in [
        (&boot.disk, &["raw", "rbd"][..]),
        (&boot.cdrom, &["iso"][..]),
        (&boot.shared_folder, &["cephfs"][..]),
        (&boot.kernel, &["artifact"][..]),
        (&boot.initrd, &["artifact"][..]),
        (&boot.seed, &["artifact"][..]),
        (&boot.bios, &["artifact"][..]),
    ] {
        if reference.is_empty()
            || (std::ptr::eq(reference, &boot.disk)
                && (boot.create_disk_gib != 0 || !boot.overlay_base.is_empty()))
        {
            continue;
        }
        let source = if request.source_node.is_empty() {
            target
        } else {
            Some(request.source_node.as_str())
        };
        let resource = authorized_reference(
            client,
            &controller.0.name,
            kinds,
            reference,
            source,
            group,
            &context,
        )
        .await?;
        if let Some(node) = resource.node.as_deref() {
            if request.source_node.is_empty() {
                require_node(node)?;
            } else if node != request.source_node {
                return Err(bad("source node does not match the registered disk"));
            }
        }
    }
    for disk in &boot.data_disks {
        let item = reference_resource(client, &controller.0.name, &["rbd"], disk, None).await?;
        group_can_use(client, &controller.0.name, &item, group, &context).await?;
    }
    if !boot.overlay_base.is_empty() {
        let node = target.ok_or_else(|| bad("overlay creation requires a node"))?;
        let item = resource(
            client,
            &controller.0.name,
            "raw",
            &format!("{node}/{}", boot.overlay_base),
        )
        .await
        .map_err(internal)?
        .ok_or_else(|| forbidden("registered overlay base required"))?;
        group_can_use(client, &controller.0.name, &item, group, &context).await?;
    }
    let lans = if boot.no_network {
        vec![]
    } else {
        crate::net::lan_requests(request).map_err(|e| bad(e.to_string()))?
    };
    for lan in lans {
        let item = resource(client, &controller.0.name, "network", &lan.name)
            .await
            .map_err(internal)?
            .ok_or_else(|| forbidden("LAN must be assigned to the group or shared for use"))?;
        group_can_use(client, &controller.0.name, &item, group, &context).await?;
    }
    Ok(allowed)
}

pub(super) async fn preflight_snapshot_capacity(
    controller: &Controller,
    request: &crate::api::Request,
) -> Http<()> {
    let Some(context) = current() else {
        return Ok(());
    };
    let Some(group) = context.group else {
        return Ok(());
    };
    let source = raw_node(controller, &request.source_node).await?;
    let demand = controller
        .snapshot_demand(&source, &request.snapshot_template_id)
        .await
        .map_err(|error| unavailable(error.to_string()))?;
    let slot = controller.db().await.map_err(internal)?;
    let (limits, allocated, pending) =
        quota(slot.as_ref().unwrap(), &controller.0.name, &group).await?;
    let required = Amount {
        cpus: i64::from(demand.cpus),
        memory_mib: i64::from(demand.memory_mib),
        disk_bytes: i64::try_from(demand.disk_bytes).map_err(internal)?,
        vms: 1,
    };
    limits.check(allocated, pending, required)?;
    Ok(())
}

pub(super) async fn prepare_inline_volume(
    controller: &Controller,
    request: &mut crate::api::Request,
    target: Option<&str>,
    eligible: Option<&HashSet<String>>,
) -> Http<Option<String>> {
    let Some(context) = current() else {
        return Ok(None);
    };
    let Some(group) = context.group.as_deref() else {
        return Ok(None);
    };
    let requested_lans = if request.boot.as_ref().is_some_and(|boot| !boot.no_network) {
        crate::net::lan_requests(request).map_err(|error| bad(error.to_string()))?
    } else {
        vec![]
    };
    let Some(boot) = request.boot.as_mut() else {
        return Ok(None);
    };
    if boot.create_disk_gib == 0 && boot.overlay_base.is_empty() {
        return Ok(None);
    }
    if !request.source_node.is_empty() {
        return Err(bad(
            "inline managed volume cannot use a separate source node",
        ));
    }
    context
        .disk_name
        .as_deref()
        .filter(|name| valid_name(name))
        .ok_or_else(|| bad("valid RAW volume name required"))?;
    let allowed = {
        let slot = controller.db().await.map_err(internal)?;
        allowed_nodes(slot.as_ref().unwrap(), &controller.0.name, group).await?
    };
    if let Some(target) = target {
        if allowed
            .as_ref()
            .is_some_and(|nodes| !nodes.contains(target))
        {
            return Err(forbidden("node_not_allowed"));
        }
    }
    if !boot.overlay_base.is_empty() && target.is_none() {
        return Err(bad("overlay creation requires the base node"));
    }
    let ready_networks: HashSet<(String, String)> = {
        let slot = controller.db().await.map_err(internal)?;
        slot.as_ref().unwrap().query(
            "SELECT nn.node,nn.network FROM remu_cluster_node_network nn
             JOIN remu_cluster_network net ON net.cluster=nn.cluster AND net.name=nn.network
             WHERE nn.cluster=$1 AND nn.ready AND nn.applied_generation=net.generation AND NOT net.deleting",
            &[&controller.0.name],
        ).await.map_err(internal)?.into_iter().map(|row| (row.get(0),row.get(1))).collect()
    };
    let (nodes, tracked) = controller.inventory().await.map_err(internal)?;
    let candidate = nodes
        .into_iter()
        .filter(|node| {
            node.ready_for_vms()
                && target.is_none_or(|target| node.endpoint.name == target)
                && eligible.is_none_or(|nodes| nodes.contains(&node.endpoint.name))
                && requested_lans.iter().all(|lan| {
                    ready_networks.contains(&(node.endpoint.name.clone(), lan.name.clone()))
                })
                && allowed
                    .as_ref()
                    .is_none_or(|nodes| nodes.contains(&node.endpoint.name))
        })
        .filter(|node| {
            let free = node.status(&tracked).available;
            free.cpus >= u64::from(boot.cpus)
                && free.memory_mib >= u64::from(boot.memory_mib)
                && free.disk_bytes >= (u64::from(boot.create_disk_gib) << 30)
        })
        .max_by_key(|node| {
            let free = node.status(&tracked).available;
            (free.cpus, free.memory_mib, free.disk_bytes)
        })
        .ok_or_else(|| conflict("no_eligible_node"))?;
    let node = candidate.endpoint.name.clone();
    let reply = controller
        .node_request(
            candidate.endpoint,
            Method::GET,
            "/v1/node/storage/raw-root".into(),
            Bytes::new(),
            None,
        )
        .await
        .map_err(internal)?;
    if !reply.status.is_success() {
        return Err(unavailable("node managed RAW directory is unavailable"));
    }
    let body: Value = serde_json::from_slice(&reply.body).map_err(internal)?;
    let directory = body["path"]
        .as_str()
        .filter(|path| path.starts_with('/'))
        .ok_or_else(|| unavailable("invalid node RAW directory"))?;
    boot.disk = format!("{directory}/{}.raw", new_backend_name()?);
    Ok(Some(node))
}

pub(in crate::cluster) async fn reserve_vm(
    client: &impl GenericClient,
    cluster: &str,
    admission: &VmAdmission,
    guest: &Guest,
    disk_bytes: u64,
    boot: &crate::api::Boot,
) -> Http<()> {
    let amount = Amount {
        cpus: i64::from(guest.cpus.unwrap_or(0)),
        memory_mib: i64::from(guest.memory_mib.unwrap_or(0)),
        disk_bytes: if admission.disk_name.is_some() {
            0
        } else {
            i64::try_from(disk_bytes).map_err(|e| bad(e.to_string()))?
        },
        vms: 1,
    };
    reserve_resource(
        client,
        cluster,
        &Resource {
            kind: "vm".into(),
            key: guest.id.clone(),
            group: admission.group.clone(),
            owner: admission.owner.clone(),
            visibility: admission.visibility.clone(),
            public_use: false,
            description: String::new(),
            name: admission.display_name.clone(),
            node: guest.node.clone(),
            reference: None,
            amount,
            pending: true,
        },
    )
    .await?;
    let mut dependencies = admission.dependencies.clone();
    if let Some(name) = &admission.disk_name {
        let node = guest
            .node
            .as_deref()
            .ok_or_else(|| bad("managed RAW requires a node"))?;
        let artifact = crate::server::artifacts::disk_artifact(&boot.disk).is_some();
        let backend = if artifact {
            guest.id.as_str()
        } else {
            std::path::Path::new(&boot.disk)
                .file_stem()
                .and_then(|name| name.to_str())
                .ok_or_else(|| bad("invalid RAW path"))?
        };
        let key = format!("{node}/{backend}");
        reserve_resource(
            client,
            cluster,
            &Resource {
                kind: "raw".into(),
                key: key.clone(),
                group: admission.group.clone(),
                owner: admission.owner.clone(),
                visibility: "private".into(),
                public_use: false,
                description: String::new(),
                name: name.clone(),
                node: Some(node.into()),
                reference: (!artifact).then(|| boot.disk.clone()),
                amount: Amount {
                    disk_bytes: i64::try_from(disk_bytes).map_err(internal)?,
                    ..Amount::default()
                },
                pending: true,
            },
        )
        .await?;
        client.execute(
            "INSERT INTO remu_access_operation(cluster,kind,resource_key,operation,detail) VALUES($1,'raw',$2,'create',$3)",
            &[&cluster,&key,&json!({"inline_vm":guest.id})],
        ).await.map_err(internal)?;
        dependencies.push(("raw".into(), key));
    }
    set_dependencies(client, cluster, "vm", &guest.id, &dependencies).await?;
    idempotency::link(client, cluster, "vm", &guest.id).await
}

pub(super) async fn update_vm_usage(
    client: &impl GenericClient,
    cluster: &str,
    vm: &str,
    guest: &Guest,
) -> Http<()> {
    if let Some(item) = resource(client, cluster, "vm", vm)
        .await
        .map_err(internal)?
    {
        adjustment(
            client,
            cluster,
            &item,
            Amount {
                cpus: i64::from(guest.cpus.unwrap_or(0)),
                memory_mib: i64::from(guest.memory_mib.unwrap_or(0)),
                ..item.amount
            },
        )
        .await?;
    }
    Ok(())
}

pub(super) async fn check_vm_reference(
    controller: &Controller,
    vm: &str,
    kind: &str,
    key: &str,
) -> Http<()> {
    let context = ctx()?;
    let slot = controller.db().await.map_err(internal)?;
    let client = slot.as_ref().unwrap();
    if let Some(parent) = resource(client, &controller.0.name, "vm", vm)
        .await
        .map_err(internal)?
    {
        let item = resource(client, &controller.0.name, kind, key)
            .await
            .map_err(internal)?
            .ok_or_else(|| forbidden("resource must be registered in a group"))?;
        group_can_use(client, &controller.0.name, &item, &parent.group, &context).await?;
    }
    Ok(())
}

pub(super) async fn reserve_hot_disk_dependency(
    client: &impl GenericClient, cluster: &str, vm: &str, kind: &str, key: &str,
) -> Http<bool> {
    let context = ctx()?;
    let Some(parent) = resource(client, cluster, "vm", vm).await.map_err(internal)? else {
        return Ok(false);
    };
    require(rights(client, cluster, &context, &parent).await.map_err(internal)?, Action::Manage)?;
    let target = resource(client, cluster, kind, key).await.map_err(internal)?
        .ok_or_else(|| forbidden("resource must be registered in a group"))?;
    group_can_use(client, cluster, &target, &parent.group, &context).await?;
    if client.query_one("SELECT deleting FROM remu_access_resource WHERE cluster=$1 AND kind=$2 AND resource_key=$3", &[&cluster,&kind,&key]).await.map_err(internal)?.get::<_, bool>(0) {
        return Err(conflict("resource is being deleted"));
    }
    Ok(client.execute("INSERT INTO remu_access_dependency(cluster,consumer_kind,consumer_key,target_kind,target_key) VALUES($1,'vm',$2,$3,$4) ON CONFLICT DO NOTHING", &[&cluster,&vm,&kind,&key]).await.map_err(internal)? != 0)
}

pub(in crate::cluster) async fn lock_vm_operation(
    controller: &Controller,
    vm: &str,
) -> Http<impl Drop> {
    operations::lock(controller, "vm", vm).await
}

pub(super) async fn require_vm_manage(
    client: &impl GenericClient,
    cluster: &str,
    vm: &str,
) -> Http<Option<Resource>> {
    require_vm_action(client, cluster, vm, Action::Manage).await
}

pub(in crate::cluster) async fn require_vm_control(
    client: &impl GenericClient,
    cluster: &str,
    vm: &str,
) -> Http<()> {
    require_vm_action(client, cluster, vm, Action::Control)
        .await
        .map(|_| ())
}

pub(super) async fn require_vm_stop(
    client: &impl GenericClient,
    cluster: &str,
    vm: &str,
) -> Http<()> {
    require_vm_action(client, cluster, vm, Action::Stop)
        .await
        .map(|_| ())
}

async fn require_vm_action(
    client: &impl GenericClient,
    cluster: &str,
    vm: &str,
    action: Action,
) -> Http<Option<Resource>> {
    let context = ctx()?;
    let item = resource(client, cluster, "vm", vm)
        .await
        .map_err(internal)?;
    if let Some(item) = &item {
        require(
            rights(client, cluster, &context, item)
                .await
                .map_err(internal)?,
            action,
        )?;
        if item.pending {
            return Err(conflict("VM operation pending"));
        }
    } else if context.enabled && !context.actor.admin {
        return Err(missing("VM not found"));
    }
    Ok(item)
}

pub(super) async fn prepare_vm_media(
    tx: &tokio_postgres::Transaction<'_>,
    cluster: &str,
    vm: &str,
    path: &str,
    running: bool,
) -> Http<()> {
    let Some(parent) = require_vm_manage(tx, cluster, vm).await? else {
        return Ok(());
    };
    let mut iso = None;
    if !path.is_empty() {
        let item = reference_resource(tx, cluster, &["iso"], path, None).await?;
        group_can_use(tx, cluster, &item, &parent.group, &ctx()?).await?;
        iso = Some(item.key);
    }
    if let Some(iso) = &iso {
        tx.execute("INSERT INTO remu_access_dependency(cluster,consumer_kind,consumer_key,target_kind,target_key) VALUES($1,'vm',$2,'iso',$3) ON CONFLICT DO NOTHING", &[&cluster,&vm,iso]).await.map_err(internal)?;
    }
    if running {
        tx.execute("UPDATE remu_access_resource SET pending=true WHERE cluster=$1 AND kind='vm' AND resource_key=$2", &[&cluster,&vm]).await.map_err(internal)?;
        operations::begin(tx, cluster, &parent, "update", &json!({"cdrom":true})).await?;
    } else {
        tx.execute("DELETE FROM remu_access_dependency WHERE cluster=$1 AND consumer_kind='vm' AND consumer_key=$2 AND target_kind='iso' AND ($3::text IS NULL OR target_key<>$3)", &[&cluster,&vm,&iso]).await.map_err(internal)?;
    }
    Ok(())
}

pub(super) async fn settle_vm_media(
    tx: &tokio_postgres::Transaction<'_>,
    cluster: &str,
    vm: &str,
    path: &str,
) -> Http<()> {
    if resource(tx, cluster, "vm", vm)
        .await
        .map_err(internal)?
        .is_none()
    {
        return Ok(());
    }
    let iso = if path.is_empty() {
        None
    } else {
        Some(
            reference_resource(tx, cluster, &["iso"], path, None)
                .await?
                .key,
        )
    };
    if let Some(iso) = &iso {
        tx.execute("INSERT INTO remu_access_dependency(cluster,consumer_kind,consumer_key,target_kind,target_key) VALUES($1,'vm',$2,'iso',$3) ON CONFLICT DO NOTHING", &[&cluster,&vm,iso]).await.map_err(internal)?;
    }
    tx.execute("DELETE FROM remu_access_dependency WHERE cluster=$1 AND consumer_kind='vm' AND consumer_key=$2 AND target_kind='iso' AND ($3::text IS NULL OR target_key<>$3)", &[&cluster,&vm,&iso]).await.map_err(internal)?;
    tx.execute("UPDATE remu_access_resource SET pending=false WHERE cluster=$1 AND kind='vm' AND resource_key=$2 AND NOT deleting", &[&cluster,&vm]).await.map_err(internal)?;
    operations::finish(tx, cluster, "vm", vm)
        .await
        .map_err(internal)?;
    Ok(())
}

pub(super) async fn validate_vm_settings(
    client: &impl GenericClient,
    cluster: &str,
    vm: &str,
    original: &crate::api::Request,
    request: &mut crate::api::Request,
    guest: &mut Guest,
) -> Http<()> {
    if current().is_some_and(|ctx| ctx.enabled)
        && request
            .boot
            .as_ref()
            .is_some_and(|boot| boot.shared_folder == "remu-share")
    {
        return Err(forbidden(
            "the common CephFS root is unavailable in group mode",
        ));
    }
    let Some(item) = resource(client, cluster, "vm", vm)
        .await
        .map_err(internal)?
    else {
        if current().is_some_and(|ctx| ctx.enabled) && let Some(boot) = &request.boot {
            check_boot_artifacts(client, cluster, boot, guest.node.as_deref(), None).await?;
        }
        return Ok(());
    };
    let context = ctx()?;
    // Cached paths copied during placement are not resource identifiers. Keep
    // the approved dependencies for unchanged settings; authorize only new
    // attachments in the current group.
    let mut changed = request.clone();
    let old = original
        .boot
        .as_ref()
        .ok_or_else(|| bad("boot settings required"))?;
    let boot = changed
        .boot
        .as_mut()
        .ok_or_else(|| bad("boot settings required"))?;
    let mut unchanged_artifacts = Vec::new();
    for (old_path, new_path) in [
        (&old.kernel, &mut boot.kernel),
        (&old.initrd, &mut boot.initrd),
        (&old.seed, &mut boot.seed),
        (&old.bios, &mut boot.bios),
    ] {
        if old_path == new_path {
            if !old_path.is_empty() {
                unchanged_artifacts.push(old_path.clone());
            }
            new_path.clear();
        }
    }
    let same_share = boot.shared_folder == old.shared_folder;
    if same_share {
        boot.shared_folder.clear();
    }
    boot.disk.clear();
    boot.overlay_base.clear();
    boot.cdrom.clear();
    let retained_data: Vec<_> = boot
        .data_disks
        .iter()
        .filter(|disk| old.data_disks.contains(disk))
        .cloned()
        .collect();
    boot.data_disks
        .retain(|disk| !old.data_disks.contains(disk));
    let old_lans = if old.no_network {
        vec![]
    } else {
        crate::net::lan_requests(original)
            .map_err(|error| bad(error.to_string()))?
            .into_iter()
            .map(|lan| lan.name)
            .collect::<Vec<_>>()
    };
    let new_lans = if boot.no_network {
        vec![]
    } else {
        crate::net::lan_requests(request)
            .map_err(|error| bad(error.to_string()))?
            .into_iter()
            .map(|lan| lan.name)
            .collect::<Vec<_>>()
    };
    let same_lans = old_lans == new_lans;
    if same_lans {
        boot.no_network = true;
    }
    let mut references = vm_references(
        client,
        cluster,
        &context,
        &item.group,
        &changed,
        item.node.as_deref(),
    )
    .await?;
    let rows = client.query(
        "SELECT r.kind,r.resource_key,r.reference FROM remu_access_dependency d JOIN remu_access_resource r ON r.cluster=d.cluster AND r.kind=d.target_kind AND r.resource_key=d.target_key WHERE d.cluster=$1 AND d.consumer_kind='vm' AND d.consumer_key=$2",
        &[&cluster,&vm],
    ).await.map_err(internal)?;
    let source: Option<crate::api::Request> = client
        .query_one(
            "SELECT source_request FROM remu_cluster_vm WHERE cluster=$1 AND id=$2",
            &[&cluster, &vm],
        )
        .await
        .map_err(internal)?
        .get::<_, Option<Value>>(0)
        .map(serde_json::from_value)
        .transpose()
        .map_err(internal)?;
    if let Some(source_boot) = source.as_ref().and_then(|source| source.boot.as_ref()) {
        for (old_path, source_path) in [
            (&old.kernel, &source_boot.kernel),
            (&old.initrd, &source_boot.initrd),
            (&old.seed, &source_boot.seed),
            (&old.bios, &source_boot.bios),
        ] {
            if unchanged_artifacts.contains(old_path) && !source_path.is_empty() {
                unchanged_artifacts.push(source_path.clone());
            }
        }
    }
    for row in rows {
        let kind: String = row.get(0);
        let key: String = row.get(1);
        let reference: Option<String> = row.get(2);
        let keep = match kind.as_str() {
            "snapshot" | "raw" | "iso" => true,
            "rbd" => reference
                .as_ref()
                .is_some_and(|path| path == &old.disk || retained_data.contains(path)),
            "artifact" => reference
                .as_ref()
                .is_some_and(|path| unchanged_artifacts.contains(path)),
            "network" => same_lans,
            "cephfs" => same_share,
            _ => false,
        };
        if keep {
            references.push((kind, key));
        }
    }
    set_dependencies(client, cluster, "vm", vm, &references).await?;
    if context.enabled && let Some(boot) = &request.boot {
        check_boot_artifacts(client, cluster, boot, item.node.as_deref(), Some(("vm", vm))).await?;
    }
    if request.name != item.name {
        group_name(&request.name)?;
        client.execute("UPDATE remu_access_resource SET display_name=$3 WHERE cluster=$1 AND kind='vm' AND resource_key=$2",&[&cluster,&vm,&request.name]).await.map_err(|_|conflict("resource name already exists"))?;
    }
    request.name = original.name.clone();
    guest.name = request.name.clone();
    Ok(())
}

pub(super) async fn check_root_delete(
    client: &impl GenericClient,
    cluster: &str,
    node: &str,
    path: &str,
    vm: &str,
) -> Http<Option<Resource>> {
    let context = ctx()?;
    let rows=client.query(&format!("{RECORD} WHERE cluster=$1 AND kind IN ('raw','rbd') AND reference=$2 AND (node IS NULL OR node=$3)"),&[&cluster,&path,&node]).await.map_err(internal)?;
    if let Some(row) = rows.into_iter().next() {
        let item = Resource::from_row(row);
        require(
            rights(client, cluster, &context, &item)
                .await
                .map_err(internal)?,
            Action::Delete,
        )?;
        if item.pending {
            return Err(conflict("root volume operation pending"));
        }
        if client.query_opt("SELECT 1 FROM remu_access_dependency WHERE cluster=$1 AND target_kind=$2 AND target_key=$3 AND NOT (consumer_kind='vm' AND consumer_key=$4) LIMIT 1",
            &[&cluster, &item.kind, &item.key, &vm]).await.map_err(internal)?.is_some() {
            return Err(conflict("root volume is in use"));
        }
        Ok(Some(item))
    } else if context.enabled && !context.actor.admin {
        Err(forbidden("root volume ownership is unknown"))
    } else {
        Ok(None)
    }
}

pub(super) async fn require_archive_delete(
    client: &impl GenericClient,
    cluster: &str,
    vm: &str,
) -> Http<()> {
    require_vm_action(client, cluster, vm, Action::Delete).await.map(|_| ())
}

pub(super) async fn restore_archive_resource(
    client: &impl GenericClient,
    cluster: &str,
    value: &Value,
) -> Http<()> {
    let text = |key: &str| value[key].as_str().unwrap_or_default().to_owned();
    let amount = |key: &str| value[key].as_i64().unwrap_or_default();
    let item = Resource {
        kind: text("kind"),
        key: text("resource_key"),
        group: text("group_id"),
        owner: text("owner_id"),
        visibility: text("visibility"),
        public_use: value["public_use"] == true,
        name: text("display_name"),
        description: text("description"),
        node: value["node"].as_str().map(str::to_owned),
        reference: value["reference"].as_str().map(str::to_owned),
        amount: Amount {
            cpus: amount("cpus"),
            memory_mib: amount("memory_mib"),
            disk_bytes: amount("disk_bytes"),
            vms: amount("vms"),
        },
        pending: true,
    };
    reserve_resource(client, cluster, &item).await?;
    client.execute("UPDATE remu_access_resource SET description=$4 WHERE cluster=$1 AND kind=$2 AND resource_key=$3", &[&cluster,&item.kind,&item.key,&item.description]).await.map_err(internal)?;
    Ok(())
}

pub(super) struct SnapshotReservation {
    pub id: String,
    _operation: operations::OperationLock,
}

pub(super) async fn reserve_snapshot(
    controller: &Controller,
    vm: &str,
    kind: api::SnapshotKind,
    request_key: Option<&str>,
) -> Http<Option<SnapshotReservation>> {
    let context = ctx()?;
    let id = if let Some(key) = request_key {
        if !valid_name(key) {
            return Err(bad("invalid request key"));
        }
        format!(
            "snap-{}",
            internal_name(&context.actor.id, vm, key).trim_start_matches("g-")
        )
    } else {
        format!("snap-{}", api::random_id().map_err(internal)?)
    };
    let operation = operations::lock(controller, "snapshot", &id).await?;
    let mut slot = controller.db().await.map_err(internal)?;
    let tx = slot
        .as_mut()
        .unwrap()
        .transaction()
        .await
        .map_err(internal)?;
    controller.lock(&tx).await.map_err(internal)?;
    let Some(parent) = resource(&tx, &controller.0.name, "vm", vm)
        .await
        .map_err(internal)?
    else {
        return Ok(None);
    };
    require(
        rights(&tx, &controller.0.name, &context, &parent)
            .await
            .map_err(internal)?,
        Action::Manage,
    )?;
    if parent.pending {
        return Err(conflict("VM operation pending"));
    }
    if let Some(existing) = resource(&tx, &controller.0.name, "snapshot", &id)
        .await
        .map_err(internal)?
    {
        if existing.reference.as_deref() != Some(vm) {
            return Err(conflict("snapshot request key conflicts"));
        }
        if let Some(row)=tx.query_opt("SELECT detail FROM remu_access_operation WHERE cluster=$1 AND kind='snapshot' AND resource_key=$2",&[&controller.0.name,&id]).await.map_err(internal)? {
            let detail:Value=row.get(0);if detail["type"]!=json!(kind){return Err(conflict("snapshot request key conflicts"));}
        }
        tx.commit().await.map_err(internal)?;
        return Ok(Some(SnapshotReservation {
            id,
            _operation: operation,
        }));
    }
    let row = tx
        .query_opt(
            "SELECT guest,node FROM remu_cluster_vm WHERE cluster=$1 AND id=$2",
            &[&controller.0.name, &vm],
        )
        .await
        .map_err(internal)?
        .ok_or_else(|| missing("VM not found"))?;
    let guest: Guest = serde_json::from_value(row.get(0)).map_err(internal)?;
    let total = guest
        .disk_bytes
        .unwrap_or(0)
        .saturating_add(u64::from(guest.memory_mib.unwrap_or(0)) << 20);
    let bytes = total.saturating_add(total / 64).saturating_add(64 << 20);
    let key = id.clone();
    let item = Resource {
        kind: "snapshot".into(),
        key: key.clone(),
        group: parent.group,
        owner: parent.owner,
        visibility: parent.visibility,
        public_use: false,
        description: String::new(),
        name: key.clone(),
        node: Some(row.get(1)),
        reference: Some(vm.into()),
        amount: Amount {
            disk_bytes: i64::try_from(bytes).map_err(internal)?,
            ..Amount::default()
        },
        pending: true,
    };
    reserve_resource(&tx, &controller.0.name, &item).await?;
    operations::begin(
        &tx,
        &controller.0.name,
        &item,
        "snapshot",
        &json!({"type":kind}),
    )
    .await?;
    tx.commit().await.map_err(internal)?;
    Ok(Some(SnapshotReservation {
        id,
        _operation: operation,
    }))
}

pub(super) async fn finish_snapshot(
    controller: &Controller,
    reservation: SnapshotReservation,
    response: Response,
) -> Http<Response> {
    if response.status().is_success() {
        return rewrite_response(response, async |value| {
            if value["id"].as_str() != Some(reservation.id.as_str()) {
                return Err(unavailable("snapshot response ID mismatch"));
            }
            Ok(())
        })
        .await;
    }
    if response.status().is_client_error() {
        let item = {
            let slot = controller.db().await.map_err(internal)?;
            resource(
                slot.as_ref().unwrap(),
                &controller.0.name,
                "snapshot",
                &reservation.id,
            )
            .await
            .map_err(internal)?
        };
        if let Some(item) = item.filter(|item| item.pending) {
            if matches!(
                operations::probe(controller, &item).await,
                Ok(operations::Backend::Absent)
            ) {
                let slot = controller.db().await.map_err(internal)?;
                release_resource(
                    slot.as_ref().unwrap(),
                    &controller.0.name,
                    "snapshot",
                    &reservation.id,
                )
                .await
                .map_err(internal)?;
            }
        }
    }
    Ok(response)
}

pub(super) async fn reconcile_snapshots(
    controller: &Controller,
    snapshots: &[api::Snapshot],
    node: Option<&str>,
) -> Http<()> {
    let mut slot = controller.db().await.map_err(internal)?;
    let tx = slot
        .as_mut()
        .unwrap()
        .transaction()
        .await
        .map_err(internal)?;
    controller.lock(&tx).await.map_err(internal)?;
    let client = &tx;
    // Older controllers reserved snapshots under a temporary identifier.
    // Recover only a one-to-one match from the authoritative node catalog.
    let legacy = client.query("SELECT resource_key,reference,node FROM remu_access_resource WHERE cluster=$1 AND kind='snapshot' AND pending AND NOT deleting AND resource_key LIKE 'pending-%' AND ($2::text IS NULL OR node=$2)",&[&controller.0.name,&node]).await.map_err(internal)?;
    for row in &legacy {
        let key: String = row.get(0);
        let vm: Option<String> = row.get(1);
        let source: Option<String> = row.get(2);
        if legacy
            .iter()
            .filter(|row| {
                row.get::<_, Option<String>>(1) == vm && row.get::<_, Option<String>>(2) == source
            })
            .count()
            != 1
        {
            continue;
        }
        let mut unmatched = Vec::new();
        for snapshot in snapshots.iter().filter(|snapshot| {
            Some(snapshot.vm_id.as_str()) == vm.as_deref()
                && Some(snapshot.node.as_str()) == source.as_deref()
        }) {
            if resource(client, &controller.0.name, "snapshot", &snapshot.id)
                .await
                .map_err(internal)?
                .is_none()
            {
                unmatched.push(snapshot);
            }
        }
        if let [snapshot] = unmatched.as_slice() {
            client.execute("UPDATE remu_access_resource SET resource_key=$3,display_name=$3 WHERE cluster=$1 AND kind='snapshot' AND resource_key=$2",&[&controller.0.name,&key,&snapshot.id]).await.map_err(internal)?;
        }
    }
    for snapshot in snapshots {
        client.execute("UPDATE remu_access_resource SET node=$3 WHERE cluster=$1 AND kind='snapshot' AND resource_key=$2 AND node IS NULL AND reference=$4",&[&controller.0.name,&snapshot.id,&snapshot.node,&snapshot.vm_id]).await.map_err(internal)?;
        if snapshot.state != api::SnapshotState::Saving {
            let size = i64::try_from(snapshot.stored_bytes).map_err(internal)?;
            if let Some(item) = resource(client, &controller.0.name, "snapshot", &snapshot.id)
                .await
                .map_err(internal)?
            {
                if !item.pending
                    || item.reference.as_deref() != Some(snapshot.vm_id.as_str())
                    || item
                        .node
                        .as_deref()
                        .is_some_and(|node| node != snapshot.node)
                {
                    continue;
                }
                // Finalize observed bytes and permit deletion even when the
                // actual allocation exceeds the original reservation.
                client.execute("UPDATE remu_access_resource SET disk_bytes=$3,pending=false WHERE cluster=$1 AND kind='snapshot' AND resource_key=$2 AND pending AND NOT deleting AND reference=$4 AND node=$5",&[&controller.0.name,&snapshot.id,&size,&snapshot.vm_id,&snapshot.node]).await.map_err(internal)?;
                client.execute("DELETE FROM remu_access_operation WHERE cluster=$1 AND kind='snapshot' AND resource_key=$2 AND operation='snapshot'",&[&controller.0.name,&snapshot.id]).await.map_err(internal)?;
            }
        }
    }
    let observed: Vec<_> = snapshots
        .iter()
        .map(|snapshot| snapshot.id.clone())
        .collect();
    client.execute("DELETE FROM remu_access_resource s WHERE s.cluster=$1 AND s.kind='snapshot' AND ($3::text IS NULL OR s.node=$3) AND NOT(s.resource_key=ANY($2)) AND (s.deleting OR EXISTS(SELECT 1 FROM remu_access_operation o WHERE o.cluster=s.cluster AND o.kind='vm' AND o.resource_key=s.reference AND o.operation='delete' AND o.detail->>'delete_snapshots'='true'))",&[&controller.0.name,&observed,&node]).await.map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    Ok(())
}

pub(in crate::cluster) async fn remove_snapshot_record(
    controller: &Controller,
    id: &str,
    vm: &str,
) -> Http<()> {
    let mut slot = controller.db().await.map_err(internal)?;
    let tx = slot
        .as_mut()
        .unwrap()
        .transaction()
        .await
        .map_err(internal)?;
    controller.lock(&tx).await.map_err(internal)?;
    release_resource(&tx, &controller.0.name, "snapshot", id)
        .await
        .map_err(internal)?;
    tx.execute("DELETE FROM remu_access_resource r WHERE r.cluster=$1 AND r.kind='vm' AND r.resource_key=$2 AND r.vms=0 AND NOT r.pending AND NOT EXISTS(SELECT 1 FROM remu_access_resource s WHERE s.cluster=r.cluster AND s.kind='snapshot' AND s.reference=r.resource_key)",&[&controller.0.name,&vm]).await.map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_architecture_remains_visible_to_scoped_users() {
        let mut node = json!({
            "name": "node-c",
            "state": "ready",
            "architecture": "aarch64",
            "gpu_proxy": {"backend": "cuda"},
            "url": "http://127.0.0.1:18082",
            "available": {"cpus": 4},
        });
        redact_node(&mut node);
        assert_eq!(node["architecture"], "aarch64");
        assert_eq!(node["gpu_proxy"]["backend"], "cuda");
        assert!(node.get("url").is_none());
        redact_unassigned_node(&mut node);
        assert_eq!(node["architecture"], "aarch64");
        assert!(node.get("available").is_none());
    }

    #[test]
    fn independent_quota_limits() {
        let limits = Limits {
            cpus: Some(4),
            memory_mib: None,
            disk_bytes: Some(0),
            vms: Some(2),
        };
        let used = Amount {
            cpus: 2,
            memory_mib: 1024,
            disk_bytes: 0,
            vms: 1,
        };
        let pending = Amount {
            cpus: 1,
            memory_mib: 4096,
            disk_bytes: 0,
            vms: 0,
        };
        assert!(limits.permits(
            used,
            pending,
            Amount {
                cpus: 1,
                memory_mib: 8192,
                disk_bytes: 0,
                vms: 1
            }
        ));
        assert!(!limits.permits(
            used,
            pending,
            Amount {
                cpus: 2,
                ..Amount::default()
            }
        ));
        assert!(!limits.permits(
            used,
            pending,
            Amount {
                disk_bytes: 1,
                ..Amount::default()
            }
        ));
    }

    #[tokio::test]
    async fn group_admission_and_sharing_in_postgres() -> anyhow::Result<()> {
        let Ok(database) = std::env::var("REMU_DATABASE_URL") else {
            return Ok(());
        };
        let cluster = format!("access-{}", api::random_id()?);
        let controller = Controller(std::sync::Arc::new(crate::cluster::Inner {
            name: cluster.clone(),
            default_network_mtu: 1450,
            token: "test".into(),
            database: database.parse()?,
            client: tokio::sync::Mutex::new(None),
            read_pool: crate::cluster::db::ReadPool::new(),
            gpu_observations: Default::default(),
            local_iso_node: None,
            ingress: crate::cluster::ingress::Ingress::new(Ipv4Addr::LOCALHOST.into())?,
            dispatch_wake: Default::default(),
            agent: ureq::Agent::config_builder()
                .proxy(None)
                .build()
                .new_agent(),
            hotplug_agent: ureq::Agent::config_builder()
                .proxy(None)
                .build()
                .new_agent(),
            artifact_agent: ureq::Agent::config_builder()
                .proxy(None)
                .build()
                .new_agent(),
        }));
        controller.init().await?;
        let mut slot = controller.db().await?;
        let tx = slot.as_mut().unwrap().transaction().await?;
        controller.lock(&tx).await?;
        tx.execute("INSERT INTO remu_access_group(cluster,id,name,cpus,memory_mib,disk_bytes,vms) VALUES($1,'a','A',4,NULL,100,2),($1,'b','B',2,2048,NULL,1)",&[&cluster]).await?;
        tx.execute("INSERT INTO remu_access_member(cluster,group_id,user_id,role) VALUES($1,'a','owner','member'),($1,'a','admin','group_admin'),($1,'b','viewer','group_admin')",&[&cluster]).await?;
        let item = Resource {
            kind: "vm".into(),
            key: "vm-test".into(),
            group: "a".into(),
            owner: "owner".into(),
            visibility: "group".into(),
            public_use: false,
            description: String::new(),
            name: "vm".into(),
            node: None,
            reference: None,
            amount: Amount {
                cpus: 2,
                memory_mib: 4096,
                disk_bytes: 50,
                vms: 1,
            },
            pending: false,
        };
        reserve_resource(&tx, &cluster, &item)
            .await
            .map_err(|e| anyhow::anyhow!(e.1))?;
        let mut overflow = item.clone();
        overflow.key = "vm-over".into();
        overflow.name = "over".into();
        overflow.amount.cpus = 3;
        assert!(reserve_resource(&tx, &cluster, &overflow).await.is_err());
        tx.execute("INSERT INTO remu_access_enabled(cluster) VALUES($1)", &[&cluster]).await?;
        let kernel = format!("/store/artifacts/{}", "a".repeat(64));
        let mut boot = crate::api::Boot { kernel: kernel.clone(), ..Default::default() };
        let consumer = Some(("vm", "vm-test"));
        assert!(check_boot_artifacts(&tx, &cluster, &boot, Some("node-c"), None).await.is_err());
        tx.execute(
            "INSERT INTO remu_access_resource(cluster,kind,resource_key,group_id,owner_id,visibility,display_name,node,reference)
             VALUES($1,'artifact','kernel','a','owner','private','kernel','node-c',$2)",
            &[&cluster, &kernel],
        ).await?;
        assert!(check_boot_artifacts(&tx, &cluster, &boot, Some("node-c"), None).await.is_ok());
        assert!(check_boot_artifacts(&tx, &cluster, &boot, Some("node-b"), consumer).await.is_err());
        set_dependencies(&tx, &cluster, "vm", "vm-test", &[("artifact".into(), "kernel".into())])
            .await.map_err(|error| anyhow::anyhow!(error.1))?;
        assert!(check_boot_artifacts(&tx, &cluster, &boot, Some("node-b"), consumer).await.is_ok());
        boot.initrd = "/hidden/initrd".into();
        assert!(check_boot_artifacts(&tx, &cluster, &boot, Some("node-c"), consumer).await.is_err());
        set_dependencies(&tx, &cluster, "vm", "vm-test", &[]).await.map_err(|error| anyhow::anyhow!(error.1))?;
        release_resource(&tx, &cluster, "artifact", "kernel").await?;
        let viewer = Actor {
            id: "viewer".into(),
            admin: false,
            viewer: false,
        };
        let context = Context {
            actor: viewer.clone(),
            enabled: true,
            group: None,
            view_group: None,
            visibility: "private".into(),
            members: memberships(&tx, &cluster, &viewer).await?,
            display_name: None,
            disk_name: None,
        };
        assert!(!rights(&tx, &cluster, &context, &item).await?.view);
        tx.execute("INSERT INTO remu_access_share(cluster,kind,resource_key,recipient_group_id,permission) VALUES($1,'vm','vm-test','b','view')",&[&cluster]).await?;
        let read = rights(&tx, &cluster, &context, &item).await?;
        assert!(read.view && !read.use_resource && !read.delete && !read.share);
        tx.execute(
            "UPDATE remu_access_share SET permission='use' WHERE cluster=$1",
            &[&cluster],
        )
        .await?;
        let use_rights = rights(&tx, &cluster, &context, &item).await?;
        assert!(
            use_rights.use_resource
                && use_rights.control
                && !use_rights.delete
                && !use_rights.manage
        );
        // An old reconciler must never act on a replacement intent with the
        // same resource ID and operation type.
        let artifact = Resource {
            kind: "artifact".into(),
            key: "generation-test".into(),
            name: "generation-test".into(),
            amount: Amount::default(),
            pending: true,
            ..item
        };
        reserve_resource(&tx, &cluster, &artifact)
            .await
            .map_err(|error| anyhow::anyhow!(error.1))?;
        operations::begin(&tx, &cluster, &artifact, "create", &json!({}))
            .await
            .map_err(|error| anyhow::anyhow!(error.1))?;
        let generation: String = tx.query_one("SELECT started_at::text FROM remu_access_operation WHERE cluster=$1 AND kind='artifact' AND resource_key=$2", &[&cluster,&artifact.key]).await?.get(0);
        tx.execute("UPDATE remu_access_operation SET started_at=started_at+interval '1 microsecond',detail='{\"replacement\":true}'::jsonb WHERE cluster=$1 AND kind='artifact' AND resource_key=$2", &[&cluster,&artifact.key]).await?;
        tx.commit().await?;
        drop(slot);
        let mut view = context.clone();
        view.view_group = Some("b".into());
        let mut entries = json!([{"id":"vm-test","name":"vm","node":"one"},{"id":"unregistered"}]);
        filter_list(&controller, &view, "vm", None, &mut entries)
            .await
            .map_err(|error| anyhow::anyhow!(error.1))?;
        assert_eq!(entries.as_array().unwrap().len(), 1);
        assert_eq!(entries[0]["permissions"]["use_resource"], true);
        assert_eq!(entries[0]["group_use"], true);
        let mut snapshots = json!([{"id":"snapshot-one","vm_id":"vm-test"},{"id":"snapshot-two","vm_id":"vm-test"}]);
        filter_list(&controller, &view, "snapshot", None, &mut snapshots)
            .await
            .map_err(|error| anyhow::anyhow!(error.1))?;
        assert_eq!(snapshots.as_array().unwrap().len(), 2);
        assert_eq!(snapshots[1]["group_id"], "a");
        let mut admin_context = context.clone();
        admin_context.actor.admin = true;
        let Json(resources) = CONTEXT
            .scope(
                admin_context,
                group_resources(State(controller.clone()), Path("a".into())),
            )
            .await
            .map_err(|error| anyhow::anyhow!(error.1))?;
        assert!(resources.as_array().unwrap().iter().any(
            |resource| resource["id"] == "vm-test" && resource["permissions"]["manage"] == true
        ));
        let started = inventory_cache::started_at(&controller)
            .await
            .map_err(|error| anyhow::anyhow!(error.1))?;
        inventory_cache::store(&controller, "snapshots", snapshots.clone(), started)
            .await
            .map_err(|error| anyhow::anyhow!(error.1))?;
        inventory_cache::store(&controller, "snapshots", json!([]), started - 1.0)
            .await
            .map_err(|error| anyhow::anyhow!(error.1))?;
        let mut headers = HeaderMap::new();
        assert!(
            inventory_cache::read(&controller, &headers, "snapshots")
                .await
                .map_err(|error| anyhow::anyhow!(error.1))?
                .is_none()
        );
        headers.insert("x-remu-inventory-cache", "true".parse()?);
        assert_eq!(
            inventory_cache::read(&controller, &headers, "snapshots")
                .await
                .map_err(|error| anyhow::anyhow!(error.1))?,
            Some(snapshots)
        );
        inventory_cache::store(&controller, "expired", json!([]), started - 31.0)
            .await
            .map_err(|error| anyhow::anyhow!(error.1))?;
        assert!(
            inventory_cache::read(&controller, &headers, "expired")
                .await
                .map_err(|error| anyhow::anyhow!(error.1))?
                .is_none()
        );
        headers.insert(header::AUTHORIZATION, "Bearer test".parse()?);
        let held_writer = controller.db().await?;
        let Json(networks) = tokio::time::timeout(
            Duration::from_secs(2),
            network_list(State(controller.clone()), headers.clone()),
        )
        .await?
        .map_err(|error| anyhow::anyhow!(error.1))?;
        assert_eq!(networks[0].name, "default");
        let Json(forwards) = forward_list(State(controller.clone()), headers.clone())
            .await
            .map_err(|error| anyhow::anyhow!(error.1))?;
        assert!(forwards.is_empty());
        let Json(groups) = service_group_list(State(controller.clone()), headers)
            .await
            .map_err(|error| anyhow::anyhow!(error.1))?;
        assert!(groups.is_empty());
        drop(held_writer);
        let _operation = operations::lock(&controller, "artifact", &artifact.key)
            .await
            .map_err(|error| anyhow::anyhow!(error.1))?;
        assert!(
            operations::reconcile_one(
                &controller,
                "artifact",
                &artifact.key,
                "create",
                &json!({}),
                &generation
            )
            .await
            .is_ok()
        );
        let slot = controller.db().await?;
        let row = slot.as_ref().unwrap().query_one("SELECT detail FROM remu_access_operation WHERE cluster=$1 AND kind='artifact' AND resource_key=$2", &[&cluster,&artifact.key]).await?;
        assert_eq!(row.get::<_, Value>(0), json!({"replacement":true}));
        drop(slot);
        verify_public_use(&controller, &context).await?;
        Ok(())
    }

    async fn set_public_use(
        controller: &Controller,
        context: &Context,
        kind: &str,
        id: &str,
        visibility: &str,
        public_use: Option<bool>,
    ) -> Http<StatusCode> {
        CONTEXT
            .scope(
                context.clone(),
                visibility_update(
                    State(controller.clone()),
                    Path((kind.into(), id.into())),
                    Json(Visibility {
                        visibility: visibility.into(),
                        description: String::new(),
                        public_use,
                    }),
                ),
            )
            .await
    }

    async fn verify_public_use(controller: &Controller, viewer: &Context) -> anyhow::Result<()> {
        let cluster = &controller.0.name;
        let mut admin = viewer.clone();
        admin.actor.admin = true;
        let slot = controller.db().await?;
        slot.as_ref().unwrap().execute(
            "INSERT INTO remu_access_resource(cluster,kind,resource_key,group_id,owner_id,visibility,display_name,node,reference)
             VALUES($1,'raw','node-a/base','a','owner','public','base','node-a','/raw/base.raw'),
                   ($1,'network','default','a','system','public','default',NULL,NULL),
                   ($1,'vm','consumer','b','viewer','private','consumer',NULL,NULL)",
            &[cluster],
        ).await?;
        drop(slot);

        // Legacy public resources are catalog-only for an unrelated group.
        let slot = controller.read_db().await?;
        for (kind, key) in [("raw", "node-a/base"), ("network", "default")] {
            let item = resource(slot.client(), cluster, kind, key).await?.unwrap();
            assert!(!item.public_use);
            assert!(
                !rights(slot.client(), cluster, viewer, &item)
                    .await?
                    .use_resource
            );
        }
        drop(slot);
        assert_eq!(
            set_public_use(
                controller,
                viewer,
                "raw",
                "node-a:base",
                "public",
                Some(true)
            )
            .await
            .unwrap_err()
            .0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            set_public_use(controller, &admin, "vm", "vm-test", "public", Some(true))
                .await
                .unwrap_err()
                .0,
            StatusCode::BAD_REQUEST
        );
        for (kind, id) in [("raw", "node-a:base"), ("network", "default")] {
            set_public_use(controller, &admin, kind, id, "public", Some(true))
                .await
                .map_err(|e| anyhow::anyhow!(e.1))?;
        }

        // The permission is also effective in a group created after publication.
        let slot = controller.db().await?;
        let client = slot.as_ref().unwrap();
        client
            .execute(
                "INSERT INTO remu_access_group(cluster,id,name) VALUES($1,'c','C')",
                &[cluster],
            )
            .await?;
        client.execute("INSERT INTO remu_access_member(cluster,group_id,user_id,role) VALUES($1,'c','new-user','member')", &[cluster]).await?;
        let mut newcomer = viewer.clone();
        newcomer.actor.id = "new-user".into();
        newcomer.view_group = Some("c".into());
        newcomer.members = memberships(client, cluster, &newcomer.actor).await?;
        let mut unaffiliated = newcomer.clone();
        unaffiliated.actor.id = "unaffiliated".into();
        unaffiliated.view_group = None;
        unaffiliated.members.clear();
        for (kind, key) in [("raw", "node-a/base"), ("network", "default")] {
            let item = resource(client, cluster, kind, key).await?.unwrap();
            let permission = rights(client, cluster, &newcomer, &item).await?;
            assert!(permission.view && permission.use_resource);
            assert!(!permission.manage && !permission.delete && !permission.share);
            let permission = rights(client, cluster, &unaffiliated, &item).await?;
            assert!(permission.view && permission.use_resource && !permission.manage);
            group_can_use(client, cluster, &item, "c", &newcomer)
                .await
                .map_err(|e| anyhow::anyhow!(e.1))?;
        }
        let raw = authorized_reference(
            client,
            cluster,
            &["raw"],
            "/raw/base.raw",
            Some("node-a"),
            "c",
            &newcomer,
        )
        .await
        .map_err(|e| anyhow::anyhow!(e.1))?;
        assert_eq!(raw.key, "node-a/base");
        set_dependencies(
            client,
            cluster,
            "vm",
            "consumer",
            &[
                ("raw".into(), "node-a/base".into()),
                ("network".into(), "default".into()),
            ],
        )
        .await
        .map_err(|e| anyhow::anyhow!(e.1))?;
        drop(slot);

        let mut raw_list = json!([{"name":"base","path":"/raw/base.raw"}]);
        filter_list(controller, &newcomer, "raw", Some("node-a"), &mut raw_list)
            .await
            .map_err(|e| anyhow::anyhow!(e.1))?;
        assert_eq!(raw_list[0]["group_use"], true);
        assert_eq!(raw_list[0]["public_use"], true);
        assert_eq!(raw_list[0]["path"], "/raw/base.raw");
        let mut networks = json!([{"name":"default","cidr":"10.42.0.0/24"}]);
        filter_list(controller, &newcomer, "network", None, &mut networks)
            .await
            .map_err(|e| anyhow::anyhow!(e.1))?;
        assert_eq!(networks[0]["group_use"], true);
        assert_eq!(networks[0]["permissions"]["manage"], false);

        for (kind, id) in [("raw", "node-a:base"), ("network", "default")] {
            assert_eq!(
                set_public_use(controller, &admin, kind, id, "public", Some(false))
                    .await
                    .unwrap_err()
                    .1,
                "share_in_use"
            );
            assert_eq!(
                set_public_use(controller, &admin, kind, id, "group", None)
                    .await
                    .unwrap_err()
                    .1,
                "share_in_use"
            );
            CONTEXT
                .scope(
                    admin.clone(),
                    change_share(controller, kind, id, "b", Some("use")),
                )
                .await
                .map_err(|e| anyhow::anyhow!(e.1))?;
            CONTEXT
                .scope(admin.clone(), change_share(controller, kind, id, "b", None))
                .await
                .map_err(|e| anyhow::anyhow!(e.1))?;
            assert_eq!(
                set_public_use(controller, &admin, kind, id, "public", Some(false))
                    .await
                    .unwrap_err()
                    .1,
                "share_in_use"
            );
            CONTEXT
                .scope(
                    admin.clone(),
                    change_share(controller, kind, id, "b", Some("use")),
                )
                .await
                .map_err(|e| anyhow::anyhow!(e.1))?;
            set_public_use(controller, &admin, kind, id, "public", Some(false))
                .await
                .map_err(|e| anyhow::anyhow!(e.1))?;
        }
        let slot = controller.read_db().await?;
        for (kind, key) in [("raw", "node-a/base"), ("network", "default")] {
            let item = resource(slot.client(), cluster, kind, key).await?.unwrap();
            assert!(!item.public_use);
            assert!(
                !rights(slot.client(), cluster, &newcomer, &item)
                    .await?
                    .use_resource
            );
            assert!(
                rights(slot.client(), cluster, viewer, &item)
                    .await?
                    .use_resource
            );
        }
        Ok(())
    }
}
