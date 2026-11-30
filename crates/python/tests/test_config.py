"""The Rust-backed configuration API preserves paths, TOML values and errors."""

import datetime
import errno
import inspect
import math
import os
import sys
import tomllib
from pathlib import Path
from unittest.mock import patch

import pytest
from covalence import config


class TestDirectory:
    @pytest.mark.parametrize("name", config.__all__)
    def test_public_functions_are_named_for_the_public_module(self, name) -> None:
        function = getattr(config, name)
        assert function.__module__ == "covalence.config"
        assert function.__name__ == name
        assert inspect.isbuiltin(function)

    def test_explicit_paths_are_unchanged_and_never_created(
        self, tmp_path: Path
    ) -> None:
        temp = tmp_path
        for lookup in self.lookups():
            path = Path(temp) / lookup.__name__ / "absent"
            assert lookup("../ignored", override_dir=path) == path
            assert isinstance(lookup("example", override_dir=str(path)), Path)
            assert not path.exists()
            assert lookup("", override_dir="relative/directory") == Path(
                "relative/directory"
            )

    def test_invalid_names_raise_value_error(self) -> None:
        for lookup in self.lookups():
            for name in (
                "",
                ".",
                "..",
                "../escape",
                "/absolute",
                "a/b",
                "a\\b",
                "C:drive",
                "a\0b",
            ):
                with pytest.raises(ValueError):
                    lookup(name)

    @staticmethod
    def lookups():
        return (
            config.config_dir,
            config.cache_dir,
            config.data_dir,
            config.state_dir,
            config.runtime_dir,
        )

    @pytest.mark.skipif(os.name == "nt", reason="XDG directories are used on Unix")
    def test_xdg_values_and_runtime_fallback(self, tmp_path: Path) -> None:
        temp = tmp_path
        env = {
            "HOME": str(temp),
            "XDG_CONFIG_HOME": str(Path(temp) / "config"),
            "XDG_CACHE_HOME": str(Path(temp) / "cache"),
            "XDG_DATA_HOME": str(Path(temp) / "data"),
            "XDG_STATE_HOME": str(Path(temp) / "state"),
            "XDG_RUNTIME_DIR": str(Path(temp) / "runtime"),
        }
        with patch.dict(os.environ, env, clear=True):
            for name in ("config", "cache", "data", "state", "runtime"):
                assert (
                    getattr(config, name + "_dir")("example")
                    == Path(temp) / name / "example"
                )
            del os.environ["XDG_RUNTIME_DIR"]
            assert config.runtime_dir("example") == Path(temp) / "state" / "example"
        assert list(Path(temp).iterdir()) == []


class TestToml:
    def test_python_value_types_match_tomllib(self) -> None:
        text = """
text = "hello"
flag = true
minimum = -9223372036854775808
maximum = 9223372036854775807
number = 3.5
local_date = 1979-05-27
local_time = 07:32:00.123456789
local_datetime = 1979-05-27T07:32:00.123456789
utc = 1979-05-27T07:32:00Z
offset = 1979-05-27T07:32:00-07:30
mixed = [1, "two", false]
[section]
items = [{name = "one"}, {name = "two"}]
"""
        result = config.parse(text)
        expected = tomllib.loads(text)
        assert result == expected
        for name, value in result.items():
            assert type(value) is type(expected[name])
        assert isinstance(result["local_date"], datetime.date)
        assert result["local_time"].microsecond == 123456
        assert result["local_datetime"].microsecond == 123456
        assert result["offset"].utcoffset() == datetime.timedelta(hours=-7, minutes=-30)

    def test_float_special_values_are_preserved(self) -> None:
        result = config.parse(
            "infinity = inf\nnegative = -inf\nnot_a_number = nan\nzero = -0.0"
        )
        assert result["infinity"] == math.inf
        assert result["negative"] == -math.inf
        assert math.isnan(result["not_a_number"])
        assert math.copysign(1, result["zero"]) == -1

    @pytest.mark.parametrize(
        "text",
        (
            "x =",
            "x = 1\nx = 2",
            "x = 9223372036854775808",
            "x = -9223372036854775809",
            "x = 1979-02-30",
        ),
    )
    def test_invalid_toml_and_integer_overflow_raise_value_error(self, text) -> None:
        with pytest.raises(ValueError):
            config.parse(text)
        with pytest.raises(TypeError):
            config.parse(b"x = 1")

    def test_read_defaults_only_for_missing_files(self, tmp_path: Path) -> None:
        temp = tmp_path
        path = Path(temp) / "missing-parent" / "settings.toml"
        assert config.read(path) == {}
        assert not path.parent.exists()
        with pytest.raises(FileNotFoundError) as raised:
            config.read_required(path)
        assert raised.value.errno == errno.ENOENT
        assert Path(raised.value.filename) == path
        path.parent.mkdir()
        path.write_text('name = "example"', encoding="utf-8")
        assert config.read(path) == {"name": "example"}
        assert config.read_required(str(path)) == {"name": "example"}
        path.write_text("name =", encoding="utf-8")
        for read in (config.read, config.read_required):
            with pytest.raises(ValueError, match="settings.toml"):
                read(path)
        path.write_bytes(b"\xff")
        with pytest.raises(OSError):
            config.read(path)
        with pytest.raises(OSError):
            config.read_required(path.parent)

    def test_path_overrides_preserve_non_utf8_names_on_unix(
        self, tmp_path: Path
    ) -> None:
        if os.name == "nt":
            pytest.skip("surrogate-escaped filenames are a Unix convention")
        temp = tmp_path
        path = Path(temp) / os.fsdecode(b"settings-\xff.toml")
        assert config.config_dir("example", override_dir=path) == path

    @pytest.mark.skipif(
        not (sys.platform.startswith("linux")),
        reason="macOS filesystems reject invalid UTF-8 filenames",
    )
    def test_read_preserves_non_utf8_names_on_linux(self, tmp_path: Path) -> None:
        temp = tmp_path
        path = Path(temp) / os.fsdecode(b"settings-\xff.toml")
        path.write_text("enabled = true", encoding="utf-8")
        assert config.read(path) == {"enabled": True}
