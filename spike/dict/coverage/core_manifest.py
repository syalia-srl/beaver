"""Build a whole_core manifest from native, Node WASM and optional binding lanes."""

import argparse
import hashlib
import json
import sys
from pathlib import Path

import whole_core


def digest_sources(crate, sources=None):
    return {
        name: hashlib.sha256((crate / "src" / name).read_bytes()).hexdigest()
        for name in sorted(sources or whole_core.ALL_SOURCES)
    }


def native_objects(artifacts):
    objects = []
    for line in artifacts.read_text().splitlines():
        record = json.loads(line)
        if (
            record.get("reason") == "compiler-artifact"
            and record.get("profile", {}).get("test")
            and record.get("executable")
        ):
            objects.append(record["executable"])
    return objects


def entry(crate, profile, objects, digests):
    missing = [path for path in (profile, *objects) if not Path(path).is_file()]
    if missing:
        raise SystemExit(f"missing lane artifacts: {missing}")
    if not objects:
        raise SystemExit(f"no linked objects for {profile}")
    return {
        "crate": str(crate),
        "profile": str(profile),
        "objects": [str(path) for path in objects],
        "source_sha256": digests,
    }


def pair(values, flag):
    if values is None:
        return None
    if len(values) != 2:
        raise SystemExit(f"{flag} takes PROFILE OBJECT")
    return values


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path)
    parser.add_argument(
        "--native", type=Path, default=None, help="native lane run directory"
    )
    parser.add_argument(
        "--wasm", type=Path, default=None, help="Node WASM lane run directory"
    )
    parser.add_argument("--python312", nargs=2, metavar=("PROFILE", "OBJECT"))
    parser.add_argument("--python314", nargs=2, metavar=("PROFILE", "OBJECT"))
    parser.add_argument("--browser", nargs=2, metavar=("PROFILE", "OBJECT"))
    parser.add_argument("--python312-crate", type=Path)
    parser.add_argument("--python314-crate", type=Path)
    parser.add_argument("--browser-crate", type=Path)
    parser.add_argument("--sources", nargs="+", choices=sorted(whole_core.ALL_SOURCES))
    args = parser.parse_args()

    crate = whole_core.CRATE
    digests = digest_sources(crate, args.sources)
    manifest = {}
    if args.native:
        manifest["native"] = entry(
            crate,
            args.native / "native.profdata",
            native_objects(args.native / "native-artifacts.jsonl"),
            digests,
        )
    if args.wasm:
        manifest["wasm-probe"] = entry(
            crate,
            args.wasm / "wasm.profdata",
            [args.wasm / "coverage.wasm"],
            digests,
        )
    for lane, dest, flag in [
        ("python312", "python312", "--python312"),
        ("python314", "python314", "--python314"),
        ("wasm-browser", "browser", "--browser"),
    ]:
        values = pair(getattr(args, dest), flag)
        if values:
            lane_crate = getattr(args, f"{dest}_crate") or crate
            manifest[lane] = entry(
                lane_crate, Path(values[0]), [Path(values[1])], digests
            )
    if not manifest:
        raise SystemExit("no lanes selected")
    json.dump(manifest, sys.stdout, indent=2)
    sys.stdout.write("\n")


if __name__ == "__main__":
    main()
