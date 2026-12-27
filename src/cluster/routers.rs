use super::*;
use crate::api::RouterConfig;
use anyhow::{Result, ensure};
use serde_json::Value;

impl Controller {
    pub(super) async fn reconcile_routers(&self) -> Result<()> {
        let rows = {
            let slot = self.db().await?;
            slot.as_ref()
                .unwrap()
                .query(
                    "SELECT r.name,r.config,r.generation,r.deleting,
                            n.name,n.url,n.token,n.sample->>'instance',
                            nr.applied_generation,nr.ready,nr.instance,
                            n.observed_at>clock_timestamp()-interval '15 seconds'
                     FROM remu_cluster_router r
                     LEFT JOIN remu_cluster_node_router nr ON nr.cluster=r.cluster AND nr.router=r.name
                     LEFT JOIN remu_cluster_node n ON n.cluster=nr.cluster AND n.name=nr.node
                     WHERE r.cluster=$1 AND (r.deleting OR NOT nr.ready
                        OR nr.applied_generation<>r.generation
                        OR nr.instance IS DISTINCT FROM n.sample->>'instance')
                     ORDER BY r.name,n.name",
                    &[&self.0.name],
                )
                .await?
        };
        let deleting_any = rows.iter().any(|row| row.get::<_, bool>(3));
        for row in rows {
            // A deleting router may have no remaining node assignments.
            if !row.get::<_, Option<bool>>(11).unwrap_or(false) {
                continue;
            }
            let router_name: String = row.get(0);
            let config: RouterConfig = serde_json::from_value(row.get::<_, Value>(1))?;
            let generation: i64 = row.get(2);
            let deleting: bool = row.get(3);
            let node_name: String = row.get(4);
            let instance: Option<String> = row.get(7);
            if instance.is_none() {
                continue;
            }
            let instance = instance.unwrap();
            if row.get::<_, bool>(9)
                && row.get::<_, i64>(8) == generation
                && row.get::<_, Option<String>>(10).as_deref() == Some(&instance)
            {
                continue;
            }
            if !deleting {
                let names: Vec<String> = config
                    .interfaces
                    .iter()
                    .map(|interface| interface.lan.clone())
                    .collect();
                let slot = self.db().await?;
                let count: i64 = slot
                    .as_ref()
                    .unwrap()
                    .query_one(
                        "SELECT count(*) FROM remu_cluster_node_network nn
                     JOIN remu_cluster_network net ON net.cluster=nn.cluster AND net.name=nn.network
                     WHERE nn.cluster=$1 AND nn.node=$2 AND nn.network=ANY($3)
                       AND nn.ready AND nn.applied_generation=net.generation",
                        &[&self.0.name, &node_name, &names],
                    )
                    .await?
                    .get(0);
                if count != names.len() as i64 {
                    continue;
                }
            }
            let endpoint = Endpoint {
                name: node_name.clone(),
                url: row.get(5),
                token: row.get(6),
                underlay_ip: None,
            };
            let result: Result<()> = async {
                if deleting {
                    let reply = self
                        .node_request(
                            endpoint,
                            Method::DELETE,
                            format!("/v1/routers/{router_name}"),
                            Bytes::new(),
                            None,
                        )
                        .await?;
                    ensure!(
                        reply.status.is_success() || reply.status == StatusCode::NOT_FOUND,
                        "node {node_name} rejected router deletion: {}",
                        reply.status
                    );
                } else {
                    let mut applied = config.clone();
                    applied.gateway_owner = config.owner_node.as_deref() == Some(&node_name);
                    let body = Bytes::from(serde_json::to_vec(&applied)?);
                    let reply = self
                        .node_request(
                            endpoint.clone(),
                            Method::PUT,
                            format!("/v1/routers/{router_name}"),
                            body.clone(),
                            None,
                        )
                        .await?;
                    let reply = if reply.status == StatusCode::NOT_FOUND {
                        self.node_request(endpoint, Method::POST, "/v1/routers".into(), body, None)
                            .await?
                    } else {
                        reply
                    };
                    ensure!(
                        reply.status.is_success(),
                        "node {node_name} rejected router {router_name}: {}",
                        String::from_utf8_lossy(&reply.body)
                    );
                }
                Ok(())
            }
            .await;
            let (ready, error) = match result {
                Ok(()) => (true, None),
                Err(error) => (false, Some(format!("{error:#}"))),
            };
            let slot = self.db().await?;
            slot.as_ref()
                .unwrap()
                .execute(
                    "UPDATE remu_cluster_node_router nr SET ready=$5,error=$6,
                    applied_generation=CASE WHEN $5 THEN $4 ELSE nr.applied_generation END,
                    instance=CASE WHEN $5 THEN $7 ELSE nr.instance END
                 FROM remu_cluster_router r
                 WHERE nr.cluster=$1 AND nr.node=$2 AND nr.router=$3
                   AND r.cluster=nr.cluster AND r.name=nr.router
                   AND r.generation=$4 AND r.deleting=$8",
                    &[
                        &self.0.name,
                        &node_name,
                        &router_name,
                        &generation,
                        &ready,
                        &error,
                        &instance,
                        &deleting,
                    ],
                )
                .await?;
        }
        if !deleting_any {
            return Ok(());
        }
        let mut slot = self.db().await?;
        let tx = slot.as_mut().unwrap().transaction().await?;
        self.lock(&tx).await?;
        let removed = tx.query(
                "DELETE FROM remu_cluster_router r WHERE r.cluster=$1 AND r.deleting
             AND NOT EXISTS (SELECT 1 FROM remu_cluster_node_router nr
                 WHERE nr.cluster=r.cluster AND nr.router=r.name AND NOT nr.ready) RETURNING r.name",
                &[&self.0.name],
            )
            .await?;
        for row in removed {
            super::routes::access::release_resource(
                &tx,
                &self.0.name,
                "router",
                &row.get::<_, String>(0),
            )
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }
}
