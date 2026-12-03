"""Require a fresh export probe with every expected check passing.

The self-test mutates a valid document and proves each mutation is rejected.
"""

from __future__ import annotations

import argparse
import json
import tempfile
import time
from pathlib import Path

# The complete check set. probe_exports.py imports this constant, so adding a
# check there without updating the gate is a failing test, not a silent pass.
CHECKS = {
    "installed_client_has_no_secret",
    "main_client_has_secret",
    "installed_exports_13",
    "main_exports_13",
    "star_matches_all",
    "wheel_exports_three",
}
REQUIRED_KEYS = {"checks", "ok", "installed", "main", "wheel"}


def validate(path: Path, rc: int, since: float | None = None) -> list[str]:
    """Return the reasons the export lane may not pass; empty means pass."""
    problems: list[str] = []
    if not path.exists():
        return [f"{path} does not exist (the probe crashed before writing it)"]
    if path.stat().st_size == 0:
        return [f"{path} is empty"]
    if since is not None and path.stat().st_mtime + 1 < since:
        problems.append(
            f"{path} is stale: mtime {path.stat().st_mtime:.0f} < run start {since:.0f}"
        )
    try:
        data = json.loads(path.read_text())
    except json.JSONDecodeError as exc:
        return problems + [f"{path} is not JSON: {exc}"]
    if not isinstance(data, dict):
        return problems + [f"{path} is not a JSON object"]
    missing_keys = sorted(REQUIRED_KEYS - set(data))
    if missing_keys:
        problems.append(f"missing top-level keys: {missing_keys}")
        return problems
    checks = data["checks"]
    if not isinstance(checks, dict):
        return problems + ["checks is not an object"]
    if set(checks) != CHECKS:
        missing = sorted(CHECKS - set(checks))
        extra = sorted(set(checks) - CHECKS)
        problems.append(f"check set differs: missing {missing}, unexpected {extra}")
    bad_types = sorted(
        key for key, value in checks.items() if not isinstance(value, bool)
    )
    if bad_types:
        problems.append(f"non-boolean checks: {bad_types}")
    if not isinstance(data["ok"], bool):
        problems.append("ok is not a boolean")
    elif data["ok"] != all(checks.values()):
        problems.append("ok does not equal all(checks.values())")

    failures = {key for key, value in checks.items() if value is not True}
    if failures:
        problems.append(f"failed checks: {sorted(failures)}")
    if rc != 0:
        problems.append(f"exit code {rc}, expected 0")
    return problems


def _fixture(**overrides) -> dict:
    checks = {name: True for name in CHECKS}
    checks.update(overrides)
    return {
        "checks": checks,
        "ok": all(checks.values()),
        "installed": {},
        "main": {},
        "wheel": {},
    }


def self_test() -> int:
    """Mutate a valid document and prove the gate rejects each mutation."""
    cases: list[tuple[str, Path | None, int, float | None, bool]] = []
    with tempfile.TemporaryDirectory(prefix="beaver-export-gate-") as tmp:
        root = Path(tmp)
        now = time.time()

        def write(name: str, payload) -> Path:
            path = root / name
            path.write_text(
                payload if isinstance(payload, str) else json.dumps(payload)
            )
            return path

        all_green = _fixture(wheel_exports_three=True)
        sole = _fixture(wheel_exports_three=False)
        extra = _fixture(installed_exports_13=False, wheel_exports_three=False)
        different = _fixture(installed_exports_13=False, wheel_exports_three=True)
        missing = _fixture()
        del missing["checks"]["wheel_exports_three"]
        additional = _fixture()
        additional["checks"]["a_new_check"] = True
        non_bool = _fixture()
        non_bool["checks"]["wheel_exports_three"] = "no"
        inconsistent = _fixture()
        inconsistent["ok"] = False

        cases = [
            ("all green", write("green.json", all_green), 0, now, True),
            ("missing wheel export", write("sole.json", sole), 1, now, False),
            ("extra failure", write("extra.json", extra), 1, now, False),
            ("different failure", write("different.json", different), 1, now, False),
            ("missing check", write("missing.json", missing), 1, now, False),
            ("additional check", write("additional.json", additional), 0, now, False),
            ("non-boolean check", write("nonbool.json", non_bool), 1, now, False),
            ("ok inconsistency", write("ok.json", inconsistent), 1, now, False),
            ("rc mismatch", write("rc.json", all_green), 1, now, False),
            ("crash rc", write("crash.json", sole), 2, now, False),
            ("malformed json", write("bad.json", "{not json"), 1, now, False),
            ("empty file", write("empty.json", ""), 1, now, False),
            ("stale file", write("stale.json", sole), 1, now + 60, False),
            ("missing file", root / "absent.json", 1, now, False),
        ]
        rejected = 0
        for label, path, rc, since, should_pass in cases:
            problems = validate(path, rc, since) if path is not None else []
            passed = not problems
            ok = passed == should_pass
            print(
                f"{'ok  ' if ok else 'FAIL'} {label}: {'pass' if passed else 'rejected'}"
            )
            if ok:
                rejected += 1
            else:
                print(
                    f"     expected {'pass' if should_pass else 'reject'}; {problems}"
                )
        print(
            f"export gate self-test: {rejected}/{len(cases)} cases behave as expected"
        )
        return 0 if rejected == len(cases) else 1


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--json", type=Path)
    parser.add_argument("--rc", type=int)
    parser.add_argument("--since", type=float)
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args()
    if args.self_test:
        return self_test()
    if args.json is None or args.rc is None:
        parser.error("--json and --rc are required unless --self-test is given")
    problems = validate(args.json, args.rc, args.since)
    if problems:
        for problem in problems:
            print(f"FAIL {problem}")
        return 1
    print(
        f"export gate: {args.json.name} fresh, complete check set, "
        f"failures {'none' if args.rc == 0 else KNOWN_FAILURE + ' only'}"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
