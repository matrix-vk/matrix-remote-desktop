use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use futures_util::{SinkExt, StreamExt};
use matrix_protocol::{
    CONTROL_PATH, Hello, INSTANCE_PATH, InstanceBinding, InstanceInfo, MAX_CONTROL_MESSAGE,
    Platform, VERSION, Welcome, supports_version,
};
use prost::Message as _;
use rustls_platform_verifier::BuilderVerifierExt;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use uuid::Uuid;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
const IO_TIMEOUT: Duration = Duration::from_secs(3);
const LIVENESS_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_INSTANCE_DOCUMENT: usize = 4096;

#[tokio::main]
async fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let source = args.next();
    ensure!(
        args.next().is_none(),
        "usage: matrix-connect [instance.json]"
    );
    let binding = match source {
        Some(source) if source == "--binding-stdin" => read_binding(std::io::stdin().lock())?,
        Some(path) => open_binding(&PathBuf::from(path))?,
        None if cfg!(windows) => {
            open_binding(&std::env::current_exe()?.with_file_name("instance.json"))?
        }
        None => bail!("usage: matrix-connect <instance.json>"),
    };

    // Keep the prototype on the provider already selected by the HTTP stack.
    #[allow(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    let tls = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()?
        .with_platform_verifier()?
        .with_no_client_auth();
    let http = reqwest::Client::builder()
        .use_preconfigured_tls(tls.clone())
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .timeout(CONNECT_TIMEOUT)
        .build()
        .map_err(|_| anyhow::anyhow!("cannot initialize HTTPS client"))?;
    verify_instance(&http, &binding).await?;

    let installation_id = installation_id(binding.instance_id)?;
    let mut ws_url = binding.public_base_url.join(CONTROL_PATH)?;
    ws_url
        .set_scheme("wss")
        .map_err(|_| anyhow::anyhow!("invalid WSS endpoint"))?;
    let ws_config = WebSocketConfig::default()
        .max_message_size(Some(MAX_CONTROL_MESSAGE))
        .max_frame_size(Some(MAX_CONTROL_MESSAGE));
    let (mut socket, _) = timeout(
        CONNECT_TIMEOUT,
        tokio_tungstenite::connect_async_tls_with_config(
            ws_url.as_str(),
            Some(ws_config),
            false,
            Some(tokio_tungstenite::Connector::Rustls(Arc::new(tls))),
        ),
    )
    .await
    .context("control connection timed out")?
    .map_err(|_| anyhow::anyhow!("control connection failed during WSS handshake"))?;

    let hello = Hello {
        instance_id: binding.instance_id.as_bytes().to_vec(),
        installation_id: installation_id.as_bytes().to_vec(),
        client_version: env!("CARGO_PKG_VERSION").into(),
        platform: platform()? as i32,
        protocol_min: VERSION,
        protocol_max: VERSION,
    };
    timeout(
        IO_TIMEOUT,
        socket.send(Message::binary(hello.encode_to_vec())),
    )
    .await
    .context("control handshake timed out")??;
    let received = timeout(IO_TIMEOUT, socket.next())
        .await
        .context("server did not acknowledge Hello")?;
    let Some(Ok(Message::Binary(bytes))) = received else {
        bail!("server rejected control sign-in");
    };
    let welcome = Welcome::decode(bytes).context("invalid control handshake response")?;
    ensure!(
        welcome.instance_id == binding.instance_id.as_bytes(),
        "control instance ID does not match binding"
    );
    ensure!(
        welcome.protocol_version == VERSION,
        "control protocol is incompatible"
    );
    println!(
        "Connected to {} ({})",
        binding.display_name,
        binding.public_base_url.origin().ascii_serialization()
    );

    let listen = async {
        loop {
            match timeout(LIVENESS_TIMEOUT, socket.next())
                .await
                .context("server heartbeat timed out")?
            {
                Some(Ok(Message::Ping(_))) => {
                    // Tungstenite queues the matching pong when it reads the ping.
                    timeout(IO_TIMEOUT, socket.flush())
                        .await
                        .context("heartbeat response timed out")??;
                }
                Some(Ok(Message::Close(_))) | None => bail!("server closed the control connection"),
                _ => bail!("unexpected control response or disconnected transport"),
            }
        }
    };
    tokio::select! {
        result = listen => result,
        result = tokio::signal::ctrl_c() => {
            result.context("cannot listen for shutdown signal")?;
            let _ = timeout(IO_TIMEOUT, socket.close(None)).await;
            Ok(())
        }
    }
}

