use super::{App, Entry, Http, bad, conflict};
use crate::api::{CONSOLE_FRAME_LIMIT, CONSOLE_INPUT_LIMIT, ConsoleCursor, ConsoleSize, State};
use axum::{
    Json,
    extract::{
        Path as UrlPath, Query, State as AxState,
        ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade, close_code},
    },
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use futures_util::{SinkExt, StreamExt};
use std::{sync::Arc, time::Duration};

pub(super) async fn size(
    AxState(app): AxState<App>,
    headers: HeaderMap,
    UrlPath(vm): UrlPath<String>,
) -> Http<Json<Option<ConsoleSize>>> {
    let entry = app.guest(&headers, &vm)?;
    let size = entry.state.lock().unwrap().console_size.clone();
    Ok(Json(size))
}

pub(super) async fn set_size(
    AxState(app): AxState<App>,
    headers: HeaderMap,
    UrlPath(vm): UrlPath<String>,
    Json(size): Json<ConsoleSize>,
) -> Http<StatusCode> {
    let entry = app.guest(&headers, &vm)?;
    if size.cols == 0 || size.rows == 0 {
        return Err(bad("console rows and columns must be positive"));
    }
    if size.stream != entry.serial_ids[0] {
        return Err(conflict("console stream changed"));
    }
    let mut state = entry.state.lock().unwrap();
    if state.info.state != State::Running {
        return Err(conflict("VM is not running"));
    }
    state.console_size = Some(size);
    drop(state);
    entry.notify();
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn upgrade(
    AxState(app): AxState<App>,
    headers: HeaderMap,
    UrlPath(vm): UrlPath<String>,
    Query(cursor): Query<ConsoleCursor>,
    ws: WebSocketUpgrade,
) -> Http<Response> {
    let entry = app.guest(&headers, &vm)?;
    if !cursor.valid() {
        return Err(bad("invalid console cursor"));
    }
    let port = entry.check_serial_port(cursor.port)?;
    Ok(ws
        .max_frame_size(CONSOLE_INPUT_LIMIT)
        .max_message_size(CONSOLE_INPUT_LIMIT)
        .on_upgrade(move |socket| stream(entry, socket, cursor, port))
        .into_response())
}

async fn stream(entry: Arc<Entry>, socket: WebSocket, cursor: ConsoleCursor, port: usize) {
    let (mut sender, mut receiver) = socket.split();
    let output = async {
        let mut changed = entry.serial_changed[port].subscribe();
        let stream_id = &entry.serial_ids[port];
        let mut offset = if &cursor.stream == stream_id {
            cursor.offset
        } else {
            0
        };
        let mut initial = true;
        loop {
            changed.borrow_and_update();
            let (packet, next, finished) = {
                let state = entry.state.lock().unwrap();
                let buffer = &state.serial[port];
                let oldest = buffer.oldest();
                let start = if offset > buffer.offset {
                    oldest
                } else {
                    offset.max(oldest)
                };
                let count = (buffer.offset - start).min((CONSOLE_FRAME_LIMIT - 40) as u64);
                let packet = (initial || count != 0).then(|| {
                    let mut packet = Vec::with_capacity(40 + count as usize);
                    packet.extend_from_slice(stream_id.as_bytes());
                    packet.extend_from_slice(&start.to_be_bytes());
                    packet.extend(
                        buffer
                            .data
                            .iter()
                            .skip((start - oldest) as usize)
                            .take(count as usize),
                    );
                    packet
                });
                (packet, start + count, state.info.state.finished())
            };
            if let Some(packet) = packet {
                if !matches!(
                    tokio::time::timeout(
                        Duration::from_secs(5),
                        sender.send(Message::Binary(packet.into()))
                    )
                    .await,
                    Ok(Ok(()))
                ) {
                    return None;
                }
                offset = next;
                initial = false;
                continue;
            }
            if finished {
                return Some(close(close_code::NORMAL, "VM stopped"));
            }
            if changed.changed().await.is_err() {
                return None;
            }
        }
    };
    let input = async {
        let mut changed = entry.serial_changed[port].subscribe();
        while let Some(Ok(message)) = receiver.next().await {
            let data = match message {
                Message::Ping(_) | Message::Pong(_) => continue,
                Message::Close(_) => return None,
                _ if port != 0 => {
                    return Some(close(close_code::POLICY, "serial log is read-only"));
                }
                Message::Binary(data) => data,
                Message::Text(_) => {
                    return Some(close(
                        close_code::UNSUPPORTED,
                        "serial input must be binary",
                    ));
                }
            };
            loop {
                changed.borrow_and_update();
                match entry.queue_serial_input(data.clone()) {
                    Ok(()) => break,
                    Err(error) if error.0 == StatusCode::TOO_MANY_REQUESTS => {
                        if changed.changed().await.is_err() {
                            return None;
                        }
                    }
                    Err(error) if error.0 == StatusCode::CONFLICT => {
                        return Some(close(close_code::AGAIN, &error.1));
                    }
                    Err(error) => return Some(close(close_code::POLICY, &error.1)),
                }
            }
        }
        None
    };
    let close = tokio::select! { frame = output => frame, frame = input => frame };
    if let Some(frame) = close {
        let _ = tokio::time::timeout(
            Duration::from_secs(1),
            sender.send(Message::Close(Some(frame))),
        )
        .await;
    }
}

fn close(code: u16, reason: &str) -> CloseFrame {
    CloseFrame {
        code,
        reason: reason.to_owned().into(),
    }
}
