#!/usr/bin/env python3
"""Verify a retained release-candidate artifact and its source identity.

The workflow builds each artifact once, uploads it, downloads the same bytes in
a validation job, and runs this check before the artifact may be marked
eligible. It reads identity out of the artifact itself, so a renamed or rebuilt
file cannot pass with an old digest.

    release_candidate.py verify --kind wheel --artifact beaver_db-3.0.0rc1-...whl \
        --sha256 <hex> --source <commit> --head <commit>
    release_candidate.py self-test --kind wheel --artifact ... --sha256 <hex> \
        --source <commit> --head <commit>
"""

from __future__ import annotations

import argparse
import hashlib
import io
import json
import shutil
import sys
import tarfile
import tempfile
import zipfile
from pathlib import Path

EXPECTED = {
    "wheel": {
        "distribution": "beaver-db",
        "version": "3.0.0rc1",
        "tag": "cp312-cp312-linux_x86_64",
    },
    "crate": {
        "name": "beaver-db",
        "version": "3.0.0-rc.1",
    },
    "npm": {
        "name": "beaver-db",
        "version": "3.0.0-rc.1",
    },
}
HEX = set("0123456789abcdef")


def sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for block in iter(lambda: stream.read(1 << 20), b""):
            digest.update(block)
    return digest.hexdigest()


def _require_hex(value: str, length: int, label: str):
    if len(value) != length or set(value) - HEX:
        raise SystemExit(
            f"{label} must be {length} lowercase hex characters: {value!r}"
        )


def _wheel_identity(path: Path):
    expected = EXPECTED["wheel"]
    with zipfile.ZipFile(path) as archive:
        metadata = [
            name for name in archive.namelist() if name.endswith(".dist-info/METADATA")
        ]
        wheels = [
            name for name in archive.namelist() if name.endswith(".dist-info/WHEEL")
        ]
        if len(metadata) != 1 or len(wheels) != 1:
            raise SystemExit(
                f"wheel has {len(metadata)} METADATA and {len(wheels)} WHEEL files"
            )
        fields = {}
        for line in archive.read(metadata[0]).decode("utf-8").splitlines():
            key, _, value = line.partition(": ")
            fields.setdefault(key, value)
        if fields.get("Name") != expected["distribution"]:
            raise SystemExit(f"wheel distribution is {fields.get('Name')!r}")
        if fields.get("Version") != expected["version"]:
            raise SystemExit(f"wheel version is {fields.get('Version')!r}")
        wheel_fields = {}
        for line in archive.read(wheels[0]).decode("utf-8").splitlines():
            key, _, value = line.partition(": ")
            wheel_fields.setdefault(key, value)
        tags = wheel_fields.get("Tag", "").split()
        if expected["tag"] not in tags:
            raise SystemExit(f"wheel tags {tags!r} do not include {expected['tag']}")
        return {
            "distribution": fields["Name"],
            "version": fields["Version"],
            "tags": tags,
        }


def _tar_member(path: Path, suffix: str):
    with tarfile.open(path, "r:gz") as archive:
        for member in archive.getmembers():
            if member.name.endswith(suffix):
                return archive.extractfile(member).read()
    raise SystemExit(f"{path.name} has no {suffix}")


def _crate_identity(path: Path):
    body = _tar_member(path, "/Cargo.toml").decode("utf-8")
    expected = EXPECTED["crate"]
    name = version = None
    for line in body.splitlines():
        if line.startswith("name = "):
            name = line.split('"')[1]
        elif line.startswith("version = "):
            version = line.split('"')[1]
    if (name, version) != (expected["name"], expected["version"]):
        raise SystemExit(
            f"crate is {name} {version}, expected {expected['name']} {expected['version']}"
        )
    return {"name": name, "version": version}


def _npm_identity(path: Path):
    manifest = json.loads(_tar_member(path, "/package.json"))
    expected = EXPECTED["npm"]
    if (
        manifest.get("name") != expected["name"]
        or manifest.get("version") != expected["version"]
    ):
        raise SystemExit(
            f"npm package is {manifest.get('name')} {manifest.get('version')}, "
            f"expected {expected['name']} {expected['version']}"
        )
    files = sorted(
        name.removeprefix("package/")
        for name in tarfile.open(path, "r:gz").getnames()
        if not name.endswith("/")
    )
    for required in ("beaver.js", "pkg/beaver_db.js", "pkg/beaver_db_bg.wasm"):
        if required not in files:
            raise SystemExit(f"npm package is missing {required}")
    return {
        "name": manifest["name"],
        "version": manifest["version"],
        "files": len(files),
    }


IDENTITY = {
    "wheel": _wheel_identity,
    "crate": _crate_identity,
    "npm": _npm_identity,
}


def verify(kind: str, artifact: Path, expected_sha: str, source: str, head: str):
    _require_hex(expected_sha, 64, "sha256")
    _require_hex(source, 40, "source")
    _require_hex(head, 40, "head")
    if source != head:
        raise SystemExit(f"artifact source {source} is not the checked-out head {head}")
    if not artifact.is_file():
        raise SystemExit(f"artifact is missing: {artifact}")
    actual = sha256(artifact)
    if actual != expected_sha:
        raise SystemExit(f"artifact digest is {actual}, expected {expected_sha}")
    identity = IDENTITY[kind](artifact)
    result = {
        "kind": kind,
        "artifact": artifact.name,
        "sha256": actual,
        "source": source,
        "identity": identity,
    }
    print(json.dumps(result, sort_keys=True))
    return result


def self_test(kind: str, artifact: Path, expected_sha: str, source: str, head: str):
    verify(kind, artifact, expected_sha, source, head)
    with tempfile.TemporaryDirectory(prefix="rc-negative-") as directory:
        copy = Path(directory) / artifact.name
        shutil.copyfile(artifact, copy)
        payload = bytearray(copy.read_bytes())
        position = len(payload) // 2
        payload[position] ^= 0x01
        copy.write_bytes(payload)
        try:
            verify(kind, copy, expected_sha, source, head)
        except SystemExit as error:
            print(f"negative digest control passed: {error}")
        else:
            raise SystemExit(
                "negative digest control failed: a tampered artifact passed"
            )
        try:
            verify(kind, artifact, expected_sha, source, "0" * 40)
        except SystemExit as error:
            print(f"negative source control passed: {error}")
        else:
            raise SystemExit("negative source control failed: a foreign source passed")


def main(argv):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("command", choices=("verify", "self-test"))
    parser.add_argument("--kind", required=True, choices=sorted(EXPECTED))
    parser.add_argument("--artifact", required=True, type=Path)
    parser.add_argument("--sha256", required=True)
    parser.add_argument("--source", required=True)
    parser.add_argument("--head", required=True)
    args = parser.parse_args(argv)
    action = verify if args.command == "verify" else self_test
    action(args.kind, args.artifact, args.sha256, args.source, args.head)


if __name__ == "__main__":
    main(sys.argv[1:])