fn open_binding(path: &Path) -> Result<InstanceBinding> {
    read_binding(File::open(path).context("missing or unreadable instance binding")?)
}

fn read_binding(source: impl Read) -> Result<InstanceBinding> {
    let mut document = Vec::new();
    source
        .take((MAX_INSTANCE_DOCUMENT + 1) as u64)
        .read_to_end(&mut document)?;
    ensure!(
        document.len() <= MAX_INSTANCE_DOCUMENT,
        "instance binding is too large"
    );
    let binding: InstanceBinding = serde_json::from_slice(&document)
        .map_err(|_| anyhow::anyhow!("invalid instance binding format"))?;
    ensure!(binding.is_valid(), "invalid instance binding fields");
    Ok(binding)
}

async fn verify_instance(http: &reqwest::Client, binding: &InstanceBinding) -> Result<()> {
    let endpoint = binding.public_base_url.join(INSTANCE_PATH)?;
    let mut response = http
        .get(endpoint)
        .send()
        .await
        .map_err(|_| anyhow::anyhow!("cannot reach instance over verified HTTPS"))?;
    ensure!(
        response.status().is_success(),
        "instance metadata request failed"
    );
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| anyhow::anyhow!("cannot read instance metadata"))?
    {
        ensure!(
            chunk.len() <= MAX_INSTANCE_DOCUMENT - bytes.len(),
            "instance metadata is too large"
        );
        bytes.extend_from_slice(&chunk);
    }
    let info: InstanceInfo =
        serde_json::from_slice(&bytes).map_err(|_| anyhow::anyhow!("invalid instance metadata"))?;
    ensure!(
        info.instance_id == binding.instance_id,
        "server instance ID does not match binding"
    );
    ensure!(
        supports_version(info.protocol_min, info.protocol_max),
        "server protocol is incompatible"
    );
    Ok(())
}

fn installation_id(instance_id: Uuid) -> Result<Uuid> {
    let directory = dirs::data_local_dir()
        .context("local application data directory is unavailable")?
        .join("matrix-remote-desktop")
        .join(instance_id.to_string());
    fs::create_dir_all(&directory).context("cannot create instance profile")?;
    let path = directory.join("installation-id");
    match File::open(&path) {
        Ok(file) => return read_installation_id(file),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
        Err(error) => return Err(error).context("cannot read instance profile"),
    }

    let id = Uuid::new_v4();
    let mut file = tempfile::NamedTempFile::new_in(directory)?;
    file.write_all(id.to_string().as_bytes())?;
    file.as_file().sync_all()?;
    match file.persist_noclobber(&path) {
        Ok(_) => Ok(id),
        Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => {
            read_installation_id(File::open(path)?)
        }
        Err(error) => Err(error.error).context("cannot persist instance profile"),
    }
}

fn read_installation_id(file: File) -> Result<Uuid> {
    let mut value = String::new();
    file.take(37).read_to_string(&mut value)?;
    ensure!(value.len() == 36, "invalid stored installation ID");
    let id = Uuid::parse_str(&value).context("invalid stored installation ID")?;
    ensure!(
        id.get_version() == Some(uuid::Version::Random),
        "invalid stored installation ID"
    );
    Ok(id)
}

fn platform() -> Result<Platform> {
    match std::env::consts::OS {
        "windows" => Ok(Platform::Windows),
        "macos" => Ok(Platform::Macos),
        "linux" => Ok(Platform::Ubuntu),
        _ => bail!("unsupported platform"),
    }
}
