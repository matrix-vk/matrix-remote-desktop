"""Exercise the downloaded package on a disposable native runner."""

import argparse
import asyncio
import contextlib
import hashlib
import json
import os
import platform
import shutil
import socket
import ssl
import subprocess
import sys
import tempfile
import tomllib
import urllib.request
import uuid
from pathlib import Path


PROJECT = Path(__file__).resolve().parent.parent
LSREGISTER = "/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister"
SYSTEM_KEYCHAIN = "/Library/Keychains/System.keychain"
APP = "Matrix Remote Desktop.app"


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def run(*args, env=None, capture=False, timeout=60):
    return subprocess.run(
        [str(value) for value in args], env=env, check=True, timeout=timeout,
        capture_output=capture, text=True,
    ).stdout


def make_tls(openssl, temporary):
    ca, ca_key = temporary / "ca.pem", temporary / "ca.key"
    cert, key, csr = (temporary / name for name in ("localhost.pem", "localhost.key", "localhost.csr"))
    extensions = temporary / "tls.conf"
    extensions.write_text(
        "subjectAltName=DNS:localhost\nbasicConstraints=critical,CA:FALSE\n"
        "keyUsage=critical,digitalSignature,keyEncipherment\nextendedKeyUsage=serverAuth\n",
        encoding="ascii",
    )
    run(openssl, "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1", "-sha256",
        "-subj", "/CN=Matrix acceptance test root", "-addext", "basicConstraints=critical,CA:TRUE,pathlen:0",
        "-addext", "keyUsage=critical,keyCertSign,cRLSign", "-keyout", ca_key, "-out", ca, capture=True)
    run(openssl, "req", "-new", "-newkey", "rsa:2048", "-nodes", "-subj", "/CN=localhost",
        "-keyout", key, "-out", csr, capture=True)
    run(openssl, "x509", "-req", "-sha256", "-days", "1", "-in", csr, "-CA", ca, "-CAkey", ca_key,
        "-CAcreateserial", "-extfile", extensions, "-out", cert, capture=True)
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(cert, key)
    return ca, context


@contextlib.contextmanager
def macos_trust(ca):
    fingerprint = hashlib.sha256(ssl.PEM_cert_to_DER_cert(ca.read_text("ascii"))).hexdigest()
    run("sudo", "-n", "security", "add-trusted-cert", "-d", "-r", "trustRoot", "-p", "ssl",
        "-k", SYSTEM_KEYCHAIN, ca)
    try:
        yield
    finally:
        run("sudo", "-n", "security", "delete-certificate", "-Z", fingerprint, SYSTEM_KEYCHAIN)


def prepare_assets(openssl, temporary, asset, platform_name, arch, version):
    suffix = ".zip" if platform_name == "macos" else ""
    key = temporary / "release-key.pem"
    bundle = temporary / "assets"
    bundle.mkdir()
    shutil.copyfile(asset, bundle / f"{platform_name}-{arch}{suffix}")
    run(openssl, "genpkey", "-algorithm", "ED25519", "-out", key, capture=True)
    verified_key = run(sys.executable, PROJECT / "scripts/release-manifest.py", bundle,
                       "--key", key, "--version", version, "--channel", "development",
                       "--openssl", openssl, capture=True).strip()
    key.unlink()
    return bundle, verified_key


def read_json(url, context=None):
    with urllib.request.urlopen(url, context=context, timeout=5) as response:
        return json.load(response)


def reserve_port():
    reservation = socket.socket()
    reservation.bind(("127.0.0.1", 0))
    return reservation, reservation.getsockname()[1]


async def forward_tls(client_reader, client_writer, backend_port):
    async def pump(reader, writer):
        while chunk := await reader.read(64 * 1024):
            writer.write(chunk)
            await writer.drain()

    backend_writer = None
    tasks = []
    try:
        backend_reader, backend_writer = await asyncio.open_connection("127.0.0.1", backend_port)
        tasks = [
            asyncio.create_task(pump(client_reader, backend_writer)),
            asyncio.create_task(pump(backend_reader, client_writer)),
        ]
        await asyncio.wait(tasks, return_when=asyncio.FIRST_COMPLETED)
    finally:
        for task in tasks:
            task.cancel()
        await asyncio.gather(*tasks, return_exceptions=True)
        if backend_writer:
            backend_writer.close()
        client_writer.close()


