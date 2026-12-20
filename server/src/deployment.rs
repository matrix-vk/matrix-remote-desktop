use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use http::uri::Authority;
use matrix_protocol::{
    BINDING_SCHEMA, InstanceBinding, InstanceInfo, VERSION, valid_display_name, valid_public_url,
};
use serde::{Deserialize, Serialize};
use url::Url;
use uuid::Uuid;

use crate::release::ReleaseSettings;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Settings {
    pub public_base_url: Url,
    pub public_listen: SocketAddr,
    pub admin_listen: SocketAddr,
    pub data_dir: PathBuf,
    pub display_name: String,
    pub release: Option<ReleaseSettings>,
    #[serde(default)]
    admin_hosts: Vec<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Identity {
    instance_id: Uuid,
    public_base_url: Url,
}

pub(crate) struct Deployment {
    pub settings: Settings,
    pub admin_hosts: Vec<Authority>,
    identity: Identity,
    _data_lock: File,
}

impl Deployment {
    pub fn load(path: &Path) -> Result<Self> {
        let raw = fs::read_to_string(path).context("cannot read server configuration")?;
        let mut settings: Settings = toml::from_str(&raw)
            .map_err(|_| anyhow::anyhow!("invalid server configuration fields"))?;
        ensure!(
            valid_display_name(&settings.display_name),
            "invalid instance display name"
        );
        ensure!(
            valid_public_url(&settings.public_base_url),
            "public_base_url must be an HTTPS origin"
        );
        ensure!(
            [settings.public_listen, settings.admin_listen]
                .into_iter()
                .all(|address| {
                    let loopback = match address.ip() {
                        IpAddr::V4(ip) => ip.is_loopback(),
                        IpAddr::V6(ip) => ip.is_loopback(),
                    };
                    loopback && address.port() != 0
                })
                && settings.public_listen != settings.admin_listen,
            "public_listen and admin_listen must be distinct loopback addresses with nonzero ports"
        );

        let mut admin_hosts: Vec<_> = ["localhost", "127.0.0.1", "[::1]"]
            .map(|host| format!("{host}:{}", settings.admin_listen.port()))
            .into();
        admin_hosts.append(&mut settings.admin_hosts);
        let admin_hosts = admin_hosts
            .iter()
            .map(|host| {
                let authority: Authority = host.parse().context("invalid admin host")?;
                ensure!(!host.contains('@'), "invalid admin host");
                Ok(authority)
            })
            .collect::<Result<Vec<_>>>()?;

        let config_dir = path.parent().unwrap_or(Path::new("."));
        settings.data_dir = config_dir.join(&settings.data_dir);
        if let Some(release) = &mut settings.release {
            release.bundle_dir = config_dir.join(&release.bundle_dir);
        }
        fs::create_dir_all(&settings.data_dir).context("cannot create instance data directory")?;
        let data_lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(settings.data_dir.join("instance.lock"))
            .context("cannot open instance lock")?;
        data_lock
            .try_lock()
            .context("instance data directory is already locked or unavailable")?;

        let identity_path = settings.data_dir.join("instance.toml");
        let identity = match fs::read_to_string(&identity_path) {
            Ok(raw) => toml::from_str::<Identity>(&raw)
                .map_err(|_| anyhow::anyhow!("invalid stored instance identity"))?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let identity = Identity {
                    instance_id: Uuid::new_v4(),
                    public_base_url: settings.public_base_url.clone(),
                };
                let mut temporary = tempfile::NamedTempFile::new_in(&settings.data_dir)?;
                temporary.write_all(toml::to_string(&identity)?.as_bytes())?;
                temporary.as_file().sync_all()?;
                temporary
                    .persist_noclobber(identity_path)
                    .map_err(|error| error.error)
                    .context("cannot persist instance identity")?;
                #[cfg(unix)]
                File::open(&settings.data_dir)?.sync_all()?;
                identity
            }
            Err(error) => return Err(error).context("cannot read stored instance identity"),
        };
        ensure!(
            !identity.instance_id.is_nil(),
            "invalid stored instance identity"
        );
        ensure!(
            identity.public_base_url == settings.public_base_url,
            "configured public URL differs from the stored instance URL"
        );

        Ok(Self {
            settings,
            admin_hosts,
            identity,
            _data_lock: data_lock,
        })
    }

    pub fn instance_info(&self) -> InstanceInfo {
        InstanceInfo {
            instance_id: self.identity.instance_id,
            display_name: self.settings.display_name.clone(),
            release_version: super::RELEASE_VERSION.into(),
            protocol_min: VERSION,
            protocol_max: VERSION,
        }
    }

    pub fn binding(&self) -> InstanceBinding {
        InstanceBinding {
            schema_version: BINDING_SCHEMA,
            instance_id: self.identity.instance_id,
            display_name: self.settings.display_name.clone(),
            public_base_url: self.identity.public_base_url.clone(),
        }
    }
}
