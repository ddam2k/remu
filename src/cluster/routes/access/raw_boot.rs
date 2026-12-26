// A boot file is an immutable, hash-addressed file on its node. Grouped
// uploads use the same ACL and dependency records as earlier registrations.
use super::*;
use crate::server::artifacts::disk_artifact;

pub(super) async fn collection(
    controller: &Controller,
    context: &Context,
    node: &str,
    response: Response,
) -> Http<Response> {
    rewrite_response(response, async |value| {
        if context.enabled {
            filter_list(controller, context, "raw", Some(node), value).await?;
        }
        let items = value.as_array_mut().ok_or_else(|| internal("expected RAW list"))?;
        let slot = controller.read_db().await.map_err(internal)?;
        let client = slot.client();
        let cluster = &controller.0.name;
        if !context.enabled {
            for row in client.query(
                "SELECT id,name,kind,format,path,size_bytes FROM remu_cluster_raw_boot
                 WHERE cluster=$1 AND node=$2 AND NOT grouped ORDER BY name",
                &[cluster, &node],
            ).await.map_err(internal)? {
                items.push(json!({
                    "name":row.get::<_,String>(0), "display_name":row.get::<_,String>(1),
                    "kind":row.get::<_,String>(2), "format":row.get::<_,String>(3),
                    "path":row.get::<_,String>(4), "size_bytes":row.get::<_,i64>(5), "node":node
                }));
            }
            return Ok(());
        }

        let records = client.query(
            &format!("{RECORD} WHERE cluster=$1 AND node=$2 AND kind='artifact' AND NOT pending ORDER BY display_name"),
            &[cluster, &node],
        ).await.map_err(internal)?.into_iter().map(Resource::from_row).collect::<Vec<_>>();
        if records.is_empty() {
            return Ok(());
        }
        let access = ListAccess::load(client, cluster, context, &records).await?;
        let formats = client.query(
            "SELECT id,kind,format FROM remu_cluster_raw_boot WHERE cluster=$1 AND node=$2 AND grouped",
            &[cluster, &node],
        ).await.map_err(internal)?.into_iter()
            .map(|r| (r.get::<_,String>(0), (r.get::<_,String>(1),r.get::<_,String>(2))))
            .collect::<HashMap<_,_>>();
        for item in records {
            let permission = access.rights(&item);
            if !permission.view || !access.visible(&item) {
                continue;
            }
            let (kind, format) = formats.get(&item.key).cloned().unwrap_or_else(|| legacy_format(&item.name));
            let mut entry = json!({
                "id":item.key,"name":item.key,"path":item.reference,"node":node,
                "size_bytes":item.amount.disk_bytes,"kind":kind,"format":format
            });
            decorate(&mut entry, &item, permission, !context.actor.admin);
            if let Some(group) = &context.view_group {
                entry["group_use"] = json!(access.group_use(&item, group, permission));
            }
            items.push(entry);
        }
        Ok(())
    }).await
}

fn legacy_format(name: &str) -> (String, String) {
    let lower = name.to_ascii_lowercase();
    let kind = if lower.contains("initrd") || lower.contains("initramfs") {
        "initrd"
    } else if lower.contains("kernel") || lower.contains("vmlinuz") || lower.contains("image") {
        "kernel"
    } else {
        "boot"
    };
    (
        kind.into(),
        if kind == "boot" {
            "Boot".into()
        } else {
            kind.into()
        },
    )
}

