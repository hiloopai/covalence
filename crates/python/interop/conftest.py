"""Explicit interop requires a native artifact built before pytest starts."""

import os
from pathlib import Path

import pytest


@pytest.fixture(scope="session")
def storage_peer() -> Path:
    value = os.environ.get("COVALENCE_STORAGE_PEER")
    if not value:
        pytest.fail("COVALENCE_STORAGE_PEER must name the prebuilt native SQLite peer")
    peer = Path(value)
    if not peer.is_absolute() or not peer.is_file():
        pytest.fail(f"native SQLite peer is missing: {peer}")
    return peer
