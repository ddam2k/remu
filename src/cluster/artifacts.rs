use super::*;
use crate::{
    api::Boot,
    server::artifacts::{Artifact, CHUNK, ContainerRuntime, Size, Skip, SnapshotTemplate, disk_artifact},
};

fn accepted(reply: &NodeReply, operation: &str) -> Result<()> {
    ensure!(
        reply.status.is_success(),
        "{operation} failed: {} {}",
        reply.status,
        String::from_utf8_lossy(&reply.body)
    );
    Ok(())
}

impl Controller {
    pub(super) async fn snapshot_demand(
        &self,
        source: &Endpoint,
        id: &str,
    ) -> Result<crate::server::artifacts::SnapshotDemand> {
        ensure!(crate::api::valid_snapshot_id(id), "invalid snapshot ID");
        let reply = self
            .node_request(
                source.clone(),
                Method::GET,
                format!("/v1/node/artifacts/snapshot-template/{id}/info"),
                Bytes::new(),
                None,
            )
            .await?;
        accepted(&reply, "snapshot template information")?;
        Ok(serde_json::from_slice(&reply.body)?)
    }
    pub(super) async fn copy_boot(
        &self,
        source: &Endpoint,
        target: &Endpoint,
        mut boot: Boot,
    ) -> Result<Boot> {
        for path in [
            &mut boot.disk,
            &mut boot.kernel,
            &mut boot.initrd,
            &mut boot.cdrom,
            &mut boot.seed,
            &mut boot.bios,
        ] {
            // Only reuse immutable artifacts. Mutable paths still need to be
            // imported, even on the same node, to freeze the template.
            if source.name == target.name && disk_artifact(path).is_some() {
                continue;
            }
            if !path.is_empty() && !crate::rbd::is_uri(path) {
                *path = self.copy_artifact(source, target, path).await?.path;
            }
        }
        Ok(boot)
    }

    pub(super) async fn prepare_arm64_runtime(
        &self,
        source: &Endpoint,
        target: &Endpoint,
        boot: &mut Boot,
    ) -> Result<()> {
        if boot.architecture != crate::api::Architecture::Aarch64
            || !boot.kernel.is_empty()
            || boot.firmware != "uefi"
        {
            return Ok(());
        }
        let hash = disk_artifact(&boot.disk).context("missing imported RAW disk")?;
        let reply = self.node_request(
            source.clone(),
            Method::POST,
            format!("/v1/node/artifacts/{hash}/arm64-runtime"),
            Bytes::new(),
            None,
        ).await?;
        accepted(&reply, "ARM64 container runtime")?;
        let Some(runtime) = serde_json::from_slice::<Option<ContainerRuntime>>(&reply.body)? else {
            return Ok(());
        };
        boot.kernel = self.transfer_artifact(source, target, runtime.kernel).await?.path;
        boot.initrd = self.transfer_artifact(source, target, runtime.initrd).await?.path;
        boot.append = runtime.args;
        Ok(())
    }

    pub(super) async fn copy_artifact(
        &self,
        source: &Endpoint,
        target: &Endpoint,
        source_path: &str,
    ) -> Result<Artifact> {
        let reply = self
            .node_request(
                source.clone(),
                Method::POST,
                "/v1/node/artifacts/import".into(),
                Bytes::from(serde_json::to_vec(
                    &serde_json::json!({"path":source_path}),
                )?),
                None,
            )
            .await?;
        accepted(&reply, "source import")?;
        let imported: Artifact = serde_json::from_slice(&reply.body)?;
        self.transfer_artifact(source, target, imported).await
    }

    pub(super) async fn prepare_group_boot(
        &self,
        service: &str,
        source: &Endpoint,
        target: &Endpoint,
        snapshot_id: Option<&str>,
        boot: Option<Boot>,
    ) -> Result<Boot> {
        let mut boot = if let Some(snapshot_id) = snapshot_id {
            self.prepare_snapshot_boot(source, target, snapshot_id, Some(service))
                .await?
        } else {
            let boot = boot.context("service group needs a snapshot or boot template")?;
            self.check_template_artifacts(source, &boot, Some(service)).await?;
            self.copy_boot(source, target, boot).await?
        };
        boot.create_disk_gib = 0;
        boot.no_network = false;
        Ok(boot)
    }

    pub(super) async fn prepare_snapshot_boot(
        &self,
        source: &Endpoint,
        target: &Endpoint,
        snapshot_id: &str,
        service: Option<&str>,
    ) -> Result<Boot> {
        let template = self.export_snapshot(source, snapshot_id).await?;
        self.check_template_artifacts(source, &template.boot, service).await?;
        let disk = self
            .transfer_artifact(source, target, template.disk)
            .await?;
        let mut boot = template.boot;
        boot.disk = disk.path;
        for path in [
            &mut boot.kernel,
            &mut boot.initrd,
            &mut boot.cdrom,
            &mut boot.seed,
            &mut boot.bios,
        ] {
            if !path.is_empty() {
                *path = self.copy_artifact(source, target, path).await?.path;
            }
        }
        boot.create_disk_gib = 0;
        Ok(boot)
    }

    async fn check_template_artifacts(
        &self,
        source: &Endpoint,
        boot: &Boot,
        service: Option<&str>,
    ) -> Result<()> {
        let slot = self.read_db().await?;
        routes::access::check_boot_artifacts(
            slot.client(), &self.0.name, boot, Some(&source.name),
            service.map(|name| ("service_group", name)),
        ).await.map_err(|error| anyhow::anyhow!(error.1))
    }

