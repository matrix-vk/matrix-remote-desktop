mod package;

use std::fs::{self, File};
use std::io::{Read, Seek, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use ed25519_dalek::{Signature, VerifyingKey};
use matrix_protocol::{InstanceBinding, supports_version, valid_release_version};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const SCHEMA_VERSION: u32 = 1;
const PACKAGING_REVISION: &[u8] = b"mrd-packaging-3";
const MAX_MANIFEST: usize = 32 * 1024;
const MAX_ASSET: u64 = 512 * 1024 * 1024;
const MAX_PACKAGE: u64 = MAX_ASSET + 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReleaseSettings {
    pub bundle_dir: PathBuf,
    trusted_public_key: String,
    #[serde(default)]
    allow_development: bool,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd)]
enum Target {
    #[serde(rename = "windows-x64")]
    WindowsX64,
    #[serde(rename = "macos-arm64")]
    MacosArm64,
    #[serde(rename = "macos-x86_64")]
    MacosX86_64,
    #[serde(rename = "ubuntu-amd64")]
    UbuntuAmd64,
}

impl Target {
    fn coordinates(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Self::WindowsX64 => ("windows", "x64", "Windows 11"),
            Self::MacosArm64 => ("macos", "arm64", "macOS 15"),
            Self::MacosX86_64 => ("macos", "x86_64", "macOS 15"),
            Self::UbuntuAmd64 => ("ubuntu", "amd64", "Ubuntu 24.04 LTS"),
        }
    }

    fn asset_name(self) -> &'static str {
        match self {
            Self::WindowsX64 => "windows-x64.exe",
            Self::MacosArm64 => "macos-arm64.zip",
            Self::MacosX86_64 => "macos-x86_64.zip",
            Self::UbuntuAmd64 => "ubuntu-amd64",
        }
    }

    fn extension(self) -> &'static str {
        match self {
            Self::UbuntuAmd64 => "deb",
            _ => "zip",
        }
    }
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Channel {
    Stable,
    Development,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    schema_version: u32,
    version: String,
    protocol_min: u32,
    protocol_max: u32,
    channel: Channel,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Asset {
    target: Target,
    bytes: u64,
    sha256: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PackageFingerprint {
    bytes: u64,
    sha256: String,
}

#[derive(Serialize)]
pub(crate) struct Catalog {
    pub version: String,
    channel: Channel,
    packages: Vec<Download>,
}

#[derive(Serialize)]
pub(crate) struct Download {
    pub platform: &'static str,
    pub arch: &'static str,
    minimum_os: &'static str,
    pub filename: String,
    pub bytes: u64,
    sha256: String,
    url: String,
    #[serde(skip)]
    pub path: PathBuf,
    #[serde(skip)]
    pub extension: &'static str,
}

impl Catalog {
    pub fn prepare(
        settings: &ReleaseSettings,
        data_dir: &Path,
        binding: &InstanceBinding,
    ) -> Result<Self> {
        let manifest_bytes = read_small(&settings.bundle_dir.join("manifest.json"), MAX_MANIFEST)
            .context("cannot read release manifest")?;
        let signature = read_small(&settings.bundle_dir.join("manifest.sig"), 64)
            .context("cannot read release signature")?;
        let key = VerifyingKey::from_bytes(&decode_hash(&settings.trusted_public_key)?)
            .context("invalid release verification key")?;
        let signature =
            Signature::from_slice(&signature).context("invalid release signature format")?;
        key.verify_strict(&manifest_bytes, &signature)
            .context("release manifest signature verification failed")?;

        let mut manifest: Manifest =
            serde_json::from_slice(&manifest_bytes).context("invalid release manifest")?;
        ensure!(
            manifest.schema_version == SCHEMA_VERSION && valid_release_version(&manifest.version),
            "unsupported release manifest"
        );
        ensure!(
            supports_version(manifest.protocol_min, manifest.protocol_max),
            "release protocol incompatible with server"
        );
        ensure!(
            manifest.channel == Channel::Stable || settings.allow_development,
            "development release requires explicit opt-in"
        );
        ensure!(
            matches!(manifest.assets.len(), 1..=4),
            "invalid release target count"
        );
        ensure!(
            manifest.channel != Channel::Stable || manifest.assets.len() == 4,
            "stable release requires all four platform targets"
        );
        manifest.assets.sort_unstable_by_key(|asset| asset.target);
        ensure!(
            manifest
                .assets
                .windows(2)
                .all(|pair| pair[0].target != pair[1].target),
            "duplicate release target"
        );
        for asset in &manifest.assets {
            ensure!((1..=MAX_ASSET).contains(&asset.bytes), "invalid asset size");
            decode_hash(&asset.sha256)?;
        }

        let binding_bytes = serde_json::to_vec(binding)?;
        let mut key = Sha256::new();
        key.update(PACKAGING_REVISION);
        key.update(Sha256::digest(&manifest_bytes));
        key.update(Sha256::digest(&binding_bytes));
        let cache = data_dir.join("releases");
        fs::create_dir_all(&cache)?;
        let published = cache.join(format!(
            "{}-{}",
            manifest.version,
            hex::encode(key.finalize())
        ));
        let names: Vec<_> = manifest
            .assets
            .iter()
            .map(|asset| package_name(asset.target, &manifest.version, binding))
            .collect();
        if !published.exists() {
            build_release(
                &manifest,
                &settings.bundle_dir,
                &binding_bytes,
                binding,
                &cache,
                &published,
                &names,
            )?;
        }
        let fingerprints: Vec<PackageFingerprint> =
            serde_json::from_slice(&read_small(&published.join("packages.json"), MAX_MANIFEST)?)?;
        ensure!(
            fingerprints.len() == names.len(),
            "incomplete packaged release"
        );
        let mut packages = Vec::new();
        for ((asset, filename), fingerprint) in manifest.assets.iter().zip(names).zip(fingerprints)
        {
            let path = published.join(&filename);
            let (actual_len, actual_hash) = fingerprint_file(&path, MAX_PACKAGE)?;
            ensure!(
                actual_len == fingerprint.bytes && actual_hash == decode_hash(&fingerprint.sha256)?,
                "local release package failed integrity verification"
            );
            let (platform, arch, minimum_os) = asset.target.coordinates();
            let url = binding.public_base_url.join(&format!(
                "/downloads/{}/{platform}/{arch}",
                manifest.version
            ))?;
            packages.push(Download {
                platform,
                arch,
                minimum_os,
                filename,
                bytes: actual_len,
                sha256: fingerprint.sha256,
                url: url.into(),
                path,
                extension: asset.target.extension(),
            });
        }
        Ok(Self {
            version: manifest.version,
            channel: manifest.channel,
            packages,
        })
    }

    pub fn health(&self) -> &'static str {
        match self.channel {
            Channel::Stable => "ready",
            Channel::Development => "development",
        }
    }

    pub fn find(&self, version: &str, platform: &str, arch: &str) -> Option<&Download> {
        if version != self.version {
            return None;
        }
        self.packages
            .iter()
            .find(|package| package.platform == platform && package.arch == arch)
    }
}

fn package_name(target: Target, version: &str, binding: &InstanceBinding) -> String {
    let (platform, arch, _) = target.coordinates();
    format!(
        "matrix-remote-desktop-{version}-{platform}-{arch}-{}.{}",
        binding.instance_id,
        target.extension()
    )
}

fn build_release(
    manifest: &Manifest,
    input: &Path,
    binding_bytes: &[u8],
    binding: &InstanceBinding,
    cache: &Path,
    published: &Path,
    names: &[String],
) -> Result<()> {
    let staging = tempfile::tempdir_in(cache)?;
    let mut fingerprints = Vec::new();
    for (asset, filename) in manifest.assets.iter().zip(names) {
        let mut source =
            File::open(input.join(asset.target.asset_name())).context("missing release asset")?;
        ensure!(
            source.metadata()?.is_file(),
            "release asset must be a regular file"
        );
        let mut snapshot = tempfile::tempfile_in(staging.path())?;
        let (len, digest) = copy_and_hash(&mut source, &mut snapshot, asset.bytes)?;
        ensure!(
            len == asset.bytes && digest == decode_hash(&asset.sha256)?,
            "release asset size or SHA-256 verification failed"
        );
        snapshot.rewind()?;

        let path = staging.path().join(filename);
        package::build(
            asset.target,
            snapshot,
            &path,
            binding_bytes,
            binding.instance_id,
            &manifest.version,
        )
        .with_context(|| format!("cannot package {}", asset.target.asset_name()))?;
        let (bytes, sha256) = fingerprint_file(&path, MAX_PACKAGE)?;
        fingerprints.push(PackageFingerprint {
            bytes,
            sha256: hex::encode(sha256),
        });
    }
    let mut index = File::create(staging.path().join("packages.json"))?;
    serde_json::to_writer(&mut index, &fingerprints)?;
    index.sync_all()?;
    drop(index);
    #[cfg(unix)]
    File::open(staging.path())?.sync_all()?;
    fs::rename(staging.path(), published).context("cannot publish generated packages")?;
    #[cfg(unix)]
    File::open(cache)?.sync_all()?;
    Ok(())
}

fn decode_hash(value: &str) -> Result<[u8; 32]> {
    let mut bytes = [0; 32];
    hex::decode_to_slice(value, &mut bytes)
        .context("invalid 32-byte hex value in release configuration")?;
    Ok(bytes)
}

fn read_small(path: &Path, max: usize) -> Result<Vec<u8>> {
    let source = File::open(path)?;
    ensure!(
        source.metadata()?.is_file(),
        "release metadata must be a regular file"
    );
    let mut bytes = Vec::new();
    source.take(max as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= max, "release metadata is too large");
    Ok(bytes)
}

fn fingerprint_file(path: &Path, max: u64) -> Result<(u64, [u8; 32])> {
    copy_and_hash(&mut File::open(path)?, &mut std::io::sink(), max)
}

fn copy_and_hash(
    source: &mut File,
    output: &mut impl Write,
    limit: u64,
) -> Result<(u64, [u8; 32])> {
    let mut input = source.take(limit + 1);
    let mut hash = Sha256::new();
    let mut bytes = 0;
    let mut buffer = [0; 32 * 1024];
    loop {
        let read = input.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        bytes += read as u64;
        ensure!(bytes <= limit, "release size exceeds declared bound");
        hash.update(&buffer[..read]);
        output.write_all(&buffer[..read])?;
    }
    Ok((bytes, hash.finalize().into()))
}