class Instance:
    def __init__(self, name, directory):
        self.name = name
        self.directory = directory
        directory.mkdir()

    @contextlib.asynccontextmanager
    async def start(self, server, bundle, public_key, tls):
        public_slot, public_port = reserve_port()
        admin_slot, admin_port = reserve_port()
        self.admin = f"http://127.0.0.1:{admin_port}"
        async def forward(reader, writer):
            await forward_tls(reader, writer, public_port)

        try:
            proxy = await asyncio.start_server(forward, "127.0.0.1", 0, ssl=tls)
        finally:
            public_slot.close()
            admin_slot.close()
        self.origin = f"https://localhost:{proxy.sockets[0].getsockname()[1]}"
        config = self.directory / "server.toml"
        config.write_text(
            f'public_base_url = "{self.origin}"\npublic_listen = "127.0.0.1:{public_port}"\n'
            f'admin_listen = "127.0.0.1:{admin_port}"\ndisplay_name = "Acceptance {self.name}"\n'
            f'data_dir = "data"\n\n[release]\nbundle_dir = {json.dumps(str(bundle))}\n'
            f'trusted_public_key = "{public_key}"\nallow_development = true\n', encoding="utf-8",
        )
        log_path = self.directory / "server.log"
        async with proxy:
            with log_path.open("wb") as log:
                process = subprocess.Popen([str(server), str(config)], stdout=log, stderr=log)
            try:
                for _ in range(80):
                    require(process.poll() is None, f"Instance {self.name} failed to start")
                    try:
                        await asyncio.to_thread(read_json, self.admin + "/admin/api/v1/summary")
                        break
                    except OSError:
                        await asyncio.sleep(0.25)
                else:
                    raise RuntimeError(f"Instance {self.name} did not start")
                yield self
            finally:
                if process.poll() is None:
                    process.terminate()
                try:
                    await asyncio.to_thread(process.wait, 8)
                except subprocess.TimeoutExpired:
                    process.kill()
                    await asyncio.to_thread(process.wait, 5)

    def download(self, output, context, os_name, arch, version):
        info = read_json(self.origin + "/api/v1/instance", context)
        self.id = str(uuid.UUID(info["instance_id"]))
        self.binding = {
            "schema_version": 1, "instance_id": self.id, "display_name": info["display_name"],
            "public_base_url": self.origin + "/",
        }
        catalog = read_json(self.origin + "/api/v1/releases", context)
        require(catalog["version"] == version and len(catalog["packages"]) == 1, "Unexpected release catalogue")
        package = catalog["packages"][0]
        url = f"{self.origin}/downloads/{version}/{os_name}/{arch}"
        require(package["url"] == url, "Download URL did not use the configured instance")
        extension = "zip" if os_name == "macos" else "deb"
        output = output / f"instance-{self.name}-{os_name}-{arch}.{extension}"
        with urllib.request.urlopen(url, context=context, timeout=20) as response, output.open("wb") as dest:
            shutil.copyfileobj(response, dest)
        with output.open("rb") as source:
            digest = hashlib.file_digest(source, "sha256").hexdigest()
        require(output.stat().st_size == package["bytes"] and digest == package["sha256"], "Downloaded package differs from catalogue")
        return output

    def online(self, os_name):
        clients = read_json(self.admin + "/admin/api/v1/clients?connection=online")
        require(all(client["platform"] == os_name for client in clients["clients"]), "Unexpected online client platform")
        return clients["total"]


async def check_pair(instances, os_name, launch):
    for index, expected in enumerate(([1, 0], [1, 1])):
        await asyncio.to_thread(launch, index)
        observed = []
        for _ in range(120):
            observed = await asyncio.to_thread(lambda: [instance.online(os_name) for instance in instances])
            if observed == expected:
                print(f"After opening package {instances[index].name}, online clients on A/B: {observed}", flush=True)
                break
            await asyncio.sleep(0.25)
        else:
            raise RuntimeError(f"After opening package {instances[index].name}, expected {expected}, got {observed}")


async def verify_macos(instances, packages, scratch, ca, arch):
    documents = []
    apps = []
    for instance, package in zip(instances, packages, strict=True):
        extracted = scratch / f"extracted-{instance.name}"
        run("ditto", "-x", "-k", package, extracted)
        app = extracted / APP
        document = extracted / "Connect.mrdconnect"
        require(json.loads(document.read_text("utf-8")) == instance.binding, "Incorrect macOS launch document")
        run("codesign", "--verify", "--deep", "--strict", app)
        for executable in ("Matrix Remote Desktop", "matrix-connect"):
            architecture = run("lipo", "-archs", app / "Contents" / "MacOS" / executable, capture=True).strip()
            require(architecture == arch, f"Unexpected architecture for {executable}: {architecture}")
        documents.append(document)
        apps.append(app)

    applications = Path.home() / "Applications"
    applications.mkdir(exist_ok=True)
    app = applications / APP
    require(not app.exists() and not app.is_symlink(), "Acceptance runner already has a Matrix application")
    run("ditto", apps[0], app)
    try:
        with macos_trust(ca):
            run(LSREGISTER, "-f", app)
            try:
                check_macos_handler(app, documents, scratch)
                await check_pair(instances, "macos", lambda index: run("open", documents[index]))
                capabilities = scratch / "native-capabilities.json"
                capabilities.touch()
                run("open", "-g", "-n", "-W", "--stdout", capabilities, app, "--args", "--native-capabilities", timeout=45)
                return json.loads(capabilities.read_text(encoding="utf-8"))
            finally:
                run(LSREGISTER, "-u", app)
    finally:
        shutil.rmtree(app)


