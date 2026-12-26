use super::*;
use crate::server::artifacts;
use axum::{
    body::Body,
    http::header,
    response::{IntoResponse, Response},
};
use std::io::Read;
use tokio_util::io::ReaderStream;

const MAX_BOOT: u64 = 512 << 20;

fn format(kind: &str, prefix: &[u8]) -> Http<&'static str> {
    let kernel = if prefix.get(0x202..0x206) == Some(b"HdrS") {
        Some("bzImage")
    } else if prefix.get(0x38..0x3c) == Some(b"ARM\x64") {
        Some("ARM64 Image")
    } else if prefix.get(4..8) == Some(b"zimg") {
        Some("ARM64 zboot")
    } else {
        None
    };
    let initrd = if prefix.starts_with(b"070701") || prefix.starts_with(b"070702") {
        Some("CPIO")
    } else if prefix.starts_with(b"\x1f\x8b") {
        Some("gzip")
    } else if prefix.starts_with(b"\xfd7zXZ\0") {
        Some("XZ")
    } else if prefix.starts_with(b"\x28\xb5\x2f\xfd") {
        Some("Zstandard")
    } else if prefix.starts_with(b"\x02\x21\x4c\x18") {
        Some("LZ4")
    } else {
        None
    };
    match kind {
        "disk" if kernel.is_some() || initrd.is_some() || prefix.starts_with(b"QFI\xfb") => {
            Err(bad("upload is not a RAW disk"))
        }
        "disk" => Ok("RAW"),
        "kernel" if kernel.is_none() && initrd.is_some() => Err(bad("expected a kernel image")),
        "kernel" => Ok(kernel.unwrap_or("Linux kernel")),
        "initrd" if kernel.is_some() => Err(bad("expected an initrd image")),
        "initrd" => Ok(initrd.unwrap_or("initrd")),
        _ => Err(bad("invalid RAW upload type")),
    }
}

pub(super) async fn store(
    State(app): State<App>,
    Path((name, kind)): Path<(String, String)>,
    headers: HeaderMap,
    body: Body,
) -> Http<Response> {
    app.auth(&headers)?;
    let size = headers
        .get("x-remu-upload-length")
        .or_else(|| headers.get(header::CONTENT_LENGTH))
        .and_then(|value| value.to_str().ok()?.parse::<u64>().ok())
        .filter(|&n| n > 0 && n <= disk::MAX_DISK)
        .ok_or_else(|| bad("invalid RAW upload size"))?;
    if kind == "disk" && size % 512 != 0 {
        return Err(bad("RAW disk size must be a multiple of 512 bytes"));
    }
    if kind != "disk" && (size > MAX_BOOT || !matches!(kind.as_str(), "kernel" | "initrd")) {
        return Err(bad("invalid boot file or size"));
    }
    let directory = root(&app)?;
    let operation = operation_lock(&directory, &name)?;
    let path = image_path(&directory, &name)?;
    let staged = tempfile::NamedTempFile::new_in(&directory).map_err(internal)?;
    let mut file = tokio::fs::File::from_std(staged.reopen().map_err(internal)?);
    qcow2::receive_sparse(body, Some(&mut file), None, size).await?;
    if file.metadata().await.map_err(internal)?.len() != size {
        return Err(bad("incomplete RAW upload"));
    }
    drop(file);
    tokio::task::spawn_blocking(move || {
        let _operation = operation;
        let mut prefix = vec![0; size.min(1024) as usize];
        staged
            .reopen()
            .map_err(internal)?
            .read_exact(&mut prefix)
            .map_err(internal)?;
        let format = format(&kind, &prefix)?;
        if kind == "disk" {
            staged.as_file().sync_all().map_err(internal)?;
            staged.persist_noclobber(&path).map_err(|err| {
                if err.error.kind() == std::io::ErrorKind::AlreadyExists {
                    conflict("RAW image already exists")
                } else {
                    internal(err)
                }
            })?;
            File::open(directory)
                .and_then(|dir| dir.sync_all())
                .map_err(internal)?;
            return Ok((StatusCode::CREATED, Json(describe(&path, name)?)).into_response());
        }
        let root = artifacts::root(&app).map_err(internal)?;
        let artifact =
            artifacts::import_open_file(&root, staged.reopen().map_err(internal)?, Some(size))
                .map_err(internal)?;
        Ok((
            StatusCode::CREATED,
            Json(serde_json::json!({
                "name": name, "kind": kind, "format": format, "path": artifact.path,
                "size_bytes": size, "supported_architectures": [crate::api::Architecture::native()]
            })),
        )
            .into_response())
    })
    .await
    .map_err(internal)?
}

pub(super) async fn download(
    State(app): State<App>,
    Path(hash): Path<String>,
    headers: HeaderMap,
) -> Http<Response> {
    app.auth(&headers)?;
    let path = artifacts::stored_artifact(&app, &hash)?;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(internal)?;
    let size = file.metadata().map_err(internal)?.len();
    let body = Body::from_stream(ReaderStream::new(tokio::fs::File::from_std(file)));
    Response::builder()
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::CONTENT_LENGTH, size)
        .header(header::CONTENT_DISPOSITION, "attachment")
        .header(header::CACHE_CONTROL, "no-store")
        .body(body)
        .map_err(internal)
}
