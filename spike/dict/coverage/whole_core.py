"""Export per-target LLVM coverage and union executable source rows and branch outcomes."""

import argparse
import csv
import hashlib
import json
import subprocess
from collections import defaultdict
from pathlib import Path

CRATE = Path(__file__).resolve().parents[1]
LANES = ("native", "python312", "python314", "wasm-browser", "wasm-probe")
QUEUE_SOURCES = {
    "dictionary.rs",
    "format.rs",
    "fracdex.rs",
    "json.rs",
    "lib.rs",
    "list.rs",
    "list_schema.rs",
    "operation.rs",
    "queue.rs",
    "queue_schema.rs",
    "security.rs",
}
LOG_SOURCES = {"field_index.rs", "log.rs", "log_schema.rs"}
BLOB_SOURCES = {"blob.rs", "blob_schema.rs"}
DOCS_SOURCES = {"docs.rs", "docs_schema.rs"}
GRAPH_SOURCES = {"graph.rs", "graph_schema.rs"}
CHANNEL_SOURCES = {"channel.rs", "channel_schema.rs"}
LOCK_SOURCES = {"lock.rs", "lock_schema.rs"}
EVENT_SOURCES = {"events.rs"}
VECTOR_SOURCES = {"vectors.rs", "vectors_schema.rs", "vector_graph.rs"}
SKETCH_SOURCES = {
    "sketch.rs",
    "sketch_db.rs",
    "sketch_format.rs",
    "sketch_schema.rs",
    "legacy_hash.rs",
}
ALL_SOURCES = (
    QUEUE_SOURCES
    | LOG_SOURCES
    | BLOB_SOURCES
    | DOCS_SOURCES
    | GRAPH_SOURCES
    | CHANNEL_SOURCES
    | LOCK_SOURCES
    | EVENT_SOURCES
    | VECTOR_SOURCES
    | SKETCH_SOURCES
)
EXCLUDED = {
    "python.rs",
    "python_runtime.rs",
    "web.rs",
    "list_coverage_tests.rs",
    "queue_coverage_tests.rs",
    "field_index_coverage_tests.rs",
    "log_coverage_tests.rs",
    "log_schema_coverage_tests.rs",
    "blob_coverage_tests.rs",
    "docs_coverage_tests.rs",
    "graph_coverage_tests.rs",
    "channel_coverage_tests.rs",
    "lock_coverage_tests.rs",
    "events_coverage_tests.rs",
    "vectors_coverage_tests.rs",
    "vector_graph_tests.rs",
    "sketch_coverage_tests.rs",
    "migrate_coverage_tests.rs",
    "sql_coverage_tests.rs",
    "durability_tests.rs",
    "readonly_coverage_tests.rs",
}

# Native-only sources are compiled out on wasm32. Backup, migration and SQL are
# measured by their own native lanes. The optional HTTP client exists only behind
# the `remote` feature and is exercised by the external packaged-crate consumer,
# not by the shared coverage union.
NATIVE_ONLY_SOURCES = {
    "backup.rs",
    "migrate.rs",
    "sql.rs",
    "sql/spool.rs",
    "client.rs",
}


def production_sources(root, names=None):
    names = set(ALL_SOURCES if names is None else names)
    sources = {}
    for path in sorted((root / "src").rglob("*.rs")):
        name = path.relative_to(root / "src").as_posix()
        if name in EXCLUDED or name.startswith(("python/", "web/")):
            continue
        if name in NATIVE_ONLY_SOURCES:
            continue
        if name not in ALL_SOURCES:
            raise ValueError(f"unclassified shared source: {name}")
        if name not in names:
            continue
        lines = path.read_text().splitlines()
        # Only these modules close with an inline test module.
        if "#[cfg(test)]" in lines:
            if name not in ("fracdex.rs", "blob.rs", "legacy_hash.rs"):
                raise ValueError(f"review inline test scope in {path}")
            lines = lines[: lines.index("#[cfg(test)]")]
        # The final declaration in lib.rs includes the external test-only module.
        if name == "lib.rs" and "mod list_coverage_tests;" in lines:
            lines = lines[: lines.index("mod list_coverage_tests;") - 2]
        sources[name] = lines
    if set(sources) != names:
        extra = sorted(set(sources) - names)
        missing = sorted(names - set(sources))
        raise ValueError(f"shared source set changed: extra={extra} missing={missing}")
    return sources


