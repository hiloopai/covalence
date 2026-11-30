"""The installed type stubs match the runtime, and type-check typical use."""

import importlib.util
import os
import shutil
import subprocess
import sys
from pathlib import Path

import covalence
import pytest

TESTS = Path(__file__).resolve().parent


def mypy(module, script):
    """A command running mypy's `module`, or None if mypy is not installed.

    Uses mypy from this interpreter if it has it, else the `script` on PATH
    when mypy was installed separately.
    """
    if importlib.util.find_spec("mypy") is not None:
        return [sys.executable, "-m", module]
    path = shutil.which(script)
    return None if path is None else [path]


class TestStub:
    def run_mypy(self, cwd: Path, module, script, *args):
        command = mypy(module, script)
        if command is None:
            pytest.skip("mypy is not installed")
        # A mypy outside this venv still imports the installed covalence.
        site_packages = str(Path(covalence.__file__).resolve().parent.parent)
        env = {**os.environ, "PYTHONPATH": site_packages}
        result = subprocess.run(
            [*command, *args], cwd=cwd, env=env, capture_output=True, text=True
        )
        assert result.returncode == 0, result.stdout + result.stderr

    def test_stubtest(self, tmp_path: Path) -> None:
        self.run_mypy(tmp_path, "mypy.stubtest", "stubtest", "covalence")

    def test_strict_usage(self, tmp_path: Path) -> None:
        self.run_mypy(
            tmp_path,
            "mypy",
            "mypy",
            "--strict",
            "--cache-dir",
            os.devnull,
            "--python-executable",
            sys.executable,
            str(TESTS / "typed_usage.py"),
        )
