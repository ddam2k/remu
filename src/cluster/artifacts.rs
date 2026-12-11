use super::*;
use crate::{
    api::Boot,
    server::artifacts::{Artifact, CHUNK, Size, SnapshotTemplate},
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
        source: &Endpoint,
        target: &Endpoint,
        snapshot_id: Option<&str>,
        boot: Option<Boot>,
    ) -> Result<Boot> {
        let mut boot = if let Some(snapshot_id) = snapshot_id {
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
            let template: SnapshotTemplate = serde_json::from_slice(&reply.body)?;
            let disk = self
                .transfer_artifact(source, target, template.disk)
                .await?;
            let mut boot = template.boot;
            boot.disk = disk.path;
            boot
        } else {
            boot.context("service group needs a snapshot or boot template")?
        };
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
        if snapshot_id.is_none() && !boot.disk.is_empty() {
            boot.disk = self.copy_artifact(source, target, &boot.disk).await?.path;
        }
        boot.create_disk_gib = 0;
        boot.no_network = false;
        Ok(boot)
    }

    async fn transfer_artifact(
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

        for offset in (0..imported.size).step_by(CHUNK) {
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
}
