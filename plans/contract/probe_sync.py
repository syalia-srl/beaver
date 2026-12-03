"""Run #75's manager operations through either installed sync facade."""

import argparse
import ast
import inspect
import json
from concurrent.futures import ThreadPoolExecutor
from importlib.metadata import version
from pathlib import Path
from tempfile import TemporaryDirectory
from threading import Event
from time import sleep


class BlockingCalls(ast.NodeTransformer):
    """The inventory's straight-line awaits and async protocols become blocking."""

    def visit_Await(self, node):
        return self.visit(node.value)

    def visit_AsyncWith(self, node):
        return self.generic_visit(ast.With(items=node.items, body=node.body))

    def visit_comprehension(self, node):
        node.is_async = 0
        return self.generic_visit(node)


def stream(db, operation):
    if operation == "log.live":
        manager = db.log("stream")
        iterator = manager.live(poll_interval=0.01)
        publish = manager.log
    else:
        manager = db.channel("stream")
        iterator = manager.listen()
        publish = manager.publish
    with ThreadPoolExecutor(max_workers=1) as pool:
        read = pool.submit(next, iterator)
        # Repeated publication also covers the listener registration boundary.
        for _ in range(50):
            publish("sync")
            if read.done():
                break
            sleep(0.01)
        message = read.result(timeout=2)
        assert (message.data if operation == "log.live" else message.payload) == "sync"
    close = getattr(iterator, "close", None)
    if close is not None:
        close()


def events(db, operation):
    bus = db.events("probe")
    delivered = Event()
    callback = lambda _: delivered.set()
    handler = bus.attach("custom", callback)
    assert handler is not None
    if operation == "events.emit":
        bus.emit("custom", {"n": 1})
        assert delivered.wait(2)
    bus.detach("custom", callback)


def cases():
    source = Path(__file__).with_name("probe_25.py")
    for node in ast.parse(source.read_text()).body:
        if not isinstance(node, ast.AsyncFunctionDef) or node.name != "_":
            continue
        name = node.decorator_list[0].args[0].value
        if name in {"log.live", "channel.listen"}:
            yield name, lambda db, name=name: stream(db, name)
        elif name.startswith("events."):
            yield name, lambda db, name=name: events(db, name)
        elif name == "lock.release":

            def release(db):
                lock = db.lock("release")
                assert lock.acquire(timeout=1)
                lock.release()
                with db.lock("release", timeout=1):
                    pass

            yield name, release
        elif name == "docs.query":

            def query(db):
                db.docs("docs").index(body={"text": "alpha"})
                rows = db.docs("docs").query().fts("alpha").execute()
                if inspect.iscoroutine(rows):
                    rows.close()
                    raise TypeError("execute returned a coroutine")
                assert rows

            yield name, query
        else:
            body = BlockingCalls().visit(
                ast.FunctionDef(
                    name="run",
                    args=node.args,
                    body=node.body,
                    decorator_list=[],
                    type_params=[],
                )
            )
            namespace = {"json": json}
            exec(
                compile(
                    ast.fix_missing_locations(ast.Module(body=[body], type_ignores=[])),
                    str(source),
                    "exec",
                ),
                namespace,
            )
            yield name, namespace["run"]


def compare(released_path, native_path):
    released = json.loads(released_path.read_text())
    native = json.loads(native_path.read_text())
    assert released.keys() == native.keys() and len(native) == 103
    expected_released = {"docs.query", "log.indexes", "log.reindex"}
    released_failures = {name for name, result in released.items() if result != "pass"}
    native_failures = {name for name, result in native.items() if result != "pass"}
    assert released_failures == expected_released, released_failures
    assert not native_failures, {name: native[name] for name in native_failures}
    print(
        f"{len(native) - len(expected_released)} matching operations and {len(expected_released)} native improvements"
    )


def main():
    import sys

    if len(sys.argv) == 4 and sys.argv[1] == "--compare":
        compare(Path(sys.argv[2]), Path(sys.argv[3]))
        return
    parser = argparse.ArgumentParser()
    parser.add_argument("binding", choices=["released", "native"])
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    if args.binding == "released":
        import beaver as binding

        assert version("beaver-db") == "2.5.0"
    else:
        import beaver_spike as binding

        assert version("beaver-dict-spike") == binding.__version__
    assert "site-packages" in Path(binding.__file__).parts
    results = {}
    with (
        TemporaryDirectory() as tmp,
        binding.BeaverDB(str(Path(tmp) / "probe.db")) as db,
    ):
        for name, run in cases():
            try:
                run(db)
                results[name] = "pass"
            except Exception as error:
                results[name] = f"{type(error).__name__}: {error}"
    args.output.write_text(json.dumps(results, indent=2, sort_keys=True) + "\n")
    print(
        f"{list(results.values()).count('pass')} / {len(results)} operation assertions passed"
    )


if __name__ == "__main__":
    main()
