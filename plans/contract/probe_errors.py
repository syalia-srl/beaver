"""Merge the observed shapes from both lines and assert the documented cells."""

from __future__ import annotations

import argparse
import json
import os
import subprocess
from pathlib import Path

HERE = Path(__file__).resolve().parent


def run(interpreter: str, script: str, out: Path) -> dict:
    subprocess.run([interpreter, str(HERE / script), "--json", str(out)], check=True)
    return json.loads(out.read_text())


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--json", type=Path)
    args = parser.parse_args()
    py25 = os.environ.get("PY25")
    py30 = os.environ.get("PY30")
    if not py25 or not py30:
        raise SystemExit("set PY25 and PY30")
    work = Path(__file__).with_suffix(".tmp")
    work.mkdir(exist_ok=True)
    try:
        a = run(py25, "probe_errors_25.py", work / "a.json")
        b = run(py30, "probe_errors_30.py", work / "b.json")
    finally:
        for child in work.glob("*.json"):
            child.unlink()
        work.rmdir()
    checks = {
        "25_load_partial": a["load"].get("count_after") == 1,
        "25_six_loads_partial": all(
            item.get("count_after") == 1 for item in a["loads"].values()
        ),
        "30_six_loads_atomic": all(
            item.get("count_after") == 0 for item in b["loads"].values()
        ),
        "30_load_atomic": b["load"].get("count_after") == 0,
        "25_sketch_count_zero": a["sketch_count_missing"]["value"] == 0,
        "25_sketch_clear_none": a["sketch_clear_missing"]["value"] is None,
        "30_sketch_count_zero": b["sketch_count_missing"]["value"] == 0,
        "30_sketch_clear_none": b["sketch_clear_missing"]["value"] is None,
        "25_near_unknown_empty": a["vectors_near_unknown"]["value"] == [],
        "30_near_unknown_empty": b["vectors_near_unknown"]["ok"]
        and b["vectors_near_unknown"]["value"][0] == [],
        "both_wrong_dim_valueerror": (
            not a["vectors_near_wrong_dim"]["ok"]
            and not b["vectors_near_wrong_dim"]["ok"]
        ),
        "30_synchronous_normal": b["synchronous"] == 1,
        "25_has_synchronous": a["synchronous"] is False,
        "25_secret_value_type": a["secret"]["fields"] == ["hash", "salt"]
        and a["secret"]["matches_string"]
        and a["secret"]["rejects_other"]
        and a["secret"]["str"] == "********",
    }
    data = {"phase_25": a, "phase_30": b, "checks": checks, "ok": all(checks.values())}
    text = json.dumps(data, indent=1, sort_keys=True)
    if args.json:
        args.json.write_text(text + "\n")
    print(f"{sum(checks.values())} / {len(checks)} shape checks passed")
    for key, value in checks.items():
        print(("ok  " if value else "FAIL") + " " + key)
    return 0 if data["ok"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
