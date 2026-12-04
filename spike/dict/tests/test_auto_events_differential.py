"""Run the automatic-event oracle against installed 2.5 and the 3.0 wheel.

Each side runs in its own clean interpreter: the released oracle in the
``beaver-db==2.5.0`` process and the candidate in this wheel's process. The
probe asserts the distribution it loaded, so the same interpreter cannot be
mistaken for both sides.
"""

import json
import subprocess
import sys
from pathlib import Path

import pytest

import reference25

PROBE = Path(__file__).parents[3] / "plans" / "contract" / "probe_auto_events.py"
RECORDED_DIFFERENCES = {}


def run_probe(python, impl, destination):
    completed = subprocess.run(
        [
            python,
            "-E",
            "-s",
            str(PROBE),
            "--impl",
            impl,
            "--json",
            str(destination),
        ],
        capture_output=True,
        text=True,
    )
    if completed.returncode != 0:
        raise AssertionError(
            f"auto-event probe {impl} failed: {completed.stdout}\n"
            f"{completed.stderr}"
        )
    return json.loads(destination.read_text())


@pytest.fixture(scope="module")
def oracles(tmp_path_factory):
    released = reference25.interpreter()
    if released is None:
        pytest.skip("the differential lane needs beaver-db==2.5.0")
    root = tmp_path_factory.mktemp("auto-events")
    return (
        run_probe(released, "25", root / "25.json"),
        run_probe(sys.executable, "30", root / "30.json"),
    )


def signature(case):
    return [
        (
            event["channel"],
            event["event"],
            event["payload"],
            event["id_hex"],
            event["timestamp_float"],
        )
        for event in case["events"]
    ]


def test_oracle_matrix_matches(oracles):
    reference, wheel = oracles
    left = {case["name"]: case for case in reference["cases"]}
    right = {case["name"]: case for case in wheel["cases"]}
    assert set(left) == set(right)
    assert len(left) == 72

    differences = []
    for name in left:
        for event in left[name]["events"] + right[name]["events"]:
            assert event["id_hex"], (name, event)
            assert event["timestamp_float"], (name, event)
        if signature(left[name]) != signature(right[name]) or (
            left[name]["error"] is None
        ) != (right[name]["error"] is None):
            differences.append(name)

    assert set(differences) == set(RECORDED_DIFFERENCES), differences
    missing = left["vectors.delete.missing"]
    assert [event["event"] for event in missing["events"]] == ["delete"]
    assert missing["events"][0]["payload"] == {"id": "missing"}
    assert missing["error"] is None
    assert signature(right["vectors.delete.missing"]) == signature(missing)
    assert right["vectors.delete.missing"]["error"] is None


def test_failed_calls_are_failures_on_both_sides(oracles):
    reference, wheel = oracles
    left = {case["name"]: case for case in reference["cases"]}
    right = {case["name"]: case for case in wheel["cases"]}
    for name in left:
        if left[name]["failed"]:
            assert left[name]["error"] is not None, name
            assert right[name]["error"] is not None, name
