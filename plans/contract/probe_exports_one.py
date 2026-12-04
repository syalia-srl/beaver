"""Inspect one installed package: exports, star import and client signature."""

from __future__ import annotations

import argparse
import inspect
import json
import sys


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--package", choices=("beaver",), required=True)
    parser.add_argument("--json")
    args = parser.parse_args()
    module = __import__(args.package)
    exported = list(getattr(module, "__all__", []))
    namespace: dict = {}
    exec(f"from {args.package} import *", namespace)  # noqa: S102 - controlled
    star = sorted(name for name in namespace if not name.startswith("_"))
    result = {
        "package": args.package,
        "file": module.__file__,
        "version": getattr(module, "__version__", None),
        "all": exported,
        "star": star,
        "public_classes": sorted(
            name
            for name, value in vars(module).items()
            if inspect.isclass(value)
            and not name.startswith("_")
            and getattr(value, "__module__", "").split(".")[0] == args.package
        ),
    }
    if args.package == "beaver":
        version = getattr(module, "__version__", None)
        if version == "2.5.0":
            from beaver.client import AsyncBeaverClient

            result["client_dict_signature"] = str(
                inspect.signature(AsyncBeaverClient.dict)
            )
            result["client_dict_has_secret"] = (
                "secret" in inspect.signature(AsyncBeaverClient.dict).parameters
            )
            result["client_present"] = True
        else:
            try:
                __import__("beaver.client")
            except ModuleNotFoundError:
                result["client_present"] = False
            else:
                raise SystemExit("the candidate wheel unexpectedly ships beaver.client")
            expected = {"AsyncBeaverVectors", "AsyncSketchBatch", "VectorHit"}
            result["missing_from_all"] = sorted(expected - set(exported))
            result["not_imported"] = sorted(expected - set(result["public_classes"]))
            result["star_missing_from_all"] = sorted(set(exported) - set(star))
    text = json.dumps(result, indent=1, sort_keys=True)
    if args.json:
        from pathlib import Path

        Path(args.json).write_text(text + "\n")
    print(text)
    return 0


if __name__ == "__main__":
    sys.exit(main())