def collect(llvm, name, entry, output, sources):
    root = Path(entry["crate"]).resolve()
    for path in sources:
        current = (CRATE / "src" / path).read_bytes()
        mapped = (root / "src" / path).read_bytes()
        if mapped != current:
            raise ValueError(f"{name}: incompatible source {root / 'src' / path}")
        if entry["source_sha256"].get(path) != hashlib.sha256(current).hexdigest():
            raise ValueError(f"{name}: source digest mismatch for {path}")
    first, *extra = entry["objects"]
    command = [
        str(llvm),
        "export",
        "-num-threads=1",
        first,
        f"-instr-profile={entry['profile']}",
    ]
    for obj in extra:
        command.extend(["-object", obj])
    # Select actual mapped source paths. This deliberately accepts historical
    # checkouts only when their in-scope source passed the comparison above.
    command.extend(str(root / "src" / path) for path in sources)
    paths = {str(root / "src" / path): path for path in sources}

    def export(suffix, *flags):
        result = subprocess.run(
            [*command, *flags], capture_output=True, check=True, text=True
        )
        if result.stderr:
            raise ValueError(f"{name}: {result.stderr.strip()}")
        (output / f"{name}.{suffix}").write_text(result.stdout)
        return result.stdout

    rows = {}
    current = None
    for record in export("lcov", "-format=lcov").splitlines():
        if record.startswith("SF:"):
            current = paths.get(record[3:])
        elif current and record.startswith("DA:"):
            line, count = map(int, record[3:].split(",")[:2])
            if line <= len(sources[current]):
                key = current, line
                rows[key] = rows.get(key, False) or count > 0
    branches = defaultdict(bool)
    for report in json.loads(export("json", "-skip-functions"))["data"]:
        for file in report["files"]:
            path = paths.get(file["filename"])
            if not path:
                continue
            for start, column, end, end_column, yes, no, *_ in file["branches"]:
                if end <= len(sources[path]):
                    for direction, count in (("true", yes), ("false", no)):
                        key = path, start, column, end, end_column, direction
                        branches[key] |= count > 0
    missing = sources.keys() - {key[0] for key in rows}
    if missing:
        raise ValueError(f"{name}: modules without mappings: {sorted(missing)}")
    if not any(rows.values()) or not any(branches.values()):
        raise ValueError(f"{name}: expected executed rows and branch outcomes")
    return rows, dict(branches)


def summarize(targets, mode, output, sources):
    union = {}
    for entries in targets.values():
        for key, hit in entries.items():
            union[key] = union.get(key, False) or hit
    targets = {**targets, "combined": union}
    columns = (
        ["file", "line"]
        if mode == "lines"
        else [
            "file",
            "start_line",
            "start_column",
            "end_line",
            "end_column",
            "outcome",
        ]
    )
    with (output / f"{mode}.tsv").open("w", newline="") as file:
        writer = csv.writer(file, delimiter="\t", lineterminator="\n")
        writer.writerow([*columns, *targets])
        for key in sorted(union):
            writer.writerow(
                [*key, *(int(t[key]) if key in t else "-" for t in targets.values())]
            )

    def score(entries, path=None):
        hits = [
            value for key, value in entries.items() if path is None or key[0] == path
        ]
        return f"{sum(hits)}/{len(hits)}"

    print(mode, *targets, sep="\t")
    for path in sources:
        print(path, *(score(entries, path) for entries in targets.values()), sep="\t")
    print("Total", *(score(entries) for entries in targets.values()), sep="\t")
    for (path, line, *location), hit in sorted(union.items()):
        if not hit:
            detail = f" {location}" if location else ""
            print(f"Miss: {path}:{line}{detail} {sources[path][line - 1].strip()}")
    return sum(union.values()), len(union)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "manifest",
        type=Path,
        help="JSON mapping lanes to crate, profile, objects, and source_sha256",
    )
    parser.add_argument("output", type=Path)
    parser.add_argument("--llvm-cov", type=Path, required=True)
    parser.add_argument("--lanes", nargs="+", choices=LANES, default=list(LANES))
    parser.add_argument("--sources", nargs="+", choices=sorted(ALL_SOURCES))
    parser.add_argument("--expect-lines", type=int, required=True)
    parser.add_argument("--expect-branches", type=int, required=True)
    args = parser.parse_args()
    sources = production_sources(CRATE, args.sources)
    args.output.mkdir(parents=True, exist_ok=True)
    lines, branches = {}, {}
    manifest = json.loads(args.manifest.read_text())
    if set(manifest) != set(args.lanes):
        raise ValueError(f"expected lanes {sorted(args.lanes)}, got {sorted(manifest)}")
    for name, entry in manifest.items():
        lines[name], branches[name] = collect(
            args.llvm_cov, name, entry, args.output, sources
        )
    failed = False
    for mode, targets, expected in [
        ("lines", lines, args.expect_lines),
        ("branches", branches, args.expect_branches),
    ]:
        hit, total = summarize(targets, mode, args.output, sources)
        if (hit, total) != (expected, expected):
            print(f"Expected {expected}/{expected} {mode}, got {hit}/{total}")
            failed = True
    return failed


if __name__ == "__main__":
    raise SystemExit(main())
