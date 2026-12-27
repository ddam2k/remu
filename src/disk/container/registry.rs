use super::Image;
use crate::{
    api::{CreateDockerRaw, DockerArchitecture, DockerImageReference},
    disk::MAX_DISK,
};
use anyhow::{Context, Result, ensure};
use docker_credential::DockerCredential;
use futures_util::TryStreamExt;
use oci_client::{
    Client, Reference,
    client::{ClientConfig, ClientProtocol},
    manifest::{
        IMAGE_CONFIG_MEDIA_TYPE, IMAGE_DOCKER_CONFIG_MEDIA_TYPE,
        IMAGE_DOCKER_LAYER_GZIP_MEDIA_TYPE, IMAGE_DOCKER_LAYER_TAR_MEDIA_TYPE,
        IMAGE_LAYER_GZIP_MEDIA_TYPE, IMAGE_LAYER_MEDIA_TYPE, OCI_IMAGE_INDEX_MEDIA_TYPE,
        OCI_IMAGE_MEDIA_TYPE, OciDescriptor, OciImageManifest, OciManifest,
    },
    secrets::RegistryAuth,
};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    net::{IpAddr, SocketAddr},
    path::Path,
    time::Duration,
};
use tokio::io::AsyncWriteExt;

const MAX_METADATA: u64 = 4 << 20;
const MAX_BLOBS: u64 = MAX_DISK + (128 << 20);
const OCI_ZSTD: &str = "application/vnd.oci.image.layer.v1.tar+zstd";

async fn read_image(
    work: &Path,
    image: &str,
    architecture: DockerArchitecture,
) -> Result<(Client, Reference, RegistryAuth, OciImageManifest, Image)> {
    let reference: Reference = image.parse().context("parse Docker image reference")?;
    let registry = reference.resolve_registry();
    let protocol = if loopback_registry(registry) {
        ClientProtocol::HttpsExcept(vec![registry.into()])
    } else {
        ClientProtocol::Https
    };
    let client = Client::try_from(ClientConfig {
        protocol,
        connect_timeout: Some(Duration::from_secs(10)),
        read_timeout: Some(Duration::from_secs(45)),
        ..Default::default()
    })?;
    let auth = registry_auth(&reference);
    let manifest = pull_image_manifest(&client, &reference, &auth, architecture).await?;
    ensure!(
        manifest.artifact_type.is_none() && manifest.layers.len() <= 1024,
        "invalid OCI image manifest"
    );
    ensure!(
        matches!(
            manifest.config.media_type.as_str(),
            IMAGE_CONFIG_MEDIA_TYPE | IMAGE_DOCKER_CONFIG_MEDIA_TYPE
        ),
        "unsupported OCI image config media type"
    );

    let layout = work.join("oci");
    let blobs = layout.join("blobs/sha256");
    fs::create_dir_all(&blobs)?;
    fetch_blob(&client, &reference, &blobs, &manifest.config, MAX_METADATA).await?;
    let config_path = blobs.join(sha256_name(&manifest.config.digest)?);
    let image: Image =
        serde_json::from_reader(File::open(config_path)?).context("parse OCI image config")?;
    ensure!(
        image.os == "linux" && image.architecture == architecture.platform(),
        "Docker image must target linux/{}",
        architecture.platform()
    );
    Ok((client, reference, auth, manifest, image))
}

pub(crate) async fn inspect(
    request: &DockerImageReference,
) -> Result<crate::api::DockerImageSettings> {
    let work = tempfile::tempdir()?;
    let (_, _, _, _, image) = read_image(work.path(), &request.image, request.architecture).await?;
    let (config, autostart) = image.config.encode(BTreeMap::new())?;
    let (env, _) = super::read_config(&config)?;
    Ok(crate::api::DockerImageSettings { env, autostart })
}

pub(super) async fn pull(
    work: &Path,
    request: CreateDockerRaw,
) -> Result<(Vec<u8>, crate::api::Autostart, u64)> {
    let (client, reference, _auth, manifest, image) =
        read_image(work, &request.image, request.architecture).await?;
    let layout = work.join("oci");
    let blobs = layout.join("blobs/sha256");
    let (config, startup) = image.config.encode(request.env)?;

    let mut config_blob = manifest.config;
    config_blob.media_type = IMAGE_CONFIG_MEDIA_TYPE.to_owned();
    config_blob.urls = None;
    let mut cached_layers: BTreeMap<String, OciDescriptor> = BTreeMap::new();
    let mut remaining = MAX_BLOBS - config_blob.size as u64;
    let mut layers = Vec::with_capacity(manifest.layers.len());
    for layer in manifest.layers {
        let digest = layer.digest.clone();
        let media_type = layer_media_type(&layer.media_type)?;
        if let Some(local) = cached_layers.get(&digest) {
            ensure!(
                local.media_type == media_type && local.size == layer.size,
                "inconsistent OCI layer descriptors"
            );
            layers.push(local.clone());
            continue;
        }
        let size = fetch_blob(&client, &reference, &blobs, &layer, remaining).await?;
        let mut local = layer;
        local.media_type = media_type.to_owned();
        local.urls = None;
        remaining -= size;
        cached_layers.insert(digest, local.clone());
        layers.push(local);
    }
    let manifest = serde_json::to_vec(&json!({
        "schemaVersion": 2,
        "mediaType": OCI_IMAGE_MEDIA_TYPE,
        "config": config_blob,
        "layers": layers,
    }))?;
    let digest = hex_digest(&Sha256::digest(&manifest));
    fs::write(blobs.join(&digest), &manifest)?;
    fs::write(
        layout.join("oci-layout"),
        b"{\"imageLayoutVersion\":\"1.0.0\"}",
    )?;
    fs::write(
        layout.join("index.json"),
        serde_json::to_vec(&json!({
            "schemaVersion": 2,
            "mediaType": OCI_IMAGE_INDEX_MEDIA_TYPE,
            "manifests": [{
                "mediaType": OCI_IMAGE_MEDIA_TYPE,
                "digest": format!("sha256:{digest}"),
                "size": manifest.len(),
                "annotations": {"org.opencontainers.image.ref.name": "image"},
            }],
        }))?,
    )?;
    Ok((
        config,
        startup,
        MAX_BLOBS - remaining + manifest.len() as u64,
    ))
}

