"""Derive a cargo test lane's totals from its individual result lines.

The release contract quotes the Rust suite totals, so a summary line is never
trusted on its own. Every total is recomputed from the top-level ``Running``
blocks in the log; a child test process prints its own ``test result:`` line
inside the parent block and is not a suite. The appended summary is accepted
only when it is the final non-empty line and exactly equals that derivation.

``cargo test --tests`` also runs the library target's harness. Its result line
comes first, so the appended summary names the library and integration suite
counts separately instead of presenting the library tests as integration tests.
"""

from __future__ import annotations

import argparse
import re
import sys
from dataclasses import dataclass
from pathlib import Path

RESULT = re.compile(
    r"^test result: (ok|FAILED)\. (\d+) passed; (\d+) failed; (\d+) ignored;"
)
SUMMARY = re.compile(
    r"^(?P<suites>\d+) suites?"
    r"(?: \((?P<library>\d+) library \+ (?P<integration>\d+) integration\))?"
    r", (?P<passed>\d+) passed, (?P<failed>\d+) failed, (?P<ignored>\d+) ignored$"
)
FAILURE = re.compile(r"^failures:$", re.M)


class EvidenceError(ValueError):
    """A cargo log that cannot back the displayed totals."""


@dataclass(frozen=True)
class Totals:
    suites: int
    passed: int
    failed: int
    ignored: int

    @property
    def zero_failed(self) -> bool:
        return self.failed == 0

    def as_dict(self) -> dict[str, int]:
        return {
            "suites": self.suites,
            "passed": self.passed,
            "failed": self.failed,
            "ignored": self.ignored,
        }


def nonempty(text: str) -> list[str]:
    return [line.rstrip() for line in text.splitlines() if line.strip()]


RUNNING = re.compile(r"^\s*Running\s+")


def blocks(text: str) -> list[list[str]]:
    """Split a cargo log at its top-level ``Running`` markers.

    A test can spawn another copy of the test binary (the migration child
    fixtures do), and that child prints its own ``test result:`` line inside
    the parent's block. Only the last result line in a block is the target's
    own suite; earlier lines belong to child processes and are not suites.
    """
    groups: list[list[str]] = []
    current: list[str] | None = None
    for line in text.splitlines():
        if RUNNING.match(line):
            if current is not None:
                groups.append(current)
            current = [line]
        elif current is not None:
            current.append(line)
    if current is not None:
        groups.append(current)
    return groups


def suite_results(text: str) -> list[Totals]:
    """One entry per top-level test target, in file order."""
    groups = blocks(text)
    if not groups:
        groups = [text.splitlines()]
    found: list[Totals] = []
    for number, group in enumerate(groups, 1):
        results = [match for line in group if (match := RESULT.match(line))]
        if not results:
            raise EvidenceError(f"top-level target {number} has no 'test result:' line")
        status, passed, failed, ignored = results[-1].groups()
        if status == "FAILED":
            raise EvidenceError(
                f"top-level target {number} failed: {passed} passed, {failed} failed"
            )
        found.append(Totals(1, int(passed), int(failed), int(ignored)))
    return found


def derive(text: str) -> Totals:
    results = suite_results(text)
    return Totals(
        len(results),
        sum(item.passed for item in results),
        sum(item.failed for item in results),
        sum(item.ignored for item in results),
    )


def summary_matches(line: str) -> bool:
    return SUMMARY.match(line) is not None


def parse_summary(line: str) -> tuple[Totals, tuple[int, int] | None]:
    match = SUMMARY.match(line)
    if not match:
        raise EvidenceError(f"not a cargo summary line: {line!r}")
    totals = Totals(
        *(int(match.group(name)) for name in ("suites", "passed", "failed", "ignored"))
    )
    note = (
        (int(match.group("library")), int(match.group("integration")))
        if match.group("library") is not None
        else None
    )
    return totals, note


