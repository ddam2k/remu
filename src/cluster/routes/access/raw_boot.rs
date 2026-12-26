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

pub(in crate::cluster::routes) async fn download(
    State(controller): State<Controller>,
    Path((node, id)): Path<(String, String)>,
) -> Http<Response> {
    let context = ctx()?;
    let slot = controller.db().await.map_err(internal)?;
    let client = slot.as_ref().unwrap();
    let cluster = &controller.0.name;
    let path = if context.enabled {
        let item = resource(client, cluster, "artifact", &id)
            .await
            .map_err(internal)?
            .filter(|item| !item.pending && item.node.as_deref() == Some(&node))
            .ok_or_else(|| missing("RAW boot file not found"))?;
        require(
            rights(client, cluster, &context, &item)
                .await
                .map_err(internal)?,
            Action::Manage,
        )?;
        item.reference
            .ok_or_else(|| missing("RAW boot file not found"))?
    } else {
        client.query_opt("SELECT path FROM remu_cluster_raw_boot WHERE cluster=$1 AND node=$2 AND id=$3 AND NOT grouped",
            &[cluster,&node,&id]).await.map_err(internal)?
            .ok_or_else(|| missing("RAW boot file not found"))?.get(0)
    };
    drop(slot);
    let hash = disk_artifact(&path).ok_or_else(|| bad("invalid boot file path"))?;
    let target = raw_node(&controller, &node).await?;
    let url = format!("{}/v1/node/storage/boot/{hash}", target.url);
    let revoked = watch_resource(
        controller.clone(),
        "artifact",
        id,
        Some(context),
        Action::Manage,
    );
    transfer::download_from(&controller, target, url, revoked).await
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
    if tx.query_opt(
        "SELECT 1 FROM remu_cluster_vm WHERE cluster=$1 AND node=$2 AND $3 IN (request#>>'{boot,kernel}',request#>>'{boot,initrd}')
         UNION ALL SELECT 1 FROM remu_cluster_service_group WHERE cluster=$1 AND source_node=$2 AND $3 IN (automatic_snapshot_boot->>'kernel',automatic_snapshot_boot->>'initrd') LIMIT 1",
        &[cluster,&node,&path],
    ).await.map_err(internal)?.is_some() {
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
