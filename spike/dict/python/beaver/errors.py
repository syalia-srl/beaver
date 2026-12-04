"""The released error names.

The local engine raises the schema, timeout and credential errors exported
here. The two remote-client envelopes are retained so a 2.5 import keeps
working; this candidate ships no remote client, so it never raises them.
"""

from __future__ import annotations

from ._native import (
    BeaverIncompatibleSchemaError,
    BeaverReadOnlyError,
    TransactionTimeoutError,
)
from .migrate import BeaverLegacySchemaError


class BeaverRemoteError(Exception):
    """Placeholder for the 2.5 server envelope; no remote client ships here."""


class LocalOnlyError(Exception):
    """Placeholder for the 2.5 remote refusal; every operation is local here."""


__all__ = [
    "BeaverIncompatibleSchemaError",
    "BeaverLegacySchemaError",
    "BeaverReadOnlyError",
    "BeaverRemoteError",
    "LocalOnlyError",
    "TransactionTimeoutError",
]
