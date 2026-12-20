use std::{sync::Arc, time::Duration};

use axum::{
    body::Bytes,
    extract::{
        State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    response::{IntoResponse, Response},
};
use http::{HeaderMap, StatusCode, header};
use matrix_protocol::{MAX_SCREEN_INPUT, SCREEN_FRAME_BYTES, ScreenInput};
use prost::Message as _;
use tokio::time::{Instant, timeout, timeout_at};
use uuid::Uuid;

use crate::{ServerState, assistance::ScreenBinding};

pub(crate) async fn upgrade(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    if headers.contains_key(header::ORIGIN) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Ok(slot) = state.screen_slots.clone().try_acquire_owned() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    ws.max_message_size(SCREEN_FRAME_BYTES)
        .max_frame_size(SCREEN_FRAME_BYTES)
        .read_buffer_size(8192)
        .max_write_buffer_size(2 * SCREEN_FRAME_BYTES)
        .on_upgrade(move |mut socket| async move {
            let _slot = slot;
            let Ok(Some(Ok(Message::Binary(bytes)))) =
                timeout(Duration::from_secs(4), socket.recv()).await
            else {
                return;
            };
            let Ok(ticket) = Uuid::from_slice(&bytes) else {
                return;
            };
            let binding = state.assistance().open_screen(ticket);
            let Some(mut binding) = binding else { return };
            let request = binding.request;
            let linked = timeout_at(binding.ticket_expires, async {
                binding.ready.wait_for(|ready| *ready).await.is_ok()
            })
            .await
            .unwrap_or(false);
            if linked
                && matches!(
                    timeout(
                        Duration::from_secs(2),
                        socket.send(Message::binary(Bytes::new()))
                    )
                    .await,
                    Ok(Ok(()))
                )
            {
                relay(&mut socket, &state, binding).await;
            }
            state.assistance().screen_disconnected(request);
        })
}

async fn relay(socket: &mut WebSocket, state: &ServerState, mut binding: ScreenBinding) {
    if binding.sender {
        let mut window_started = Instant::now();
        let mut frames_seen = 0;
        loop {
            tokio::select! {
                _ = async { let _ = binding.frames.wait_for(|_| false).await; } => break,
                Some(input) = async {
                    match binding.input.as_mut() {
                        Some(inbox) => inbox.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    if !matches!(timeout(Duration::from_secs(2), socket.send(Message::binary(input.encode_to_vec()))).await, Ok(Ok(()))) {
                        break;
                    }
                }
                frame = timeout(Duration::from_secs(15), socket.recv()) => {
                    let Ok(Some(Ok(Message::Binary(frame)))) = frame else { break };
                    if frame.len() != SCREEN_FRAME_BYTES { break }
                    if window_started.elapsed() >= Duration::from_secs(1) {
                        window_started = Instant::now();
                        frames_seen = 0;
                    }
                    frames_seen += 1;
                    if frames_seen > 12 { break }
                    if !state.assistance().publish_screen(binding.request, frame) { break }
                }
            }
        }
    } else {
        let mut window_started = Instant::now();
        let mut inputs = 0;
        loop {
            tokio::select! {
                incoming = socket.recv() => match incoming {
                    Some(Ok(Message::Binary(bytes))) if binding.control && bytes.len() <= MAX_SCREEN_INPUT => {
                        if window_started.elapsed() >= Duration::from_secs(1) {
                            window_started = Instant::now();
                            inputs = 0;
                        }
                        inputs += 1;
                        let Ok(input) = ScreenInput::decode(bytes) else { break };
                        if !input.is_valid()
                            || inputs > 60
                            || !state.assistance().forward_input(binding.request, input) {
                            break;
                        }
                    },
                    Some(Ok(Message::Pong(_))) => {},
                    _ => break,
                },
                update = binding.frames.changed() => {
                    if update.is_err() { break }
                    let frame = binding.frames.borrow_and_update().clone();
                    if let Some(data) = frame
                        && !matches!(timeout(Duration::from_secs(2), socket.send(Message::Binary(data))).await, Ok(Ok(()))) {
                        break;
                    }
                }
            }
        }
    }
}
