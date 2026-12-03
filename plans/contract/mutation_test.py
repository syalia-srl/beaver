"""Prove the contract check sees source drift, in an isolated copy.

The check compares the page against a manifest derived from the live source.
That only guards the inherited surface if a deleted or added base method changes
the manifest. This test copies the tree to a temporary directory, confirms the
clean copy passes, then:

1. deletes ``AsyncBeaverBase.on`` and expects the check to fail;
2. restores the file, confirms the check passes again;
3. adds ``AsyncBeaverBase.brand_new_public_op`` and expects the check to fail;
4. changes ``AsyncBeaverDict.clear``'s signature while keeping its ID;
5. shifts every line in ``beaver/dicts.py`` by one without changing a name.

The page check compares ``path:line``, so step 5 must fail even though every
public name and signature is unchanged. The working tree is never edited. Exit 0 only when every expectation holds.
"""

from __future__ import annotations

import ast
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

from inventory import EXPECTED_CARGO_LIB, EXPECTED_SHARED

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
PAGE = ROOT / "plans/2026-11-30-beaver-3.0-contract-inventory.html"
INVENTORY = HERE / "inventory.py"
BUILD_PAGE = HERE / "build_page.py"
RUST_FILES = [
    "spike/dict/src/dictionary.rs",
    "spike/dict/src/list.rs",
    "spike/dict/src/queue.rs",
    "spike/dict/src/log.rs",
    "spike/dict/src/blob.rs",
    "spike/dict/src/docs.rs",
    "spike/dict/src/vectors.rs",
    "spike/dict/src/sketch.rs",
    "spike/dict/src/graph.rs",
    "spike/dict/src/channel.rs",
    "spike/dict/src/lock.rs",
    "spike/dict/src/events.rs",
]
JS_FILES = ["spike/dict/web/beaver.js"]


def run_check(root: Path, page: Path) -> subprocess.CompletedProcess:
    return subprocess.run(
        [
            sys.executable,
            str(INVENTORY),
            "--root",
            str(root),
            "--check-html",
            str(page),
        ],
        capture_output=True,
        text=True,
    )


def run_rebuild(page: Path) -> subprocess.CompletedProcess:
    return subprocess.run(
        [sys.executable, str(BUILD_PAGE), "--check", str(page)],
        capture_output=True,
        text=True,
    )


def copy_tree(target: Path) -> None:
    shutil.copytree(
        ROOT / "beaver",
        target / "beaver",
        ignore=shutil.ignore_patterns("__pycache__", "*.pyc"),
    )
    for rel in RUST_FILES + JS_FILES:
        destination = target / rel
        destination.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(ROOT / rel, destination)
    shutil.copy2(PAGE, target / "page.html")


def delete_base_method(target: Path, name: str) -> None:
    path = target / "beaver/manager.py"
    lines = path.read_text().splitlines(keepends=True)
    tree = ast.parse("".join(lines))
    node = None
    for item in tree.body:
        if isinstance(item, ast.ClassDef) and item.name == "AsyncBeaverBase":
            for member in item.body:
                if isinstance(member, (ast.FunctionDef, ast.AsyncFunctionDef)):
                    if member.name == name:
                        node = member
    if node is None:
        raise SystemExit(f"cannot find AsyncBeaverBase.{name}")
    del lines[node.lineno - 1 : node.end_lineno]
    path.write_text("".join(lines))


def add_base_method(target: Path, name: str) -> None:
    path = target / "beaver/manager.py"
    text = path.read_text()
    marker = "\n\ndef atomic"
    if marker not in text:
        raise SystemExit("cannot find the end of AsyncBeaverBase")
    method = (
        f"\n\n    async def {name}(self):\n"
        '        """A new public base operation."""\n'
        "        return None\n"
    )
    path.write_text(text.replace(marker, method + marker, 1))


def change_signature(target: Path) -> None:
    path = target / "beaver/dicts.py"
    text = path.read_text()
    old = "    async def clear(self):"
    new = "    async def clear(self, force: bool = False):"
    if text.count(old) != 1:
        raise SystemExit("cannot find the unique AsyncBeaverDict.clear signature")
    path.write_text(text.replace(old, new, 1))


def shift_lines(target: Path) -> None:
    """Move every AST line in dicts.py without changing any name or signature."""
    path = target / "beaver/dicts.py"
    path.write_text(
        "# a comment shifts every AST line in this module\n" + path.read_text()
    )


