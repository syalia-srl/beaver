#!/usr/bin/env python3
"""Discriminate the OpenTelemetry bound without asking a resolver.

The known-bad pair is FastAPI 0.165.1 with opentelemetry-api 1.46.0: the first
HTTP request logs a TypeError from FastAPI's telemetry and uvicorn answers 500.
The known-good pair replaces only opentelemetry-api with 1.45.3.

Run it with the interpreter of an environment that has one of the pairs::

    "$ENV/bin/python" tests/rc_otel_control.py --expect fail
    "$ENV/bin/python" tests/rc_otel_control.py --expect pass

Both lanes start a real uvicorn server on a loopback socket and issue a real
request. ``fail`` requires HTTP 500 and the ``get_logger()`` TypeError in the
server log; ``pass`` requires HTTP 200 and no such error. The two explicit
installs live in the workflow, so the control still names the same pair after
a later upstream release changes what a normal resolver would select.
"""

from __future__ import annotations

import argparse
import io
import logging
import socket
import sys
import threading
import time
import urllib.request

import httpx
import uvicorn
from fastapi import FastAPI

SIGNATURE = "get_logger() takes 1 positional argument"


def free_port() -> int:
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        return probe.getsockname()[1]


def build_app() -> FastAPI:
    app = FastAPI()

    @app.get("/ping")
    def ping():
        return {"ok": True}

    return app


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--expect", choices=("fail", "pass"), required=True)
    args = parser.parse_args()

    log = io.StringIO()
    handler = logging.StreamHandler(log)
    logging.getLogger().addHandler(handler)
    logging.getLogger().setLevel(logging.ERROR)

    port = free_port()
    server = uvicorn.Server(
        uvicorn.Config(
            build_app(),
            host="127.0.0.1",
            port=port,
            log_level="error",
            log_config=None,
            lifespan="off",
        )
    )
    thread = threading.Thread(target=server.run, daemon=True)
    thread.start()
    deadline = time.monotonic() + 20
    while not server.started and time.monotonic() < deadline:
        time.sleep(0.01)
    if not server.started:
        print("FAIL: uvicorn did not start", file=sys.stderr)
        raise SystemExit(1)

    try:
        response = httpx.get(f"http://127.0.0.1:{port}/ping", timeout=10)
        status = response.status_code
    finally:
        server.should_exit = True
        thread.join(timeout=15)

    output = log.getvalue()
    if args.expect == "fail":
        if status != 500:
            print(f"FAIL: expected HTTP 500, got {status}\n{output}", file=sys.stderr)
            raise SystemExit(1)
        if SIGNATURE not in output:
            print(f"FAIL: expected {SIGNATURE!r}\n{output}", file=sys.stderr)
            raise SystemExit(1)
        print(f"expected failure reproduced: HTTP {status}, {SIGNATURE}")
        return

    if status != 200:
        print(f"FAIL: expected HTTP 200, got {status}\n{output}", file=sys.stderr)
        raise SystemExit(1)
    if SIGNATURE in output:
        print(f"FAIL: the signature error still appears\n{output}", file=sys.stderr)
        raise SystemExit(1)
    print(f"expected pass reproduced: HTTP {status}, no telemetry error")


if __name__ == "__main__":
    main()