pub(in crate::cluster::routes) async fn upload(
    controller: &Controller,
    node: &str,
    name: &str,
    kind: &str,
    size: u64,
    headers: HeaderMap,
    body: Body,
) -> Http<Response> {
    let context = ctx()?;
    let target = raw_node(controller, node).await?;
    let key = new_backend_name()?;
    let _guard = operations::lock(controller, "artifact", &key).await?;
    let cluster = &controller.0.name;
    let item = if context.enabled {
        let group = context
            .group
            .as_deref()
            .ok_or_else(|| bad("group_id required"))?;
        let item = resource_from(
            &context,
            "artifact",
            key.clone(),
            name.into(),
            Some(node.into()),
            Amount {
                disk_bytes: size as i64,
                ..Default::default()
            },
            true,
        )?;
        let mut slot = controller.db().await.map_err(internal)?;
        let tx = slot
            .as_mut()
            .unwrap()
            .transaction()
            .await
            .map_err(internal)?;
        controller.lock(&tx).await.map_err(internal)?;
        validate_create(&tx, cluster, &context, group).await?;
        if allowed_nodes(&tx, cluster, group)
            .await?
            .is_some_and(|nodes| !nodes.contains(node))
        {
            return Err(forbidden("node_not_allowed"));
        }
        reserve_resource(&tx, cluster, &item).await?;
        operations::begin(&tx, cluster, &item, "create", &json!({"raw_upload":true})).await?;
        tx.commit().await.map_err(internal)?;
        Some(item)
    } else {
        None
    };

    let result = async {
        let response = raw_upload::send(controller, target, &key, kind, headers, body).await?;
        if response.status() != StatusCode::CREATED {
            return Ok(response);
        }
        rewrite_response(response, async |value| {
            let path = value["path"].as_str().filter(|p| disk_artifact(p).is_some())
                .ok_or_else(|| internal("invalid boot file path"))?;
            let format = value["format"].as_str().ok_or_else(|| internal("missing boot format"))?;
            if value["size_bytes"].as_u64() != Some(size) || value["kind"] != kind {
                return Err(conflict("boot file differs from reservation"));
            }
            let mut slot = controller.db().await.map_err(internal)?;
            let tx = slot.as_mut().unwrap().transaction().await.map_err(internal)?;
            controller.lock(&tx).await.map_err(internal)?;
            if tx.query_opt("SELECT 1 FROM remu_access_resource WHERE cluster=$1 AND kind='artifact' AND node=$2 AND reference=$3 AND NOT pending",
                &[cluster,&node,&path]).await.map_err(internal)?.is_some() {
                return Err(conflict("boot file already registered"));
            }
            let inserted = tx.execute(
                "INSERT INTO remu_cluster_raw_boot(cluster,node,id,name,kind,format,path,size_bytes,grouped)
                 VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9) ON CONFLICT DO NOTHING",
                &[cluster,&node,&key,&name,&kind,&format,&path,&(size as i64),&context.enabled],
            ).await.map_err(internal)?;
            if inserted == 0 {
                return Err(conflict("boot file already registered"));
            }
            if let Some(item) = &item {
                tx.execute("UPDATE remu_access_resource SET pending=false,reference=$3 WHERE cluster=$1 AND kind='artifact' AND resource_key=$2",
                    &[cluster,&key,&path]).await.map_err(internal)?;
                operations::finish(&tx,cluster,"artifact",&key).await.map_err(internal)?;
                decorate(value,item,Rights::admin(),false);
            }
            tx.commit().await.map_err(internal)?;
            value["id"] = json!(key);
            value["node"] = json!(node);
            value["display_name"] = json!(name);
            Ok(())
        }).await
    }.await;
    if let Some(item) = &item
        && !matches!(&result, Ok(r) if r.status()==StatusCode::CREATED)
    {
        abandon_artifact(controller, item).await?;
    }
    result
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::cluster::routes) struct BootQuery {
    initrd: Option<String>,
}

struct Registered {
    name: String,
    path: String,
    resource: Option<Resource>,
}

async fn registered(
    client: &impl GenericClient,
    cluster: &str,
    context: &Context,
    node: &str,
    id: &str,
    initrd: bool,
) -> Http<Registered> {
    let item = if context.enabled {
        let item = resource(client, cluster, "artifact", id)
            .await
            .map_err(internal)?
            .filter(|item| !item.pending && item.node.as_deref() == Some(node))
            .ok_or_else(|| missing("RAW boot file not found"))?;
        require(
            rights(client, cluster, context, &item)
                .await
                .map_err(internal)?,
            Action::Manage,
        )?;
        Some(item)
    } else {
        None
    };
    let row = client.query_opt(
        "SELECT name,path,kind FROM remu_cluster_raw_boot WHERE cluster=$1 AND node=$2 AND id=$3 AND grouped=$4",
        &[&cluster, &node, &id, &context.enabled],
    ).await.map_err(internal)?;
    let (name, path, kind) = match (item.as_ref(), row) {
        (Some(item), row) => (
            item.name.clone(),
            item.reference
                .clone()
                .ok_or_else(|| missing("RAW boot file not found"))?,
            row.map(|r| r.get(2))
                .unwrap_or_else(|| legacy_format(&item.name).0),
        ),
        (None, Some(row)) => (row.get(0), row.get(1), row.get(2)),
        (None, None) => return Err(missing("RAW boot file not found")),
    };
    if initrd && kind != "initrd" {
        return Err(bad("expected an initrd image"));
    }
    Ok(Registered {
        name,
        path,
        resource: item,
    })
}

