"""Count unique executable production rows from the union of LLVM LCOV reports."""

import argparse
import json
import re
import subprocess
from collections import defaultdict
from pathlib import Path

CRATE = "spike/dict/"
# The outer #[cfg(test)] module is the last section of fracdex.rs.
PRODUCTION_FILES = {
    "dictionary.rs",
    "format.rs",
    "fracdex.rs",
    "json.rs",
    "lib.rs",
    "list.rs",
    "list_schema.rs",
    "operation.rs",
}


def changed_rows(root, base):
    diff = subprocess.check_output(
        ["git", "-C", root, "diff", "--no-ext-diff", "-U0", base, "--", f"{CRATE}src"],
        text=True,
    )
    changes = defaultdict(set)
    path = ""
    for row in diff.splitlines():
        if row.startswith("+++ "):
            path = row[6:].removeprefix(CRATE) if row.startswith("+++ b/") else ""
        elif row.startswith("@@") and path:
            start, count = re.search(r"\+(\d+)(?:,(\d+))? @@", row).groups()
            changes[path].update(range(int(start), int(start) + int(count or "1")))
    return changes


def read_lcov(report, changes, fracdex_test_start):
    counts = defaultdict(dict)
    path = ""
    for row in report.read_text().splitlines():
        if row.startswith("SF:"):
            filename = row[3:]
            path = filename.rsplit(CRATE, 1)[-1]
            if path not in changes or path.removeprefix("src/") not in PRODUCTION_FILES:
                path = ""
        elif row.startswith("DA:") and path:
            line, count = map(int, row[3:].split(",")[:2])
            if path == "src/fracdex.rs" and line >= fracdex_test_start:
                continue
            if line in changes[path]:
                counts[path][line] = counts[path].get(line, False) or count > 0
    if not any(counts.values()):
        raise ValueError(f"{report} has no measured list source rows")
    return counts


def report_branches(reports, changes, fracdex_test_start):
    outcomes = {}
    for report in reports:
        for data in json.loads(report.read_text())["data"]:
            for file in data["files"]:
                path = file["filename"].rsplit(CRATE, 1)[-1]
                if path.removeprefix("src/") not in PRODUCTION_FILES:
                    continue
                for branch in file["branches"]:
                    start, column, end, end_column, true, false = branch[:6]
                    if path == "src/fracdex.rs" and start >= fracdex_test_start:
                        continue
                    if not any(line in changes[path] for line in range(start, end + 1)):
                        continue
                    key = path, start, column, end, end_column
                    counts = outcomes.setdefault(key, [0, 0])
                    counts[0] += true
                    counts[1] += false
    covered = sum(bool(count) for counts in outcomes.values() for count in counts)
    total = 2 * len(outcomes)
    if not total:
        raise ValueError("no measured branch ranges")
    print(f"Combined: {covered}/{total} changed source branch outcomes")
    for (path, start, column, _, _), counts in sorted(outcomes.items()):
        for direction, count in zip(("true", "false"), counts):
            if not count:
                print(f"Uncovered branch: {path}:{start}:{column} ({direction})")
    return covered != total


def score(rows):
    return sum(rows.values()), len(rows)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("native", type=Path)
    parser.add_argument("wasm", type=Path)
    parser.add_argument(
        "--branches", type=Path, nargs=2, metavar=("NATIVE_JSON", "WASM_JSON")
    )
    parser.add_argument("--rows", type=Path, help="write per-target row status as TSV")
    parser.add_argument("--base", default="45062e4")
    args = parser.parse_args()
    crate = Path(__file__).resolve().parents[1]
    changes = changed_rows(crate.parents[1], args.base)
    fracdex = (crate / "src/fracdex.rs").read_text().splitlines()
    fracdex_test_start = fracdex.index("#[cfg(test)]") + 1
    native = read_lcov(args.native, changes, fracdex_test_start)
    wasm = read_lcov(args.wasm, changes, fracdex_test_start)
    combined = {}
    print("file\tnative\tWASM\tcombined")
    for path in sorted(native.keys() | wasm.keys()):
        union = {
            line: native[path].get(line, False) or wasm[path].get(line, False)
            for line in native[path].keys() | wasm[path].keys()
        }
        combined.update({(path, line): covered for line, covered in union.items()})
        scores = (score(native[path]), score(wasm[path]), score(union))
        print(path, *(f"{covered}/{total}" for covered, total in scores), sep="\t")

    if args.rows:
        with args.rows.open("w") as output:
            print("file", "line", "native", "wasm", "combined", sep="\t", file=output)
            for (path, line), hit in sorted(combined.items()):
                statuses = [
                    "-" if line not in target[path] else int(target[path][line])
                    for target in (native, wasm)
                ]
                print(path, line, *statuses, int(hit), sep="\t", file=output)

    for name, report in (("Native", native), ("WASM", wasm)):
        covered, total = score(
            {
                (path, line): hit
                for path, rows in report.items()
                for line, hit in rows.items()
            }
        )
        print(f"{name}: {covered}/{total} changed production rows")
    covered, total = score(combined)
    print(
        f"Combined: {covered}/{total} changed production rows ({covered / total:.2%})"
    )
    for path, line in sorted(combined):
        if not combined[path, line]:
            print(f"Uncovered: {path}:{line}")
    branches_missed = (
        report_branches(args.branches, changes, fracdex_test_start)
        if args.branches
        else False
    )
    return covered != total or branches_missed


if __name__ == "__main__":
    raise SystemExit(main())
