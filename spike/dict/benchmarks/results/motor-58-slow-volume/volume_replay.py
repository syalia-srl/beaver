"""Run #58 process trials on a separate ext4 mount with runtime provenance."""

import argparse
import hashlib
import itertools
import json
import os
from pathlib import Path
import platform
import shutil
import sqlite3
import subprocess
import sys

from beaver_spike import _native
import processes


def digest(path):
    with open(path, "rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def mount(path):
    with open(path, "rb") as stream:
        fd = stream.fileno()
        info = Path(f"/proc/self/fdinfo/{fd}").read_text().splitlines()
        mount_id = int(
            next(line.split()[1] for line in info if line.startswith("mnt_id:"))
        )
        device = os.fstat(fd).st_dev
    return {"mount_id": mount_id, "device": f"{os.major(device)}:{os.minor(device)}"}


def find_mount(path):
    output = subprocess.check_output(
        ["findmnt", "-n", "-T", str(path), "-o", "ID,MAJ:MIN,FSTYPE,OPTIONS,TARGET"],
        text=True,
    )
    mount_id, device, filesystem, options, target = output.strip().split()
    return dict(
        mount_id=int(mount_id),
        device=device,
        filesystem=filesystem,
        options=options,
        target=target,
    )


def runtime(source, wheel):
    libraries = {
        Path(line.split()[-1]).resolve()
        for line in Path("/proc/self/maps").read_text().splitlines()
        if "/libsqlite3.so" in line
    }
    (sqlite_library,) = libraries
    for extension in (_native.__file__, __import__("_sqlite3").__file__):
        dependencies = subprocess.check_output(["ldd", extension], text=True)
        (dependency,) = [
            Path(line.split()[2]).resolve()
            for line in dependencies.splitlines()
            if "libsqlite3.so" in line
        ]
        assert dependency == sqlite_library
    with sqlite3.connect(":memory:") as conn:
        sqlite_source_id = conn.execute("SELECT sqlite_source_id()").fetchone()[0]
        compile_options = [row[0] for row in conn.execute("PRAGMA compile_options")]
    return dict(
        source=source,
        wheel_sha256=digest(wheel),
        extension_sha256=digest(_native.__file__),
        python=platform.python_version(),
        sqlite=sqlite3.sqlite_version,
        sqlite_source_id=sqlite_source_id,
        sqlite_library_sha256=digest(sqlite_library),
        compile_options=compile_options,
    )


def run_trial(args):
    control, workload, writers, readers, source, wheel = json.loads(args.trial)
    identity = runtime(source, wheel)
    expected = find_mount(args.volume)
    root = find_mount("/")
    assert expected.pop("target") == str(args.volume.resolve())
    root.pop("target")
    assert expected["filesystem"] == "ext4" and expected["device"] != root["device"]
    identity_mount = {}

    original_initialize = processes.initialize

    async def initialize(path, timeout):
        await original_initialize(path, timeout)
        identity_mount.update(mount(path))
        assert all(expected[key] == value for key, value in identity_mount.items())
        with sqlite3.connect(path) as connection:
            page_size = connection.execute("PRAGMA page_size").fetchone()[0]
            assert page_size == 4096
            identity_mount["page_size"] = page_size

    processes.initialize = initialize
    client = "sqlite" if control == "sqlite" else "beaver"
    row = processes.trial(
        args.directory, client, workload, writers, readers, 150, 32, 30
    )
    row.update(
        backend=control,
        runtime=identity,
        database=identity_mount,
        volume=expected,
        root=root,
        cpu_count=len(os.sched_getaffinity(0)),
        load_average=os.getloadavg(),
        volume_free_bytes=shutil.disk_usage(args.volume).free,
    )
    print(json.dumps(row))


def replay(args):
    controls = {
        "sqlite": (sys.executable, args.candidate_source, args.candidate_wheel),
        "beaver": (sys.executable, args.candidate_source, args.candidate_wheel),
        "parent": (args.parent_python, args.parent_source, args.parent_wheel),
    }
    permutations = list(itertools.permutations(controls))
    for repeat, order_index in enumerate((0, 3, 4, 5, 2, 1), 1):
        for workload, writers, readers in (
            ("reader", 0, 1),
            ("write", 2, 2),
            ("batch", 2, 2),
        ):
            for position, control in enumerate(permutations[order_index], 1):
                python, source, wheel = controls[control]
                spec = json.dumps([control, workload, writers, readers, source, wheel])
                output = subprocess.check_output(
                    [
                        python,
                        __file__,
                        str(args.volume),
                        str(args.directory),
                        "--trial",
                        spec,
                    ],
                    text=True,
                    timeout=240,
                )
                row = json.loads(output)
                print(
                    json.dumps(dict(repeat=repeat, position=position, **row)),
                    flush=True,
                )
                if row["failures"]:
                    raise SystemExit("Operation failures recorded in trial output")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("volume", type=Path)
    parser.add_argument("directory", type=Path)
    parser.add_argument("--parent-python")
    for side in ("parent", "candidate"):
        parser.add_argument(f"--{side}-source")
        parser.add_argument(f"--{side}-wheel")
    parser.add_argument("--trial", help=argparse.SUPPRESS)
    args = parser.parse_args()
    (run_trial if args.trial else replay)(args)
