"""The 3.0 ``beaver`` command line: one registry, local files or a remote URL.

The 2.5 CLI walked ``@expose`` metadata and built a Typer command for every
decorated manager method. The 3.0 transport keeps that metadata in the
explicit tables of :mod:`beaver.api`; this package walks the same tables and
adds an explicit shape for each operation, so a registry row without a CLI
shape fails at import instead of disappearing from the command list.
"""

from __future__ import annotations

from .commands import build_group

__all__ = ["build_group"]
