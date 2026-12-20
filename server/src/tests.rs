use std::fs;
use std::io::{Cursor, Read, Write};
use std::path::Path;
use std::time::Duration;

use ed25519_dalek::{Signer, SigningKey};
use futures_util::{SinkExt, StreamExt};
use matrix_protocol::{
    CONTROL_PATH, Hello, INSTANCE_PATH, InstanceInfo, Platform, VERSION, Welcome,
};
use prost::Message as _;
use reqwest::{Client, StatusCode};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};
use uuid::Uuid;

use crate::{Deployment, ServerState, web};

fn write_config(path: &Path, public_port: u16, admin_port: u16) {
    fs::write(
        path,
        format!(
            r#"
public_base_url = "https://remote.example.org"
public_listen = "127.0.0.1:{public_port}"
admin_listen = "127.0.0.1:{admin_port}"
data_dir = "data"
display_name = "Test instance"
"#
        ),
    )
    .unwrap();
}

#[test]
fn deployment_identity_persists_and_data_directory_has_one_owner() {
    let directory = tempfile::tempdir().unwrap();
    let config = directory.path().join("server.toml");
    write_config(&config, 8080, 8081);
    let first = Deployment::load(&config).unwrap();
    let id = first.instance_info().instance_id;
    assert!(directory.path().join("data/instance.toml").is_file());
    assert!(Deployment::load(&config).is_err());
    drop(first);
    assert_eq!(
        Deployment::load(&config)
            .unwrap()
            .instance_info()
            .instance_id,
        id
    );
    let changed_url = fs::read_to_string(&config)
        .unwrap()
        .replace("https://remote.example.org", "https://other.example.org");
    fs::write(&config, changed_url).unwrap();
    assert!(Deployment::load(&config).is_err());
}

struct RunningInstance {
    public: String,
    admin: String,
    websocket: String,
    _directory: tempfile::TempDir,
    _deployment: Deployment,
    tasks: [JoinHandle<()>; 2],
}

impl Drop for RunningInstance {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

impl RunningInstance {
    async fn start() -> Self {
        Self::configured(|_| {}).await
    }

