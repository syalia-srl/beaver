"""Summarize process trials, keeping tail latency separate from throughput."""

import argparse
import collections
import itertools
import json
import statistics
from pathlib import Path


def distribution(values):
    return {
        "median": statistics.median(values),
        "stdev": statistics.pstdev(values),
        "min": min(values),
        "max": max(values),
    }


def writer_fairness(trial):
    workers = [worker for worker in trial["workers"] if worker["role"] != "reader"]
    if len(workers) < 2:
        return None
    # Compare completions while every writer still has work, since fixed
    # workloads finish with identical success counts in an error-free trial.
    start = max(worker["started_ns"] for worker in workers)
    end = min(worker["finished_ns"] for worker in workers)
    finishes = []
    counts = []
    for worker in workers:
        count = 0
        for attempt in worker["attempts"]:
            finish = attempt["start_ns"] + attempt["duration_ns"]
            if attempt["ok"] and start <= finish <= end:
                finishes.append((finish, worker["index"]))
                count += 1
        counts.append(count)
    # This measures progress skew and clumping, not FIFO admission.
    runs = [
        sum(1 for _ in group)
        for _, group in itertools.groupby(i for _, i in sorted(finishes))
    ]
    total = sum(counts)
    return {
        "minimum_progress_share": min(counts) / total if total else 0,
        "max_consecutive_completions": max(runs, default=0),
        "overlap_ms": max(0, end - start) / 1e6,
    }


def summarize(trials):
    groups = collections.defaultdict(list)
    for trial in trials:
        key = (trial["workload"], trial["writers"], trial["readers"], trial["backend"])
        groups[key].append(trial)
    for (workload, writers, readers, backend), group in sorted(groups.items()):
        role = workload
        summary = dict(
            backend=backend,
            workload=workload,
            writers=writers,
            readers=readers,
            trials=len(group),
            confirmed_writes=sum(t["verified_writes"] for t in group),
            errors=dict(
                sum(
                    (collections.Counter(t["failures"]) for t in group),
                    collections.Counter(),
                )
            ),
            operations_s=distribution([t["operations_s"] for t in group]),
            writes_s=distribution([t["writes_s"] for t in group]),
            latency_ms={
                worker_role: {
                    percentile: distribution(
                        [t["latency_ms"][worker_role][percentile] for t in group]
                    )
                    for percentile in ("p50", "p95", "p99")
                }
                for worker_role in sorted({role, "reader"} if readers else {role})
                if all(worker_role in t["latency_ms"] for t in group)
            },
        )
        fairness = [writer_fairness(t) for t in group]
        if all(fairness):
            summary["writer_fairness"] = {
                metric: distribution([row[metric] for row in fairness])
                for metric in fairness[0]
            }
        yield summary


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("trials", type=Path)
    args = parser.parse_args()
    with args.trials.open() as stream:
        for summary in summarize(map(json.loads, stream)):
            print(json.dumps(summary))