def drift_visible_lock(target: Path) -> None:
    """Change the visible lock row without touching any manifest or probe."""
    page = target / "page.html"
    text = page.read_text()
    match = re.search(r'<tr data-manager="lock">.*?</tr>', text, re.S)
    if match is None:
        raise SystemExit("cannot find the visible lock row")
    row = match.group(0)
    drifted = row.replace(
        '<td data-label="3.0 Python">4</td>',
        '<td data-label="3.0 Python">0</td>',
        1,
    )
    if drifted == row:
        raise SystemExit("cannot find lock's visible 3.0 Python cell")
    page.write_text(text.replace(row, drifted, 1))


def drift_visible_total(target: Path) -> None:
    """Make the visible Rust total disagree with the rows it sums."""
    page = target / "page.html"
    text = page.read_text()
    match = re.search(r'<tr data-manager="total">.*?</tr>', text, re.S)
    if match is None:
        raise SystemExit("cannot find the visible total row")
    row = match.group(0)
    drifted = re.sub(
        r'(<td data-label="Rust"><strong>)\d+(</strong></td>)',
        r"\g<1>0\g<2>",
        row,
        count=1,
    )
    if drifted == row:
        raise SystemExit("cannot find the visible Rust total")
    page.write_text(text.replace(row, drifted, 1))


def duplicate_evidence_id(target: Path) -> None:
    """Repeat a displayed evidence ID cell without changing any generated row."""
    page = target / "page.html"
    text = page.read_text()
    match = re.search(r'<td data-label="ID">(B3-E\d+)</td>', text)
    if match is None:
        raise SystemExit("cannot find a displayed evidence ID")
    page.write_text(text.replace(match.group(0), match.group(0) * 2, 1))


def replace_once(page: Path, old: str, new: str, label: str) -> None:
    text = page.read_text()
    if text.count(old) != 1:
        raise SystemExit(f"cannot find one {label}: found {text.count(old)}")
    page.write_text(text.replace(old, new, 1))


