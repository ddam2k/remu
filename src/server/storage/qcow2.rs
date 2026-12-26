use super::{
    App, Http, bad, conflict, describe, disk, image_path, internal, locked, operation_lock, root,
};
use crate::server::ApiError;
use axum::{
    Json,
    body::Body,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use futures_util::StreamExt;
use sha2::{Digest, Sha256};
use std::io;
use tokio::{
    fs::File,
    io::{AsyncSeekExt, AsyncWriteExt, SeekFrom},
};
use tokio_util::io::ReaderStream;

mod format;

// Allow for container metadata in addition to the guest's virtual disk.
const MAX_UPLOAD: u64 = disk::MAX_DISK + (1 << 30);
const UPLOAD_BATCH: usize = 1 << 20;

fn import_error(error: anyhow::Error) -> ApiError {
    match error.downcast_ref::<io::Error>().map(io::Error::kind) {
        Some(kind)
            if !matches!(
                kind,
                io::ErrorKind::UnexpectedEof
                    | io::ErrorKind::InvalidData
                    | io::ErrorKind::InvalidInput
            ) =>
        {
            internal(error)
        }
        _ => bad(format!("{error:#}")),
    }
}

pub(super) async fn import(
    State(app): State<App>,
    headers: HeaderMap,
    Path(name): Path<String>,
    body: Body,
) -> Http<Response> {
    app.auth(&headers)?;
    let directory = root(&app)?;
    let operation = operation_lock(&directory, &name)?;
    let expected = headers
        .get("x-remu-content-sha256")
        .map(|value| {
            value
                .to_str()
                .ok()
                .filter(|v| v.len() == 64 && v.bytes().all(|byte| byte.is_ascii_hexdigit()))
                .map(str::to_ascii_lowercase)
                .ok_or_else(|| bad("invalid upload digest"))
        })
        .transpose()?;
    let path = image_path(&directory, &name)?;
    match std::fs::symlink_metadata(&path) {
        Ok(_) => {
            // Finish receiving the body so the upload proxies can relay the conflict.
            receive(body, None, expected.as_deref()).await?;
            return Err(conflict("RAW image already exists"));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(internal(error)),
    }

    let staged = tempfile::NamedTempFile::new_in(&directory).map_err(internal)?;
    let mut upload = File::from_std(staged.reopen().map_err(internal)?);
    receive(body, Some(&mut upload), expected.as_deref()).await?;
    drop(upload);

    let (raw, _operation) = tokio::task::spawn_blocking(move || -> Http<_> {
        let raw = tempfile::NamedTempFile::new_in(directory).map_err(internal)?;
        format::import(staged.as_file(), raw.as_file()).map_err(import_error)?;
        drop(staged);
        raw.as_file().sync_all().map_err(internal)?;
        Ok((raw, operation))
    })
    .await
    .map_err(internal)??;
    raw.persist_noclobber(&path).map_err(|error| {
        if error.error.kind() == io::ErrorKind::AlreadyExists {
            conflict("RAW image already exists")
        } else {
            internal(error)
        }
    })?;
    Ok((StatusCode::CREATED, Json(describe(&path, name)?)).into_response())
}

async fn receive(
    body: Body,
    destination: Option<&mut File>,
    expected: Option<&str>,
) -> Http<()> {
    receive_sparse(body, destination, expected, MAX_UPLOAD).await
}

pub(super) async fn receive_sparse(
    body: Body,
    mut destination: Option<&mut File>,
    expected: Option<&str>,
    limit: u64,
) -> Http<()> {
    let mut stream = body.into_data_stream();
    let mut received = 0;
    let mut offset = 0;
    let mut position = 0;
    let mut batch = Vec::new();
    let mut digest = expected.map(|_| Sha256::new());
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(bad)?;
        if let Some(digest) = digest.as_mut() {
            digest.update(&chunk);
        }
        received += chunk.len() as u64;
        if received > limit {
            return Err(ApiError(
                StatusCode::PAYLOAD_TOO_LARGE,
                "upload exceeds allowed length".into(),
            ));
        }
        if let Some(file) = &mut destination {
            // Accumulate whole blocks regardless of HTTP chunk boundaries.
            let mut bytes = chunk.as_ref();
            while !bytes.is_empty() {
                let count = (UPLOAD_BATCH - batch.len()).min(bytes.len());
                batch.extend_from_slice(&bytes[..count]);
                bytes = &bytes[count..];
                if batch.len() == UPLOAD_BATCH {
                    write_upload_batch(file, &batch, offset, &mut position).await?;
                    offset += UPLOAD_BATCH as u64;
                    batch.clear();
                }
            }
        }
    }
    if let (Some(expected), Some(digest)) = (expected, digest) {
        let actual: String = digest
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        if actual != expected {
            return Err(bad("QCOW2 upload digest mismatch"));
        }
    }
    if let Some(file) = destination {
        write_upload_batch(file, &batch, offset, &mut position).await?;
        file.flush().await.map_err(internal)?;
        file.set_len(received).await.map_err(internal)?;
    }
    Ok(())
}

async fn write_upload_batch(
    file: &mut File,
    data: &[u8],
    offset: u64,
    position: &mut u64,
) -> Http<()> {
    for range in disk::nonzero_ranges(data) {
        let start = offset + range.start as u64;
        if *position != start {
            file.seek(SeekFrom::Start(start)).await.map_err(internal)?;
        }
        *position = start + range.len() as u64;
        file.write_all(&data[range]).await.map_err(internal)?;
    }
    Ok(())
}

pub(super) async fn export(
    State(app): State<App>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Http<Response> {
    app.auth(&headers)?;
    let directory = root(&app)?;
    let path = image_path(&directory, &name)?;
    let image = describe(&path, name.clone())?;
    let file = tokio::task::spawn_blocking(move || -> Http<_> {
        let output = tempfile::tempfile_in(&directory).map_err(internal)?;
        if image.overlay_base.is_empty() {
            let lock = locked(&path)?;
            format::export(&lock, &output).map_err(internal)?;
        } else {
            let disk = disk::overlay::open(&directory, &path, "", None, "")
                .map_err(|error| conflict(&format!("{error:#}")))?;
            let raw = tempfile::tempfile_in(&directory).map_err(internal)?;
            disk.full_image(&raw).map_err(internal)?;
            format::export(&raw, &output).map_err(internal)?;
        }
        Ok(output)
    })
    .await
    .map_err(internal)??;
    let size = file.metadata().map_err(internal)?.len();
    Ok((
        [
            (header::CONTENT_TYPE, "application/octet-stream".to_owned()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{name}.qcow2\""),
            ),
            (header::CONTENT_LENGTH, size.to_string()),
            (header::CACHE_CONTROL, "no-store".to_owned()),
        ],
        Body::from_stream(ReaderStream::new(File::from_std(file))),
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Bytes;
    use std::os::unix::fs::MetadataExt;

    #[tokio::test]
    async fn staged_upload_preserves_bytes_and_trailing_holes_across_chunks() {
        let mut data = vec![0; 3 * UPLOAD_BATCH + 513];
        data[3] = 1;
        data[UPLOAD_BATCH - 1..=UPLOAD_BATCH].copy_from_slice(&[2, 3]);
        data[2 * UPLOAD_BATCH + 912] = 4;
        let chunks: Vec<_> = data
            .chunks(32_771)
            .map(|chunk| Ok::<_, io::Error>(Bytes::copy_from_slice(chunk)))
            .collect();
        let staged = tempfile::NamedTempFile::new().unwrap();
        let mut upload = File::from_std(staged.reopen().unwrap());
        receive(
            Body::from_stream(futures_util::stream::iter(chunks)),
            Some(&mut upload),
            None,
        )
        .await
        .map_err(|error| error.1)
        .unwrap();
        drop(upload);
        assert_eq!(std::fs::read(staged.path()).unwrap(), data);
        let metadata = staged.as_file().metadata().unwrap();
        assert_eq!(metadata.len(), data.len() as u64);
        assert!(metadata.blocks() * 512 < (64 << 10));
    }
}