    async fn configured(configure: impl FnOnce(&Path)) -> Self {
        let public = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let admin = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let public_addr = public.local_addr().unwrap();
        let admin_addr = admin.local_addr().unwrap();
        let directory = tempfile::tempdir().unwrap();
        let config = directory.path().join("server.toml");
        write_config(&config, public_addr.port(), admin_addr.port());
        configure(&config);
        let deployment = Deployment::load(&config).unwrap();
        let state = ServerState::new(&deployment).unwrap();
        let public_router = web::public_router(state.clone());
        let admin_router = web::admin_router(state);
        Self {
            public: format!("http://{public_addr}"),
            admin: format!("http://{admin_addr}"),
            websocket: format!("ws://{public_addr}{CONTROL_PATH}"),
            tasks: [
                tokio::spawn(async move { axum::serve(public, public_router).await.unwrap() }),
                tokio::spawn(async move { axum::serve(admin, admin_router).await.unwrap() }),
            ],
            _deployment: deployment,
            _directory: directory,
        }
    }
}

fn fixture_release(root: &Path) -> String {
    fs::write(root.join("windows-x64.exe"), b"MZWindows packaging fixture").unwrap();
    let mut ubuntu = [0; 20];
    ubuntu[..6].copy_from_slice(b"\x7fELF\x02\x01");
    ubuntu[18] = 0x3e;
    fs::write(root.join("ubuntu-amd64"), ubuntu).unwrap();

    for arch in ["arm64", "x86_64"] {
        let file = fs::File::create(root.join(format!("macos-{arch}.zip"))).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default();
        zip.start_file("Matrix Remote Desktop.app/Contents/Info.plist", options)
            .unwrap();
        zip.write_all(b"fixture metadata").unwrap();
        for executable in ["Matrix Remote Desktop", "matrix-connect"] {
            zip.start_file(
                format!("Matrix Remote Desktop.app/Contents/MacOS/{executable}"),
                options.unix_permissions(0o755),
            )
            .unwrap();
            zip.write_all(arch.as_bytes()).unwrap();
        }
        zip.add_symlink(
            "Matrix Remote Desktop.app/Contents/Resources/alias",
            "resource",
            options,
        )
        .unwrap();
        zip.finish().unwrap();
    }

    let assets: Vec<_> = [
        ("windows-x64", "windows-x64.exe"),
        ("macos-arm64", "macos-arm64.zip"),
        ("macos-x86_64", "macos-x86_64.zip"),
        ("ubuntu-amd64", "ubuntu-amd64"),
    ].into_iter().map(|(target, name)| {
        let bytes = fs::read(root.join(name)).unwrap();
        serde_json::json!({ "target": target, "bytes": bytes.len(), "sha256": hex::encode(Sha256::digest(bytes)) })
    }).collect();
    let manifest = serde_json::to_vec(&serde_json::json!({
        "schema_version": 1, "version": "0.1.7", "protocol_min": VERSION,
        "protocol_max": VERSION, "channel": "stable", "assets": assets
    }))
    .unwrap();
    let key = SigningKey::from_bytes(
        Uuid::new_v4()
            .as_bytes()
            .repeat(2)
            .as_slice()
            .try_into()
            .unwrap(),
    );
    fs::write(root.join("manifest.json"), &manifest).unwrap();
    fs::write(root.join("manifest.sig"), key.sign(&manifest).to_bytes()).unwrap();
    hex::encode(key.verifying_key().to_bytes())
}

fn configure_release(config: &Path, bundle: &Path, key: &str) {
    let mut file = fs::OpenOptions::new().append(true).open(config).unwrap();
    writeln!(
        file,
        "\n[release]\nbundle_dir = {}\ntrusted_public_key = \"{key}\"",
        serde_json::to_string(bundle.to_str().unwrap()).unwrap()
    )
    .unwrap();
}

#[tokio::test]
async fn published_downloads_embed_only_their_own_binding_and_preserve_mac_bundle() {
    let bundle = tempfile::tempdir().unwrap();
    let key = fixture_release(bundle.path());
    let app =
        RunningInstance::configured(|path| configure_release(path, bundle.path(), &key)).await;
    let other =
        RunningInstance::configured(|path| configure_release(path, bundle.path(), &key)).await;
    let http = http_client();
    let status = http
        .get(format!("{}/healthz", app.admin))
        .send()
        .await
        .unwrap();
    assert_eq!(status.status(), StatusCode::OK);
    let catalog: Value = http
        .get(format!("{}/api/v1/releases", app.public))
        .header("host", "example.net")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(catalog["packages"].as_array().unwrap().len(), 4);
    assert_eq!(
        catalog["packages"][0]["url"],
        "https://remote.example.org/downloads/0.1.7/windows/x64"
    );
    for (app, target, name) in [
        (&app, "windows/x64", "instance.json"),
        (&app, "macos/arm64", "Connect.mrdconnect"),
        (&other, "macos/x86_64", "Connect.mrdconnect"),
    ] {
        let response = http
            .get(format!("{}/downloads/0.1.7/{target}", app.public))
            .header("host", "example.net")
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        assert_eq!(response.headers()["content-type"], "application/zip");
        assert!(
            response.headers()["content-disposition"]
                .to_str()
                .unwrap()
                .contains(&app._deployment.instance_info().instance_id.to_string())
        );
        let mut zip = zip::ZipArchive::new(Cursor::new(response.bytes().await.unwrap())).unwrap();
        let mut binding = Vec::new();
        let binding_header = {
            let mut entry = zip.by_name(name).unwrap();
            entry.read_to_end(&mut binding).unwrap();
            entry.header_start()
        };
        assert_eq!(
            serde_json::from_slice::<Value>(&binding).unwrap(),
            serde_json::to_value(app._deployment.binding()).unwrap()
        );
        if target.starts_with("macos/") {
            let source_name = format!("{}.zip", target.replace('/', "-"));
            let source_file = fs::File::open(bundle.path().join(source_name)).unwrap();
            let source = zip::ZipArchive::new(source_file).unwrap();
            assert_eq!(binding_header, source.central_directory_start());
            let executable = zip
                .by_name("Matrix Remote Desktop.app/Contents/MacOS/matrix-connect")
                .unwrap();
            assert_eq!(executable.unix_mode().unwrap() & 0o777, 0o755);
            drop(executable);
            let symlink = zip
                .by_name("Matrix Remote Desktop.app/Contents/Resources/alias")
                .unwrap();
            assert!(symlink.is_symlink());
        }
    }
    let deb = http
        .get(format!("{}/downloads/0.1.7/ubuntu/amd64", other.public))
        .send()
        .await
        .unwrap();
    assert_eq!(
        deb.headers()["content-type"],
        "application/vnd.debian.binary-package"
    );
    let mut archive = ar::Archive::new(Cursor::new(deb.bytes().await.unwrap()));
    let mut entries = Vec::new();
    while let Some(entry) = archive.next_entry() {
        let mut entry = entry.unwrap();
        let name = entry.header().identifier().to_vec();
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes).unwrap();
        entries.push((name, bytes));
    }
    assert_eq!(entries[0], (b"debian-binary".to_vec(), b"2.0\n".to_vec()));
    assert_eq!(entries[1].0, b"control.tar.gz");
    assert_eq!(entries[2].0, b"data.tar.gz");
    let id = other._deployment.instance_info().instance_id;
    let install_dir = format!("opt/matrix-remote-desktop/{id}");
    let install_dir = Path::new(&install_dir);
    let mut data = tar::Archive::new(flate2::read::GzDecoder::new(&entries[2].1[..]));
    let mut directory_seen = false;
    let mut client_seen = false;
    let mut installed_binding = None;
    let mut desktop_entry = None;
    for entry in data.entries().unwrap() {
        let mut entry = entry.unwrap();
        let path = entry.path().unwrap();
        if path == install_dir {
            assert!(entry.header().entry_type().is_dir());
            directory_seen = true;
        } else if path == install_dir.join("client.py") {
            assert!(
                directory_seen,
                "dpkg requires the directory before its files"
            );
            client_seen = true;
        } else if path == install_dir.join("instance.json") {
            installed_binding = Some(serde_json::from_reader::<_, Value>(entry).unwrap());
        } else if path
            == Path::new(&format!(
                "usr/share/applications/matrix-remote-desktop-{id}.desktop"
            ))
        {
            let mut contents = String::new();
            entry.read_to_string(&mut contents).unwrap();
            desktop_entry = Some(contents);
        }
    }
    assert!(
        client_seen,
        "Ubuntu launcher must be included in the package"
    );
    assert_eq!(
        installed_binding.unwrap(),
        serde_json::to_value(other._deployment.binding()).unwrap()
    );
    assert!(desktop_entry.unwrap().contains(&format!("Exec=/usr/bin/python3 /opt/matrix-remote-desktop/{id}/client.py /opt/matrix-remote-desktop/{id}/instance.json")));
    let arbitrary = http
        .get(format!("{}/downloads/0.1.7/macos/unknown", app.public))
        .send()
        .await
        .unwrap();
    assert_eq!(arbitrary.status(), StatusCode::NOT_FOUND);
}

