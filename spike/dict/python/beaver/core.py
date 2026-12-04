"""The 2.5 database entry points, now backed by the native engine.

``beaver.core`` was the released import path for the two database classes and
the schema errors. It keeps that path while the implementation lives in the
package root and the Rust extension.
"""

from __future__ import annotations

from . import AsyncBeaverDB, BeaverDB
from ._native import (
    BeaverIncompatibleSchemaError,
    BeaverReadOnlyError,
    TransactionTimeoutError,
)
from .migrate import BeaverLegacySchemaError

BEAVER_DB_VERSION = 1

__all__ = [
    "AsyncBeaverDB",
    "BEAVER_DB_VERSION",
    "BeaverDB",
    "BeaverIncompatibleSchemaError",
    "BeaverLegacySchemaError",
    "BeaverReadOnlyError",
    "TransactionTimeoutError",
]
