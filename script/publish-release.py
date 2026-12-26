#!/usr/bin/env python3
"""Publish the built Nidavellir release artifacts to MinIO + the Linode feed.

Run by ``release.yml`` on the ``linux-build`` runner. All connection details and
credentials come from the environment (GitHub Actions injects the secrets); none
are committed. Large binaries go to the isolated ``nidavellir-releases`` MinIO
bucket; the small manifest files (sha256sums.txt, latest, notes.html,
notes.json) land on the Linode feed's local disk over SSH.

Expected inputs (env):
    NIDAVELLIR_RELEASE_CHANNEL   "stable"
    NIDAVELLIR_RELEASE_VERSION   semver, e.g. "1.20.1"
    NIDAVELLIR_MINIO_ENDPOINT    "minio.tailfadeec.ts.net:9000"
    NIDAVELLIR_MINIO_BUCKET      "nidavellir-releases"
    NIDAVELLIR_MINIO_ACCESS_KEY  scoped write cred
    NIDAVELLIR_MINIO_SECRET_KEY  scoped write cred
    NIDAVELLIR_MINIO_CA          PEM of the MinIO CA (TLS verify-full)
    NIDAVELLIR_LINODE_HOST       feed host (scp target)
    NIDAVELLIR_LINODE_USER       ssh user on the feed host
    NIDAVELLIR_LINODE_DEPLOY_KEY private key (PEM) for scp/ssh
    NIDAVELLIR_FEED_ROOT         feed data root, e.g. /opt/nidavellir-feed/feed-data
    ARTIFACT_DIR                 dir holding the downloaded build artifacts (default release-artifacts)
"""

from __future__ import annotations

import certifi
import hashlib
import os
import subprocess
import tempfile
from pathlib import Path

from minio import Minio

CHANNEL = os.environ["NIDAVELLIR_RELEASE_CHANNEL"]
VERSION = os.environ["NIDAVELLIR_RELEASE_VERSION"]
ENDPOINT = os.environ["NIDAVELLIR_MINIO_ENDPOINT"]
BUCKET = os.environ["NIDAVELLIR_MINIO_BUCKET"]
ACCESS_KEY = os.environ["NIDAVELLIR_MINIO_ACCESS_KEY"]
SECRET_KEY = os.environ["NIDAVELLIR_MINIO_SECRET_KEY"]
CA_PEM = os.environ.get("NIDAVELLIR_MINIO_CA", "")
LINODE_HOST = os.environ["NIDAVELLIR_LINODE_HOST"]
LINODE_USER = os.environ["NIDAVELLIR_LINODE_USER"]
DEPLOY_KEY = os.environ["NIDAVELLIR_LINODE_DEPLOY_KEY"]
FEED_ROOT = os.environ["NIDAVELLIR_FEED_ROOT"].rstrip("/")
ARTIFACT_DIR = Path(os.environ.get("ARTIFACT_DIR", "release-artifacts"))

# feed asset name -> artifact glob under ARTIFACT_DIR (recursive)
ASSETS = {
    "zed-linux-x86_64": "zed-linux-*.tar.gz",
    "zed-remote-server-linux-x86_64": "zed-remote-server-linux-*.gz",
    "zed-windows-x86_64": "Nidavellir-*.exe",
}

SSH_OPTIONS = [
    "-o",
    "IdentitiesOnly=yes",
    "-o",
    "StrictHostKeyChecking=accept-new",
    "-o",
    "BatchMode=yes",
    "-o",
    "ConnectTimeout=15",
]


def find_artifact(glob_pattern: str) -> Path:
    matches = list(ARTIFACT_DIR.rglob(glob_pattern))
    if not matches:
        raise SystemExit(f"no artifact matching {glob_pattern!r} under {ARTIFACT_DIR}")
    if len(matches) > 1:
        raise SystemExit(f"ambiguous: {glob_pattern!r} matched {[str(m) for m in matches]}")
    return matches[0]


def sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(65536), b""):
            digest.update(chunk)
    return digest.hexdigest()


def main() -> None:
    with tempfile.TemporaryDirectory() as tmp:
        tmp_path = Path(tmp)

        # minio-py's `cert_check` is a bool, not a CA path: its PoolManager
        # trusts only `SSL_CERT_FILE` (falling back to certifi). Bake the
        # private MinIO CA into a combined bundle and point SSL_CERT_FILE at
        # it so the client still verifies the server cert (verify-full)
        # against minio-ca instead of the system store.
        if CA_PEM:
            bundle = tmp_path / "ca_bundle.crt"
            bundle.write_bytes(
                CA_PEM.encode("utf-8") + b"\n" + Path(certifi.where()).read_bytes()
            )
            os.environ["SSL_CERT_FILE"] = str(bundle)

        client = Minio(
            ENDPOINT,
            access_key=ACCESS_KEY,
            secret_key=SECRET_KEY,
            secure=True,
        )

        sums_lines: list[str] = []
        for asset, glob_pattern in ASSETS.items():
            path = find_artifact(glob_pattern)
            key = f"releases/{CHANNEL}/{VERSION}/{asset}"
            client.fput_object(BUCKET, key, str(path))
            digest = sha256(path)
            sums_lines.append(f"{digest}  {asset}")
            print(f"uploaded {path} -> {BUCKET}/{key} sha256={digest}", flush=True)

        (tmp_path / "sha256sums.txt").write_text(
            "\n".join(sorted(sums_lines)) + "\n", encoding="utf-8"
        )
        (tmp_path / "latest").write_text(VERSION + "\n", encoding="utf-8")

        notes = Path("script/release-notes.html")
        if notes.exists():
            (tmp_path / "notes.html").write_bytes(notes.read_bytes())

        notes_json = Path("script/release-notes.json")
        if notes_json.exists():
            (tmp_path / "notes.json").write_bytes(notes_json.read_bytes())

        key_file = tmp_path / "deploy_key"
        key_file.write_text(DEPLOY_KEY if DEPLOY_KEY.endswith("\n") else DEPLOY_KEY + "\n", encoding="utf-8")
        os.chmod(key_file, 0o600)

        host = f"{LINODE_USER}@{LINODE_HOST}"
        remote_dir = f"{FEED_ROOT}/releases/{CHANNEL}/{VERSION}"
        remote_channel_dir = f"{FEED_ROOT}/releases/{CHANNEL}"

        subprocess.run(
            ["ssh", "-i", str(key_file), *SSH_OPTIONS, host, "mkdir", "-p", remote_dir],
            check=True,
        )
        for name in ("sha256sums.txt", "notes.html", "notes.json"):
            src = tmp_path / name
            if src.exists():
                subprocess.run(
                    ["scp", "-i", str(key_file), *SSH_OPTIONS, str(src), f"{host}:{remote_dir}/{name}"],
                    check=True,
                )
        subprocess.run(
            ["scp", "-i", str(key_file), *SSH_OPTIONS, str(tmp_path / "latest"), f"{host}:{remote_channel_dir}/latest"],
            check=True,
        )

    print("publish complete", flush=True)


if __name__ == "__main__":
    main()