def expected_summary(totals: Totals, tests_scope: bool, library: Totals | None) -> str:
    if tests_scope:
        if library is None:
            raise EvidenceError("--tests needs the library suite totals")
        if totals.suites < library.suites:
            raise EvidenceError("--tests has fewer suites than the library target")
        integration = totals.suites - library.suites
        return (
            f"{totals.suites} suites ({library.suites} library + "
            f"{integration} integration), {totals.passed} passed, "
            f"{totals.failed} failed, {totals.ignored} ignored"
        )
    unit = "suite" if totals.suites == 1 else "suites"
    return (
        f"{totals.suites} {unit}, {totals.passed} passed, "
        f"{totals.failed} failed, {totals.ignored} ignored"
    )


def validate(
    text: str,
    expected: Totals,
    *,
    tests_scope: bool = False,
    library: Totals | None = None,
) -> Totals:
    """Raise unless ``text`` derives to ``expected`` and carries one real summary."""
    stripped = nonempty(text)
    if not stripped:
        raise EvidenceError("the cargo log is empty")
    derived = derive(text)
    if derived != expected:
        raise EvidenceError(
            f"derived totals {derived.as_dict()} do not equal "
            f"the expected {expected.as_dict()}"
        )
    if FAILURE.search(text):
        raise EvidenceError("the cargo log contains a failures section")

    summaries = [line for line in stripped if summary_matches(line)]
    if not summaries:
        raise EvidenceError("the cargo log has no appended summary line")
    if len(summaries) > 1:
        raise EvidenceError(
            f"the cargo log has {len(summaries)} summary lines; exactly one is allowed"
        )
    if stripped[-1] != summaries[0]:
        raise EvidenceError("the summary line is not the final non-empty line")
    stated, note = parse_summary(summaries[0])
    if stated != derived:
        raise EvidenceError(
            f"the summary says {stated.as_dict()} but the result lines derive "
            f"{derived.as_dict()}"
        )
    if tests_scope:
        if library is None:
            raise EvidenceError("--tests validation needs the library totals")
        results = suite_results(text)
        if results[0] != library:
            raise EvidenceError(
                f"the first result line is {results[0].as_dict()}, not the "
                f"library target {library.as_dict()}"
            )
        if sum(1 for item in results if item == library) != 1:
            raise EvidenceError("the library target result is not unique")
        wanted_note = (library.suites, derived.suites - library.suites)
        if note != wanted_note:
            raise EvidenceError(
                f"the summary note is {note!r}, expected {wanted_note!r}: "
                "name the library and integration suite counts separately"
            )
        if (
            library.passed > derived.passed
            or library.ignored > derived.ignored
            or library.failed > derived.failed
        ):
            raise EvidenceError("the library totals exceed the derived totals")
    elif note is not None:
        raise EvidenceError("a non---tests lane cannot carry a library note")
    return derived


def append(
    path: Path,
    expected: Totals,
    *,
    tests_scope: bool = False,
    library: Totals | None = None,
) -> str:
    """Append the derived summary, refusing a log that already carries one."""
    text = path.read_text()
    stripped = nonempty(text)
    if stripped and summary_matches(stripped[-1]):
        raise EvidenceError(f"{path} already ends with a summary line")
    totals = derive(text)
    if totals != expected:
        raise EvidenceError(
            f"{path} derives {totals.as_dict()}, expected {expected.as_dict()}"
        )
    line = expected_summary(totals, tests_scope, library)
    path.write_text(text.rstrip() + "\n\n" + line + "\n")
    validate(path.read_text(), expected, tests_scope=tests_scope, library=library)
    return line


def totals_from_args(suites: int, passed: int, failed: int, ignored: int) -> Totals:
    return Totals(suites, passed, failed, ignored)


