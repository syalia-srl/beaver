"""Report installed-client coverage without counting the same source twice."""

import json
from pathlib import Path


def python_files(version):
    report = json.loads(Path(f"python-coverage{version}.json").read_text())
    return {Path(path).name: data for path, data in report["files"].items()}


def check_python():
    system = python_files(312)
    standalone = python_files(314)
    assert system.keys() == standalone.keys()
    statements = branches = line_gaps = branch_gaps = 0
    for name, data in sorted(system.items()):
        extra = standalone[name]
        assert data["summary"]["num_statements"] == extra["summary"]["num_statements"]
        assert data["summary"]["num_branches"] == extra["summary"]["num_branches"]
        missing = set(data["missing_lines"]) - set(extra["executed_lines"])
        arcs = set(map(tuple, data["missing_branches"])) - set(
            map(tuple, extra["executed_branches"])
        )
        lines = data["summary"]["num_statements"]
        outcomes = data["summary"]["num_branches"]
        statements += lines
        branches += outcomes
        line_gaps += len(missing)
        branch_gaps += len(arcs)
        print(
            f"{name} {lines-len(missing)}/{lines} lines, "
            f"{outcomes-len(arcs)}/{outcomes} branch outcomes"
        )
        if missing or arcs:
            print(f"  missed lines {sorted(missing)}, missed arcs {sorted(arcs)}")
    print(
        f"Python facade {statements-line_gaps}/{statements} lines, "
        f"{branches-branch_gaps}/{branches} branch outcomes"
    )
    return not (line_gaps or branch_gaps)


def rust_files(name):
    report = json.loads(Path(f"{name}.json").read_text())
    return {file["filename"]: file for file in report["data"][0]["files"]}


def rust_lines(name):
    files = {}
    for record in Path(f"{name}.lcov").read_text().splitlines():
        if record.startswith("SF:"):
            lines = files[record[3:]] = {}
        elif record.startswith("DA:"):
            line, count = map(int, record[3:].split(","))
            lines[line] = count
    return files


def check_rust():
    wheel = rust_files("rust312")
    unit = rust_files("rust-unit")
    wheel_lines = rust_lines("rust312")
    unit_lines = rust_lines("rust-unit")
    assert set(wheel_lines) == set(wheel)
    assert {Path(path).name for path in wheel_lines} == {
        "python.rs",
        "lists.rs",
        "queues.rs",
        "logs.rs",
        "sqlite.rs",
        "python_runtime.rs",
    }
    unique_total = raw_total = raw_hit = generated = generated_hit = missed = (
        outcomes
    ) = branch_hits = 0
    for path, lines in sorted(wheel_lines.items()):
        summary = wheel[path]["summary"]
        source = Path(path).read_text().splitlines()
        macro_lines = {
            line for line in lines if source[line - 1].strip() == "#[pymethods]"
        }
        generated += len(macro_lines)
        generated_hit += sum(lines[line] > 0 for line in macro_lines)
        uncovered = {line for line, count in lines.items() if count == 0}
        # LCOV identifies a source line once. LLVM's summary can count several
        # expansions at the same location, including PyO3 method wrappers.
        assert lines
        unique_total += len(lines)
        raw_total += summary["lines"]["count"]
        raw_hit += summary["lines"]["covered"]
        unit_hits = {line for line, count in unit_lines.get(path, {}).items() if count}
        missing = uncovered - macro_lines - unit_hits
        missed += len(missing)

        # LLVM emits the same Rust branch for every monomorphization. Each
        # outcome is exercised when any instance takes it at this source span.
        taken = {}
        for report in (wheel[path], unit.get(path, {})):
            for start, col, end, end_col, yes, no, *_ in report.get("branches", []):
                span = (start, col, end, end_col)
                if report is not wheel[path] and span not in taken:
                    continue  # The native test may have branches of its own.
                old_yes, old_no = taken.get(span, (False, False))
                taken[span] = (old_yes or yes > 0, old_no or no > 0)
        branch_total = summary["branches"]["count"]
        assert 2 * len(taken) == branch_total, path
        outcomes += branch_total
        branch_hits += sum(sum(counts) for counts in taken.values())
        print(
            f"{Path(path).name} raw missed {sorted(uncovered)}, "
            f"generated-only lines {sorted(macro_lines)}, "
            f"first-party missed {sorted(missing)}"
        )
        for span, counts in sorted(taken.items()):
            if not all(counts):
                print(f"  missed branch at {span}: true={counts[0]}, false={counts[1]}")

    first_party = unique_total - generated
    print(f"Rust wheel raw {raw_hit}/{raw_total} lines")
    print(f"Unique wheel source locations {unique_total}")
    print(f"PyO3-generated-only attribution {generated_hit}/{generated} lines")
    print(
        f"Rust adapters {first_party-missed}/{first_party} first-party lines, "
        f"{branch_hits}/{outcomes} branch outcomes"
    )
    return not missed and branch_hits == outcomes


if __name__ == "__main__":
    python_ok = check_python()
    rust_ok = check_rust()
    raise SystemExit(0 if python_ok and rust_ok else 1)
