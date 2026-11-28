"""Export per-target LLVM coverage and union executable source rows and branch outcomes."""

import argparse
import csv
import json
import re
import subprocess
from collections import defaultdict
from pathlib import Path

CRATE = Path(__file__).resolve().parents[1]
EXCLUDED = {"python.rs", "python_runtime.rs", "web.rs", "list_coverage_tests.rs"}


def production_sources(root):
    sources = {}
    for path in sorted((root / "src").rglob("*.rs")):
        name = path.relative_to(root / "src").as_posix()
        if name in EXCLUDED or name.startswith("python/"):
            continue
        lines = path.read_text().splitlines()
        # The only inline test module is the final item in fracdex.rs.
        if "#[cfg(test)]" in lines:
            if name != "fracdex.rs":
                raise ValueError(f"review inline test scope in {path}")
            lines = lines[:lines.index("#[cfg(test)]")]
        # The final declaration in lib.rs includes the external test-only module.
        if name == "lib.rs" and "mod list_coverage_tests;" in lines:
            lines = lines[:lines.index("mod list_coverage_tests;") - 2]
        sources[name] = lines
    return sources


def collect(llvm, name, entry, output, sources):
    root = Path(entry["crate"]).resolve()
    mapped_sources = production_sources(root)
    for path, lines in sources.items():
        if mapped_sources.get(path) != lines:
            raise ValueError(f"{name}: incompatible source {root / 'src' / path}")
    first, *extra = entry["objects"]
    command = [str(llvm), "export", first, f"-instr-profile={entry['profile']}"]
    for obj in extra:
        command.extend(["-object", obj])
    # Select actual mapped source paths. This deliberately accepts historical
    # checkouts only when their in-scope source passed the comparison above.
    command.extend(str(root / "src" / path) for path in sources)
    paths = {str(root / "src" / path): path for path in sources}

    def export(suffix, *flags):
        result = subprocess.run([*command, *flags], capture_output=True, check=True, text=True)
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
    if not rows or not any(rows.values()) or not branches or not any(branches.values()):
        raise ValueError(f"{name}: expected executed rows and branch outcomes")
    return rows, dict(branches)


def summarize(targets, mode, output, sources):
    union = {}
    for entries in targets.values():
        for key, hit in entries.items():
            union[key] = union.get(key, False) or hit
    targets = {**targets, "combined": union}
    columns = ["file", "line"] if mode == "lines" else [
        "file", "start_line", "start_column", "end_line", "end_column", "outcome",
    ]
    with (output / f"{mode}.tsv").open("w", newline="") as file:
        writer = csv.writer(file, delimiter="\t", lineterminator="\n")
        writer.writerow([*columns, *targets])
        for key in sorted(union):
            writer.writerow([*key, *(int(t[key]) if key in t else "-" for t in targets.values())])

    def score(entries, path=None):
        hits = [value for key, value in entries.items() if path is None or key[0] == path]
        return f"{sum(hits)}/{len(hits)}"

    print(mode, *targets, sep="\t")
    for path in sources:
        print(path, *(score(entries, path) for entries in targets.values()), sep="\t")
    print("Total", *(score(entries) for entries in targets.values()), sep="\t")
    if mode == "lines":
        missing_sources = sources.keys() - {key[0] for key in union}
        if missing_sources:
            raise ValueError(f"modules without mappings: {sorted(missing_sources)}")
        for (path, line), hit in sorted(union.items()):
            if not hit:
                print(f"Miss: {path}:{line} {sources[path][line - 1].strip()}")
    return all(union.values())


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("manifest", type=Path, help="JSON mapping target labels to crate, profile, and objects")
    parser.add_argument("output", type=Path)
    parser.add_argument("--llvm-cov", type=Path, required=True)
    args = parser.parse_args()
    sources = production_sources(CRATE)
    args.output.mkdir(parents=True, exist_ok=True)
    lines, branches = {}, {}
    for name, entry in json.loads(args.manifest.read_text()).items():
        if not re.fullmatch(r"[a-z][a-z0-9-]*", name) or name == "combined":
            raise ValueError(f"invalid target label: {name}")
        lines[name], branches[name] = collect(args.llvm_cov, name, entry, args.output, sources)
    complete = summarize(lines, "lines", args.output, sources)
    summarize(branches, "branches", args.output, sources)
    return not complete


if __name__ == "__main__":
    raise SystemExit(main())
