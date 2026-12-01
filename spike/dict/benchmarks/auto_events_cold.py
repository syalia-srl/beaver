"""Cold-path automatic-event benchmark for one installed wheel.

The bus is never opened, so no automatic event row is written. This measures
what an ordinary mutation pays when nobody listens: 2.5 parsed and serialized
the event payload regardless, and the first 3.0 auto-events wheel did too. The
comparison script runs a parent wheel and a head wheel alternately and hashes
both inputs and outputs.

    python benchmarks/auto_events_cold.py --package beaver_spike \
      --artifact beaver_dict_spike-*.whl --label head --out head.jsonl

One JSON object per line; no host names, user names or database paths.
"""

import argparse
import asyncio
import hashlib
import importlib
import json
import platform
import sqlite3
import statistics
import time
from pathlib import Path


def digest_bytes(data):
    return hashlib.sha256(data).hexdigest()


def digest_file(path):
    if not path:
        return None
    return hashlib.sha256(Path(path).read_bytes()).hexdigest()


def percentile(values, fraction):
    values = sorted(values)
    return values[round((len(values) - 1) * fraction)]


def commit():
    try:
        import subprocess

        return subprocess.run(
            ["git", "rev-parse", "HEAD"],
            capture_output=True,
            text=True,
            check=True,
        ).stdout.strip()
    except Exception:
        return "unknown"


async def run(args):
    module = importlib.import_module(args.package)
    payload = "x" * args.bytes
    value = {"payload": payload}
    payload_sha256 = digest_bytes(payload.encode())
    path = Path(args.database)
    if path.exists():
        path.unlink()
    db = module.AsyncBeaverDB(path)
    await db.connect()
    lines = []
    try:
        lines.append(
            {
                "case": "provenance",
                "label": args.label,
                "package": args.package,
                "version": getattr(module, "__version__", "unknown"),
                "artifact": Path(args.artifact).name if args.artifact else None,
                "artifact_sha256": digest_file(args.artifact),
                "commit": args.commit or commit(),
                "python": platform.python_version(),
                "sqlite": sqlite3.sqlite_version,
                "platform": f"{platform.system().lower()}-{platform.machine()}",
                "bytes": args.bytes,
                "payload_sha256": payload_sha256,
                "iterations": args.iterations,
            }
        )

        # A dict stores the large value; its event payload is only the key.
        dictionary = db.dict("cold")
        samples = []
        for index in range(args.iterations):
            started = time.perf_counter()
            await dictionary.set(f"k{index}", value)
            samples.append((time.perf_counter() - started) * 1_000)
        lines.append(case_line("dict_set_cold", samples, args, payload_sha256))

        # A log's automatic event payload carries the whole value. This is the
        # duplicate parse the cold path must not pay.
        log = db.log("cold")
        samples = []
        for index in range(args.iterations):
            started = time.perf_counter()
            await log.log(value)
            samples.append((time.perf_counter() - started) * 1_000)
        lines.append(case_line("log_log_cold", samples, args, payload_sha256))

        # A channel publish likewise includes the value in its event payload.
        channel = db.channel("cold")
        samples = []
        for index in range(args.iterations):
            started = time.perf_counter()
            await channel.publish(value)
            samples.append((time.perf_counter() - started) * 1_000)
        lines.append(case_line("channel_publish_cold", samples, args, payload_sha256))

        assert await log.count() == args.iterations
        with sqlite3.connect(path) as connection:
            events = connection.execute(
                "SELECT count(*) FROM __beaver_pubsub_log__"
                " WHERE channel_name LIKE '__events_%'"
            ).fetchone()[0]
        assert events == 0, f"cold path wrote {events} event rows"
    finally:
        await db.close()
    return lines


def case_line(case, samples, args, payload_sha256):
    elapsed = sum(samples) / 1_000
    return {
        "case": case,
        "label": args.label,
        "operations": args.iterations,
        "payload_bytes": args.bytes,
        "payload_sha256": payload_sha256,
        "seconds": elapsed,
        "per_second": args.iterations / elapsed,
        "p50_ms": percentile(samples, 0.50),
        "p95_ms": percentile(samples, 0.95),
        "median_ms": statistics.median(samples),
    }


def parse_args():
    parser = argparse.ArgumentParser()
    parser.add_argument("--package", required=True)
    parser.add_argument("--artifact")
    parser.add_argument("--label", required=True)
    parser.add_argument("--commit")
    parser.add_argument("--database", required=True)
    parser.add_argument("--out", required=True)
    parser.add_argument("--bytes", type=int, default=256 * 1024)
    parser.add_argument("--iterations", type=int, default=100)
    return parser.parse_args()


def main():
    args = parse_args()
    lines = asyncio.run(run(args))
    out = Path(args.out)
    out.write_text("".join(json.dumps(line) + "\n" for line in lines))
    for line in lines:
        print(json.dumps(line), flush=True)


if __name__ == "__main__":
    main()