#[test]
fn tampered_release_cannot_be_published() {
    let bundle = tempfile::tempdir().unwrap();
    let key = fixture_release(bundle.path());
    let directory = tempfile::tempdir().unwrap();
    let config = directory.path().join("server.toml");
    write_config(&config, 8080, 8081);
    configure_release(&config, bundle.path(), &key);
    let deployment = Deployment::load(&config).unwrap();
    let manifest = fs::read(bundle.path().join("manifest.json")).unwrap();
    fs::write(bundle.path().join("manifest.json"), b"{}").unwrap();
    assert!(
        matches!(ServerState::new(&deployment), Err(error) if format!("{error:#}").contains("signature verification failed"))
    );
    fs::write(bundle.path().join("manifest.json"), manifest).unwrap();
    fs::write(bundle.path().join("ubuntu-amd64"), [0; 20]).unwrap();
    assert!(
        matches!(ServerState::new(&deployment), Err(error) if format!("{error:#}").contains("SHA-256 verification failed"))
    );
    assert_eq!(
        fs::read_dir(deployment.settings.data_dir.join("releases"))
            .unwrap()
            .count(),
        0
    );
}

type Connection = WebSocketStream<MaybeTlsStream<TcpStream>>;

#[tokio::test]
async fn assistance_needs_host_approval_and_disconnect_consumes_the_invitation() {
    use matrix_protocol::{
        AssistanceAction as Action, AssistanceCommand as Command, AssistanceEvent as Event,
        AssistanceStatus as Status,
    };

    async fn send(
        socket: &mut Connection,
        action: Action,
        code: &str,
        password: &str,
        request: &str,
    ) {
        let command = Command {
            action: action as i32,
            code: code.into(),
            password: password.into(),
            request_id: request.into(),
        };
        socket
            .send(Message::binary(command.encode_to_vec()))
            .await
            .unwrap();
    }

    async fn next(socket: &mut Connection, status: Status) -> Event {
        let result = timeout(Duration::from_secs(3), async {
            loop {
                match socket.next().await.unwrap().unwrap() {
                    Message::Binary(bytes) => break Event::decode(bytes).unwrap(),
                    Message::Ping(_) => socket.flush().await.unwrap(),
                    _ => panic!("unexpected WebSocket frame"),
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(result.status, status as i32);
        result
    }

    let app = RunningInstance::start().await;
    let id = app._deployment.instance_info().instance_id;
    let mut host = send_hello_with_screen(&app, id, Uuid::new_v4(), true).await;
    let mut guest = send_hello_with_screen(&app, id, Uuid::new_v4(), true).await;
    let mut stranger = send_hello(&app, id, Uuid::new_v4()).await;
    for connection in [&mut host, &mut guest, &mut stranger] {
        assert!(matches!(receive(connection).await, Message::Binary(_)));
    }

    send(&mut host, Action::Create, "", "", "").await;
    let invitation = next(&mut host, Status::Invitation).await;
    assert_eq!(invitation.code.len(), 8);
    assert_eq!(invitation.password.len(), 8);
    send(&mut guest, Action::Join, &invitation.code, "wrong", "").await;
    next(&mut guest, Status::CredentialsUnavailable).await;
    send(
        &mut guest,
        Action::Join,
        &invitation.code,
        &invitation.password,
        "",
    )
    .await;
    let pending = next(&mut guest, Status::AwaitingHost).await;
    assert_eq!(
        next(&mut host, Status::LocalApprovalNeeded)
            .await
            .request_id,
        pending.request_id
    );

    send(&mut guest, Action::AcceptView, "", "", &pending.request_id).await;
    send(&mut guest, Action::Create, "", "", "").await;
    next(&mut guest, Status::Busy).await;
    send(&mut stranger, Action::End, "", "", &pending.request_id).await;
    send(
        &mut stranger,
        Action::Join,
        &invitation.code,
        &invitation.password,
        "",
    )
    .await;
    next(&mut stranger, Status::CredentialsUnavailable).await;

    send(&mut host, Action::AcceptView, "", "", &pending.request_id).await;
    let upload = next(&mut host, Status::ViewingApproved).await;
    let download = next(&mut guest, Status::ViewingApproved).await;
    assert!(upload.screen_sender);
    assert!(!download.screen_sender);
    assert_ne!(upload.screen_ticket, download.screen_ticket);
    let screen_url = format!(
        "{}{}",
        app.public.replacen("http:", "ws:", 1),
        matrix_protocol::SCREEN_PATH
    );
    async fn open_screen(url: &str, ticket: Uuid) -> Connection {
        let (mut connection, _) = connect_async(url).await.unwrap();
        connection
            .send(Message::binary(ticket.as_bytes().to_vec()))
            .await
            .unwrap();
        connection
    }
    let host_ticket = Uuid::parse_str(&upload.screen_ticket).unwrap();
    let guest_ticket = Uuid::parse_str(&download.screen_ticket).unwrap();
    let mut screen_host = open_screen(&screen_url, host_ticket).await;
    assert!(
        timeout(Duration::from_millis(100), screen_host.next())
            .await
            .is_err()
    );
    let mut screen_guest = open_screen(&screen_url, guest_ticket).await;
    assert!(matches!(receive(&mut screen_host).await, Message::Binary(data) if data.is_empty()));
    assert!(matches!(receive(&mut screen_guest).await, Message::Binary(data) if data.is_empty()));
    let mut replay = open_screen(&screen_url, host_ticket).await;
    assert!(!matches!(
        timeout(Duration::from_secs(2), replay.next())
            .await
            .unwrap(),
        Some(Ok(Message::Binary(_)))
    ));
    let frame = vec![42; matrix_protocol::SCREEN_FRAME_BYTES];
    screen_host
        .send(Message::binary(frame.clone()))
        .await
        .unwrap();
    let Message::Binary(actual) = receive(&mut screen_guest).await else {
        panic!("expected frame")
    };
    assert_eq!(actual.as_ref(), frame.as_slice());
    let input = matrix_protocol::ScreenInput {
        kind: matrix_protocol::ScreenInputKind::Character as i32,
        x: 0,
        y: 0,
        character: u32::from('x'),
    };
    assert!(!download.screen_control);
    screen_guest
        .send(Message::binary(input.encode_to_vec()))
        .await
        .unwrap();
    assert!(!matches!(
        timeout(Duration::from_secs(2), screen_host.next())
            .await
            .unwrap(),
        Some(Ok(Message::Binary(_)))
    ));
    next(&mut host, Status::Closed).await;
    next(&mut guest, Status::Closed).await;
    host.close(None).await.unwrap();
    assert!(!matches!(
        timeout(Duration::from_secs(2), screen_guest.next())
            .await
            .unwrap(),
        Some(Ok(Message::Binary(_)))
    ));
    send(
        &mut guest,
        Action::Join,
        &invitation.code,
        &invitation.password,
        "",
    )
    .await;
    next(&mut guest, Status::CredentialsUnavailable).await;

    let mut host = send_hello_with_screen(&app, id, Uuid::new_v4(), true).await;
    assert!(matches!(receive(&mut host).await, Message::Binary(_)));
    send(&mut host, Action::Create, "", "", "").await;
    let invitation = next(&mut host, Status::Invitation).await;
    send(
        &mut guest,
        Action::Join,
        &invitation.code,
        &invitation.password,
        "",
    )
    .await;
    let pending = next(&mut guest, Status::AwaitingHost).await;
    next(&mut host, Status::LocalApprovalNeeded).await;
    send(
        &mut host,
        Action::AcceptControl,
        "",
        "",
        &pending.request_id,
    )
    .await;
    let upload = next(&mut host, Status::ViewingApproved).await;
    let download = next(&mut guest, Status::ViewingApproved).await;
    assert!(upload.screen_control && download.screen_control);
    let mut screen_host =
        open_screen(&screen_url, Uuid::parse_str(&upload.screen_ticket).unwrap()).await;
    let mut screen_guest = open_screen(
        &screen_url,
        Uuid::parse_str(&download.screen_ticket).unwrap(),
    )
    .await;
    assert!(matches!(receive(&mut screen_host).await, Message::Binary(data) if data.is_empty()));
    assert!(matches!(receive(&mut screen_guest).await, Message::Binary(data) if data.is_empty()));
    screen_guest
        .send(Message::binary(input.encode_to_vec()))
        .await
        .unwrap();
    let Message::Binary(payload) = receive(&mut screen_host).await else {
        panic!("expected forwarded input")
    };
    assert_eq!(
        matrix_protocol::ScreenInput::decode(payload).unwrap(),
        input
    );
    host.close(None).await.unwrap();
    next(&mut guest, Status::Closed).await;
    assert!(!matches!(
        timeout(Duration::from_secs(2), screen_guest.next())
            .await
            .unwrap(),
        Some(Ok(Message::Binary(_)))
    ));
}

async fn send_hello(app: &RunningInstance, instance: Uuid, installation: Uuid) -> Connection {
    send_hello_with_screen(app, instance, installation, false).await
}

async fn send_hello_with_screen(
    app: &RunningInstance,
    instance: Uuid,
    installation: Uuid,
    screen_stream: bool,
) -> Connection {
    let (mut socket, _) = connect_async(&app.websocket).await.unwrap();
    let hello = Hello {
        instance_id: instance.as_bytes().to_vec(),
        installation_id: installation.as_bytes().to_vec(),
        client_version: "1.2.3".into(),
        platform: Platform::Windows as i32,
        protocol_min: VERSION,
        protocol_max: VERSION,
        screen_stream,
    };
    socket
        .send(Message::binary(hello.encode_to_vec()))
        .await
        .unwrap();
    socket
}

async fn receive(socket: &mut Connection) -> Message {
    timeout(Duration::from_secs(2), socket.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
}

fn http_client() -> Client {
    Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(3))
        .build()
        .unwrap()
}

async fn clients(http: &Client, app: &RunningInstance, query: &str) -> Value {
    let response = http
        .get(format!("{}/admin/api/v1/clients{query}", app.admin))
        .send()
        .await
        .unwrap();
    assert_eq!(response.headers()["cache-control"], "no-store");
    response.error_for_status().unwrap().json().await.unwrap()
}

#[tokio::test]
async fn two_instances_keep_sign_in_and_admin_state_separate() {
    let a = RunningInstance::start().await;
    let b = RunningInstance::start().await;
    let http = http_client();
    let info_a: InstanceInfo = http
        .get(format!("{}{INSTANCE_PATH}", a.public))
        .header("host", "unrelated.example.org")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let info_b: InstanceInfo = http
        .get(format!("{}{INSTANCE_PATH}", b.public))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_ne!(info_a.instance_id, info_b.instance_id);

    let installation = Uuid::new_v4();
    let mut wrong = send_hello(&b, info_a.instance_id, installation).await;
    match receive(&mut wrong).await {
        Message::Close(Some(frame)) => assert_eq!(frame.reason, "instance_mismatch"),
        other => panic!("expected instance mismatch, received {other:?}"),
    }
    assert_eq!(clients(&http, &b, "").await["total"], 0);

    let mut socket = send_hello(&a, info_a.instance_id, installation).await;
    let Message::Binary(response) = receive(&mut socket).await else {
        panic!("expected Welcome")
    };
    let welcome = Welcome::decode(response).unwrap();
    assert_eq!(welcome.instance_id, info_a.instance_id.as_bytes());
    assert_eq!(welcome.protocol_version, VERSION);
    let online = clients(&http, &a, "?platform=windows&connection=online").await;
    assert_eq!(online["total"], 1);
    let row = online["clients"][0].as_object().unwrap();
    let mut keys: Vec<_> = row.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "activity",
            "anonymous_id",
            "connection",
            "platform",
            "transferring",
            "updated_at",
            "version"
        ]
    );
    assert_ne!(row["anonymous_id"], installation.to_string());
    assert_eq!(clients(&http, &a, "?platform=macos").await["total"], 0);
    assert_eq!(clients(&http, &b, "").await["total"], 0);

    socket.close(None).await.unwrap();
    timeout(Duration::from_secs(2), async {
        loop {
            let offline = clients(&http, &a, "?connection=offline").await;
            if offline["total"] == 1 {
                assert_eq!(offline["clients"][0]["anonymous_id"], row["anonymous_id"]);
                break;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn public_routes_and_untrusted_admin_requests_cannot_read_status() {
    let app = RunningInstance::start().await;
    let http = http_client();
    for route in [
        "/admin/",
        "/admin/api/v1/clients",
        "/admin/assets/app.js",
        "/healthz",
    ] {
        let reply = http
            .get(format!("{}{route}", app.public))
            .send()
            .await
            .unwrap();
        assert_eq!(reply.status(), StatusCode::NOT_FOUND);
    }
    for route in [
        "/download/",
        "/download/assets/app.js",
        "/download/assets/app.css",
    ] {
        let reply = http
            .get(format!("{}{route}", app.public))
            .send()
            .await
            .unwrap();
        assert_eq!(reply.status(), StatusCode::OK);
    }
    let admin_host = &app.admin["http://".len()..];
    let summary_url = format!("{}/admin/api/v1/summary", app.admin);
    let summary = http
        .get(&summary_url)
        .header("origin", &app.admin)
        .send()
        .await
        .unwrap();
    assert_eq!(summary.status(), StatusCode::OK);
    assert_eq!(
        summary.json::<Value>().await.unwrap()["download_page"],
        "https://remote.example.org/download/"
    );
    for (name, value) in [
        ("host", "unrelated.example.org"),
        ("origin", "https://unrelated.example.org"),
        ("sec-fetch-site", "cross-site"),
    ] {
        let reply = http
            .get(&summary_url)
            .header(name, value)
            .header("x-forwarded-host", admin_host)
            .send()
            .await
            .unwrap();
        assert_eq!(reply.status(), StatusCode::FORBIDDEN);
    }
    let health = http
        .get(format!("{}/healthz", app.admin))
        .send()
        .await
        .unwrap();
    assert_eq!(health.status(), StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn no_pong_causes_disconnect() {
    let app = RunningInstance::start().await;
    let mut socket = send_hello(
        &app,
        app._deployment.instance_info().instance_id,
        Uuid::new_v4(),
    )
    .await;
    assert!(matches!(receive(&mut socket).await, Message::Binary(_)));
    let http = http_client();
    timeout(Duration::from_secs(10), async {
        loop {
            if clients(&http, &app, "?connection=offline").await["total"] == 1 {
                break;
            }
            sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .unwrap();
}
