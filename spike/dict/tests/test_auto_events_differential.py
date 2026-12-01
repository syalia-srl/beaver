"""Run the automatic-event oracle against installed 2.5 and the 3.0 wheel."""

import asyncio
import importlib.util
from pathlib import Path

import pytest


PROBE = Path(__file__).parents[3] / "plans" / "contract" / "probe_auto_events.py"
RECORDED_DIFFERENCES = {
    "vectors.delete.missing": (
        "2.5 deleted a missing vector and emitted `delete`; 3.0's port raises"
        " Error::Missing, so the operation has no event (vectors contract)."
    )
}


def load_probe():
    pytest.importorskip("beaver")
    spec = importlib.util.spec_from_file_location("probe_auto_events", PROBE)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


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


@pytest.mark.asyncio
async def test_oracle_matrix_matches_except_recorded_deviations():
    probe = load_probe()
    reference = await probe.main("25", set())
    wheel = await probe.main("30", set())
    left = {case["name"]: case for case in reference["cases"]}
    right = {case["name"]: case for case in wheel["cases"]}
    assert set(left) == set(right)
    assert len(left) == 60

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
    assert right["vectors.delete.missing"]["events"] == []
    assert right["vectors.delete.missing"]["error"] == "KeyError"


@pytest.mark.asyncio
async def test_failed_calls_are_failures_on_both_sides():
    probe = load_probe()
    reference = await probe.main("25", set())
    wheel = await probe.main("30", set())
    left = {case["name"]: case for case in reference["cases"]}
    right = {case["name"]: case for case in wheel["cases"]}
    for name in left:
        if left[name]["failed"]:
            assert left[name]["error"] is not None, name
            assert right[name]["error"] is not None, name
