use super::Image;
use crate::{
    api::{CreateDockerRaw, DockerArchitecture, DockerImageReference, ImageVersion, ResolvedImage},
    disk::MAX_DISK,
};
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::TryStreamExt;
use oci_client::{
    Client, Reference,
    client::{ClientConfig, ClientProtocol},
    manifest::{
        IMAGE_CONFIG_MEDIA_TYPE, IMAGE_DOCKER_CONFIG_MEDIA_TYPE,
        IMAGE_DOCKER_LAYER_GZIP_MEDIA_TYPE, IMAGE_DOCKER_LAYER_TAR_MEDIA_TYPE,
        IMAGE_LAYER_GZIP_MEDIA_TYPE, IMAGE_LAYER_MEDIA_TYPE, OciDescriptor, OciImageManifest,
        OciManifest,
    },
    secrets::RegistryAuth,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::File,
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::io::AsyncWriteExt;

const MAX_METADATA: u64 = 4 << 20;
const MAX_BLOBS: u64 = MAX_DISK + (128 << 20);
pub(super) const OCI_ZSTD: &str = "application/vnd.oci.image.layer.v1.tar+zstd";

pub(super) struct Layer {
    pub path: PathBuf,
    pub media_type: &'static str,
}

async fn read_image(
    work: &Path,
    image: &str,
    architecture: DockerArchitecture,
) -> Result<(Client, Reference, ResolvedImage, OciImageManifest, Image)> {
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
    let auth = registry_auth(&reference)?;
    let (manifest, manifest_digest, index_digest) =
        pull_image_manifest(&client, &reference, &auth, architecture).await?;
    let resolved = ResolvedImage {
        requested: image.to_owned(),
        repository: format!("{}/{}", reference.registry(), reference.repository()),
        architecture,
        reference: reference.clone_with_digest(manifest_digest.clone()).whole(),
        manifest_digest,
        index_digest,
    };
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

    fetch_blob(&client, &reference, work, &manifest.config, MAX_METADATA).await?;
    let config_path = work.join(sha256_name(&manifest.config.digest)?);
    let image: Image =
        serde_json::from_reader(File::open(config_path)?).context("parse OCI image config")?;
    ensure!(
        image.os == "linux" && image.architecture == architecture.platform(),
        "Docker image must target linux/{}",
        architecture.platform()
    );
    Ok((client, reference, resolved, manifest, image))
}

pub(crate) async fn inspect(
    request: &DockerImageReference,
) -> Result<crate::api::DockerImageSettings> {
    let work = tempfile::tempdir()?;
    let (_, _, resolved_image, _, image) =
        read_image(work.path(), &request.image, request.architecture).await?;
    let (config, autostart) = image.config.encode(BTreeMap::new())?;
    let (env, _) = super::read_config(&config)?;
    Ok(crate::api::DockerImageSettings { env, autostart, resolved_image })
}

pub(super) async fn pull(
    work: &Path,
    request: CreateDockerRaw,
) -> Result<(Vec<u8>, crate::api::Autostart, Vec<Layer>, ImageVersion)> {
    let (client, reference, resolved, manifest, image) =
        read_image(work, &request.image, request.architecture).await?;
    let version = if let Some(version) = request.version {
        let expected = &version.resolved_image;
        ensure!(
            request.image == expected.reference
                && expected.reference == resolved.reference
                && expected.manifest_digest == resolved.manifest_digest
                && expected.architecture == resolved.architecture
                && expected.repository == resolved.repository,
            "OCI image differs from the pinned version"
        );
        version
    } else {
        ImageVersion {
            image_version_id: format!("img-{}", crate::api::random_id()?),
            resolved_image: resolved,
        }
    };
    let (config, startup) = image.config.encode(request.env)?;

    let mut cached_layers = BTreeMap::new();
    let mut remaining = MAX_BLOBS - manifest.config.size as u64;
    let mut layers = Vec::with_capacity(manifest.layers.len());
    for layer in manifest.layers {
        let digest = layer.digest.clone();
        let media_type = layer_media_type(&layer.media_type)?;
        if let Some(previous) = cached_layers.get(&digest) {
            ensure!(
                *previous == (media_type, layer.size),
                "inconsistent OCI layer descriptors"
            );
        } else {
            remaining -= fetch_blob(&client, &reference, work, &layer, remaining).await?;
            cached_layers.insert(digest.clone(), (media_type, layer.size));
        }
        layers.push(Layer {
            path: work.join(sha256_name(&digest)?),
            media_type,
        });
    }
    Ok((config, startup, layers, version))
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Credentials {
    auth: String,
    username: String,
    password: String,
    identitytoken: String,
}

fn registry_auth(reference: &Reference) -> Result<RegistryAuth> {
    let directory = std::env::var_os("DOCKER_CONFIG")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".docker")));
    let Some(directory) = directory else {
        return Ok(RegistryAuth::Anonymous);
    };
    let config = match File::open(directory.join("config.json")) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(RegistryAuth::Anonymous);
        }
        Err(err) => return Err(err).context("read registry credentials"),
    };
    let config: serde_json::Value = serde_json::from_reader(config)?;
    let registry = reference.registry();
    let keys = if registry == "docker.io" {
        vec![
            "https://index.docker.io/v1/".to_owned(),
            registry.to_owned(),
            "registry-1.docker.io".into(),
        ]
    } else {
        vec![
            registry.to_owned(),
            format!("https://{registry}"),
            format!("https://{registry}/v1/"),
        ]
    };
    for key in keys {
        let Some(entry) = config["auths"].get(&key) else {
            continue;
        };
        let credentials: Credentials = serde_json::from_value(entry.clone())?;
        if !credentials.identitytoken.is_empty() {
            return Ok(RegistryAuth::Bearer(credentials.identitytoken));
        }
        if !credentials.auth.is_empty() {
            let value = String::from_utf8(STANDARD.decode(credentials.auth)?)?;
            let (user, password) = value
                .split_once(':')
                .context("invalid registry credentials")?;
            return Ok(RegistryAuth::Basic(user.into(), password.into()));
        }
        if !credentials.username.is_empty() {
            return Ok(RegistryAuth::Basic(
                credentials.username,
                credentials.password,
            ));
        }
    }
    Ok(RegistryAuth::Anonymous)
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
) -> Result<(OciImageManifest, String, Option<String>)> {
    let mut next = reference.clone();
    let mut index_digest = None;
    for _ in 0..4 {
        // oci-client verifies the response bytes against the registry header
        // and the requested digest before decoding the manifest.
        let (manifest, digest) = client
            .pull_manifest(&next, auth)
            .await
            .context("read OCI registry manifest")?;
        sha256_name(&digest)?;
        ensure!(next.digest().is_none_or(|expected| expected == digest),
            "OCI manifest digest mismatch");
        match manifest {
            OciManifest::Image(image) => return Ok((image, digest, index_digest)),
            OciManifest::ImageIndex(index) => {
                index_digest.get_or_insert(digest);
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
                        format!(
                            "OCI image index has no linux/{} image",
                            architecture.platform()
                        )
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
    let mut hash = Sha256::new();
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
        hash.update(&bytes);
        file.write_all(&bytes).await?;
    }
    ensure!(
        copied == length,
        "OCI blob is smaller than its manifest descriptor"
    );
    file.flush().await?;
    let digest: String = hash
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    ensure!(
        digest == sha256_name(&blob.digest)?,
        "OCI blob digest mismatch"
    );
    Ok(length)
}
