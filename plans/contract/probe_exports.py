"""Compare the installed 2.5 exports, main 2.5 and the 3.0 wheel."""

from __future__ import annotations

import argparse
import json
import os
import subprocess
import tempfile
from pathlib import Path

from check_exports import CHECKS

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]


def run(
    interpreter: str, package: str, out: Path, pythonpath: str | None = None
) -> dict:
    env = dict(os.environ)
    if pythonpath:
        env["PYTHONPATH"] = pythonpath
    else:
        env.pop("PYTHONPATH", None)
    subprocess.run(
        [
            interpreter,
            str(HERE / "probe_exports_one.py"),
            "--package",
            package,
            "--json",
            str(out),
        ],
        check=True,
        cwd=out.parent,
        env=env,
    )
    return json.loads(out.read_text())


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--json", type=Path)
    args = parser.parse_args()
    py25 = os.environ.get("PY25")
    py30 = os.environ.get("PY30")
    if not py25 or not py30:
        raise SystemExit("set PY25 and PY30")
    work = Path(tempfile.mkdtemp(prefix="beaver-exports-"))
    try:
        installed = run(py25, "beaver", work / "i.json")
        main25 = run(py25, "beaver", work / "m.json", str(ROOT))
        wheel = run(py30, "beaver", work / "w.json")
    finally:
        import shutil

        shutil.rmtree(work, ignore_errors=True)
    for label, side, expected in (
        ("PY25 installed", installed, "2.5.0"),
        ("PY25 main", main25, "2.5.0"),
    ):
        if side["version"] != expected:
            raise SystemExit(f"{label} is {side['version']}, not {expected}")
        if not side.get("client_present"):
            raise SystemExit(f"{label} does not ship beaver.client")
    if wheel["version"] == "2.5.0":
        raise SystemExit(f"PY30 is beaver-db 2.5.0, not the wheel")
    if wheel.get("client_present"):
        raise SystemExit("the wheel unexpectedly ships beaver.client")
    if "site-packages" not in Path(installed["file"]).parts:
        raise SystemExit(f"PY25 installed module is {installed['file']}")
    if "site-packages" not in Path(wheel["file"]).parts:
        raise SystemExit(f"PY30 module is {wheel['file']}")
    checks = {
        "installed_client_has_no_secret": installed["client_dict_has_secret"] is False,
        "main_client_has_secret": main25["client_dict_has_secret"] is True,
        "installed_exports_13": len(installed["all"]) == 13,
        "main_exports_13": len(main25["all"]) == 13,
        "star_matches_all": sorted(installed["star"]) == sorted(installed["all"]),
        "wheel_exports_three": {
            "AsyncBeaverVectors",
            "AsyncSketchBatch",
            "VectorHit",
        }
        <= set(wheel["all"])
        and {
            "AsyncBeaverVectors",
            "AsyncSketchBatch",
            "VectorHit",
        }
        <= set(wheel["public_classes"]),
    }
    data = {
        "installed": {
            k: installed[k] for k in ("version", "all", "client_dict_has_secret")
        },
        "main": {k: main25[k] for k in ("version", "all", "client_dict_has_secret")},
        "wheel": {
            k: wheel[k]
            for k in (
                "version",
                "all",
                "missing_from_all",
                "not_imported",
                "star_missing_from_all",
            )
        },
        "checks": checks,
        "ok": all(checks.values()),
    }
    # The evidence gate (check_exports.py) owns the complete check set. Keep the
    # two in step: adding a check here without adding it there fails the lane.
    if set(checks) != CHECKS:
        raise SystemExit(
            f"probe check set {sorted(checks)} != gate check set {sorted(CHECKS)}"
        )
    text = json.dumps(data, indent=1, sort_keys=True)
    if args.json:
        args.json.write_text(text + "\n")
    print(f"{sum(checks.values())} / {len(checks)} export checks passed")
    for key, value in checks.items():
        print(("ok  " if value else "FAIL") + " " + key)
    return 0 if data["ok"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
