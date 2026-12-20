import argparse
import hashlib
import json
import re
import subprocess
from pathlib import Path


ASSETS = {
    "windows-x64": "windows-x64.exe",
    "macos-arm64": "macos-arm64.zip",
    "macos-x86_64": "macos-x86_64.zip",
    "ubuntu-amd64": "ubuntu-amd64",
}
ED25519_SPKI_PREFIX = bytes.fromhex("302a300506032b6570032100")


def main():
    parser = argparse.ArgumentParser(description="Sign a Matrix client release manifest")
    parser.add_argument("bundle", type=Path)
    parser.add_argument("--key", type=Path, required=True, help="Ed25519 private key outside the bundle")
    parser.add_argument("--version", required=True)
    parser.add_argument("--channel", choices=["development", "stable"], required=True)
    parser.add_argument("--openssl", default="openssl")
    args = parser.parse_args()

    version = args.version.split(".")
    if len(version) != 3 or any(not re.fullmatch(r"0|[1-9][0-9]{0,4}", part) or int(part) > 65535 for part in version):
        parser.error("version must have three numeric components")
    if args.key.resolve().is_relative_to(args.bundle.resolve()):
        parser.error("the signing key must stay outside the release bundle")

    public_key = subprocess.check_output([
        args.openssl, "pkey", "-in", str(args.key), "-pubout", "-outform", "DER",
    ])
    if not public_key.startswith(ED25519_SPKI_PREFIX) or len(public_key) != len(ED25519_SPKI_PREFIX) + 32:
        parser.error("the signing key must be an Ed25519 key")

    assets = []
    for target, filename in ASSETS.items():
        path = args.bundle / filename
        if not path.is_file():
            if args.channel == "stable":
                parser.error(f"stable release is missing {filename}")
            continue
        with path.open("rb") as source:
            sha256 = hashlib.file_digest(source, "sha256").hexdigest()
        assets.append({"target": target, "bytes": path.stat().st_size, "sha256": sha256})
    if not assets:
        parser.error("release contains no assets")

    manifest = {
        "schema_version": 1, "version": args.version, "channel": args.channel,
        "protocol_min": 1, "protocol_max": 1, "assets": assets,
    }
    path = args.bundle / "manifest.json"
    path.write_bytes((json.dumps(manifest, indent=2) + "\n").encode("utf-8"))
    subprocess.run([
        args.openssl, "pkeyutl", "-sign", "-rawin", "-inkey", str(args.key),
        "-in", str(path), "-out", str(args.bundle / "manifest.sig"),
    ], check=True)
    print(public_key[len(ED25519_SPKI_PREFIX):].hex())


if __name__ == "__main__":
    main()
