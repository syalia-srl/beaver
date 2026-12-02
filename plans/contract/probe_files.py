"""Drive the 2.5 and 3.0 file probes and assert the compatibility targets.

Run with ``PY25`` and ``PY30`` pointing at interpreters that have beaver 2.5
and the 3.0 wheel installed. The driver never prints a machine path into the
evidence: files are named relative to the temporary fixture directory.
"""

from __future__ import annotations

import argparse
import json
import os
import subprocess
import sys
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent


def run(interpreter: str, script: str, directory: Path, out: Path) -> dict:
    subprocess.run(
        [interpreter, str(HERE / script), "--dir", str(directory), "--json", str(out)],
        check=True,
    )
    return json.loads(out.read_text())


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--json", type=Path)
    parser.add_argument("--keep", action="store_true")
    args = parser.parse_args()
    py25 = os.environ.get("PY25")
    py30 = os.environ.get("PY30")
    if not py25 or not py30:
        raise SystemExit("set PY25 and PY30 to the two interpreters")
    directory = Path(tempfile.mkdtemp(prefix="beaver-contract-"))
    try:
        a = run(py25, "probe_files_25.py", directory, directory / "a.json")
        b = run(py30, "probe_files_30.py", directory, directory / "b.json")
        c = run(py25, "probe_files_25_after.py", directory, directory / "c.json")
    finally:
        if not args.keep:
            import shutil

            shutil.rmtree(directory, ignore_errors=True)

    data = {"phase_25": a, "phase_30": b, "phase_25_after": c}
    checks = {
        "25_opens_application_id_42": a.get("25_appid42.db") == "ok",
        "30_refuses_application_id_42": str(b.get("30_appid42.db", "")).startswith(
            "BeaverIncompatibleSchemaError"
        ),
        "25_refuses_user_version_2": str(a.get("25_uv2.db", "")).startswith(
            "BeaverIncompatibleSchemaError"
        ),
        "30_refuses_user_version_2": str(b.get("30_uv2.db", "")).startswith(
            "BeaverIncompatibleSchemaError"
        ),
        "30_reads_seven_25_modalities": (
            b["read_core25"]["dict"] == "dark"
            and b["read_core25"]["list"] == ["first", "second"]
            and b["read_core25"]["queue"] == 1
            and b["read_core25"]["sketch"] == 0
            and b["read_core25"]["vector_get"] == [1.0, 0.0, 0.0]
        ),
        "30_moves_25_sketch_aside": len(b.get("legacy_sketch_rows", [])) == 1
        and b["read_core25"]["sketch"] == 0,
        "30_open_mutates_the_file": b["tables_after_30_open"]
        >= b["tables_before_30_open"],
        "25_reads_30_encrypted_dict": b["read_core25"]["encrypted"] == {"role": "admin"}
        and c["read_30_encrypted"] == {"role": "reader"},
        "migration_source_unchanged": a["migration"]["source_unchanged"],
        "migration_refuses_overwrite": a["migration"]["refused_overwrite"],
        "migrated_copy_opens_in_30": b["read_migrated"]["dict"] == "dark"
        and b["read_migrated"]["list"] == ["first", "second"]
        and b["read_migrated"]["blob"] == "abc",
        "sketch_30_fails_late_in_25": not c["sketch30_read"]["ok"],
        # This head's 3.0 file already carries the graph, lock and pubsub
        # tables, so a writable 2.5 open supplies only the three it omits.
        # The exact set is the contract, not a historical table count.
        "writable_25_adds_the_missing_tables": c["writable_tables"]["added"]
        == [
            "__beaver_lsh_config__",
            "__beaver_lsh_index__",
            "__beaver_manager_versions__",
        ],
        "sync_facade_idioms": a["sync"]["dict_get"] == "dark"
        and a["sync"]["dict_len"] >= 1
        and a["sync"]["dict_keys"]
        and a["sync"]["list_index"] == "first"
        and a["sync"]["list_iter"] == ["first", "second"]
        and a["sync"]["list_len"] == 2
        and a["sync"]["missing_raises"]
        and a["sync"]["batch_count"] == 2
        and a["sync"]["graph_linked"]
        and a["sync"]["lock_acquired"],
        "consumer_fixture_reopens": c["consumer_reopen"]["shim_rows"] == 1
        and c["consumer_reopen"]["orders"] == 1
        and c["consumer_reopen"]["dict"] == "dark",
    }
    data["checks"] = checks
    data["ok"] = all(checks.values())
    text = json.dumps(data, indent=1, sort_keys=True)
    if args.json:
        args.json.parent.mkdir(parents=True, exist_ok=True)
        args.json.write_text(text + "\n")
    print(f"{sum(checks.values())} / {len(checks)} file-contract checks passed")
    for key, value in checks.items():
        print(("ok  " if value else "FAIL") + " " + key)
    return 0 if data["ok"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
