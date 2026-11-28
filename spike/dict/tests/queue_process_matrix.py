"""Contend one queue file from independent raw SQLite, Rust and Python processes.

Set BEAVER_PROCESS_BIN to the compiled multiprocess test binary.
"""

import asyncio
import os
import sqlite3
import subprocess
import sys
import tempfile
import time
from pathlib import Path

from beaver_spike import AsyncBeaverDB

PEER = Path(__file__).with_name("queue_client_peer.py")
RUST = Path(os.environ["BEAVER_PROCESS_BIN"])
PYTHON = sys.executable
COUNT = 40


def wait_for(path, timeout=20):
    deadline = time.monotonic() + timeout
    while not path.exists():
        if time.monotonic() > deadline:
            raise AssertionError(f"timed out waiting for {path}")
        time.sleep(0.01)


def launch(arguments, **environment):
    env = {**os.environ, **{key: str(value) for key, value in environment.items()}}
    return subprocess.Popen(arguments, env=env)


def rust_worker(directory, role, ident):
    return launch(
        [str(RUST), "--ignored", "--exact", "process_worker", "--nocapture"],
        BEAVER_PROCESS_DIR=directory,
        BEAVER_PROCESS_ROLE=role,
        BEAVER_PROCESS_ID=ident,
    )


def peer(directory, role, ident, count, *extra):
    return launch(
        [
            PYTHON,
            str(PEER),
            "--db",
            str(Path(directory) / "shared.db"),
            "--queue",
            "race",
            "--role",
            role,
            "--id",
            ident,
            "--count",
            str(count),
            *extra,
        ]
    )


def finish(process, timeout=40):
    assert process.wait(timeout=timeout) == 0, f"worker exited {process.returncode}"


async def seed(path, items=()):
    async with AsyncBeaverDB(str(path)) as db:
        queue = db.queue("race")
        for data, priority in items:
            await queue.put(data, priority)


def contention(directory):
    directory = Path(directory)
    asyncio.run(seed(directory / "shared.db"))
    workers = [
        peer(
            directory,
            "produce",
            "py",
            COUNT,
            "--ready",
            str(directory / "ready-py-produce"),
        ),
        rust_worker(directory, "queue-put", 1),
        rust_worker(directory, "queue-put", 2),
        peer(
            directory,
            "raw-produce",
            "raw",
            COUNT,
            "--ready",
            str(directory / "ready-raw"),
        ),
        peer(
            directory,
            "consume",
            "py",
            2 * COUNT,
            "--timeout",
            "30",
            "--output",
            str(directory / "delivered-py"),
            "--ready",
            str(directory / "ready-py-consume"),
        ),
        rust_worker(directory, "queue-get", 3),
        rust_worker(directory, "queue-get", 4),
    ]
    ready = [
        directory / "ready-py-produce",
        directory / "ready-1",
        directory / "ready-2",
        directory / "ready-raw",
        directory / "ready-py-consume",
        directory / "ready-3",
        directory / "ready-4",
    ]
    for marker in ready:
        wait_for(marker)
    (directory / "start").write_text("", encoding="utf-8")
    for worker in workers:
        finish(worker)

    delivered = (directory / "delivered-py").read_text(encoding="utf-8").splitlines()
    for ident in (3, 4):
        delivered.extend(
            (directory / f"delivered-{ident}").read_text(encoding="utf-8").splitlines()
        )
    expected = sorted(
        [f"py:{index}" for index in range(COUNT)]
        + [f"1:{index}" for index in range(COUNT)]
        + [f"2:{index}" for index in range(COUNT)]
        + [f"raw:{index}" for index in range(COUNT)]
    )
    assert sorted(delivered) == expected, (
        len(delivered),
        len(set(delivered)),
        set(expected) - set(delivered),
    )
    with sqlite3.connect(directory / "shared.db") as connection:
        remaining = connection.execute(
            "SELECT count(*) FROM __beaver_priority_queues__ WHERE queue_name='race'"
        ).fetchone()[0]
    assert remaining == 0
    return len(delivered)


def crash_recovery(directory):
    directory = Path(directory)
    path = directory / "crash.db"
    asyncio.run(seed(path, [("committed", 0.0)]))
    holder = launch(
        [
            PYTHON,
            str(PEER),
            "--db",
            str(path),
            "--queue",
            "race",
            "--role",
            "hold",
            "--ready",
            str(directory / "hold-ready"),
        ]
    )
    wait_for(directory / "hold-ready")
    consumer = launch(
        [
            PYTHON,
            str(PEER),
            "--db",
            str(path),
            "--queue",
            "race",
            "--role",
            "consume",
            "--count",
            "1",
            "--timeout",
            "30",
            "--output",
            str(directory / "kill-delivered"),
            "--ready",
            str(directory / "kill-ready"),
        ]
    )
    wait_for(directory / "kill-ready")
    time.sleep(0.3)
    assert consumer.poll() is None, "consumer returned while the writer was held"
    holder.kill()
    assert holder.wait(timeout=10) != 0
    finish(consumer, timeout=20)
    delivered = (directory / "kill-delivered").read_text(encoding="utf-8").splitlines()
    assert delivered == ["committed"], delivered
    with sqlite3.connect(path) as connection:
        assert connection.execute("PRAGMA integrity_check").fetchone()[0] == "ok"
        rows = connection.execute(
            "SELECT data FROM __beaver_priority_queues__"
        ).fetchall()
    assert rows == [], rows
    return len(delivered)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as root:
        race = Path(root) / "race"
        crash = Path(root) / "crash"
        race.mkdir()
        crash.mkdir()
        delivered = contention(race)
        recovered = crash_recovery(crash)
    print(
        f"{delivered} items accounted for across raw SQLite, Rust and Python; "
        f"{recovered} committed item recovered after killing a writer"
    )
