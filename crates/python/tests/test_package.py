"""Acceptance tests for the installed wheel; run from outside the source tree."""

import importlib.metadata
import importlib.resources
from pathlib import Path

import covalence
import covalence._native as native_extension
import pytest


class TestInstalledPackage:
    @pytest.mark.parametrize("module", (covalence, native_extension))
    def test_imports_come_from_installed_distribution(self, module) -> None:
        assert "site-packages" in Path(module.__file__).resolve().parts
        assert native_extension.__file__.endswith((".so", ".pyd"))

    def test_version_matches_distribution_metadata(self) -> None:
        assert isinstance(covalence.__version__, str)
        assert covalence.__version__ == native_extension.__version__
        assert covalence.__version__ == importlib.metadata.version("covalence")

    def test_type_information_is_packaged(self) -> None:
        package = importlib.resources.files("covalence")
        assert package.joinpath("py.typed").is_file()
        stub = package.joinpath("_native.pyi").read_text(encoding="utf-8")
        assert "__version__: str" in stub
        assert package.joinpath("config.py").is_file()
        assert package.joinpath("config.pyi").is_file()