    pub(super) async fn prepare_snapshot_disk(
        &self,
        source: &Endpoint,
        target: &Endpoint,
        snapshot_id: &str,
    ) -> Result<Artifact> {
        let template = self.export_snapshot(source, snapshot_id).await?;
        self.transfer_artifact(source, target, template.disk).await
    }

    async fn export_snapshot(
        &self,
        source: &Endpoint,
        snapshot_id: &str,
    ) -> Result<SnapshotTemplate> {
        let reply = self
            .node_request(
                source.clone(),
                Method::POST,
                "/v1/node/artifacts/snapshot-template".into(),
                Bytes::from(serde_json::to_vec(
                    &serde_json::json!({"snapshot_id":snapshot_id}),
                )?),
                None,
            )
            .await?;
        accepted(&reply, "snapshot template export")?;
        Ok(serde_json::from_slice(&reply.body)?)
    }

    pub(super) async fn verified_replica(&self, node: &Endpoint, expected: &Artifact) -> Result<Artifact> {
        let path = format!("/v1/node/artifacts/{}", expected.sha256);
        let reply = self.node_request(
            node.clone(), Method::GET, format!("{path}/status"), Bytes::new(), None,
        ).await?;
        accepted(&reply, "replica lookup")?;
        let found: Artifact = serde_json::from_slice(&reply.body)?;
        ensure!(found.size == expected.size && found.sha256 == expected.sha256
            && disk_artifact(&found.path) == Some(expected.sha256.as_str()), "replica identity mismatch");
        let reply = self.node_request(
            node.clone(), Method::POST, format!("{path}/verify"), Bytes::new(), None,
        ).await?;
        accepted(&reply, "replica verification")?;
        Ok(found)
    }

    pub(super) async fn transfer_artifact(
        &self,
        source: &Endpoint,
        target: &Endpoint,
        imported: Artifact,
    ) -> Result<Artifact> {
        ensure!(
            imported.sha256.len() == 64,
            "invalid source artifact digest"
        );
        if source.name == target.name {
            return Ok(imported);
        }

        let path = format!("/v1/node/artifacts/{}/status", imported.sha256);
        let reply = self
            .node_request(target.clone(), Method::GET, path, Bytes::new(), None)
            .await?;
        if reply.status.is_success() {
            let existing: Artifact = serde_json::from_slice(&reply.body)?;
            ensure!(
                existing.sha256 == imported.sha256 && existing.size == imported.size,
                "target artifact metadata mismatch"
            );
            return Ok(existing);
        }
        ensure!(
            reply.status == StatusCode::NOT_FOUND,
            "target artifact status failed: {}",
            reply.status
        );

        let reply = self
            .node_request(
                source.clone(),
                Method::GET,
                format!("/v1/node/artifacts/{}/ranges", imported.sha256),
                Bytes::new(),
                None,
            )
            .await?;
        accepted(&reply, "source sparse ranges")?;
        let ranges: Vec<[u64; 2]> = serde_json::from_slice(&reply.body)?;
        let mut next = 0;
        for [start, end] in ranges {
            ensure!(
                start >= next
                    && start % CHUNK as u64 == 0
                    && end > start
                    && end <= imported.size
                    && (end == imported.size || end % CHUNK as u64 == 0),
                "source returned invalid sparse ranges"
            );
            if start > next {
                self.skip_artifact(target, &imported.sha256, next, start)
                    .await?;
            }
            for offset in (start..end).step_by(CHUNK) {
                let path = format!("/v1/node/artifacts/{}/chunks/{offset}", imported.sha256);
                let chunk = self
                    .node_request(
                        source.clone(),
                        Method::GET,
                        path.clone(),
                        Bytes::new(),
                        None,
                    )
                    .await?;
                accepted(&chunk, "source chunk")?;
                let expected = (imported.size - offset).min(CHUNK as u64) as usize;
                ensure!(
                    chunk.body.len() == expected,
                    "source artifact chunk is incomplete"
                );
                let uploaded = self
                    .node_request(
                        target.clone(),
                        Method::POST,
                        path,
                        Bytes::from(chunk.body),
                        None,
                    )
                    .await?;
                accepted(&uploaded, "target chunk")?;
            }
            next = end;
        }
        if next < imported.size {
            self.skip_artifact(target, &imported.sha256, next, imported.size)
                .await?;
        }
        let path = format!("/v1/node/artifacts/{}/finalize", imported.sha256);
        let reply = self
            .node_request(
                target.clone(),
                Method::POST,
                path,
                Bytes::from(serde_json::to_vec(&Size {
                    size: imported.size,
                })?),
                None,
            )
            .await?;
        accepted(&reply, "target verification")?;
        let copied: Artifact = serde_json::from_slice(&reply.body)?;
        ensure!(
            copied.sha256 == imported.sha256 && copied.size == imported.size,
            "target artifact verification mismatch"
        );
        Ok(copied)
    }

    async fn skip_artifact(
        &self,
        target: &Endpoint,
        hash: &str,
        offset: u64,
        size: u64,
    ) -> Result<()> {
        let reply = self
            .node_request(
                target.clone(),
                Method::POST,
                format!("/v1/node/artifacts/{hash}/skip"),
                Bytes::from(serde_json::to_vec(&Skip { offset, size })?),
                None,
            )
            .await?;
        accepted(&reply, "target sparse range")
    }
}
