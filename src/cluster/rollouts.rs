use super::*;
use serde_json::json;

struct Member {
    id: String,
    revision: i64,
    ready: bool,
    draining: bool,
    expired: bool,
}

impl Controller {
    pub(super) async fn pause_failed_rollout(&self, group: &str, vm: &str) -> Result<()> {
        let slot = self.db().await?;
        slot.as_ref().unwrap().execute(
            "UPDATE remu_cluster_service_rollout r SET phase='paused',error='member failed: ' || $3,
             updated_at=clock_timestamp()
             FROM remu_cluster_service_group g
             WHERE r.cluster=$1 AND r.group_name=$2 AND r.cluster=g.cluster
               AND r.group_name=g.name AND r.rollout_id=g.rollout_id AND r.phase<>'paused'",
            &[&self.0.name,&group,&vm],
        ).await?;
        Ok(())
    }

    async fn rollout_phase(
        &self,
        name: &str,
        id: &str,
        phase: &str,
        error: Option<&str>,
    ) -> Result<()> {
        let slot = self.db().await?;
        slot.as_ref().unwrap().execute(
            "UPDATE remu_cluster_service_rollout SET phase=$4,error=$5,updated_at=clock_timestamp(),
             history=history || jsonb_build_array(jsonb_build_object('phase',$4::text,'at',clock_timestamp(),'error',$5::text))
             WHERE cluster=$1 AND group_name=$2 AND rollout_id=$3
             AND (phase<>$4 OR error IS DISTINCT FROM $5)",
            &[&self.0.name,&name,&id,&phase,&error],
        ).await?;
        Ok(())
    }

