//! Shared by the RAW storage node and the controller's RBD handler.
mod initrd;

use crate::disk::{Disk, MAX_DISK, files};
use anyhow::{Context, Result, ensure};
use axum::{
    Json,
    body::Body,
    extract::Query,
    http::{HeaderMap, Method, StatusCode, Uri, header},
    response::{IntoResponse, Response},
};
use futures_util::{TryStreamExt, stream};
use serde::Deserialize;
use std::io::{self, Read};
use tokio_util::io::{StreamReader, SyncIoBridge};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Params {
    volume: u32,
    #[serde(default)]
    path: String,
    version: Option<String>,
    initrd: Option<String>,
}

enum Action {
    Volumes,
    List,
    Download(Option<String>),
    Initrd(String, initrd::Request),
    EditInitrd(u64, Edit),
    Upload(u64, Option<Edit>),
    Delete(String),
}

struct Edit {
    version: String,
    tag: String,
}

pub(crate) struct Operation {
    volume: u32,
    path: String,
    action: Action,
}

impl Operation {
    pub fn parse(method: &Method, uri: &Uri, headers: &HeaderMap) -> Result<Self> {
        let resource = uri.path().rsplit('/').next().unwrap_or_default();
        if resource == "volumes" && method == Method::GET && uri.query().is_none() {
            return Ok(Self {
                volume: 0,
                path: String::new(),
                action: Action::Volumes,
            });
        }
        let Query(Params {
            volume,
            path,
            version,
            initrd,
        }) = Query::try_from_uri(uri).map_err(|_| anyhow::anyhow!("invalid volume file query"))?;
        ensure!(
            files::valid_path(&path) && (resource == "files" || !path.is_empty()),
            "invalid volume path"
        );
        ensure!(
            version
                .as_ref()
                .is_none_or(|v| resource == "file" && !v.is_empty() && v.len() <= 80),
            "invalid file version"
        );
        let tag = headers.get(header::IF_MATCH);
        ensure!(
            tag.is_none() || (method == Method::PUT && version.is_some()),
            "unexpected If-Match"
        );
        ensure!(
            initrd.is_none() || (resource == "file" && method != Method::DELETE),
            "invalid initrd operation"
        );
        let action = match (resource, method) {
            ("files", &Method::GET) => Action::List,
            ("file", &Method::GET) if initrd.is_some() => {
                let version = version.context("file version required")?;
                let request = match initrd.as_deref() {
                    Some("list") => initrd::Request::List,
                    Some(id) => initrd::Request::Read(id.parse()?),
                    None => unreachable!(),
                };
                Action::Initrd(version, request)
            }
            ("file", &Method::GET) => Action::Download(version),
            ("file", &Method::PUT) => {
                let len = headers
                    .get("x-remu-upload-length")
                    .or_else(|| headers.get(header::CONTENT_LENGTH))
                    .and_then(|v| v.to_str().ok()?.parse::<u64>().ok())
                    .filter(|n| *n <= MAX_DISK)
                    .context("valid file content length required")?;
                let edit = if let Some(version) = version {
                    ensure!(len <= files::MAX_EDIT, "file is too large to edit");
                    let tag = tag
                        .and_then(|v| v.to_str().ok())
                        .filter(|v| {
                            v.len() == 66
                                && v.starts_with('"')
                                && v.ends_with('"')
                                && v.as_bytes()[1..65].iter().all(u8::is_ascii_hexdigit)
                        })
                        .context("original file ETag required")?;
                    Some(Edit {
                        version,
                        tag: tag.to_owned(),
                    })
                } else {
                    None
                };
                if let Some(mode) = initrd {
                    ensure!(
                        mode == "edit" && (1..=initrd::MAX_PATCH).contains(&len),
                        "invalid initrd changes"
                    );
                    Action::EditInitrd(len, edit.context("file version required")?)
                } else {
                    Action::Upload(len, edit)
                }
            }
            ("file", &Method::DELETE) => Action::Delete(version.context("file version required")?),
            _ => anyhow::bail!("unsupported volume operation"),
        };
        Ok(Self {
            volume,
            path,
            action,
        })
    }

    pub fn writable(&self) -> bool {
        matches!(
            self.action,
            Action::Upload(..) | Action::Delete(_) | Action::EditInitrd(..)
        )
    }

