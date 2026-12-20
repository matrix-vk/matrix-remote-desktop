use std::sync::Arc;
use std::time::Duration;

use axum::extract::State;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade, close_code};
use axum::response::{IntoResponse, Response};
use http::{HeaderMap, StatusCode, header};
use matrix_protocol::{
    AssistanceCommand, Hello, MAX_ASSISTANCE_MESSAGE, MAX_CONTROL_MESSAGE, Platform, VERSION,
    Welcome, supports_version, valid_release_version,
};
use prost::Message as _;
use tokio::time::{Instant, MissedTickBehavior, timeout, timeout_at};
use uuid::Uuid;

use crate::ServerState;
use crate::clients::{HEARTBEAT_TIMEOUT, PING_INTERVAL};

const HELLO_TIMEOUT: Duration = Duration::from_secs(5);
const SEND_TIMEOUT: Duration = Duration::from_secs(2);

pub(crate) async fn upgrade(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    websocket: WebSocketUpgrade,
) -> Response {
    if headers.contains_key(header::ORIGIN) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Ok(slot) = state.control_slots.clone().try_acquire_owned() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    websocket
        .max_message_size(MAX_CONTROL_MESSAGE)
        .max_frame_size(MAX_CONTROL_MESSAGE)
        .read_buffer_size(8 * 1024)
        .write_buffer_size(4 * 1024)
        .max_write_buffer_size(8 * 1024)
        .on_upgrade(move |socket| async move {
            let _slot = slot;
            serve(socket, &state).await;
        })
}

struct Registration<'a> {
    state: &'a ServerState,
    installation_id: Uuid,
}

impl Drop for Registration<'_> {
    fn drop(&mut self) {
        self.state.assistance().disconnect(self.installation_id);
        self.state.clients().disconnect(self.installation_id);
    }
}

async fn serve(mut socket: WebSocket, state: &ServerState) {
    let candidate = read_hello(&mut socket, state.instance.instance_id).await;
    let (installation_id, platform, version, screen_stream) = match candidate {
        Ok(valid) => valid,
        Err(reason) => return close(&mut socket, reason).await,
    };
    if !state.clients().connect(installation_id, platform, version) {
        return close(&mut socket, "installation_unavailable").await;
    }
    let _registration = Registration {
        state,
        installation_id,
    };
    let mut assistance_events = state.assistance().register(installation_id, screen_stream);

    let welcome = Welcome {
        instance_id: state.instance.instance_id.as_bytes().to_vec(),
        protocol_version: VERSION,
        assistance_signaling: true,
    };
    if !matches!(
        timeout(
            SEND_TIMEOUT,
            socket.send(Message::binary(welcome.encode_to_vec()))
        )
        .await,
        Ok(Ok(()))
    ) {
        return;
    }

    let mut deadline = Instant::now() + HEARTBEAT_TIMEOUT;
    let mut heartbeat = tokio::time::interval(PING_INTERVAL);
    heartbeat.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut sequence = 0_u64;
    let mut pending_pong = None;

    loop {
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => return,
            Some(event) = assistance_events.recv() => {
                if !matches!(timeout_at(deadline.min(Instant::now() + SEND_TIMEOUT),
                    socket.send(Message::binary(event.encode_to_vec()))).await, Ok(Ok(()))) {
                    return;
                }
            }
            _ = heartbeat.tick() => {
                sequence += 1;
                let payload = sequence.to_be_bytes();
                let send_deadline = deadline.min(Instant::now() + SEND_TIMEOUT);
                if !matches!(timeout_at(send_deadline, socket.send(Message::Ping(payload.to_vec().into()))).await, Ok(Ok(()))) {
                    return;
                }
                pending_pong = Some(payload);
            }
            message = socket.recv() => match message {
                Some(Ok(Message::Pong(bytes))) => {
                    if pending_pong.is_some_and(|payload| bytes.as_ref() == payload) && Instant::now() < deadline {
                        pending_pong = None;
                        state.clients().heartbeat(installation_id);
                        deadline = Instant::now() + HEARTBEAT_TIMEOUT;
                    }
                }
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return,
                Some(Ok(Message::Binary(bytes))) if bytes.len() <= MAX_ASSISTANCE_MESSAGE => {
                    let Ok(command) = AssistanceCommand::decode(bytes) else {
                        return close(&mut socket, "invalid_assistance_command").await;
                    };
                    state.assistance().handle(installation_id, command);
                }
                _ => return close(&mut socket, "unexpected_control_message").await,
            }
        }
    }
}

async fn read_hello(
    socket: &mut WebSocket,
    instance_id: Uuid,
) -> Result<(Uuid, Platform, String, bool), &'static str> {
    let Ok(Some(Ok(Message::Binary(bytes)))) = timeout(HELLO_TIMEOUT, socket.recv()).await else {
        return Err("hello_required");
    };
    let hello = Hello::decode(bytes).map_err(|_| "invalid_hello")?;
    if hello.instance_id != instance_id.as_bytes() {
        return Err("instance_mismatch");
    }
    if !supports_version(hello.protocol_min, hello.protocol_max) {
        return Err("protocol_mismatch");
    }
    let installation_id = Uuid::from_slice(&hello.installation_id).map_err(|_| "invalid_hello")?;
    if installation_id.get_version() != Some(uuid::Version::Random)
        || !valid_release_version(&hello.client_version)
    {
        return Err("invalid_hello");
    }
    let platform = Platform::try_from(hello.platform).map_err(|_| "invalid_hello")?;
    Ok((
        installation_id,
        platform,
        hello.client_version,
        hello.screen_stream,
    ))
}

async fn close(socket: &mut WebSocket, reason: &'static str) {
    let _ = timeout(
        SEND_TIMEOUT,
        socket.send(Message::Close(Some(CloseFrame {
            code: close_code::POLICY,
            reason: reason.into(),
        }))),
    )
    .await;
}
