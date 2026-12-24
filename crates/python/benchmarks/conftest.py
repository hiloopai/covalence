"""The fixture that every benchmark uses."""

import pytest

from .harness import Benchmark, Measure


@pytest.fixture
def measure(benchmark: Benchmark) -> Measure:
    """Time and count one case."""
    return Measure(benchmark)