    pub async fn serve(self, disk: Disk, guard: impl Send + 'static, body: Body) -> Response {
        let result = tokio::task::spawn_blocking(move || self.run(disk, guard, body)).await;
        let mut response = match result {
            Ok(Ok(response)) => response,
            Ok(Err(error)) => (
                StatusCode::CONFLICT,
                Json(serde_json::json!({"error": error.to_string()})),
            )
                .into_response(),
            Err(_) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": "volume operation failed"})),
            )
                .into_response(),
        };
        response.headers_mut().insert(
            header::CACHE_CONTROL,
            header::HeaderValue::from_static("no-store"),
        );
        response
    }

    fn run(self, disk: Disk, guard: impl Send + 'static, body: Body) -> Result<Response> {
        let device = files::Device::new(disk);
        if matches!(self.action, Action::Volumes) {
            return Ok(Json(device.volumes()?).into_response());
        }
        let fs = device.open(self.volume, self.writable())?;
        let fs = fs.as_ref();
        let response = match self.action {
            Action::Volumes => unreachable!(),
            Action::List => Ok(Json(files::list(fs, &self.path)?).into_response()),
            Action::Initrd(version, request) => {
                let (reply, tag) = read_initrd(fs, &self.path, &version, request, None)?;
                let mut response = match reply {
                    initrd::Reply::List(listing) => Json(listing).into_response(),
                    initrd::Reply::Data(data) => {
                        ([(header::CONTENT_TYPE, "application/octet-stream")], data).into_response()
                    }
                };
                response.headers_mut().insert(header::ETAG, tag.parse()?);
                Ok(response)
            }
            Action::EditInitrd(len, edit) => {
                let reader = SyncIoBridge::new(StreamReader::new(
                    body.into_data_stream().map_err(io::Error::other),
                ));
                ExactUpload::new(reader, len).and_then(|mut data| {
                    let changes = initrd::Request::changes(&mut data, len)?;
                    let (reply, _) =
                        read_initrd(fs, &self.path, &edit.version, changes, Some(&edit.tag))?;
                    let initrd::Reply::Data(image) = reply else {
                        unreachable!()
                    };
                    files::overwrite(
                        fs,
                        &self.path,
                        &edit.version,
                        &edit.tag,
                        &mut image.as_slice(),
                        image.len() as u64,
                    )?;
                    Ok(StatusCode::NO_CONTENT.into_response())
                })
            }
            Action::Download(version) => {
                let (file, tag) = files::download(fs, &self.path, version.as_deref())?;
                let len = file.len();
                let name = self.path.rsplit('/').next().unwrap();
                let escaped: String = name.bytes().map(|b| format!("%{b:02X}")).collect();
                let data =
                    stream::try_unfold((file, guard, 0), move |(file, guard, offset)| async move {
                        if offset == len {
                            return Ok::<_, io::Error>(None);
                        }
                        tokio::task::spawn_blocking(move || {
                            let mut chunk = vec![0; (len - offset).min(256 << 10) as usize];
                            file.read_bulk(offset, &mut chunk)
                                .map_err(io::Error::other)?;
                            let next = offset + chunk.len() as u64;
                            Ok(Some((chunk, (file, guard, next))))
                        })
                        .await?
                    });
                let mut response = Response::builder();
                if let Some(tag) = tag {
                    response = response.header(header::ETAG, tag);
                }
                Ok(response
                    .header(header::CONTENT_TYPE, "application/octet-stream")
                    .header(header::CONTENT_LENGTH, len)
                    .header(
                        header::CONTENT_DISPOSITION,
                        format!("attachment; filename*=UTF-8''{escaped}"),
                    )
                    .body(Body::from_stream(data))?)
            }
            Action::Upload(len, edit) => {
                let reader = SyncIoBridge::new(StreamReader::new(
                    body.into_data_stream().map_err(io::Error::other),
                ));
                ExactUpload::new(reader, len).and_then(|mut data| {
                    if let Some(edit) = edit {
                        files::overwrite(fs, &self.path, &edit.version, &edit.tag, &mut data, len)?;
                        Ok(StatusCode::NO_CONTENT.into_response())
                    } else {
                        files::upload(fs, &self.path, &mut data, len)?;
                        Ok(StatusCode::CREATED.into_response())
                    }
                })
            }
            Action::Delete(version) => files::delete(fs, &self.path, &version)
                .map(|()| StatusCode::NO_CONTENT.into_response()),
        };
        // Always close, including when the client disconnects during a write.
        if let Some(writer) = fs.writer() {
            writer.close()?;
        }
        response
    }
}

