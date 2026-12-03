"""Validate the public replay rows without importing either wheel."""

from collections import Counter
import itertools
import json
from pathlib import Path
import sys


def verify(rows):
    assert len(rows) == 54
    reference = rows[0]
    workloads = (("reader", 0, 1, 0), ("write", 2, 2, 300), ("batch", 2, 2, 9600))
    revisions = {
        "parent": "c93d484bd03e23ce88c1686427c7b07902decc94",
        "beaver": "acaaeb816997141c0e191e4bc6d69ff1bbe2d945",
        "sqlite": "acaaeb816997141c0e191e4bc6d69ff1bbe2d945",
    }
    orders = list(itertools.permutations(("sqlite", "beaver", "parent")))
    identities = {}
    seen = iter(rows)
    for repeat, order_index in enumerate((0, 3, 4, 5, 2, 1), 1):
        for workload, writers, readers, mutations in workloads:
            for position, backend in enumerate(orders[order_index], 1):
                row = next(seen)
                assert (row["repeat"], row["position"], row["backend"]) == (
                    repeat,
                    position,
                    backend,
                )
                assert (row["workload"], row["writers"], row["readers"]) == (
                    workload,
                    writers,
                    readers,
                )
                assert (
                    row["operations_per_worker"],
                    row["batch_size"],
                    row["timeout_s"],
                ) == (150, 32, 30)
                assert (row["journal"], row["synchronous"], row["integrity_check"]) == (
                    "wal",
                    2,
                    "ok",
                )
                assert (
                    not row["failures"]
                    and row["verified_writes"]
                    == row["confirmed_mutation_rows"]
                    == mutations
                )
                assert row["confirmed_counter"] == 0
                expected_roles = Counter(
                    {
                        role: 150 * count
                        for role, count in ((workload, writers), ("reader", readers))
                        if count
                    }
                )
                assert row["operations_by_role"] == expected_roles
                assert row["acknowledged"] == sum(expected_roles.values())
                assert len(row["workers"]) == writers + readers
                for index, worker in enumerate(row["workers"]):
                    assert (worker["index"], worker["role"]) == (
                        index,
                        workload if index < writers else "reader",
                    )
                    assert (
                        not worker["errors"]
                        and worker["acknowledged"] == len(worker["attempts"]) == 150
                    )
                    assert all(
                        attempt["ok"] and attempt["duration_ns"] > 0
                        for attempt in worker["attempts"]
                    )
                assert (
                    row["volume"] == reference["volume"]
                    and row["root"] == reference["root"]
                )
                assert row["volume"]["filesystem"] == "ext4"
                assert row["volume"]["device"] != row["root"]["device"]
                assert row["volume"]["mount_id"] != row["root"]["mount_id"]
                assert row["database"]["page_size"] == 4096
                for key in ("device", "mount_id"):
                    assert row["database"][key] == row["volume"][key]
                identity = row["runtime"]
                assert identity["source"] == revisions[backend]
                assert identity == identities.setdefault(backend, identity)
                for key in (
                    "python",
                    "sqlite",
                    "sqlite_source_id",
                    "sqlite_library_sha256",
                    "compile_options",
                ):
                    assert identity[key] == reference["runtime"][key]
    assert identities["beaver"] == identities["sqlite"]
    assert identities["beaver"]["wheel_sha256"] != identities["parent"]["wheel_sha256"]


if __name__ == "__main__":
    rows = [json.loads(line) for line in Path(sys.argv[1]).read_text().splitlines()]
    verify(rows)
    print(
        f"{len(rows)} trials, {sum(row['acknowledged'] for row in rows)} calls, "
        f"{sum(row['verified_writes'] for row in rows)} verified mutations"
    )
