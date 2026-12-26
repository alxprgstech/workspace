#!/usr/bin/env python3
"""Populate workspace-private native caches from dependency_cache_prepare files.

Run INSIDE the isolated workspace, never on a production host. No provider
requests, network, install scripts, dynamic command names or shared mounts.
Manifest: [{ecosystem,name,version,file,integrity}], file is relative to the
separate download directory. All package hashes must come from project locks.
"""
import base64
import hashlib
import json
import os
from pathlib import Path, PurePosixPath
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile


def checked_file(root, item):
    relative = PurePosixPath(item["file"])
    if relative.is_absolute() or ".." in relative.parts or "\\" in str(relative):
        raise ValueError("Invalid archive path")
    path = (root / relative).resolve(strict=True)
    if not path.is_relative_to(root) or not path.is_file():
        raise ValueError("Missing or escaping archive")
    sha = hashlib.sha256()
    sha512 = hashlib.sha512()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(65536), b""):
            sha.update(chunk)
            sha512.update(chunk)
    integrity = item["integrity"]
    if integrity not in ("sha256:" + sha.hexdigest(), "sha512-" + base64.b64encode(sha512.digest()).decode()):
        raise ValueError("Artifact integrity mismatch: " + item["name"])
    return path, sha.hexdigest()


def cargo_vendor(source, target, name, version, digest):
    prefix = f"{name}-{version}"
    with tempfile.TemporaryDirectory(dir=target) as tmp:
        package = Path(tmp) / prefix
        package.mkdir()
        checksums = {}
        total = 0
        with tarfile.open(source, "r:gz") as archive:
            for count, member in enumerate(archive):
                if count >= 20000:
                    raise ValueError("Archive entry limit")
                p = PurePosixPath(member.name)
                if p.parts[:1] != (prefix,) or ".." in p.parts or p.is_absolute() or "\\" in member.name:
                    raise ValueError("Unexpected Cargo archive path")
                relative = PurePosixPath(*p.parts[1:])
                out = package / relative
                if member.isdir():
                    out.mkdir(parents=True, exist_ok=True)
                    continue
                if not member.isfile() or not p.parts[1:] or relative.as_posix()==".cargo-checksum.json":
                    raise ValueError("Unsupported Cargo archive entry")
                total += member.size
                if total > 512 * 1024 * 1024:
                    raise ValueError("Expanded crate exceeds limit")
                out.parent.mkdir(parents=True, exist_ok=True)
                with archive.extractfile(member) as src, out.open("xb") as dst:
                    shutil.copyfileobj(src, dst, length=65536)
                checksums[relative.as_posix()] = hashlib.file_digest(out.open("rb"), "sha256").hexdigest()
        if not (package / "Cargo.toml").is_file():
            raise ValueError("Missing Cargo.toml")
        (package / ".cargo-checksum.json").write_text(json.dumps({"files":checksums,"package":digest}))
        # Do not overwrite any prior vendored tree. Use a fresh directory per
        # operation; stale workspace content is never fed into a native cache.
        package.rename(target / prefix)


def hydrate(manifest, downloads, out):
    if len(manifest) > 10000:
        raise ValueError("Manifest too large")
    out.mkdir()  # caller must choose a fresh workspace-private directory
    vendor = out / "vendor"
    wheels = out / "wheels"
    vendor.mkdir()
    wheels.mkdir()
    for item in manifest:
        if not all(re.fullmatch(r"[A-Za-z0-9._-]{1,100}",item[key]) and item[key] not in (".","..") for key in ("version",)):
            raise ValueError("Invalid version")
        path, digest = checked_file(downloads, item)
        if item["ecosystem"] == "npm":
            if path.suffix != ".tgz":
                raise ValueError("Expected npm tarball")
            # Populate npm's actual cacache keyed by integrity; lockfile URL
            # and integrity still control npm ci. Explicitly forbid scripts/network.
            subprocess.run(["npm","cache","add",str(path),"--offline","--ignore-scripts","--no-audit","--no-fund"],check=True)
        elif item["ecosystem"] == "cargo":
            if not re.fullmatch(r"[A-Za-z0-9_-]{1,100}",item["name"]) or path.suffix!=".crate":
                raise ValueError("Invalid crate")
            cargo_vendor(path,vendor,item["name"],item["version"],digest)
        elif item["ecosystem"] == "pip":
            if path.suffix!=".whl":
                raise ValueError("Only verified wheels supported")
            with (wheels / path.name).open("xb") as f, path.open("rb") as source:
                shutil.copyfileobj(source,f,65536)
        else:
            raise ValueError("Unknown ecosystem")
    # Cargo's source replacement uses the native vendored checksum contract.
    # User opts into this config explicitly; never edit a tracked .cargo/config.
    (out/"cargo-config.toml").write_text('[source.crates-io]\nreplace-with = "workspace-vendor"\n[source.workspace-vendor]\ndirectory = '+json.dumps(str(vendor))+'\n[net]\noffline = true\n')


if __name__=="__main__":
    if len(sys.argv)!=4:
        raise SystemExit("usage: hydrate-dependency-cache.py manifest.json downloads-dir new-output-dir")
    manifest=Path(sys.argv[1])
    if manifest.stat().st_size>8*1024*1024:
        raise SystemExit("manifest too large")
    hydrate(json.loads(manifest.read_text()),Path(sys.argv[2]).resolve(strict=True),Path(sys.argv[3]).absolute())