fn read_initrd(
    fs: &dyn atlas_fs_core::fs::FileSystem,
    path: &str,
    version: &str,
    request: initrd::Request,
    expected: Option<&str>,
) -> Result<(initrd::Reply, String)> {
    let (file, tag) = files::download(fs, path, Some(version))?;
    let tag = tag.context("missing initrd tag")?;
    ensure!(
        expected.is_none_or(|value| value == tag),
        "file changed; refresh the directory"
    );
    let mut bytes = vec![0; file.len() as usize];
    file.read_bulk(0, &mut bytes)?;
    Ok((request.process(&bytes)?, tag))
}

// The filesystem consumes exactly the declared bytes. Check the end of the
// HTTP stream before releasing the last bytes to the filesystem writer.
struct ExactUpload<R> {
    reader: R,
    remaining: u64,
}

impl<R: Read> ExactUpload<R> {
    fn new(reader: R, remaining: u64) -> Result<Self> {
        let mut upload = Self { reader, remaining };
        if remaining == 0 {
            upload.check_end()?;
        }
        Ok(upload)
    }

    fn check_end(&mut self) -> io::Result<()> {
        if self.reader.read(&mut [0])? != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "upload exceeds declared size",
            ));
        }
        Ok(())
    }
}

impl<R: Read> Read for ExactUpload<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let size = buf.len().min(self.remaining as usize);
        if size == 0 {
            return Ok(0);
        }
        let n = self.reader.read(&mut buf[..size])?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "incomplete upload",
            ));
        }
        self.remaining -= n as u64;
        if self.remaining == 0 {
            self.check_end()?;
        }
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volume_queries_are_scoped_to_a_partition_and_relative_path() {
        let parse =
            |method, uri: &str| Operation::parse(&method, &uri.parse().unwrap(), &HeaderMap::new());
        assert!(parse(Method::GET, "/files?volume=0").is_ok());
        assert!(parse(Method::GET, "/file?volume=1&path=dir%2Fa%2Bb").is_ok());
        for uri in [
            "/file?volume=1",
            "/file?path=a",
            "/files?volume=0&volume=1",
            "/files?volume=0&path=a&path=b",
            "/files?volume=0&path=../etc",
            "/file?volume=0&path=a%2F..%2Fb",
            "/file?volume=1&path=%2Fabsolute",
            "/file?volume=1&path=foo%00",
            "/file?volume=0&path=a%5Cb",
        ] {
            assert!(parse(Method::GET, uri).is_err(), "{uri}");
        }
        assert!(parse(Method::PUT, "/file?volume=0&path=a").is_err());
        assert!(parse(Method::DELETE, "/file?volume=0&path=a").is_err());
        assert!(parse(Method::DELETE, "/file?volume=0&path=a&version=1-0-1").is_ok());
    }

    #[test]
    fn edits_require_a_version_and_a_strong_original_tag() {
        let plain = "/file?volume=0&path=initrd".parse().unwrap();
        let edit = "/file?volume=0&path=initrd&version=1-2-3".parse().unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(header::CONTENT_LENGTH, "42".parse().unwrap());
        assert!(Operation::parse(&Method::GET, &edit, &headers).is_ok());
        assert!(Operation::parse(&Method::PUT, &edit, &headers).is_err());
        headers.insert(header::IF_MATCH, "*".parse().unwrap());
        assert!(Operation::parse(&Method::PUT, &edit, &headers).is_err());
        headers.insert(
            header::IF_MATCH,
            format!("\"{}\"", "a".repeat(64)).parse().unwrap(),
        );
        assert!(Operation::parse(&Method::PUT, &plain, &headers).is_err());
        assert!(
            Operation::parse(&Method::PUT, &edit, &headers)
                .unwrap()
                .writable()
        );
        headers.insert(header::CONTENT_LENGTH, (files::MAX_EDIT + 1).into());
        assert!(Operation::parse(&Method::PUT, &edit, &headers).is_err());
    }

    #[test]
    fn upload_length_must_match_even_for_empty_uploads() {
        for (bytes, size, ok) in [
            ("", 0, true),
            ("x", 0, false),
            ("123", 3, true),
            ("123", 2, false),
            ("123", 4, false),
        ] {
            let mut out = Vec::new();
            let result = ExactUpload::new(bytes.as_bytes(), size)
                .and_then(|mut data| Ok(data.read_to_end(&mut out)?));
            assert_eq!(result.is_ok(), ok);
            if ok {
                assert_eq!(out, bytes.as_bytes());
            }
        }
    }
}