fn registry_auth(reference: &Reference) -> RegistryAuth {
    let registry = if reference.registry() == "docker.io" {
        "https://index.docker.io/v1/"
    } else {
        reference.registry()
    };
    match docker_credential::get_credential(registry) {
        Ok(DockerCredential::UsernamePassword(user, password)) => {
            RegistryAuth::Basic(user, password)
        }
        Ok(DockerCredential::IdentityToken(token)) => RegistryAuth::Bearer(token),
        Err(_) => RegistryAuth::Anonymous,
    }
}

fn loopback_registry(registry: &str) -> bool {
    registry == "localhost"
        || registry
            .strip_prefix("localhost:")
            .is_some_and(|port| port.parse::<u16>().is_ok())
        || registry.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
        || registry
            .parse::<SocketAddr>()
            .is_ok_and(|addr| addr.ip().is_loopback())
}

async fn pull_image_manifest(
    client: &Client,
    reference: &Reference,
    auth: &RegistryAuth,
    architecture: DockerArchitecture,
) -> Result<OciImageManifest> {
    let mut next = reference.clone();
    for _ in 0..4 {
        match client
            .pull_manifest(&next, auth)
            .await
            .context("read OCI registry manifest")?
            .0
        {
            OciManifest::Image(image) => return Ok(image),
            OciManifest::ImageIndex(index) => {
                let entry = index
                    .manifests
                    .into_iter()
                    .find(|entry| {
                        entry.platform.as_ref().is_some_and(|platform| {
                            platform.os == "linux".into()
                                && platform.architecture == architecture.platform().into()
                        })
                    })
                    .with_context(|| {
                        format!("OCI image index has no linux/{} image", architecture.platform())
                    })?;
                sha256_name(&entry.digest)?;
                next = reference.clone_with_digest(entry.digest);
            }
        }
    }
    anyhow::bail!("too many nested OCI image indexes")
}

fn sha256_name(digest: &str) -> Result<&str> {
    let name = digest
        .strip_prefix("sha256:")
        .context("OCI image requires SHA-256 digests")?;
    ensure!(
        name.len() == 64
            && name
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
        "invalid SHA-256 digest in OCI image"
    );
    Ok(name)
}

fn hex_digest(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn layer_media_type(media_type: &str) -> Result<&'static str> {
    match media_type {
        IMAGE_LAYER_MEDIA_TYPE
        | IMAGE_DOCKER_LAYER_TAR_MEDIA_TYPE
        | "application/vnd.oci.image.layer.nondistributable.v1.tar" => Ok(IMAGE_LAYER_MEDIA_TYPE),
        IMAGE_LAYER_GZIP_MEDIA_TYPE
        | IMAGE_DOCKER_LAYER_GZIP_MEDIA_TYPE
        | "application/vnd.docker.image.rootfs.foreign.diff.tar.gzip"
        | "application/vnd.oci.image.layer.nondistributable.v1.tar+gzip" => {
            Ok(IMAGE_LAYER_GZIP_MEDIA_TYPE)
        }
        OCI_ZSTD | "application/vnd.oci.image.layer.nondistributable.v1.tar+zstd" => Ok(OCI_ZSTD),
        _ => anyhow::bail!("unsupported OCI image layer media type {media_type}"),
    }
}

async fn fetch_blob(
    client: &Client,
    reference: &Reference,
    blobs: &Path,
    blob: &OciDescriptor,
    limit: u64,
) -> Result<u64> {
    let length = u64::try_from(blob.size).context("invalid OCI blob size")?;
    ensure!(length <= limit, "OCI image exceeds download size limit");
    let local = blobs.join(sha256_name(&blob.digest)?);
    // Passing only the digest keeps blob lookups scoped to the selected repository.
    let mut incoming = client
        .pull_blob_stream(reference, blob.digest.as_str())
        .await
        .with_context(|| format!("download OCI blob {}", blob.digest))?;
    ensure!(
        incoming.content_length.is_none_or(|size| size == length),
        "OCI blob Content-Length differs from manifest"
    );
    let mut file = tokio::fs::File::create(local).await?;
    let mut copied = 0;
    while let Some(bytes) = incoming
        .try_next()
        .await
        .with_context(|| format!("verify OCI blob {}", blob.digest))?
    {
        copied += bytes.len() as u64;
        ensure!(
            copied <= length,
            "OCI blob is larger than its manifest descriptor"
        );
        file.write_all(&bytes).await?;
    }
    ensure!(
        copied == length,
        "OCI blob is smaller than its manifest descriptor"
    );
    file.flush().await?;
    Ok(length)
}
