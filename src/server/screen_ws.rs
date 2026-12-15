use super::{App, Entry, Http, missing, screen_delta};
use crate::{
    api::{SCREEN_WHEEL_HEADER, State},
    machine::ps2::Input,
};
use axum::{
    extract::{
        Path as UrlPath, State as AxState,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::HeaderMap,
    response::{IntoResponse, Response},
};
use futures_util::{SinkExt, StreamExt, stream::SplitStream};
use std::sync::atomic::Ordering;
use std::{collections::HashSet, sync::Arc, time::Duration};
use tokio::sync::Notify;

pub(super) async fn upgrade(
    AxState(app): AxState<App>,
    headers: HeaderMap,
    UrlPath(vm): UrlPath<String>,
    ws: WebSocketUpgrade,
) -> Http<Response> {
    let entry = app.guest(&headers, &vm)?;
    if !entry.state.lock().unwrap().info.graphics {
        return Err(missing("VM has no graphical display"));
    }
    Ok((
        [(SCREEN_WHEEL_HEADER, "1")],
        ws.max_frame_size(40 << 20)
            .max_message_size(40 << 20)
            .on_upgrade(move |socket| stream(entry, socket)),
    )
        .into_response())
}

async fn stream(entry: Arc<Entry>, socket: WebSocket) {
    entry.screen_watchers.fetch_add(1, Ordering::AcqRel);
    let _watch = ScreenWatch(entry.clone());
    entry.notify();
    let (mut sender, receiver) = socket.split();
    let stop = Arc::new(Notify::new());
    let mut input_task = tokio::spawn(receive_inputs(entry.clone(), receiver, stop.clone()));
    let mut ticker = tokio::time::interval(Duration::from_millis(50));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut previous: Option<Arc<crate::machine::video::Frame>> = None;
    let mut reader_finished = false;
    loop {
        tokio::select! {
            _ = &mut input_task => {
                reader_finished = true;
                break;
            }
            _ = ticker.tick() => {}
        }
        let frame = {
            let mut state = entry.state.lock().unwrap();
            if state.info.state.finished() {
                break;
            }
            state.frame_requested = true;
            let frame = state.frame.clone();
            entry.notify();
            frame
        };
        let Some(frame) = frame else { continue };
        if previous
            .as_ref()
            .is_some_and(|last| Arc::ptr_eq(last, &frame))
        {
            continue;
        }
        let last = previous.clone();
        let packet = tokio::task::spawn_blocking(move || {
            let result = screen_delta::render_frame_packet(&frame, last.as_deref());
            (frame, result)
        })
        .await;
        let packet = match packet {
            Ok((frame, Ok(packet))) => {
                previous = Some(frame);
                packet
            }
            _ => break,
        };
        let Some(packet) = packet else { continue };
        if sender.send(Message::Binary(packet.into())).await.is_err() {
            break;
        }
    }
    if !reader_finished {
        stop.notify_one();
        let _ = input_task.await;
    }
}

struct ScreenWatch(Arc<Entry>);

impl Drop for ScreenWatch {
    fn drop(&mut self) {
        self.0.screen_watchers.fetch_sub(1, Ordering::AcqRel);
        self.0.notify();
    }
}

async fn receive_inputs(
    entry: Arc<Entry>,
    mut receiver: SplitStream<WebSocket>,
    stop: Arc<Notify>,
) {
    let mut pressed = HashSet::<String>::new();
    let mut buttons = 0;
    loop {
        let message = tokio::select! {
            value = receiver.next() => value,
            _ = stop.notified() => None,
        };
        let Some(Ok(message)) = message else { break };
        let Message::Text(raw) = message else {
            if matches!(message, Message::Ping(_) | Message::Pong(_)) {
                continue;
            }
            break;
        };
        if raw.len() > 256 {
            break;
        }
        let Ok(input) = serde_json::from_str::<Input>(&raw) else {
            break;
        };
        match &input {
            Input::Key { code, .. } if code.len() > 24 => break,
            Input::Mouse { dx, dy, buttons }
                if dx.unsigned_abs() > 1024 || dy.unsigned_abs() > 1024 || *buttons > 7 =>
            {
                break;
            }
            _ => {}
        }
        let mut state = entry.state.lock().unwrap();
        if state.info.state != State::Running || state.graphic_input.len() >= 256 {
            break;
        }
        match &input {
            Input::Key { code, down } => {
                if *down {
                    pressed.insert(code.clone());
                } else {
                    pressed.remove(code);
                }
            }
            Input::Mouse { buttons: mask, .. } => buttons = *mask,
            Input::Wheel { .. } => {}
        }
        state.graphic_input.push_back(input);
        entry.notify();
    }
    if !pressed.is_empty() || buttons != 0 {
        let mut state = entry.state.lock().unwrap();
        if state.info.state == State::Running {
            for code in pressed {
                if state.graphic_input.len() >= 256 {
                    state.graphic_input.pop_front();
                }
                state
                    .graphic_input
                    .push_back(Input::Key { code, down: false });
            }
            if buttons != 0 {
                if state.graphic_input.len() >= 256 {
                    state.graphic_input.pop_front();
                }
                state.graphic_input.push_back(Input::Mouse {
                    dx: 0,
                    dy: 0,
                    buttons: 0,
                });
            }
            entry.notify();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screen_ws_reuses_the_delta_packet_protocol() -> anyhow::Result<()> {
        let frame = crate::machine::video::Frame {
            width: 64,
            height: 64,
            rgba: vec![255; 64 * 64 * 4],
        };
        let Some(packet) = screen_delta::render_frame_packet(&frame, None)? else {
            anyhow::bail!("initial screen was omitted");
        };
        assert_eq!(&packet[..5], b"RSD1\0");
        assert!(screen_delta::render_frame_packet(&frame, Some(&frame))?.is_none());
        Ok(())
    }
}
