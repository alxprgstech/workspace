#!/usr/bin/env python3
"""Bind the stable Linux package to the exact protected main CI execution."""
from __future__ import annotations

import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
from pathlib import Path


REPOSITORY = "alxprgstech/workspace"
WORKFLOW = ".github/workflows/linux-package.yml"
PACKAGE = "workspace-linux-x86_64.zip"
CONTEXT = b"ALXPRGS CTL native release v1\0workspace\0alxprgstech/workspace\0refs/heads/main\0.github/workflows/linux-package.yml\0"


def main(source: Path, destination: Path, key: Path, version: str) -> None:
    sha = os.environ["GITHUB_SHA"]
    if (os.environ.get("GITHUB_REPOSITORY") != REPOSITORY
            or os.environ.get("GITHUB_REF") != "refs/heads/main"
            or os.environ.get("GITHUB_EVENT_NAME") != "push"
            or os.environ.get("GITHUB_WORKFLOW_REF") != f"{REPOSITORY}/{WORKFLOW}@refs/heads/main"
            or not re.fullmatch(r"[0-9a-f]{40}", sha)
            or subprocess.check_output(["git", "rev-parse", "HEAD"], text=True).strip() != sha
            or not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+", version)
            or source.name != f"workspace-{version}-linux-x86_64.zip"):
        raise SystemExit("Native signing requires exact main push and stable package")
    run_id = int(os.environ["GITHUB_RUN_ID"])
    attempt = int(os.environ["GITHUB_RUN_ATTEMPT"])
    if min(run_id, attempt) <= 0 or not 0 < source.stat().st_size <= 256 * 1024**2:
        raise SystemExit("Invalid native delivery size or CI identity")
    destination.mkdir(mode=0o700)
    package = destination / PACKAGE
    shutil.copyfile(source, package)
    with package.open("rb") as stream:
        digest = hashlib.file_digest(stream, "sha256").hexdigest()
    manifest = {
        "format": 1, "target": "workspace", "repository": REPOSITORY,
        "ref": "refs/heads/main", "workflow": WORKFLOW, "source_sha": sha,
        "version": version, "architecture": "x86_64", "run_id": run_id,
        "run_attempt": attempt, "files": {PACKAGE: {"size": package.stat().st_size, "sha256": digest}},
    }
    raw = json.dumps(manifest, sort_keys=True, separators=(",", ":")).encode()
    (destination / "manifest.json").write_bytes(raw)
    message = destination / ".message"
    try:
        message.write_bytes(CONTEXT + raw)
        subprocess.run(["openssl", "pkeyutl", "-sign", "-keyform", "DER", "-inkey", str(key),
                        "-rawin", "-in", str(message), "-out", str(destination / "manifest.sig")], check=True)
    finally:
        message.unlink(missing_ok=True)
    if (destination / "manifest.sig").stat().st_size != 64:
        raise SystemExit("Unexpected Ed25519 signature size")


if __name__ == "__main__":
    os.umask(0o077)
    main(Path(sys.argv[1]), Path(sys.argv[2]), Path(sys.argv[3]), sys.argv[4])
