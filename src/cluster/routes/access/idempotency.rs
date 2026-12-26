//! Request keys serialize retries across controllers. A reservation links its
//! resource to the request in the same PostgreSQL transaction.
use super::*;

#[derive(Clone)]
struct Identity {
    actor: String,
    group: String,
    operation: String,
    key: String,
    hash: String,
}

tokio::task_local! { static REQUEST: Identity; }

pub(super) async fn link(
    client: &impl GenericClient,
    cluster: &str,
    kind: &str,
    key: &str,
) -> Http<()> {
    if let Ok(identity) = REQUEST.try_with(Clone::clone) {
        client.execute("UPDATE remu_access_idempotency SET resource_kind=$6,resource_key=$7,linked=true WHERE cluster=$1 AND actor_id=$2 AND group_id=$3 AND operation=$4 AND request_key=$5",&[&cluster,&identity.actor,&identity.group,&identity.operation,&identity.key,&kind,&key]).await.map_err(internal)?;
    }
    Ok(())
}

fn digest(value: &Value) -> Http<String> {
    Ok(
        sha2::Sha256::digest(serde_json::to_vec(value).map_err(internal)?)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect(),
    )
}

async fn save(
    controller: &Controller,
    identity: &Identity,
    status: StatusCode,
    value: &Value,
) -> Http<()> {
    let slot = controller.db().await.map_err(internal)?;
    slot.as_ref().unwrap().execute("UPDATE remu_access_idempotency SET status=$6,response=$7 WHERE cluster=$1 AND actor_id=$2 AND group_id=$3 AND operation=$4 AND request_key=$5",&[&controller.0.name,&identity.actor,&identity.group,&identity.operation,&identity.key,&i32::from(status.as_u16()),value]).await.map_err(internal)?;
    Ok(())
}

fn response(status: StatusCode, value: Value) -> Response {
    if status == StatusCode::NO_CONTENT {
        status.into_response()
    } else {
        (status, Json(value)).into_response()
    }
}

async fn authorized(
    controller: &Controller,
    context: &Context,
    identity: &Identity,
    kind: Option<&str>,
    key: Option<&str>,
    method: &Method,
    parts: &[&str],
) -> Http<Option<Rights>> {
    if context.actor.admin {
        return Ok(None);
    }
    let slot = controller.db().await.map_err(internal)?;
    let client = slot.as_ref().unwrap();
    let members = memberships(client, &controller.0.name, &context.actor)
        .await
        .map_err(internal)?;
    if let (Some(kind), Some(key)) = (kind, key) {
        let item = resource(client, &controller.0.name, kind, key)
            .await
            .map_err(internal)?;
        if let Some(item) = item {
            let item = if kind == "snapshot" {
                resource(
                    client,
                    &controller.0.name,
                    "vm",
                    item.reference.as_deref().unwrap_or_default(),
                )
                .await
                .map_err(internal)?
                .ok_or_else(|| missing("snapshot not found"))?
            } else {
                item
            };
            let permissions = rights(client, &controller.0.name, context, &item)
                .await
                .map_err(internal)?;
            let action = if parts.first() == Some(&"resources") && parts.get(3) == Some(&"shares") {
                Action::Share
            } else if let Some((route_kind, _, nested)) = resource_route(parts) {
                action_for(route_kind, parts, method, nested)
            } else if method == Method::DELETE {
                Action::Delete
            } else {
                Action::Manage
            };
            require(permissions, action)?;
            return Ok(Some(permissions));
        } else if method != Method::DELETE {
            return Err(missing("resource not found"));
        } else if !identity.group.is_empty() && !members.contains_key(&identity.group) {
            return Err(forbidden("group membership required"));
        }
    } else if parts.first() == Some(&"groups") {
        context.require_group_admin(parts.get(1).copied().unwrap_or_default())?;
    } else if !identity.group.is_empty() && !members.contains_key(&identity.group) {
        return Err(forbidden("group membership required"));
    }
    Ok(None)
}

