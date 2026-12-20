use std::io::{BufReader, Read, Write};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use futures_util::{SinkExt, StreamExt};
use matrix_protocol::{
    InstanceBinding, MAX_SCREEN_INPUT, SCREEN_FRAME_BYTES, SCREEN_PATH, ScreenInput,
};
use prost::Message as _;
use serde::Deserialize;
use tokio::sync::mpsc;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::{Message, protocol::WebSocketConfig};
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Start {
    binding: InstanceBinding,
    ticket: Uuid,
    sender: bool,
    control: bool,
}

pub(crate) async fn run() -> Result<()> {
    let mut input = BufReader::new(std::io::stdin());
    let start: Start = serde_json::from_slice(&crate::assistance::read_line(&mut input, 4096)?)
        .context("invalid screen worker configuration")?;
    ensure!(
        start.binding.is_valid() && !start.ticket.is_nil(),
        "invalid screen grant"
    );
    let mut url = start.binding.public_base_url.join(SCREEN_PATH)?;
    url.set_scheme("wss")
        .map_err(|_| anyhow::anyhow!("invalid screen endpoint"))?;
    let options = WebSocketConfig::default()
        .max_message_size(Some(SCREEN_FRAME_BYTES))
        .max_frame_size(Some(SCREEN_FRAME_BYTES))
        .write_buffer_size(8192)
        .max_write_buffer_size(2 * SCREEN_FRAME_BYTES);
    let (mut socket, _) = timeout(
        Duration::from_secs(8),
        tokio_tungstenite::connect_async_tls_with_config(
            url.as_str(),
            Some(options),
            false,
            Some(tokio_tungstenite::Connector::Rustls(Arc::new(
                crate::verified_tls()?,
            ))),
        ),
    )
    .await
    .context("screen connection timed out")?
    .map_err(|_| anyhow::anyhow!("screen connection failed"))?;
    timeout(
        Duration::from_secs(2),
        socket.send(Message::binary(start.ticket.as_bytes().to_vec())),
    )
    .await??;
    ensure!(
        matches!(timeout(Duration::from_secs(25), socket.next()).await?, Some(Ok(Message::Binary(bytes))) if bytes.is_empty()),
        "screen grant rejected"
    );

    let (mut outgoing, mut local) = local_pipes(input, start.sender, start.control);
    send_packet(&mut outgoing, Vec::new())?;
    let mut deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => bail!("screen data timed out"),
            packet = local.recv() => {
                let Some(packet) = packet else { return Ok(()) };
                if start.sender {
                    deadline = tokio::time::Instant::now() + Duration::from_secs(15);
                }
                timeout(Duration::from_secs(2), socket.send(Message::binary(packet))).await??;
            }
            packet = socket.next() => match packet {
                Some(Ok(Message::Binary(bytes))) if !start.sender && bytes.len() == SCREEN_FRAME_BYTES => {
                    deadline = tokio::time::Instant::now() + Duration::from_secs(15);
                    send_packet(&mut outgoing, bytes.to_vec())?;
                }
                Some(Ok(Message::Binary(bytes))) if start.sender && start.control && bytes.len() <= MAX_SCREEN_INPUT => {
                    let event = ScreenInput::decode(bytes)?;
                    ensure!(event.is_valid(), "invalid screen input");
                    send_packet(&mut outgoing, serde_json::to_vec(&event)?)?;
                }
                Some(Ok(Message::Close(_))) | None => return Ok(()),
                _ => bail!("unexpected screen packet"),
            },
        }
    }
}

fn local_pipes(
    mut input: BufReader<std::io::Stdin>,
    sender: bool,
    control: bool,
) -> (mpsc::Sender<Vec<u8>>, mpsc::Receiver<Vec<u8>>) {
    let (incoming, packets) = mpsc::channel(2);
    std::thread::spawn(move || {
        let mut size = [0; 4];
        while input.read_exact(&mut size).is_ok() {
            let size = u32::from_le_bytes(size) as usize;
            if size == 0
                || (sender && size != SCREEN_FRAME_BYTES)
                || (!sender && (!control || size > 256))
            {
                return;
            }
            let mut data = vec![0; size];
            if input.read_exact(&mut data).is_err() {
                return;
            }
            if !sender {
                let Ok(event) = serde_json::from_slice::<ScreenInput>(&data) else {
                    return;
                };
                if !event.is_valid() {
                    return;
                }
                data = event.encode_to_vec();
            }
            if incoming.blocking_send(data).is_err() {
                return;
            }
        }
    });
    let (outgoing, mut output) = mpsc::channel::<Vec<u8>>(2);
    std::thread::spawn(move || {
        let mut stdout = std::io::stdout().lock();
        while let Some(data) = output.blocking_recv() {
            if stdout
                .write_all(&(data.len() as u32).to_le_bytes())
                .is_err()
                || stdout.write_all(&data).is_err()
                || stdout.flush().is_err()
            {
                return;
            }
        }
    });
    (outgoing, packets)
}

fn send_packet(outgoing: &mut mpsc::Sender<Vec<u8>>, data: Vec<u8>) -> Result<()> {
    outgoing
        .try_send(data)
        .map_err(|_| anyhow::anyhow!("native screen consumer is unavailable"))
}