pub(in crate::cluster::routes) async fn download(
    State(controller): State<Controller>,
    Path((node, id)): Path<(String, String)>,
    Query(query): Query<BootQuery>,
) -> Http<Response> {
    let context = ctx()?;
    let slot = controller.db().await.map_err(internal)?;
    let file = registered(
        slot.as_ref().unwrap(),
        &controller.0.name,
        &context,
        &node,
        &id,
        query.initrd.is_some(),
    )
    .await?;
    drop(slot);
    let hash = disk_artifact(&file.path).ok_or_else(|| bad("invalid boot file path"))?;
    let target = raw_node(&controller, &node).await?;
    let mut url = format!("{}/v1/node/storage/boot/{hash}", target.url);
    if let Some(mode) = query.initrd {
        crate::volume_files::initrd::Request::read(&mode)
            .map_err(|_| bad("invalid initrd operation"))?;
        url.push_str(&format!("?initrd={mode}"));
    }
    let revoked = watch_resource(
        controller.clone(),
        "artifact",
        id,
        Some(context),
        Action::Manage,
    );
    transfer::download_from(&controller, target, url, revoked).await
}

pub(super) async fn referenced(
    client: &impl GenericClient,
    cluster: &str,
    node: Option<&str>,
    path: Option<&str>,
) -> Http<bool> {
    Ok(client.query_opt(
        "SELECT 1 FROM remu_cluster_vm
         WHERE cluster=$1 AND node=$2 AND $3 IN (request#>>'{boot,kernel}',request#>>'{boot,initrd}',request#>>'{boot,seed}',request#>>'{boot,bios}')
         UNION ALL
         SELECT 1 FROM remu_cluster_service_group
         WHERE cluster=$1 AND source_node=$2 AND $3 IN (automatic_snapshot_boot->>'kernel',automatic_snapshot_boot->>'initrd',automatic_snapshot_boot->>'seed',automatic_snapshot_boot->>'bios')
         LIMIT 1",
        &[&cluster, &node, &path],
    ).await.map_err(internal)?.is_some())
}

pub(in crate::cluster::routes) async fn save(
    State(controller): State<Controller>,
    Path((node, id)): Path<(String, String)>,
    Query(query): Query<BootQuery>,
    headers: HeaderMap,
    body: Body,
) -> Http<Response> {
    if query.initrd.as_deref() != Some("edit") {
        return Err(bad("invalid initrd operation"));
    }
    let context = ctx()?;
    let _guard = operations::lock(&controller, "artifact", &id).await?;
    let cluster = &controller.0.name;
    let slot = controller.db().await.map_err(internal)?;
    let file = registered(slot.as_ref().unwrap(), cluster, &context, &node, &id, true).await?;
    drop(slot);
    let hash = disk_artifact(&file.path).ok_or_else(|| bad("invalid boot file path"))?;
    let tag = headers
        .get(header::IF_MATCH)
        .ok_or_else(|| bad("original file ETag required"))?;
    if tag.as_bytes() != format!("\"{hash}\"").as_bytes() {
        return Err(conflict("file changed"));
    }
    let target = raw_node(&controller, &node).await?;
    let url = format!("{}/v1/node/storage/boot/{hash}?initrd=edit", target.url);
    let revoked = watch_resource(
        controller.clone(),
        "artifact",
        id.clone(),
        Some(context.clone()),
        Action::Manage,
    );
    let response = transfer::upload_to(&controller, target, url, headers, body, revoked).await?;
    if !response.status().is_success() {
        return Ok(response);
    }
    let edited: Value = serde_json::from_slice(
        &to_bytes(response.into_body(), 64 << 10)
            .await
            .map_err(internal)?,
    )
    .map_err(internal)?;
    let path = edited["path"]
        .as_str()
        .ok_or_else(|| internal("missing initrd path"))?;
    let new_hash = disk_artifact(path).ok_or_else(|| internal("invalid initrd path"))?;
    let size = edited["size_bytes"]
        .as_i64()
        .filter(|n| (1..=512 << 20).contains(n))
        .ok_or_else(|| internal("invalid initrd size"))?;
    let format = edited["format"]
        .as_str()
        .ok_or_else(|| internal("missing initrd format"))?;

    // The node publishes an immutable hash first. Only the registration changes
    // in the transaction, after checking permissions, the original and VM links.
    let mut slot = controller.db().await.map_err(internal)?;
    let tx = slot
        .as_mut()
        .unwrap()
        .transaction()
        .await
        .map_err(internal)?;
    controller.lock(&tx).await.map_err(internal)?;
    let current = registered(&tx, cluster, &context, &node, &id, true).await?;
    if current.path != file.path {
        return Err(conflict("file changed"));
    }
    let mut copy = referenced(&tx, cluster, Some(&node), Some(&file.path)).await?;
    if let Some(item) = &current.resource {
        copy |= has_dependents(&tx, cluster, item).await?;
    }
    copy &= file.path != path;
    let (key, name) = if copy {
        let prefix: String = current.name.chars().take(32).collect();
        (
            new_backend_name()?,
            format!("{prefix}-edit-{}", &new_hash[..8]),
        )
    } else {
        (id.clone(), current.name)
    };
    if let Some(mut item) = current.resource {
        if tx.query_opt("SELECT 1 FROM remu_access_resource WHERE cluster=$1 AND node=$2 AND kind='artifact' AND reference=$3 AND resource_key<>$4 AND NOT pending",
            &[cluster,&node,&path,&id]).await.map_err(internal)?.is_some() {
            return Err(conflict("boot file already registered"));
        }
        let amount = Amount {
            disk_bytes: size,
            ..item.amount
        };
        if copy {
            validate_create(&tx, cluster, &context, &item.group).await?;
            if allowed_nodes(&tx, cluster, &item.group)
                .await?
                .is_some_and(|nodes| !nodes.contains(&node))
            {
                return Err(forbidden("node_not_allowed"));
            }
            item.key = key.clone();
            item.name = name.clone();
            item.owner = context.actor.id.clone();
            item.visibility = "private".into();
            item.public_use = false;
            item.reference = Some(path.into());
            item.amount = amount;
            reserve_resource(&tx, cluster, &item).await?;
        } else {
            adjustment(&tx, cluster, &item, amount).await?;
            tx.execute("UPDATE remu_access_resource SET reference=$3 WHERE cluster=$1 AND kind='artifact' AND resource_key=$2",
                &[cluster,&id,&path]).await.map_err(internal)?;
        }
    }
    let changed = tx.execute(
        "INSERT INTO remu_cluster_raw_boot(cluster,node,id,name,kind,format,path,size_bytes,grouped)
         VALUES($1,$2,$3,$4,'initrd',$5,$6,$7,$8)
         ON CONFLICT(cluster,node,id) DO UPDATE SET format=EXCLUDED.format,path=EXCLUDED.path,size_bytes=EXCLUDED.size_bytes",
        &[cluster,&node,&key,&name,&format,&path,&size,&context.enabled],
    ).await.map_err(|e| if e.code() == Some(&tokio_postgres::error::SqlState::UNIQUE_VIOLATION) {
        conflict("boot file already registered")
    } else { internal(e) })?;
    if changed != 1 {
        return Err(conflict("file changed"));
    }
    tx.commit().await.map_err(internal)?;
    Ok(Json(json!({"name":key,"display_name":name,"path":path,"kind":"initrd","format":format,"size_bytes":size,"copy":copy})).into_response())
}

pub(in crate::cluster::routes) async fn remove(
    State(controller): State<Controller>,
    Path((node, id)): Path<(String, String)>,
) -> Http<StatusCode> {
    if ctx()?.enabled {
        return unregister_boot(&controller, &id, Some(&node)).await;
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
    let row = tx.query_opt("SELECT path FROM remu_cluster_raw_boot WHERE cluster=$1 AND node=$2 AND id=$3 AND NOT grouped",
        &[cluster,&node,&id]).await.map_err(internal)?.ok_or_else(|| missing("RAW boot file not found"))?;
    let path: String = row.get(0);
    if referenced(&tx, cluster, Some(&node), Some(&path)).await? {
        return Err(conflict("resource_in_use"));
    }
    tx.execute(
        "DELETE FROM remu_cluster_raw_boot WHERE cluster=$1 AND node=$2 AND id=$3 AND NOT grouped",
        &[cluster, &node, &id],
    )
    .await
    .map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    Ok(StatusCode::NO_CONTENT)
}