def main() -> int:
    work = Path(tempfile.mkdtemp(prefix="beaver-mutation-"))
    try:
        copy_tree(work)
        page = work / "page.html"
        manager = work / "beaver/manager.py"
        dicts = work / "beaver/dicts.py"
        original = manager.read_text()
        original_dicts = dicts.read_text()

        clean = run_check(work, page)
        print(f"clean copy: exit {clean.returncode}")
        if clean.returncode != 0:
            print(clean.stdout[-2000:])
            print(clean.stderr[-2000:])
            return 1
        clean_rebuild = run_rebuild(page)
        print(f"clean rebuild: exit {clean_rebuild.returncode}")
        if clean_rebuild.returncode != 0:
            print(clean_rebuild.stdout[-2000:])
            print(clean_rebuild.stderr[-2000:])
            return 1

        delete_base_method(work, "on")
        deleted = run_check(work, page)
        print(f"deleted AsyncBeaverBase.on: exit {deleted.returncode}")
        print((deleted.stdout or deleted.stderr).strip().splitlines()[-3:])
        if deleted.returncode == 0:
            print("expected a failure after deleting on", file=sys.stderr)
            return 1

        manager.write_text(original)
        restored = run_check(work, page)
        print(f"restored: exit {restored.returncode}")
        if restored.returncode != 0:
            return 1

        add_base_method(work, "brand_new_public_op")
        added = run_check(work, page)
        print(f"added AsyncBeaverBase.brand_new_public_op: exit {added.returncode}")
        print((added.stdout or added.stderr).strip().splitlines()[-3:])
        if added.returncode == 0:
            print("expected a failure after adding a base method", file=sys.stderr)
            return 1

        manager.write_text(original)
        change_signature(work)
        signature = run_check(work, page)
        print(f"changed dict.clear signature, same ID: exit {signature.returncode}")
        print((signature.stdout or signature.stderr).strip().splitlines()[-3:])
        if signature.returncode == 0:
            print("expected a failure after a signature-only change", file=sys.stderr)
            return 1

        dicts.write_text(original_dicts)
        final = run_check(work, page)
        print(f"restored signature: exit {final.returncode}")
        if final.returncode != 0:
            return 1

        shift_lines(work)
        shifted = run_check(work, page)
        print(f"shifted dicts.py line numbers, same names: exit {shifted.returncode}")
        print((shifted.stdout or shifted.stderr).strip().splitlines()[-3:])
        if shifted.returncode == 0:
            print("expected a failure after a line-only shift", file=sys.stderr)
            return 1

        dicts.write_text(original_dicts)
        final = run_check(work, page)
        print(f"restored line numbers: exit {final.returncode}")
        if final.returncode != 0:
            return 1

        original_page = page.read_text()
        drift_visible_lock(work)
        visible = run_check(work, page)
        print(f"drifted visible lock Python total: exit {visible.returncode}")
        print((visible.stdout or visible.stderr).strip().splitlines()[-3:])
        if visible.returncode == 0:
            print("expected a failure after a visible-table drift", file=sys.stderr)
            return 1

        page.write_text(original_page)
        drift_visible_total(work)
        total = run_check(work, page)
        print(f"drifted visible Rust total: exit {total.returncode}")
        print((total.stdout or total.stderr).strip().splitlines()[-3:])
        if total.returncode == 0:
            print("expected a failure after a visible-total drift", file=sys.stderr)
            return 1

        page.write_text(original_page)
        duplicate_evidence_id(work)
        duplicated = run_check(work, page)
        print(f"duplicate displayed evidence ID: exit {duplicated.returncode}")
        print((duplicated.stdout or duplicated.stderr).strip().splitlines()[-3:])
        if duplicated.returncode == 0:
            print("expected a failure after a duplicate evidence ID", file=sys.stderr)
            return 1

        page.write_text(original_page)
        final = run_check(work, page)
        print(f"restored visible table: exit {final.returncode}")
        if final.returncode != 0:
            return 1

        # A stale suite summary must fail even though every structural row is
        # intact; the check reads the numbers from the committed evidence.
        page_text = page.read_text()
        passed = EXPECTED_CARGO_LIB["passed"]
        ignored = EXPECTED_CARGO_LIB["ignored"]
        summary = f"{passed} passed, {ignored} ignored"
        if page_text.count(summary) < 2:
            raise SystemExit("cannot find the Rust library summary in the page")
        page.write_text(
            page_text.replace(summary, f"{passed - 1} passed, {ignored} ignored", 1)
        )
        stale = run_check(work, page)
        print(f"stale Rust library summary: exit {stale.returncode}")
        print((stale.stdout or stale.stderr).strip().splitlines()[-3:])
        if stale.returncode == 0:
            print("expected a failure after a stale suite summary", file=sys.stderr)
            return 1

        page.write_text(original_page)
        replace_once(
            page,
            "C14 is exactly the 31 operations",
            "C14 is exactly the 30 operations",
            "C14 total",
        )
        stale_c14 = run_rebuild(page)
        print(f"drifted C14 count: rebuild exit {stale_c14.returncode}")
        print((stale_c14.stdout or stale_c14.stderr).strip().splitlines()[-3:])
        if stale_c14.returncode == 0:
            print("expected a rebuild failure after a C14 drift", file=sys.stderr)
            return 1

        expected_lines = EXPECTED_SHARED["lines"]
        current_pin = f"{expected_lines:,}/{expected_lines:,}"
        stale_lines = expected_lines - 1
        stale_pin_text = f"{stale_lines:,}/{stale_lines:,}"
        if current_pin not in original_page:
            raise SystemExit("cannot find the shared-core line pin in the page")
        page.write_text(original_page.replace(current_pin, stale_pin_text))
        stale_pin = run_check(work, page)
        print(f"stale shared-core line pin: exit {stale_pin.returncode}")
        print((stale_pin.stdout or stale_pin.stderr).strip().splitlines()[-3:])
        if stale_pin.returncode == 0:
            print("expected a failure after a stale coverage pin", file=sys.stderr)
            return 1

        page.write_text(original_page)
        final = run_check(work, page)
        rebuilt = run_rebuild(page)
        print(
            f"restored evidence and page: exit {final.returncode}/{rebuilt.returncode}"
        )
        if final.returncode != 0 or rebuilt.returncode != 0:
            return 1
    finally:
        shutil.rmtree(work, ignore_errors=True)
    print(
        "mutation self-test passed: clean=0, delete!=0, restore=0, "
        "add!=0, signature!=0, shift!=0, visible!=0, total!=0, "
        "duplicate-evidence!=0, stale-summary!=0, c14-rebuild!=0, "
        "stale-pin!=0, final=0"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