def check_macos_handler(app, documents, scratch):
    probe = scratch / "check-handler.swift"
    probe.write_text(
        r"""
import AppKit
import Darwin
import UniformTypeIdentifiers

let app = URL(fileURLWithPath: CommandLine.arguments[1]).resolvingSymlinksInPath().path
let documents = CommandLine.arguments.dropFirst(2).map { URL(fileURLWithPath: $0) }
for _ in 0..<40 {
    if documents.allSatisfy({
        NSWorkspace.shared.urlForApplication(toOpen: $0)?.resolvingSymlinksInPath().path == app
    }) {
        print("LaunchServices selects Matrix Remote Desktop for both downloaded documents")
        exit(0)
    }
    Thread.sleep(forTimeInterval: 0.25)
}
for document in documents {
    let handler = NSWorkspace.shared.urlForApplication(toOpen: document)?.lastPathComponent ?? "none"
    let type = (try? document.resourceValues(forKeys: [.contentTypeKey]))?.contentType?.identifier ?? "unknown"
    print("Unexpected LaunchServices selection: \(handler), document type: \(type)")
}
exit(1)
""",
        encoding="utf-8",
    )
    run("xcrun", "swift", probe, app, *documents, timeout=45)


async def verify_ubuntu(instances, packages, scratch, ca):
    release = platform.freedesktop_os_release()
    require(release["ID"] == "ubuntu" and release["VERSION_ID"] == "24.04", "Ubuntu 24.04 runner required")
    names = [f"matrix-remote-desktop-{instance.id}" for instance in instances]
    for name, package in zip(names, packages, strict=True):
        require(run("dpkg-deb", "-f", package, "Package", capture=True).strip() == name, "Unexpected Debian package identity")

    try:
        run("sudo", "-n", "apt-get", "install", "-y", *packages, timeout=120)
        launcher = []
        for instance, name in zip(instances, names, strict=True):
            require(run("dpkg-query", "-W", "-f=${Status}", name, capture=True) == "install ok installed",
                    "Instance package registration failed")
            binding = Path("/opt/matrix-remote-desktop") / instance.id / "instance.json"
            require(json.loads(binding.read_text("utf-8")) == instance.binding, "Incorrect installed Ubuntu binding")
            launcher.append(Path("/usr/share/applications") / f"{name}.desktop")
        environment = os.environ | {"SSL_CERT_FILE": str(ca), "XDG_DATA_HOME": str(scratch / "client-data")}
        await check_pair(instances, "ubuntu", lambda index: run("gio", "launch", launcher[index], env=environment))
        client = Path("/opt/matrix-remote-desktop") / instances[0].id / "client.py"
        return json.loads(run("/usr/bin/python3", client, "--native-capabilities", env=environment, capture=True))
    finally:
        run("sudo", "-n", "apt-get", "remove", "-y", *names, timeout=120)


async def verify(args, os_name):
    version = tomllib.loads((PROJECT / "Cargo.toml").read_text("utf-8"))["workspace"]["package"]["version"]
    args.output.mkdir(parents=True, exist_ok=False)
    output = args.output.resolve()
    with tempfile.TemporaryDirectory(prefix="matrix-acceptance-") as directory:
        scratch = Path(directory)
        ca, tls = make_tls(args.openssl, scratch)
        bundle, public_key = prepare_assets(args.openssl, scratch, args.asset, os_name, args.arch, version)
        context = ssl.create_default_context(cafile=str(ca))
        instances = [Instance(name, scratch / name) for name in ("A", "B")]
        async with contextlib.AsyncExitStack() as stack:
            for instance in instances:
                await stack.enter_async_context(instance.start(args.server.resolve(), bundle, public_key, tls))
            packages = [await asyncio.to_thread(instance.download, output, context, os_name, args.arch, version)
                        for instance in instances]
            require(instances[0].id != instances[1].id, "Instance UUIDs must differ")
            if os_name == "macos":
                native_capabilities = await verify_macos(instances, packages, scratch, ca, args.arch)
            else:
                native_capabilities = await verify_ubuntu(instances, packages, scratch, ca)
    print(f"Native desktop capabilities: {json.dumps(native_capabilities, sort_keys=True)}", flush=True)
    report = {"platform": os_name, "arch": args.arch, "version": version,
              "online_after_a": [1, 0], "online_after_b": [1, 1], "native_capabilities": native_capabilities}
    (output / "result.json").write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--server", type=Path, required=True)
    parser.add_argument("--asset", type=Path, required=True)
    parser.add_argument("--arch", required=True, choices=["arm64", "x86_64", "amd64"])
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--openssl", default="openssl")
    args = parser.parse_args()
    require(os.environ.get("RUNNER_ENVIRONMENT") == "github-hosted", "Use a disposable GitHub-hosted runner")
    if sys.platform == "darwin" and args.arch in {"arm64", "x86_64"}:
        require(platform.machine() == args.arch, "Use a native macOS runner for the requested architecture")
        os_name = "macos"
    elif sys.platform == "linux" and args.arch == "amd64":
        require(platform.machine() == "x86_64", "Use a native amd64 Ubuntu runner")
        os_name = "ubuntu"
    else:
        parser.error("platform and architecture do not match the acceptance target")
    asyncio.run(verify(args, os_name))


if __name__ == "__main__":
    main()
