"""Wire error envelope and the typed exceptions the remote client rebuilds.

The local native engine raises the schema, timeout, credential and read-only
errors. The remote path adds the 2.5 envelope (``error``/``message``/``detail``)
and a registry that turns a server response back into the closest local type.

Dictionary credential failures arrive as ``ValueError`` on the wire. The native
``CredentialError`` is a ``ValueError`` subclass, and 2.5 clients only know the
``ValueError`` name, so normalising keeps a released caller compatible.
"""

from __future__ import annotations

import pydantic
from pydantic import BaseModel

from ._native import (
    BeaverIncompatibleSchemaError,
    BeaverReadOnlyError,
    SessionClosedError,
    TransactionTimeoutError,
)
from .migrate import BeaverLegacySchemaError


class BeaverRemoteError(Exception):
    """Server raised an exception whose class is not in the client's registry."""


class LocalOnlyError(Exception):
    """Remote client cannot perform a method that is only available locally."""


class ErrorEnvelope(BaseModel):
    error: str
    message: str
    detail: dict | None = None


_REGISTRY: dict[str, type[Exception]] = {
    "AuthError": PermissionError,
    "IndexError": IndexError,
    "KeyError": KeyError,
    "ValueError": ValueError,
    "TypeError": TypeError,
    "TimeoutError": TimeoutError,
    "PermissionError": PermissionError,
    "BeaverIncompatibleSchemaError": BeaverIncompatibleSchemaError,
    "BeaverLegacySchemaError": BeaverLegacySchemaError,
    "BeaverReadOnlyError": BeaverReadOnlyError,
    "SessionClosedError": SessionClosedError,
    "TransactionTimeoutError": TransactionTimeoutError,
    "ValidationError": pydantic.ValidationError,
}


def envelope_from_exception(exc: BaseException) -> ErrorEnvelope:
    """Build a wire envelope from any exception.

    ``KeyError`` carries its argument unquoted, so a remote caller does not
    receive the double quoting ``str(KeyError(...))`` adds. Value errors
    collapse to the 2.5 name; every other class keeps its local name.
    """
    if isinstance(exc, pydantic.ValidationError):
        error = "ValidationError"
        message = str(exc)
    elif isinstance(exc, KeyError):
        error = "KeyError"
        message = str(exc.args[0]) if exc.args else str(exc)
    elif isinstance(exc, ValueError):
        error = "ValueError"
        message = str(exc)
    else:
        error = type(exc).__name__
        message = str(exc)
    return ErrorEnvelope(error=error, message=message, detail=None)


def http_code_for(exc: BaseException) -> int:
    """Pick the HTTP code for an exception; unknown classes answer 500."""
    if isinstance(exc, pydantic.ValidationError):
        return 422
    if isinstance(exc, KeyError):
        return 404
    if isinstance(exc, (BeaverReadOnlyError, PermissionError)):
        return 403
    if isinstance(exc, TimeoutError):
        return 409
    if isinstance(exc, (ValueError, TypeError)):
        return 400
    return 500


def raise_from_envelope(env: ErrorEnvelope) -> None:
    """Raise the local exception corresponding to a wire envelope.

    Known class names map to their registered class; unknown names become
    ``BeaverRemoteError`` without guessing.
    """
    cls = _REGISTRY.get(env.error)
    if cls is None:
        raise BeaverRemoteError(env.message)
    raise cls(env.message)


__all__ = [
    "BeaverIncompatibleSchemaError",
    "BeaverLegacySchemaError",
    "BeaverReadOnlyError",
    "BeaverRemoteError",
    "ErrorEnvelope",
    "LocalOnlyError",
    "SessionClosedError",
    "TransactionTimeoutError",
    "envelope_from_exception",
    "http_code_for",
    "raise_from_envelope",
]