    // Each receiver must have applied the expected backend set before a
    // replacement can take traffic or its predecessor can be stopped.
    async fn receivers_applied(&self, group: &str, vm: &str, included: bool) -> Result<bool> {
        let slot = self.read_db().await?;
        let row = slot.client().query_one(
            "SELECT NOT EXISTS(
                SELECT 1 FROM remu_cluster_ingress i
                LEFT JOIN remu_cluster_ingress_targets a ON a.cluster=i.cluster
                WHERE i.cluster=$1 AND i.config#>>'{target,type}'='service_group'
                  AND i.config#>>'{target,name}'=$2
                  AND (a.controller IS NULL OR a.observed_at<clock_timestamp()-interval '15 seconds'
                    OR NOT (a.targets ? i.name) OR (a.targets->i.name ? $3) IS DISTINCT FROM $4)
            ) AND NOT EXISTS(
                SELECT 1 FROM remu_cluster_forward f
                JOIN remu_cluster_node n ON n.cluster=f.cluster
                LEFT JOIN remu_cluster_node_forward nf ON nf.cluster=f.cluster AND nf.node=n.name AND nf.forward=f.name
                JOIN remu_cluster_vm v ON v.cluster=f.cluster AND v.id=$3
                WHERE f.cluster=$1 AND NOT f.deleting AND f.config#>>'{target,type}'='service_group'
                  AND f.config#>>'{target,name}'=$2
                  AND (n.observed_at<clock_timestamp()-interval '15 seconds' OR nf.ready IS DISTINCT FROM true
                    OR nf.applied_generation IS DISTINCT FROM f.generation OR nf.instance IS DISTINCT FROM n.sample->>'instance'
                    OR (nf.targets ? ((v.guest#>>'{lan,address}') || ':' || (SELECT config->>'guest_port'
                         FROM remu_cluster_service_group WHERE cluster=$1 AND name=$2))) IS DISTINCT FROM $4)
            )",
            &[&self.0.name,&group,&vm,&included],
        ).await?;
        Ok(row.get(0))
    }

    pub(super) async fn rollout_drain_safe(&self, group: &str, vm: &str) -> Result<bool> {
        let slot = self.read_db().await?;
        let row = slot
            .client()
            .query_one(
                "SELECT r.phase,r.target_count,(SELECT count(*) FROM remu_cluster_service_member m
                WHERE m.cluster=g.cluster AND m.group_name=g.name AND m.ready AND NOT m.draining)
             FROM remu_cluster_service_group g LEFT JOIN remu_cluster_service_rollout r
               ON r.cluster=g.cluster AND r.group_name=g.name AND r.rollout_id=g.rollout_id
             WHERE g.cluster=$1 AND g.name=$2",
                &[&self.0.name, &group],
            )
            .await?;
        let phase: Option<String> = row.get(0);
        if phase.is_none() {
            return Ok(true);
        }
        let count = row.get::<_, Option<i32>>(1).unwrap_or(0);
        if phase.as_deref() == Some("paused") || row.get::<_, i64>(2) < i64::from(count) {
            return Ok(false);
        }
        drop(slot);
        self.receivers_applied(group, vm, false).await
    }

    pub(super) async fn reconcile_rollout(
        &self,
        config: &ServiceGroupConfig,
        index: i64,
        desired: usize,
    ) -> Result<Option<bool>> {
        if config.image_version_id.is_none() {
            return Ok(None);
        }
        let name = &config.name;
        let (rollout, members) = {
            let slot = self.read_db().await?;
            let client = slot.client();
            let Some(rollout) = client.query_opt(
                "SELECT r.rollout_id,r.phase,r.target_count,r.target_revision,v.config
                 FROM remu_cluster_service_group g JOIN remu_cluster_service_rollout r
                   ON r.cluster=g.cluster AND r.group_name=g.name AND r.rollout_id=g.rollout_id
                 JOIN remu_cluster_service_revision v
                   ON v.cluster=r.cluster AND v.group_name=r.group_name AND v.revision=r.target_revision
                 WHERE g.cluster=$1 AND g.name=$2 AND g.policy_generation=r.generation",
                &[&self.0.name,name],
            ).await? else { return Ok(None); };
            if rollout.get::<_, String>(1) == "paused" {
                return Ok(Some(false));
            }
            let members = client.query(
                "SELECT vm_id,revision,ready,draining,started_at<clock_timestamp()-interval '120 seconds'
                 FROM remu_cluster_service_member WHERE cluster=$1 AND group_name=$2 ORDER BY member_index",
                &[&self.0.name,name],
            ).await?.into_iter().map(|row| Member {
                id:row.get(0),revision:row.get(1),ready:row.get(2),draining:row.get(3),expired:row.get(4),
            }).collect::<Vec<_>>();
            (rollout, members)
        };
        let id: String = rollout.get(0);
        let target: i64 = rollout.get(3);
        let mut next: ServiceGroupConfig = serde_json::from_value(rollout.get(4))?;
        next.autoscale = config.autoscale.clone();
        let count = if let Some(count) = rollout.get::<_, Option<i32>>(2) {
            count as usize
        } else {
            if members.is_empty()
                || members.iter().any(|m| !m.ready || m.draining)
                || members.len() < desired
            {
                self.rollout_phase(name, &id, "waiting_ready", None).await?;
                return Ok(Some(false));
            }
            let desired = members.len();
            let slot = self.db().await?;
            slot.as_ref()
                .unwrap()
                .execute(
                    "UPDATE remu_cluster_service_rollout SET target_count=$4
                 WHERE cluster=$1 AND group_name=$2 AND rollout_id=$3 AND target_count IS NULL",
                    &[&self.0.name, name, &id, &(desired as i32)],
                )
                .await?;
            desired
        };
        if let Some(old) = members.iter().find(|m| m.draining) {
            if members.iter().filter(|m| m.ready && !m.draining).count() < count {
                let slot = self.db().await?;
                slot.as_ref().unwrap().query(
                    "WITH changed AS (UPDATE remu_cluster_service_member m SET draining=false,drain_started_at=NULL
                     FROM remu_cluster_vm v WHERE m.cluster=$1 AND m.group_name=$2 AND m.vm_id=$3
                     AND v.cluster=m.cluster AND v.id=m.vm_id AND v.desired='running' RETURNING m.cluster)
                     SELECT pg_notify('remu_ingress',cluster) FROM changed",
                    &[&self.0.name,name,&old.id],
                ).await?;
            }
            return Ok(Some(false));
        }
        if let Some(member) = members.iter().find(|m| !m.ready) {
            if member.expired && member.revision == target {
                let slot = self.db().await?;
                slot.as_ref().unwrap().execute(
                    "UPDATE remu_cluster_vm SET desired='stopped',next_attempt=clock_timestamp()
                     WHERE cluster=$1 AND id=$2", &[&self.0.name,&member.id],
                ).await?;
                drop(slot);
                self.0.dispatch_wake.notify_one();
                self.rollout_phase(
                    name,
                    &id,
                    "paused",
                    Some(&format!("readiness timeout: {}", member.id)),
                )
                .await?;
            }
            return Ok(Some(false));
        }
        let old = members.iter().find(|member| member.revision != target);
        if old.is_none() && members.len() == count {
            for member in &members {
                if !self.receivers_applied(name, &member.id, true).await? {
                    return Ok(Some(false));
                }
            }
            self.finish_rollout(name, &id, target, &next).await?;
            return Ok(Some(false));
        }
        if members.len() <= count {
            self.rollout_phase(name, &id, "starting", None).await?;
            return match self.place_group_member(&next, index).await {
                Ok(started) => Ok(Some(started)),
                Err(error) => {
                    self.rollout_phase(name, &id, "waiting_capacity", Some(&error.to_string()))
                        .await?;
                    Ok(Some(false))
                }
            };
        }
        let Some(old) = old else {
            return Ok(Some(false));
        };
        for member in members.iter().filter(|m| m.id != old.id) {
            if !self.receivers_applied(name, &member.id, true).await? {
                return Ok(Some(false));
            }
        }
        let slot = self.db().await?;
        slot.as_ref().unwrap().query(
            "WITH changed AS (UPDATE remu_cluster_service_member SET ready=false,draining=true,drain_started_at=clock_timestamp()
              WHERE cluster=$1 AND group_name=$2 AND vm_id=$3 AND ready AND NOT draining RETURNING cluster)
             SELECT pg_notify('remu_ingress',cluster) FROM changed",
            &[&self.0.name,name,&old.id],
        ).await?;
        drop(slot);
        self.rollout_phase(name, &id, "draining", None).await?;
        Ok(Some(false))
    }

    async fn finish_rollout(
        &self,
        name: &str,
        id: &str,
        target: i64,
        config: &ServiceGroupConfig,
    ) -> Result<()> {
        let mut slot = self.db().await?;
        let tx = slot.as_mut().unwrap().transaction().await?;
        self.lock(&tx).await?;
        let changed = tx.execute(
            "UPDATE remu_cluster_service_group SET config=$5,source_node=$6,
             previous_revision=CASE WHEN active_revision=$4 THEN previous_revision ELSE active_revision END,
             active_revision=$4,target_revision=NULL,rollout_id=NULL,
             policy_generation=nextval('remu_service_policy_generation'),low_since=NULL
             WHERE cluster=$1 AND name=$2 AND rollout_id=$3 AND target_revision=$4",
            &[&self.0.name,&name,&id,&target,&json!(config),&config.source_node],
        ).await?;
        ensure!(changed == 1, "rollout was replaced");
        tx.execute(
            "UPDATE remu_cluster_service_rollout SET phase='complete',error=NULL,updated_at=clock_timestamp(),
             history=history || jsonb_build_array(jsonb_build_object('phase','complete','at',clock_timestamp()))
             WHERE cluster=$1 AND group_name=$2 AND rollout_id=$3",
            &[&self.0.name,&name,&id],
        ).await?;
        tx.execute(
            "DELETE FROM remu_access_dependency d WHERE d.cluster=$1 AND d.consumer_kind='service_group'
             AND d.consumer_key=$2 AND d.target_kind='raw' AND NOT EXISTS(
                 SELECT 1 FROM remu_cluster_service_group g JOIN remu_cluster_service_revision r
                   ON g.cluster=r.cluster AND g.name=r.group_name AND r.revision IN (g.active_revision,g.previous_revision)
                 JOIN remu_cluster_image_version v ON v.cluster=r.cluster AND v.image_version_id=r.image_version_id
                 WHERE g.cluster=d.cluster AND g.name=d.consumer_key AND d.target_key=v.node || '/' || v.raw_key)",
            &[&self.0.name,&name],
        ).await?;
        tx.commit().await?;
        Ok(())
    }
}
