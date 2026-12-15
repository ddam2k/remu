use super::{App, Http, bad, conflict, describe, disk, image_path, internal, locked, root};
use crate::server::ApiError;
use axum::{
    Json,
    body::Body,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use futures_util::StreamExt;
use std::io;
use tokio::{fs::File, io::AsyncWriteExt};
use tokio_util::io::ReaderStream;

mod format;

// Allow for container metadata in addition to the guest's virtual disk.
const MAX_UPLOAD: u64 = disk::MAX_DISK + (1 << 30);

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
    let path = image_path(&directory, &name)?;
    match std::fs::symlink_metadata(&path) {
        Ok(_) => {
            // Finish receiving the body so the upload proxies can relay the conflict.
            receive(body, None).await?;
            return Err(conflict("RAW image already exists"));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(internal(error)),
    }

    let staged = tempfile::NamedTempFile::new_in(&directory).map_err(internal)?;
    let mut upload = File::from_std(staged.reopen().map_err(internal)?);
    receive(body, Some(&mut upload)).await?;
    upload.flush().await.map_err(internal)?;
    drop(upload);

    let raw = tokio::task::spawn_blocking(move || -> Http<_> {
        let raw = tempfile::NamedTempFile::new_in(directory).map_err(internal)?;
        format::import(staged.as_file(), raw.as_file()).map_err(import_error)?;
        raw.as_file().sync_all().map_err(internal)?;
        Ok(raw)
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

async fn receive(body: Body, mut destination: Option<&mut File>) -> Http<()> {
    let mut stream = body.into_data_stream();
    let mut received = 0;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(bad)?;
        received += chunk.len() as u64;
        if received > MAX_UPLOAD {
            return Err(ApiError(
                StatusCode::PAYLOAD_TOO_LARGE,
                "QCOW2 upload exceeds 129 GiB".into(),
            ));
        }
        if let Some(file) = &mut destination {
            file.write_all(&chunk).await.map_err(internal)?;
        }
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
