use std::collections::HashSet;
use std::fs::File;
use std::io::{self, Read, Seek, Write};
use std::path::Path;

use anyhow::{Result, ensure};
use flate2::{Compression, write::GzEncoder};
use tar::{Builder, EntryType, Header};
use uuid::Uuid;
use zip::{ZipArchive, ZipWriter, write::SimpleFileOptions};

use super::Target;

const APP: &str = "Matrix Remote Desktop.app";

pub(super) fn build(
    target: Target,
    source: File,
    output: &Path,
    binding: &[u8],
    instance: Uuid,
    version: &str,
) -> Result<()> {
    match target {
        Target::WindowsX64 => windows(source, File::create(output)?, binding),
        Target::MacosArm64 | Target::MacosX86_64 => macos(source, output, binding),
        Target::UbuntuAmd64 => ubuntu(source, output, binding, instance, version),
    }
}

fn windows(mut client: File, output: File, binding: &[u8]) -> Result<()> {
    let mut magic = [0; 2];
    client.read_exact(&mut magic)?;
    ensure!(magic == *b"MZ", "asset is not a Windows executable");
    client.rewind()?;
    let mut zip = ZipWriter::new(output);
    zip.start_file(
        "Matrix Remote Desktop.exe",
        zip_options().unix_permissions(0o755),
    )?;
    io::copy(&mut client, &mut zip)?;
    zip.start_file("instance.json", zip_options())?;
    zip.write_all(binding)?;
    zip.finish()?.sync_all()?;
    Ok(())
}

fn macos(source: File, output: &Path, binding: &[u8]) -> Result<()> {
    let mut source = ZipArchive::new(source)?;
    {
        let zip = &mut source;
        ensure!(zip.len() <= 4096, "too many macOS archive entries");
        let mut names = HashSet::new();
        for index in 0..zip.len() {
            let entry = zip.by_index(index)?;
            let name = entry.name();
            ensure!(
                !name.contains('\\')
                    && entry.enclosed_name().is_some()
                    && (name.starts_with(&format!("{APP}/")) || name.starts_with("__MACOSX/")),
                "invalid path in macOS archive"
            );
            ensure!(
                names.insert(name.to_owned()),
                "duplicate macOS archive entry"
            );
        }
        let plist = zip.by_name(&format!("{APP}/Contents/Info.plist"))?;
        ensure!(plist.is_file(), "missing macOS app metadata");
        drop(plist);
        for executable in ["Matrix Remote Desktop", "matrix-connect"] {
            let entry = zip.by_name(&format!("{APP}/Contents/MacOS/{executable}"))?;
            ensure!(
                entry.is_file() && entry.unix_mode().is_some_and(|mode| mode & 0o111 != 0),
                "macOS app executable must have execute permissions"
            );
        }
    }

    // Streaming extractors stop at the first central directory. Copy the local records
    // and their metadata verbatim, then write a single directory after the binding.
    let mut zip = ZipWriter::new(File::create_new(output)?);
    zip.merge_archive(source)?;
    zip.start_file("Connect.mrdconnect", zip_options())?;
    zip.write_all(binding)?;
    zip.finish()?.sync_all()?;
    Ok(())
}

fn zip_options() -> SimpleFileOptions {
    SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated)
}

fn ubuntu(
    mut client: File,
    output: &Path,
    binding: &[u8],
    instance: Uuid,
    version: &str,
) -> Result<()> {
    let mut header = [0; 20];
    client.read_exact(&mut header)?;
    ensure!(
        &header[..6] == b"\x7fELF\x02\x01" && header[18..20] == [0x3e, 0],
        "asset is not an amd64 ELF executable"
    );
    client.rewind()?;

    let id = instance.to_string();
    let package_name = format!("matrix-remote-desktop-{id}");
    let install_dir = format!("opt/matrix-remote-desktop/{id}");
    let control = format!(
        "Package: {package_name}\nVersion: {version}\nArchitecture: amd64\nSection: net\nPriority: optional\n\
         Depends: libc6 (>= 2.39), libgcc-s1, ca-certificates, python3, python3-gi, gir1.2-gtk-3.0, gir1.2-gstreamer-1.0, gstreamer1.0-pipewire, gstreamer1.0-plugins-base, xdg-desktop-portal\n\
         Maintainer: Matrix Remote Desktop contributors\nDescription: Instance-bound Matrix Remote Desktop client\n"
    );
    let launcher = format!(
        "[Desktop Entry]\nType=Application\nName=Matrix Remote Desktop ({})\n\
         Exec=/usr/bin/python3 /{install_dir}/client.py /{install_dir}/instance.json\nTerminal=false\nCategories=Network;\n",
        &id[..8]
    );

    let mut metadata = Builder::new(GzEncoder::new(Vec::new(), Compression::default()));
    append_file(
        &mut metadata,
        "control",
        0o644,
        control.len() as u64,
        control.as_bytes(),
    )?;
    let control_archive = metadata.into_inner()?.finish()?;

    let parent = output.parent().expect("package staging directory");
    let mut data = Builder::new(GzEncoder::new(
        tempfile::tempfile_in(parent)?,
        Compression::default(),
    ));
    let launcher_source = include_bytes!("../../../desktop/ubuntu/client.py");
    append_file(
        &mut data,
        &format!("{install_dir}/client.py"),
        0o644,
        launcher_source.len() as u64,
        &launcher_source[..],
    )?;
    for path in [
        "opt",
        "opt/matrix-remote-desktop",
        &install_dir,
        "usr",
        "usr/share",
        "usr/share/applications",
    ] {
        let mut header = Header::new_ustar();
        header.set_entry_type(EntryType::Directory);
        header.set_mode(0o755);
        header.set_size(0);
        data.append_data(&mut header, path, io::empty())?;
    }
    append_file(
        &mut data,
        &format!("{install_dir}/matrix-connect"),
        0o755,
        client.metadata()?.len(),
        client,
    )?;
    append_file(
        &mut data,
        &format!("{install_dir}/instance.json"),
        0o644,
        binding.len() as u64,
        binding,
    )?;
    append_file(
        &mut data,
        &format!("usr/share/applications/{package_name}.desktop"),
        0o644,
        launcher.len() as u64,
        launcher.as_bytes(),
    )?;
    let mut data_archive = data.into_inner()?.finish()?;
    data_archive.rewind()?;

    let mut deb = ar::Builder::new(File::create(output)?);
    deb.append(
        &ar::Header::new(b"debian-binary".to_vec(), 4),
        &b"2.0\n"[..],
    )?;
    deb.append(
        &ar::Header::new(b"control.tar.gz".to_vec(), control_archive.len() as u64),
        control_archive.as_slice(),
    )?;
    deb.append(
        &ar::Header::new(b"data.tar.gz".to_vec(), data_archive.metadata()?.len()),
        data_archive,
    )?;
    deb.into_inner()?.sync_all()?;
    Ok(())
}

fn append_file<W: Write>(
    archive: &mut Builder<W>,
    path: &str,
    mode: u32,
    length: u64,
    contents: impl Read,
) -> Result<()> {
    let mut header = Header::new_ustar();
    header.set_entry_type(EntryType::Regular);
    header.set_mode(mode);
    header.set_size(length);
    archive.append_data(&mut header, path, contents)?;
    Ok(())
}