/// Streaming uploads have their own offset and conversion protocol. For JSON
/// commands a key applies to the exact method, URI, group, actor and body.
pub(super) async fn invoke(
    controller: &Controller,
    context: &Context,
    request: HttpRequest,
    next: Next,
) -> Http<Response> {
    let Some(key) = request.headers().get("idempotency-key") else {
        return guard(controller, context, request, next).await;
    };
    let method = request.method().clone();
    let path = request.uri().path().trim_start_matches("/v1/").to_owned();
    let parts: Vec<_> = path.split('/').collect();
    if (!context.enabled && path != "groups")
        || path.starts_with("container-jobs")
        || path.starts_with("archives")
        || path.ends_with("/archive")
        || method == Method::GET
        || path.contains("/chunks/")
        || path.contains("/transfer")
        || (parts.get(0..2) == Some(&["storage", "raw"]) && matches!(parts.get(4), Some(&"upload" | &"boot")))
        || volume_files::is_route(&parts)
        || path.contains("/hotplug")
        || path.contains("/development")
        || path.contains("/container-env")
        || path.contains("/autostart")
        || path.ends_with("/input")
        || path.contains("/console")
        || path.contains("/screen")
    {
        return guard(controller, context, request, next).await;
    }
    let key = key
        .to_str()
        .map_err(|_| bad("invalid request key"))?
        .to_owned();
    if !valid_name(&key) {
        return Err(bad("invalid request key"));
    }
    let (mut head, body) = request.into_parts();
    let streaming = path.ends_with("/qcow2") && method == Method::POST;
    let (body, parsed) = if streaming {
        let digest = head
            .headers
            .get("x-remu-content-sha256")
            .and_then(|value| value.to_str().ok())
            .filter(|value| value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .ok_or_else(|| bad("QCOW2 idempotency requires X-Remu-Content-SHA256"))?;
        let length = head
            .headers
            .get(header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<u64>().ok())
            .ok_or_else(|| bad("QCOW2 upload length required"))?;
        (
            body,
            json!({"sha256":digest.to_ascii_lowercase(),"length":length}),
        )
    } else {
        let bytes = to_bytes(body, 1 << 20)
            .await
            .map_err(|_| bad("request too large"))?;
        let parsed = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).map_err(|_| bad("invalid JSON request"))?
        };
        head.headers.remove(header::CONTENT_LENGTH);
        (Body::from(bytes), parsed)
    };
    let mut resource_target =
        resource_route(&parts).and_then(|(kind, key, _)| key.map(|key| (kind.to_owned(), key)));
    if parts.first() == Some(&"resources") && parts.len() >= 4 {
        resource_target = route_key(parts[1], parts[2])
            .ok()
            .map(|key| (parts[1].into(), key));
    } else if parts.first() == Some(&"resources")
        && parts.get(1) == Some(&"artifacts")
        && parts.len() == 3
    {
        resource_target = Some(("artifact".into(), parts[2].into()));
    }
    let group = {
        let slot = controller.db().await.map_err(internal)?;
        let client = slot.as_ref().unwrap();
        if let Some((kind, key)) = &resource_target {
            resource(client, &controller.0.name, kind, key)
                .await
                .map_err(internal)?
                .map(|item| item.group)
        } else {
            None
        }
    }
    .or_else(|| context.group.clone())
    .or_else(|| {
        parts
            .first()
            .filter(|p| **p == "groups")
            .and_then(|_| parts.get(1))
            .map(|p| (*p).into())
    })
    .unwrap_or_default();
    let mut identity = Identity {
        actor: context.actor.id.clone(),
        group,
        operation: format!("{} {}", method, path),
        key,
        hash: digest(
            &json!({"body":parsed,"query":head.uri.query(),"visibility":context.visibility,"target_node":head.headers.get("x-remu-target-node").and_then(|value|value.to_str().ok())}),
        )?,
    };
    // A successful delete may already have removed the ownership row. Recover
    // the original scope for the same caller and operation, without accepting
    // a key from another group or caller.
    if identity.group.is_empty() && method == Method::DELETE {
        let slot = controller.db().await.map_err(internal)?;
        let rows=slot.as_ref().unwrap().query("SELECT group_id FROM remu_access_idempotency WHERE cluster=$1 AND actor_id=$2 AND operation=$3 AND request_key=$4",&[&controller.0.name,&identity.actor,&identity.operation,&identity.key]).await.map_err(internal)?;
        if rows.len() == 1 {
            identity.group = rows[0].get(0);
        }
    }
    let lock_key = digest(&json!([
        identity.actor,
        identity.group,
        identity.operation,
        identity.key
    ]))?;
    let _lock = operations::lock(controller, "request", &lock_key).await?;
    let previous = {
        let slot = controller.db().await.map_err(internal)?;
        let client = slot.as_ref().unwrap();
        client.query_opt("SELECT request_hash,status,response,resource_kind,resource_key,linked FROM remu_access_idempotency WHERE cluster=$1 AND actor_id=$2 AND group_id=$3 AND operation=$4 AND request_key=$5",&[&controller.0.name,&identity.actor,&identity.group,&identity.operation,&identity.key]).await.map_err(internal)?
    };
    if let Some(row) = previous {
        if row.get::<_, String>(0) != identity.hash {
            return Err(conflict("idempotency_key_conflict"));
        }
        let kind: Option<String> = row.get(3);
        let key: Option<String> = row.get(4);
        if let Some(status) = row.get::<_, Option<i32>>(1) {
            let permission = authorized(
                controller,
                context,
                &identity,
                kind.as_deref(),
                key.as_deref(),
                &method,
                &parts,
            )
            .await?;
            let mut value = row.get::<_, Option<Value>>(2).unwrap_or(Value::Null);
            if let Some(permission) = permission
                && let Some(("vm", _, true)) = resource_route(&parts)
                && matches!(
                    action_for("vm", &parts, &method, true),
                    Action::Control | Action::Stop
                )
            {
                restrict_vm_control_response(&mut value, permission);
            }
            return Ok(response(
                StatusCode::from_u16(status as u16).map_err(internal)?,
                value,
            ));
        }
        // If the resource was allocated before an interrupted response, the
        // operation reconciler can produce the original resource identity.
        if row.get::<_, bool>(5)
            && method == Method::POST
            && let (Some(kind), Some(key)) = (kind, key)
        {
            if kind == "group" && context.actor.admin {
                let slot = controller.db().await.map_err(internal)?;
                if let Some(row) = slot
                    .as_ref()
                    .unwrap()
                    .query_opt(
                        "SELECT name FROM remu_access_group WHERE cluster=$1 AND id=$2",
                        &[&controller.0.name, &key],
                    )
                    .await
                    .map_err(internal)?
                {
                    let value = json!({"id":key,"name":row.get::<_,String>(0),"role":"admin"});
                    drop(slot);
                    save(controller, &identity, StatusCode::CREATED, &value).await?;
                    return Ok(response(StatusCode::CREATED, value));
                }
            }
            let item = {
                let slot = controller.db().await.map_err(internal)?;
                resource(slot.as_ref().unwrap(), &controller.0.name, &kind, &key)
                    .await
                    .map_err(internal)?
            };
            if item.is_some() {
                authorized(
                    controller,
                    context,
                    &identity,
                    Some(&kind),
                    Some(&key),
                    &method,
                    &parts,
                )
                .await?;
            }
            if kind == "vm" && path == "vms" {
                // The VM request key can be cleared by a settings change or
                // restart. The durable link still identifies the original VM.
                let item = item.ok_or_else(|| missing("VM not found"))?;
                let value = {
                    let slot = controller.db().await.map_err(internal)?;
                    let client = slot.as_ref().unwrap();
                    let row = client
                        .query_opt(
                            "SELECT guest,node FROM remu_cluster_vm WHERE cluster=$1 AND id=$2",
                            &[&controller.0.name, &key],
                        )
                        .await
                        .map_err(internal)?
                        .ok_or_else(|| missing("VM not found"))?;
                    let mut value: Value = row.get(0);
                    value["node"] = json!(row.get::<_, String>(1));
                    let permission = rights(client, &controller.0.name, context, &item)
                        .await
                        .map_err(internal)?;
                    require(permission, Action::Manage)?;
                    decorate(&mut value, &item, permission, !context.actor.admin);
                    value
                };
                save(controller, &identity, StatusCode::ACCEPTED, &value).await?;
                return Ok(response(StatusCode::ACCEPTED, value));
            }
            if item.as_ref().is_some_and(|item| item.pending)
                && !matches!(kind.as_str(), "vm" | "snapshot")
            {
                return Err(conflict("resource creation pending"));
            }
            if let Some(item) = item
                && !item.pending
                && !matches!(kind.as_str(), "vm" | "snapshot")
            {
                let probe = operations::probe(controller, &item).await?;
                if matches!(probe, operations::Backend::Unknown) {
                    return Err(unavailable("resource creation outcome unavailable"));
                }
                if let operations::Backend::Present(mut value) = probe {
                    let permission = {
                        let slot = controller.db().await.map_err(internal)?;
                        rights(slot.as_ref().unwrap(), &controller.0.name, context, &item)
                            .await
                            .map_err(internal)?
                    };
                    decorate(&mut value, &item, permission, !context.actor.admin);
                    save(controller, &identity, StatusCode::CREATED, &value).await?;
                    return Ok(response(StatusCode::CREATED, value));
                }
            }
        }
        if row.get::<_, bool>(5) && method == Method::DELETE {
            let kind: Option<String> = row.get(3);
            let key: Option<String> = row.get(4);
            if let (Some(kind), Some(key)) = (kind, key) {
                let slot = controller.db().await.map_err(internal)?;
                let client = slot.as_ref().unwrap();
                let gone = if kind == "group" {
                    context.actor.admin
                        && client
                            .query_opt(
                                "SELECT 1 FROM remu_access_group WHERE cluster=$1 AND id=$2",
                                &[&controller.0.name, &key],
                            )
                            .await
                            .map_err(internal)?
                            .is_none()
                } else {
                    resource(client, &controller.0.name, &kind, &key)
                        .await
                        .map_err(internal)?
                        .is_none()
                };
                drop(slot);
                if gone {
                    // Only an operation explicitly linked to a resource can
                    // be recovered as a successful deletion.
                    authorized(
                        controller,
                        context,
                        &identity,
                        Some(&kind),
                        Some(&key),
                        &method,
                        &parts,
                    )
                    .await?;
                    save(controller, &identity, StatusCode::NO_CONTENT, &Value::Null).await?;
                    return Ok(StatusCode::NO_CONTENT.into_response());
                }
            }
        }
    } else {
        let slot = controller.db().await.map_err(internal)?;
        let (kind, key) = resource_target
            .map(|(kind, key)| (Some(kind), Some(key)))
            .unwrap_or_default();
        slot.as_ref().unwrap().execute("INSERT INTO remu_access_idempotency(cluster,actor_id,group_id,operation,request_key,request_hash,resource_kind,resource_key) VALUES($1,$2,$3,$4,$5,$6,$7,$8)", &[&controller.0.name,&identity.actor,&identity.group,&identity.operation,&identity.key,&identity.hash,&kind,&key]).await.map_err(internal)?;
    }
    let reply = REQUEST
        .scope(
            identity.clone(),
            guard(
                controller,
                context,
                HttpRequest::from_parts(head, body),
                next,
            ),
        )
        .await?;
    let status = reply.status();
    if !status.is_success() {
        return Ok(reply);
    }
    let (head, body) = reply.into_parts();
    let bytes = to_bytes(body, 16 << 20).await.map_err(internal)?;
    if bytes.is_empty() {
        save(controller, &identity, status, &Value::Null).await?;
    } else if let Ok(value) = serde_json::from_slice::<Value>(&bytes) {
        save(controller, &identity, status, &value).await?;
    }
    Ok(Response::from_parts(head, Body::from(bytes)))
}
