"""Content-addressed checker records and a synchronous runner protocol."""

import typing

from ._native import CheckRequest, CheckResult, CheckRun, OciChecker, Verdict
from .cas import CasClient

__all__ = [
    "CheckRequest",
    "CheckResult",
    "CheckRun",
    "CheckerRunner",
    "OciChecker",
    "Verdict",
]


class CheckerRunner(typing.Protocol):
    """Evaluate a check synchronously using the supplied CAS."""

    def run(self, request: CheckRequest, cas: CasClient, /) -> CheckRun:
        """Verify the checker and inputs, store the request and result, and return a receipt."""
        ...