def self_test() -> int:
    """Prove the checker accepts a real log and rejects each mutation."""
    lib = Totals(1, 482, 0, 1)
    tests = Totals(3, 494, 0, 2)
    lib_log = (
        "     Running unittests src/lib.rs (target/release/deps/beaver_dict-abc)\n"
        "running 483 tests\n"
        "test dictionary::a ... ok\n"
        "test dictionary::b ... ignored\n"
        "running 1 test\n"
        "test migrate::child ... ok\n\n"
        "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 482 filtered out; finished in 0.01s\n\n"
        "test result: ok. 482 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 1.0s\n"
        + expected_summary(lib, False, None)
        + "\n"
    )
    tests_log = (
        "     Running unittests src/lib.rs (target/release/deps/beaver_dict-abc)\n"
        "test dictionary::a ... ok\n\n"
        "test result: ok. 482 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 1.0s\n"
        "     Running tests/list.rs (target/release/deps/list-abc)\n"
        "test list::a ... ok\n"
        "test list::b ... ignored\n\n"
        "test result: ok. 11 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.1s\n"
        "     Running tests/queue.rs (target/release/deps/queue-abc)\n"
        "test queue::a ... ok\n\n"
        "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.1s\n"
        + expected_summary(tests, True, lib)
        + "\n"
    )
    accepted = 0
    rejected = 0
    validate(lib_log, lib)
    accepted += 1
    validate(tests_log, tests, tests_scope=True, library=lib)
    accepted += 1

    edited = lib_log.replace("482 passed", "463 passed")
    appended = lib_log + "1 suite, 463 passed, 0 failed, 1 ignored\n"
    absent = lib_log.rsplit("\n", 2)[0] + "\n"
    removed_parent = lib_log.replace(
        "test result: ok. 482 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 1.0s\n",
        "",
    )
    removed_target = tests_log.replace(
        "     Running tests/queue.rs (target/release/deps/queue-abc)\n"
        "test queue::a ... ok\n\n"
        "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.1s\n",
        "",
    )
    mislabelled = tests_log.replace(
        "3 suites (1 library + 2 integration)", "3 integration suites"
    )
    failed = lib_log.replace(
        "test result: ok. 482 passed; 0 failed; 1 ignored",
        "test result: FAILED. 481 passed; 1 failed; 1 ignored",
    )
    extra_child = lib_log.replace(
        "test result: ok. 482 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 1.0s",
        "test result: ok. 482 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 1.0s\n"
        "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 482 filtered out; finished in 0.00s",
    )
    cases = [
        (edited, lib, False, None),
        (appended, lib, False, None),
        (absent, lib, False, None),
        (removed_parent, lib, False, None),
        (removed_target, tests, True, lib),
        (mislabelled, tests, True, lib),
        (failed, lib, False, None),
        (extra_child, lib, False, None),
    ]
    for text, totals, tests_scope, library in cases:
        try:
            validate(text, totals, tests_scope=tests_scope, library=library)
        except EvidenceError:
            rejected += 1
        else:
            raise SystemExit("cargo summary self-test accepted a mutated log")
    print(
        f"cargo summary self-test: {accepted} clean logs accepted, "
        f"{rejected} mutations rejected (child worker lines are not suites)"
    )
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check", type=Path)
    parser.add_argument("--append", type=Path)
    parser.add_argument("--self-test", action="store_true")
    parser.add_argument("--expect-suites", type=int)
    parser.add_argument("--expect-passed", type=int)
    parser.add_argument("--expect-failed", type=int, default=0)
    parser.add_argument("--expect-ignored", type=int)
    parser.add_argument(
        "--tests",
        action="store_true",
        help="the log came from cargo test --tests and includes the library target",
    )
    parser.add_argument("--library-suites", type=int, default=1)
    parser.add_argument("--library-passed", type=int)
    parser.add_argument("--library-ignored", type=int, default=0)
    args = parser.parse_args(argv)
    if args.self_test:
        return self_test()
    given = [
        args.expect_suites,
        args.expect_passed,
        args.expect_ignored,
    ]
    if any(value is None for value in given):
        parser.error(
            "--check/--append need the expected suite, passed and ignored totals"
        )
    expected = totals_from_args(
        args.expect_suites, args.expect_passed, args.expect_failed, args.expect_ignored
    )
    library = None
    if args.tests:
        if args.library_passed is None:
            parser.error("--tests needs --library-passed")
        library = totals_from_args(
            args.library_suites, args.library_passed, 0, args.library_ignored
        )
    target = args.check or args.append
    if target is None:
        parser.error("one of --check, --append or --self-test is required")
    try:
        if args.append:
            line = append(target, expected, tests_scope=args.tests, library=library)
        else:
            validate(
                target.read_text(),
                expected,
                tests_scope=args.tests,
                library=library,
            )
            line = nonempty(target.read_text())[-1]
    except EvidenceError as error:
        print(f"cargo evidence error: {error}", file=sys.stderr)
        return 1
    print(line)
    return 0


if __name__ == "__main__":
    sys.exit(main())
