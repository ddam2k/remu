//! Durable resource operations shared by all controllers of a cluster.
use super::*;
use tokio_postgres::{NoTls, Transaction};

pub(in crate::cluster) struct OperationLock {
    _client: tokio_postgres::Client,
    connection: tokio::task::JoinHandle<()>,
}

impl Drop for OperationLock {
    fn drop(&mut self) {
        self.connection.abort();
    }
}

pub(in crate::cluster) async fn try_lock(
    controller: &Controller,
    kind: &str,
    key: &str,
) -> anyhow::Result<Option<OperationLock>> {
    let digest = sha2::Sha256::digest(format!(
        "remu.access.operation/{}/{kind}/{key}",
        controller.0.name
    ));
    let lock = i64::from_be_bytes(digest[..8].try_into().unwrap());
    let (client, connection) =
        tokio::time::timeout(Duration::from_secs(5), controller.0.database.connect(NoTls))
            .await??;
    let connection = tokio::spawn(async move {
        let _ = connection.await;
    });
    let guard = OperationLock {
        _client: client,
        connection,
    };
    let acquired: bool = guard
        ._client
        .query_one("SELECT pg_try_advisory_lock($1)", &[&lock])
        .await?
        .get(0);
    Ok(acquired.then_some(guard))
}

pub(in crate::cluster) async fn lock(controller: &Controller, kind: &str, key: &str) -> Http<OperationLock> {
    for _ in 0..5 {
        if let Some(lock) = try_lock(controller, kind, key).await.map_err(internal)? {
            return Ok(lock);
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    Err(conflict("resource operation in progress"))
}

pub(super) async fn begin(
    tx: &Transaction<'_>,
    cluster: &str,
    item: &Resource,
    operation: &str,
    detail: &Value,
) -> Http<()> {
    tx.execute("INSERT INTO remu_access_operation(cluster,kind,resource_key,operation,detail) VALUES($1,$2,$3,$4,$5) ON CONFLICT(cluster,kind,resource_key) DO UPDATE SET operation=EXCLUDED.operation,detail=EXCLUDED.detail,started_at=clock_timestamp(),next_attempt=clock_timestamp(),attempts=0,last_error=NULL",
        &[&cluster,&item.kind,&item.key,&operation,&detail]).await.map_err(internal)?;
    super::idempotency::link(tx, cluster, &item.kind, &item.key).await?;
    Ok(())
}

pub(super) async fn finish(
    client: &impl GenericClient,
    cluster: &str,
    kind: &str,
    key: &str,
) -> anyhow::Result<()> {
    client
        .execute(
            "DELETE FROM remu_access_operation WHERE cluster=$1 AND kind=$2 AND resource_key=$3",
            &[&cluster, &kind, &key],
        )
        .await?;
    Ok(())
}

fn table(kind: &str) -> Option<&'static str> {
    match kind {
        "network" => Some("remu_cluster_network"),
        "router" => Some("remu_cluster_router"),
        "forward" => Some("remu_cluster_forward"),
        "ingress" => Some("remu_cluster_ingress"),
        "certificate" => Some("remu_cluster_ingress_certificate"),
        "service_group" => Some("remu_cluster_service_group"),
        _ => None,
    }
}

pub(super) async fn config_hash(
    client: &impl GenericClient,
    cluster: &str,
    kind: &str,
    key: &str,
) -> anyhow::Result<Option<String>> {
    let Some(table) = table(kind) else {
        return Ok(None);
    };
    let row = client
        .query_opt(
            &format!("SELECT md5(config::text) FROM {table} WHERE cluster=$1 AND name=$2"),
            &[&cluster, &key],
        )
        .await?;
    Ok(row.map(|row| row.get(0)))
}

#[derive(Debug)]
pub(super) enum Backend {
    Present(Value),
    Absent,
    Unknown,
}

pub(super) async fn probe(controller: &Controller, item: &Resource) -> Http<Backend> {
    let result = match item.kind.as_str() {
        "raw" => {
            let (node, key) = item
                .key
                .split_once('/')
                .ok_or_else(|| bad("invalid raw key"))?;
            let endpoint = raw_node(controller, node).await?;
            let reply = controller
                .node_request(
                    endpoint,
                    Method::GET,
                    format!("/v1/node/storage/raw/{key}/operation"),
                    Bytes::new(),
                    None,
                )
                .await
                .map_err(internal)?;
            if reply.status.is_success() {
                Backend::Present(serde_json::from_slice(&reply.body).map_err(internal)?)
            } else if reply.status == StatusCode::NOT_FOUND
                && serde_json::from_slice::<Value>(&reply.body)
                    .is_ok_and(|v| v["error"] == "RAW image not found")
            {
                Backend::Absent
            } else {
                Backend::Unknown
            }
        }
        "rbd" => {
            let images = tokio::task::spawn_blocking(crate::rbd::list_managed)
                .await
                .map_err(internal)?
                .map_err(internal)?;
            match images.into_iter().find(|image| image.name == item.key) {
                Some(image) => Backend::Present(serde_json::to_value(image).map_err(internal)?),
                None => Backend::Absent,
            }
        }
        "cephfs" | "iso" => {
            let response = if item.kind == "cephfs" {
                cephfs_proxy(controller, Some(&item.key), Method::GET, Bytes::new()).await?
            } else {
                iso_proxy(controller, Some(&item.key), "", Method::GET, Bytes::new()).await?
            };
            if response.status().is_success() {
                Backend::Present(
                    serde_json::from_slice(
                        &to_bytes(response.into_body(), 1 << 20)
                            .await
                            .map_err(internal)?,
                    )
                    .map_err(internal)?,
                )
            } else if response.status() == StatusCode::NOT_FOUND {
                Backend::Absent
            } else {
                Backend::Unknown
            }
        }
        "snapshot" => {
            let node = item
                .node
                .as_deref()
                .ok_or_else(|| bad("snapshot node required"))?;
            let endpoint = raw_node(controller, node).await?;
            let reply = controller
                .node_request(
                    endpoint,
                    Method::GET,
                    "/v1/node/snapshots".into(),
                    Bytes::new(),
                    None,
                )
                .await
                .map_err(internal)?;
            if !reply.status.is_success() {
                Backend::Unknown
            } else {
                let snapshots: Vec<api::Snapshot> =
                    serde_json::from_slice(&reply.body).map_err(internal)?;
                match snapshots
                    .into_iter()
                    .find(|snapshot| snapshot.id == item.key)
                {
                    Some(snapshot) => {
                        Backend::Present(serde_json::to_value(snapshot).map_err(internal)?)
                    }
                    None => Backend::Absent,
                }
            }
        }
        "artifact" => match item.reference.as_ref() {
            Some(path) => Backend::Present(
                json!({"id":item.key,"name":item.key,"path":path,"node":item.node,"size_bytes":item.amount.disk_bytes}),
            ),
            None => Backend::Unknown,
        },
        other => {
            if let Some(table) = table(other) {
                let slot = controller.db().await.map_err(internal)?;
                let row = slot
                    .as_ref()
                    .unwrap()
                    .query_opt(
                        &format!("SELECT name FROM {table} WHERE cluster=$1 AND name=$2"),
                        &[&controller.0.name, &item.key],
                    )
                    .await
                    .map_err(internal)?;
                if row.is_some() {
                    Backend::Present(json!({"name":item.key}))
                } else {
                    Backend::Absent
                }
            } else {
                Backend::Unknown
            }
        }
    };
    Ok(result)
}

fn allocation(item: &Resource, value: &Value) -> Http<(Option<String>, i64)> {
    let reference = value
        .get("path")
        .or_else(|| value.get("uri"))
        .or_else(|| value.get("export"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| item.reference.clone());
    let size = match item.kind.as_str() {
        "raw" | "rbd" | "iso" => value["size_bytes"].as_i64(),
        "cephfs" => value["quota_bytes"].as_i64(),
        "snapshot" => value["stored_bytes"].as_i64(),
        _ => Some(item.amount.disk_bytes),
    }
    .ok_or_else(|| unavailable("backend allocation size unavailable"))?;
    // A completed snapshot is an observed allocation. Its actual size is
    // charged even if the backend exceeded the conservative reservation.
    if size < 0 || (item.kind != "snapshot" && size > item.amount.disk_bytes) {
        return Err(conflict("backend allocation exceeds reservation"));
    }
    Ok((reference, size))
}

pub(super) async fn settle_created(
    controller: &Controller,
    item: &Resource,
    value: &Value,
) -> Http<()> {
    let (reference, size) = allocation(item, value)?;
    let mut slot = controller.db().await.map_err(internal)?;
    let tx = slot
        .as_mut()
        .unwrap()
        .transaction()
        .await
        .map_err(internal)?;
    controller.lock(&tx).await.map_err(internal)?;
    tx.execute("UPDATE remu_access_resource SET pending=false,reference=$4,disk_bytes=$5 WHERE cluster=$1 AND kind=$2 AND resource_key=$3 AND NOT deleting",&[&controller.0.name,&item.kind,&item.key,&reference,&size]).await.map_err(internal)?;
    finish(&tx, &controller.0.name, &item.kind, &item.key)
        .await
        .map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    Ok(())
}

async fn settle_absent(controller: &Controller, item: &Resource) -> Http<()> {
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
    if item.kind == "snapshot" {
        tx.execute("DELETE FROM remu_access_resource r WHERE r.cluster=$1 AND r.kind='vm' AND r.resource_key=$2 AND r.vms=0 AND NOT r.pending AND NOT EXISTS(SELECT 1 FROM remu_access_resource s WHERE s.cluster=r.cluster AND s.kind='snapshot' AND s.reference=r.resource_key)",&[&controller.0.name,&item.reference]).await.map_err(internal)?;
    }
    tx.commit().await.map_err(internal)?;
    Ok(())
}

pub(super) async fn reconcile(controller: &Controller) -> anyhow::Result<()> {
    let operations = {
        let slot = controller.db().await?;
        let client = slot.as_ref().unwrap();
        // Old inline volumes predate the journal. Their VM dependency supplies
        // the original reservation's durable identity.
        client.execute("INSERT INTO remu_access_operation(cluster,kind,resource_key,operation,detail)
          SELECT r.cluster,r.kind,r.resource_key,'create',jsonb_build_object('inline_vm',d.consumer_key)
          FROM remu_access_resource r JOIN remu_access_dependency d ON d.cluster=r.cluster AND d.target_kind=r.kind AND d.target_key=r.resource_key
          WHERE r.cluster=$1 AND r.kind='raw' AND r.pending AND NOT r.deleting AND d.consumer_kind='vm'
          ON CONFLICT DO NOTHING", &[&controller.0.name]).await?;
        client.query("SELECT kind,resource_key,operation,detail,started_at::text FROM remu_access_operation WHERE cluster=$1 AND started_at<clock_timestamp()-interval '10 seconds' AND next_attempt<=clock_timestamp() ORDER BY next_attempt LIMIT 100",&[&controller.0.name]).await?
    };
    for row in operations {
        let kind: String = row.get(0);
        let key: String = row.get(1);
        let operation: String = row.get(2);
        let detail: Value = row.get(3);
        let generation: String = row.get(4);
        let Some(_lock) = try_lock(controller, &kind, &key).await? else {
            continue;
        };
        let last_error = reconcile_one(controller, &kind, &key, &operation, &detail, &generation)
            .await
            .err()
            .map(|error| error.1);
        if let Some(error) = &last_error {
            eprintln!("resource operation {kind}/{key}: {error}");
        }
        let slot = controller.db().await?;
        slot.as_ref().unwrap().execute("UPDATE remu_access_operation SET attempts=attempts+1,last_error=$5,next_attempt=clock_timestamp()+CASE WHEN attempts<6 THEN interval '10 seconds' ELSE interval '5 minutes' END WHERE cluster=$1 AND kind=$2 AND resource_key=$3 AND operation=$4 AND started_at::text=$6 AND next_attempt<=clock_timestamp()",&[&controller.0.name,&kind,&key,&operation,&last_error,&generation]).await?;
    }
    Ok(())
}

pub(super) async fn reconcile_one(
    controller: &Controller,
    kind: &str,
    key: &str,
    operation: &str,
    detail: &Value,
    generation: &str,
) -> Http<()> {
    let item = {
        let slot = controller.db().await.map_err(internal)?;
        let client = slot.as_ref().unwrap();
        if client.query_opt("SELECT 1 FROM remu_access_operation WHERE cluster=$1 AND kind=$2 AND resource_key=$3 AND operation=$4 AND started_at::text=$5 AND next_attempt<=clock_timestamp()", &[&controller.0.name,&kind,&key,&operation,&generation]).await.map_err(internal)?.is_none(){return Ok(())}
        resource(client, &controller.0.name, kind, key)
            .await
            .map_err(internal)?
    };
    let Some(mut item) = item else { return Ok(()) };
    if operation == "create"
        && kind == "raw"
        && let Some(vm) = detail["inline_vm"].as_str()
    {
        let terminal = {
            let slot = controller.db().await.map_err(internal)?;
            let row = slot.as_ref().unwrap().query_opt(
                "SELECT observed,guest->>'state' FROM remu_cluster_vm WHERE cluster=$1 AND id=$2",
                &[&controller.0.name,&vm],
            ).await.map_err(internal)?;
            row.is_none_or(|row| {
                row.get::<_, bool>(0)
                    && matches!(row.get::<_, String>(1).as_str(), "stopped" | "failed")
            })
        };
        match probe(controller, &item).await? {
            Backend::Present(value) => settle_created(controller, &item, &value).await?,
            Backend::Absent if terminal => {
                let mut slot = controller.db().await.map_err(internal)?;
                let tx = slot
                    .as_mut()
                    .unwrap()
                    .transaction()
                    .await
                    .map_err(internal)?;
                controller.lock(&tx).await.map_err(internal)?;
                tx.execute("DELETE FROM remu_access_dependency WHERE cluster=$1 AND consumer_kind='vm' AND consumer_key=$2 AND target_kind='raw' AND target_key=$3",
                    &[&controller.0.name,&vm,&item.key]).await.map_err(internal)?;
                release_resource(&tx, &controller.0.name, "raw", &item.key)
                    .await
                    .map_err(internal)?;
                tx.commit().await.map_err(internal)?;
            }
            _ => {}
        }
        return Ok(());
    }
    if operation == "create" && kind == "artifact" && item.reference.is_none() {
        if detail["raw_upload"] == true {
            return abandon_artifact(controller, &item).await;
        }
        let path = detail["path"]
            .as_str()
            .ok_or_else(|| bad("artifact source missing"))?;
        return import_artifact(controller, &mut item, path).await;
    }
    if operation == "delete"
        && kind == "vm"
        && let Some(service) = detail["service_group"].as_str()
    {
        return controller
            .cleanup_group_member_locked(service, key)
            .await
            .map_err(internal);
    }
    if operation == "delete" && kind == "vm" && item.amount.vms == 0 && !item.pending {
        let slot = controller.db().await.map_err(internal)?;
        finish(slot.as_ref().unwrap(), &controller.0.name, kind, key)
            .await
            .map_err(internal)?;
        return Ok(());
    }
    if operation == "update" {
        if kind == "cephfs" && detail["cephfs_adopt"] == true {
            return adopt_cephfs_quota(controller, &item).await;
        }
        if kind == "vm" && detail["cdrom"] == true {
            let node = item
                .node
                .as_deref()
                .ok_or_else(|| unavailable("VM node unavailable"))?;
            let reply = controller
                .node_request(
                    raw_node(controller, node).await?,
                    Method::GET,
                    format!("/v1/vms/{key}"),
                    Bytes::new(),
                    None,
                )
                .await
                .map_err(internal)?;
            if !reply.status.is_success() {
                return Ok(());
            }
            let observed: Guest = serde_json::from_slice(&reply.body).map_err(internal)?;
            let mut slot = controller.db().await.map_err(internal)?;
            let tx = slot
                .as_mut()
                .unwrap()
                .transaction()
                .await
                .map_err(internal)?;
            controller.lock(&tx).await.map_err(internal)?;
            settle_vm_media(&tx, &controller.0.name, key, &observed.cdrom).await?;
            tx.execute("UPDATE remu_cluster_vm SET request=jsonb_set(request,'{boot,cdrom}',to_jsonb($3::text)),request_key=NULL WHERE cluster=$1 AND id=$2 AND request->'boot' IS NOT NULL", &[&controller.0.name,&key,&observed.cdrom]).await.map_err(internal)?;
            tx.commit().await.map_err(internal)?;
            return Ok(());
        }
        let mut slot = controller.db().await.map_err(internal)?;
        let tx = slot
            .as_mut()
            .unwrap()
            .transaction()
            .await
            .map_err(internal)?;
        controller.lock(&tx).await.map_err(internal)?;
        let current = config_hash(&tx, &controller.0.name, kind, key)
            .await
            .map_err(internal)?;
        if let Some(current) = current {
            let dependencies = if detail["before_hash"].as_str() == Some(current.as_str()) {
                &detail["old"]
            } else {
                &detail["new"]
            };
            let refs: Vec<(String, String)> =
                serde_json::from_value(dependencies.clone()).map_err(internal)?;
            set_dependencies(&tx, &controller.0.name, kind, key, &refs).await?;
            tx.execute("UPDATE remu_access_resource SET pending=false WHERE cluster=$1 AND kind=$2 AND resource_key=$3",&[&controller.0.name,&kind,&key]).await.map_err(internal)?;
            finish(&tx, &controller.0.name, kind, key)
                .await
                .map_err(internal)?;
        }
        tx.commit().await.map_err(internal)?;
        return Ok(());
    }
    if operation == "delete" {
        let result = resume_delete(controller, &item, detail).await;
        if kind == "vm"
            && detail["approved"] != true
            && result
                .as_ref()
                .is_err_and(|error| error.0.is_client_error())
        {
            let mut slot = controller.db().await.map_err(internal)?;
            let tx = slot
                .as_mut()
                .unwrap()
                .transaction()
                .await
                .map_err(internal)?;
            controller.lock(&tx).await.map_err(internal)?;
            if tx.query_opt("SELECT 1 FROM remu_access_operation WHERE cluster=$1 AND kind='vm' AND resource_key=$2 AND detail->>'approved'='true'", &[&controller.0.name,&key]).await.map_err(internal)?.is_none() {
                tx.execute("UPDATE remu_access_resource SET pending=false,deleting=false WHERE cluster=$1 AND kind='vm' AND resource_key=$2", &[&controller.0.name,&key]).await.map_err(internal)?;
                finish(&tx,&controller.0.name,kind,key).await.map_err(internal)?;
                tx.commit().await.map_err(internal)?;
            }
        }
        return result;
    }
    match (operation, probe(controller, &item).await?) {
        ("create", Backend::Present(value)) => settle_created(controller, &item, &value).await?,
        ("resize", Backend::Present(value)) => {
            if value["size_bytes"].as_i64() == Some(item.amount.disk_bytes) {
                settle_created(controller, &item, &value).await?;
            } else {
                retry_resize(controller, &item, detail).await?;
            }
        }
        ("snapshot", Backend::Present(value)) if value["state"] != "saving" => {
            settle_created(controller, &item, &value).await?
        }
        ("snapshot", Backend::Absent) => settle_absent(controller, &item).await?,
        // The RAW node probe holds its operation lock. DB-only creates are
        // atomic and their controller operation lock has been released.
        ("create", Backend::Absent) if kind == "raw" || table(kind).is_some() => {
            settle_absent(controller, &item).await?
        }
        ("create", Backend::Absent) if matches!(kind, "rbd" | "cephfs") => {
            retry_storage_create(controller, &item, detail).await?;
        }
        _ => {}
    }
    Ok(())
}

fn trusted_headers(controller: &Controller) -> Http<HeaderMap> {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::AUTHORIZATION,
        format!("Bearer {}", controller.0.token)
            .parse()
            .map_err(internal)?,
    );
    Ok(headers)
}

pub(super) async fn adopt_cephfs_quota(controller: &Controller, item: &Resource) -> Http<()> {
    if let Backend::Present(value) = probe(controller, item).await?
        && value["quota_bytes"].as_i64() == Some(item.amount.disk_bytes)
    {
        return settle_created(controller, item, &value).await;
    }
    let response = cephfs_proxy(
        controller,
        Some(&item.key),
        Method::PUT,
        Bytes::from(
            serde_json::to_vec(&json!({"quota_bytes":item.amount.disk_bytes})).map_err(internal)?,
        ),
    )
    .await?;
    if !response.status().is_success() {
        return Err(unavailable("CephFS quota adoption awaits recovery"));
    }
    if let Backend::Present(value) = probe(controller, item).await? {
        if value["quota_bytes"].as_i64() == Some(item.amount.disk_bytes) {
            return settle_created(controller, item, &value).await;
        }
    }
    Err(unavailable("CephFS quota adoption awaits verification"))
}

async fn retry_storage_create(
    controller: &Controller,
    item: &Resource,
    detail: &Value,
) -> Http<()> {
    let Some(payload) = detail.get("storage") else {
        return Ok(());
    };
    let response = if item.kind == "rbd" {
        let (status, value) = rbd_create(
            State(controller.clone()),
            trusted_headers(controller)?,
            Json(serde_json::from_value(payload.clone()).map_err(internal)?),
        )
        .await?;
        (status, value).into_response()
    } else {
        cephfs_proxy(
            controller,
            None,
            Method::POST,
            Bytes::from(serde_json::to_vec(payload).map_err(internal)?),
        )
        .await?
    };
    if response.status().is_success() {
        let value = serde_json::from_slice(
            &to_bytes(response.into_body(), 1 << 20)
                .await
                .map_err(internal)?,
        )
        .map_err(internal)?;
        settle_created(controller, item, &value).await?;
    }
    Ok(())
}

async fn retry_resize(controller: &Controller, item: &Resource, detail: &Value) -> Http<()> {
    let requested = detail["new_size"]
        .as_i64()
        .ok_or_else(|| bad("missing resize intent"))?;
    let payload = json!({"size_gib":requested>>30});
    let response = if item.kind == "raw" {
        let (node, name) = item
            .key
            .split_once('/')
            .ok_or_else(|| bad("invalid raw key"))?;
        raw_proxy(
            controller,
            node,
            Some(name),
            Method::PUT,
            Bytes::from(serde_json::to_vec(&payload).map_err(internal)?),
        )
        .await?
    } else {
        rbd_resize(
            State(controller.clone()),
            trusted_headers(controller)?,
            Path(item.key.clone()),
            Json(serde_json::from_value(payload).map_err(internal)?),
        )
        .await?
        .into_response()
    };
    if response.status().is_success() {
        let value = serde_json::from_slice(
            &to_bytes(response.into_body(), 1 << 20)
                .await
                .map_err(internal)?,
        )
        .map_err(internal)?;
        settle_created(controller, item, &value).await?;
    }
    Ok(())
}

async fn resume_delete(controller: &Controller, item: &Resource, detail: &Value) -> Http<()> {
    let kind = item.kind.as_str();
    if kind != "vm"
        && detail["upload"] != true
        && matches!(probe(controller, item).await?, Backend::Absent)
    {
        return settle_absent(controller, item).await;
    }
    if matches!(kind, "router" | "forward" | "service_group") {
        let slot = controller.db().await.map_err(internal)?;
        let row = slot
            .as_ref()
            .unwrap()
            .query_opt(
                &format!(
                    "SELECT deleting FROM {} WHERE cluster=$1 AND name=$2",
                    table(kind).unwrap()
                ),
                &[&controller.0.name, &item.key],
            )
            .await
            .map_err(internal)?;
        if row.is_some_and(|row| row.get::<_, bool>(0)) {
            return Ok(());
        }
    }
    let actor = Actor {
        id: detail["actor"].as_str().unwrap_or("system").into(),
        admin: detail["approved"] == true || detail["admin"].as_bool().unwrap_or(true),
        viewer: false,
    };
    let members = {
        let slot = controller.db().await.map_err(internal)?;
        let client = slot.as_ref().unwrap();
        let members = memberships(client, &controller.0.name, &actor)
            .await
            .map_err(internal)?;
        let context = Context {
            actor: actor.clone(),
            enabled: true,
            group: None,
            view_group: None,
            visibility: "private".into(),
            members: members.clone(),
            display_name: None,
            disk_name: None,
        };
        let permission = if kind == "snapshot" {
            let parent = resource(
                client,
                &controller.0.name,
                "vm",
                item.reference.as_deref().unwrap_or_default(),
            )
            .await
            .map_err(internal)?
            .ok_or_else(|| missing("snapshot parent unavailable"))?;
            rights(client, &controller.0.name, &context, &parent)
                .await
                .map_err(internal)?
        } else {
            rights(client, &controller.0.name, &context, item)
                .await
                .map_err(internal)?
        };
        require(permission, Action::Delete)?;
        if has_dependents(client, &controller.0.name, item).await? {
            return Err(conflict("resource_in_use"));
        }
        members
    };
    let context = Context {
        actor,
        enabled: true,
        group: None,
        view_group: None,
        visibility: "private".into(),
        members,
        display_name: None,
        disk_name: None,
    };
    let headers = trusted_headers(controller)?;
    let name = item.key.clone();
    let response = CONTEXT
        .scope(context, async {
            match kind {
                "vm" => vm_delete(
                    State(controller.clone()),
                    headers,
                    Path(name),
                    Query(VmDelete {
                        delete_root_volume: detail["delete_root_volume"].as_bool().unwrap_or(false),
                        delete_snapshots: detail["delete_snapshots"].as_bool().unwrap_or(false),
                        snapshot_version: detail["snapshot_version"].as_str().map(str::to_owned),
                    }),
                )
                .await
                .map(IntoResponse::into_response),
                "network" => network_delete(State(controller.clone()), headers, Path(name))
                    .await
                    .map(IntoResponse::into_response),
                "router" => router_delete(State(controller.clone()), headers, Path(name))
                    .await
                    .map(IntoResponse::into_response),
                "forward" => forward_delete(State(controller.clone()), headers, Path(name))
                    .await
                    .map(IntoResponse::into_response),
                "service_group" => {
                    service_group_delete(State(controller.clone()), headers, Path(name))
                        .await
                        .map(IntoResponse::into_response)
                }
                "ingress" => ingress::delete(State(controller.clone()), headers, Path(name))
                    .await
                    .map(IntoResponse::into_response),
                "certificate" => {
                    ingress::delete_certificate(State(controller.clone()), headers, Path(name))
                        .await
                        .map(IntoResponse::into_response)
                }
                "snapshot" => snapshot_delete(State(controller.clone()), headers, Path(name))
                    .await
                    .map(IntoResponse::into_response),
                "raw" => {
                    let (node, name) = item
                        .key
                        .split_once('/')
                        .ok_or_else(|| bad("invalid raw key"))?;
                    raw_proxy(controller, node, Some(name), Method::DELETE, Bytes::new()).await
                }
                "rbd" => rbd_delete(State(controller.clone()), headers, Path(name))
                    .await
                    .map(IntoResponse::into_response),
                "cephfs" => {
                    cephfs_proxy(controller, Some(&name), Method::DELETE, Bytes::new()).await
                }
                "iso" => {
                    iso_proxy(
                        controller,
                        Some(&name),
                        if detail["upload"] == true {
                            "/upload"
                        } else {
                            ""
                        },
                        Method::DELETE,
                        Bytes::new(),
                    )
                    .await
                }
                _ => Err(bad("unsupported deletion recovery")),
            }
        })
        .await?;
    if response.status() == StatusCode::NO_CONTENT {
        if kind != "vm" {
            settle_absent(controller, item).await?;
        } else {
            let slot = controller.db().await.map_err(internal)?;
            finish(slot.as_ref().unwrap(), &controller.0.name, kind, &item.key)
                .await
                .map_err(internal)?;
        }
    }
    Ok(())
}
