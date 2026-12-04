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
import tomllib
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


def _top_directory(path: Path) -> str:
    with tarfile.open(path, "r:gz") as archive:
        files = [member for member in archive.getmembers() if member.isfile()]
        tops = {member.name.split("/", 1)[0] for member in files if "/" in member.name}
    if len(tops) != 1:
        raise SystemExit(f"{path.name} has {len(tops)} top-level directories")
    return tops.pop()


def _root_manifest(path: Path, filename: str, top: str | None = None) -> bytes:
    if top is None:
        top = _top_directory(path)
    target = f"{top}/{filename}"
    with tarfile.open(path, "r:gz") as archive:
        matches = [
            member
            for member in archive.getmembers()
            if member.isfile() and member.name == target
        ]
        if len(matches) != 1:
            raise SystemExit(f"{path.name} has {len(matches)} {target} files")
        return archive.extractfile(matches[0]).read()


def _crate_identity(path: Path):
    body = _root_manifest(path, "Cargo.toml").decode("utf-8")
    try:
        manifest = tomllib.loads(body)
    except tomllib.TOMLDecodeError as error:
        raise SystemExit(f"crate Cargo.toml is not valid TOML: {error}")
    package = manifest.get("package") or {}
    name, version = package.get("name"), package.get("version")
    expected = EXPECTED["crate"]
    if (name, version) != (expected["name"], expected["version"]):
        raise SystemExit(
            f"crate is {name} {version}, expected {expected['name']} {expected['version']}"
        )
    return {"name": name, "version": version}


def _npm_identity(path: Path):
    manifest = json.loads(_root_manifest(path, "package.json", top="package"))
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


def _read_members(path: Path):
    with tarfile.open(path, "r:gz") as archive:
        members = []
        for member in archive.getmembers():
            body = archive.extractfile(member).read() if member.isfile() else None
            members.append((member, body))
        return members


def _member(name: str, body: bytes):
    member = tarfile.TarInfo(name)
    member.mode = 0o644
    member.mtime = 0
    return member, body


def _repack(path: Path, destination: Path, edits: dict[str, bytes], extras: list):
    entries = [
        (member, edits.get(member.name, body)) for member, body in _read_members(path)
    ]
    entries.reverse()
    entries = list(extras) + entries
    with tarfile.open(destination, "w:gz") as archive:
        for member, body in entries:
            if body is None:
                archive.addfile(member)
            else:
                member.size = len(body)
                archive.addfile(member, io.BytesIO(body))


def _identity_manifest(kind: str, name: str, version: str) -> bytes:
    if kind == "crate":
        return f'[package]\nname = "{name}"\nversion = "{version}"\n'.encode("utf-8")
    return json.dumps({"name": name, "version": version}).encode("utf-8")


def _identity_controls(
    kind: str, artifact: Path, directory: Path, source: str, head: str
):
    top = _top_directory(artifact)
    if kind == "crate":
        root = f"{top}/Cargo.toml"
        decoy = f"{top}/coverage/Cargo.toml"
        decoy_identity = ("list_coverage_wasm", "0.61")
    else:
        root = "package/package.json"
        decoy = "package/pkg/package.json"
        decoy_identity = ("web", "0.0.2")
    expected = EXPECTED[kind]
    suffix = artifact.suffix

    nested = directory / f"{kind}-nested-decoy{suffix}"
    _repack(
        artifact,
        nested,
        {},
        [_member(decoy, _identity_manifest(kind, *decoy_identity))],
    )
    result = verify(kind, nested, sha256(nested), source, head)
    actual = (result["identity"]["name"], result["identity"]["version"])
    if actual != (expected["name"], expected["version"]):
        raise SystemExit(
            f"nested decoy control picked {actual[0]} {actual[1]} from {decoy}"
        )

    wrong = directory / f"{kind}-wrong-root{suffix}"
    _repack(
        artifact,
        wrong,
        {root: _identity_manifest(kind, *decoy_identity)},
        [
            _member(
                decoy, _identity_manifest(kind, expected["name"], expected["version"])
            )
        ],
    )
    try:
        verify(kind, wrong, sha256(wrong), source, head)
    except SystemExit as error:
        print(f"negative identity control passed: {error}")
    else:
        raise SystemExit(
            "negative identity control failed: a wrong top-level manifest passed"
        )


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
        if kind in ("crate", "npm"):
            _identity_controls(kind, artifact, Path(directory), source, head)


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
