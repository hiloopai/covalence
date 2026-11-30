import base64
import gzip
import io
import zlib
from pathlib import Path
from unittest import mock

import pytest
from covalence import Cas, Cid, IntegrityError, Kv

HELLO = b"blake3/5khrmpntq2bjexseshc6ldklwnig56gbj23yvbxjbdcwestheahq/bytes.zst"
# Produced by Python's streaming compression.zstd.ZstdCompressor, with no content size.
LEGACY = bytes.fromhex("28b52ffd005829000068656c6c6f")
DEFLATE_HELLO = HELLO.removesuffix(b".zst") + b".deflate"
GZIP_HELLO = HELLO.removesuffix(b".zst") + b".gz"
BROTLI_HELLO = HELLO.removesuffix(b".zst") + b".br"
# Node.js 24.21.0 node:zlib.brotliCompressSync(Buffer.from("hello")), default options.
BROTLI_FRAME = bytes.fromhex("0b028068656c6c6f03")
CODECS = ("zstd", "deflate", "gzip", "br")
WRAPPED_CODECS = (
    ("deflate", DEFLATE_HELLO, zlib.compress, zlib.decompress),
    ("gzip", GZIP_HELLO, gzip.compress, gzip.decompress),
)


class TestCompression:
    def test_empty_objects_persist_and_read_across_all_codecs_and_ingestion_paths(
        self,
    ) -> None:
        empty = Cid.of(b"")
        digest = base64.b32encode(empty.digest).lower().rstrip(b"=")
        key = b"blake3/" + digest + b"/bytes"
        # Node.js 24.21.0 node:zlib Brotli/Zstandard encoders, default options.
        codecs = (
            ("identity", b"", b""),
            ("gzip", b".gz", gzip.compress(b"")),
            ("deflate", b".deflate", zlib.compress(b"")),
            ("br", b".br", bytes.fromhex("3b")),
            ("zstd", b".zst", bytes.fromhex("28b52ffd2000010000")),
        )
        for codec, suffix, independent in codecs:
            for ingestion in ("put", "put_from", "fileobj", "independent"):
                kv = Kv.memory()
                cas = Cas.kv(kv, compression=codec)
                assert not cas.has(empty)
                if ingestion == "put":
                    assert cas.put(b"") == empty
                elif ingestion == "put_from":
                    assert cas.put_from(empty, [b"", b""], 0) == empty
                elif ingestion == "fileobj":
                    source = io.BytesIO()
                    source.read = mock.Mock(wraps=source.read)
                    assert (
                        cas.put_fileobj(source, max_bytes=0, expected_length=0) == empty
                    )
                    assert not source.closed
                    assert source.tell() == 0
                    assert source.read.called
                    for call in source.read.call_args_list:
                        assert call.args == (1,)  # Bounded EOF probes only.
                else:
                    kv.put(key + suffix, independent)
                encoded = kv.get(key + suffix)
                assert encoded is not None
                if codec == "identity":
                    assert encoded == b""
                else:
                    assert len(encoded) > 0
                if ingestion == "independent":
                    assert encoded == independent
                reader = Cas.kv(kv, compression=codec)
                assert reader.has(empty)
                assert reader.get(empty) == b""
                assert reader.size(empty) == 0
                assert reader.get_range(empty, 0, 0) == b""
                assert reader.get_range(empty, 0, 1) == b""
                assert reader.get_range(empty, 1, 1) == b""
                sink = mock.Mock()
                sink.write.side_effect = AssertionError(
                    "empty blocks must not call write"
                )
                assert reader.get_to(empty, sink, max_bytes=0, expected_length=0) == 0
                sink.write.assert_not_called()
                sink.flush.assert_not_called()
                sink.close.assert_not_called()

    @pytest.mark.parametrize(
        "options, error",
        (
            ({"compression": "other"}, ValueError),
            ({"compression": "zlib"}, ValueError),
            ({"compression": "raw"}, ValueError),
            ({"compression": "brotli"}, ValueError),
            ({"compression": 3}, TypeError),
            ({"compression": "zstd", "level": "3"}, TypeError),
            ({"compression": "zstd", "level": 1 << 31}, OverflowError),
        ),
    )
    def test_constructor_rejects_invalid_options(self, options, error) -> None:
        with pytest.raises(error):
            Cas.kv(Kv.memory(), **options)

    def test_iterable_ingestion_checks_before_publication(self) -> None:
        def failing():
            yield b"thr"
            raise RuntimeError("the client went away")

        for compression in CODECS:
            cas = Cas.kv(Kv.memory(), compression=compression)
            cid = Cid.of(b"hello")
            assert cas.put_from(cid, [b"hel", b"lo"], 5) == cid
            assert cas.get(cid) == b"hello"
            pending = Cid.of(b"three")
            with pytest.raises(IntegrityError):
                cas.put_from(pending, [b"other"], 5)
            with pytest.raises(RuntimeError, match="went away"):
                cas.put_from(pending, failing(), 5)
            assert not cas.has(pending)

    @pytest.mark.parametrize(
        "compression, key, frame",
        (
            ("zstd", HELLO, LEGACY),
            ("deflate", DEFLATE_HELLO, zlib.compress(b"hello")),
            ("gzip", GZIP_HELLO, gzip.compress(b"hello")),
            ("br", BROTLI_HELLO, BROTLI_FRAME),
        ),
    )
    def test_file_objects_preserve_existing_frames_and_use_logical_bytes(
        self, compression, key, frame
    ) -> None:
        kv = Kv.memory()
        kv.put(key, frame)
        cas = Cas.kv(kv, compression=compression)
        cid = cas.put_fileobj(io.BytesIO(b"hello"), max_bytes=5, expected_length=5)
        assert cid == Cid.of(b"hello")
        assert kv.get(key) == frame

        output = io.BytesIO()
        assert cas.get_to(cid, output, max_bytes=5, expected_length=5) == 5
        assert output.getvalue() == b"hello"
        assert not output.closed
        with pytest.raises(ValueError):
            cas.get_to(cid, io.BytesIO(), max_bytes=4)

        data = b"new logical content" * 100_000
        cid = cas.put_fileobj(io.BytesIO(data), max_bytes=len(data))
        output = io.BytesIO()
        assert cas.get_to(cid, output, max_bytes=len(data)) == len(data)
        assert output.getvalue() == data

    def test_identity_preserves_the_default_namespace(self) -> None:
        kv = Kv.memory()
        default = Cas.kv(kv)
        identity = Cas.kv(kv, compression="identity")
        alias = Cas.kv(kv, compression=None)
        cid = identity.put(b"hello")
        assert default.put(b"hello") == cid
        assert kv.get(HELLO.removesuffix(b".zst")) == b"hello"
        assert identity.get(cid) == b"hello"
        assert identity.info() == default.info()
        assert alias.get(cid) == b"hello"
        assert alias.info() == default.info()

    @pytest.mark.parametrize("codec, key, encode, decode", WRAPPED_CODECS)
    def test_http_codecs_interoperate_with_python_and_keep_namespaces_separate(
        self,
        codec,
        key,
        encode,
        decode,
    ) -> None:
        for existing, streaming in (
            (None, False),
            (None, True),
            (encode(b"hello", 9), True),
        ):
            kv = Kv.memory()
            if existing is not None:
                kv.put(key, existing)
            cas = Cas.kv(kv, compression=codec)
            cid = (
                cas.put_from(Cid.of(b"hello"), [b"he", b"llo"], 5)
                if streaming
                else cas.put(b"hello")
            )
            assert cid == Cid.of(b"hello")
            assert decode(kv.get(key)) == b"hello"
            if existing is not None:
                assert kv.get(key) == existing
            assert cas.get(cid) == b"hello"
            assert cas.size(cid) == 5
            assert cas.get_range(cid, 1, 3) == b"ell"
            assert cas.get_range(cid, 5, 1) == b""
            assert cas.info()["compression"] == codec
            assert cas.info()["level"] == 3
            for other_codec in ("identity", *CODECS):
                if other_codec == codec:
                    continue
                other = Cas.kv(kv, compression=other_codec)
                assert not other.has(cid)
                assert other.put(b"hello") == cid
                assert other.get(cid) == b"hello"

    def test_deflate_and_gzip_levels_clamp_and_zero_keeps_the_wrapper(self) -> None:
        for codec, key, _, decode in WRAPPED_CODECS:
            for requested, effective in ((-1, 0), (0, 0), (9, 9), (100, 9)):
                kv = Kv.memory()
                cas = Cas.kv(kv, "p/", compression=codec, level=requested)
                assert cas.put(b"hello") == Cid.of(b"hello")
                assert decode(kv.get(b"p/" + key)) == b"hello"
                assert cas.info()["level"] == effective

    @pytest.mark.parametrize("streaming", (False, True))
    def test_brotli_reads_independent_frames_and_keeps_logical_cids(
        self, streaming
    ) -> None:
        kv = Kv.memory()
        kv.put(BROTLI_HELLO, BROTLI_FRAME)
        cas = Cas.kv(kv, compression="br")
        cid = Cid.of(b"hello")
        assert cas.get(cid) == b"hello"
        assert cas.size(cid) == 5
        assert cas.get_range(cid, 1, 3) == b"ell"
        stored = (
            cas.put_from(cid, [b"he", b"llo"], 5) if streaming else cas.put(b"hello")
        )
        assert stored == cid
        assert kv.get(BROTLI_HELLO) == BROTLI_FRAME
        assert cas.info()["compression"] == "br"
        assert cas.info()["level"] == 3
        for codec in ("identity", "zstd", "deflate", "gzip"):
            other = Cas.kv(kv, compression=codec)
            assert not other.has(cid)
            assert other.put(b"hello") == cid
            assert other.get(cid) == b"hello"
            assert cas.get(cid) == b"hello"

    @pytest.mark.parametrize(
        "requested, effective", ((-1, 0), (0, 0), (11, 11), (100, 11))
    )
    def test_brotli_levels_clamp(self, requested, effective) -> None:
        kv = Kv.memory()
        cas = Cas.kv(kv, "p/", compression="br", level=requested)
        cid = cas.put(b"hello")
        assert cid == Cid.of(b"hello")
        assert kv.exists(b"p/" + BROTLI_HELLO)
        assert cas.get(cid) == b"hello"
        assert cas.info()["level"] == effective

    @pytest.mark.parametrize(
        "broken",
        (
            b"",
            b"not brotli",
            BROTLI_FRAME[:-1],
            BROTLI_FRAME + b"junk",
            BROTLI_FRAME + BROTLI_FRAME,
        ),
    )
    def test_invalid_brotli_downloads_preserve_the_destination(
        self, tmp_path: Path, broken
    ) -> None:
        directory = tmp_path
        root = Path(directory)
        kv = Kv.memory()
        kv.put(BROTLI_HELLO, broken)
        cas = Cas.kv(kv, compression="br")
        cid = Cid.of(b"hello")
        for operation in (cas.get, cas.size, lambda cid: cas.get_range(cid, 0, 1)):
            with pytest.raises((IntegrityError, OSError)):
                operation(cid)
        output = root / "output"
        output.write_bytes(b"keep")
        with pytest.raises((IntegrityError, OSError)):
            cas.get_file(cid, output)
        assert output.read_bytes() == b"keep"
        assert list(root.iterdir()) == [output]

    def test_valid_brotli_with_wrong_content_fails_checked_reads(
        self, tmp_path: Path
    ) -> None:
        kv = Kv.memory()
        # Brotli has no checksum: this is a valid stream for the wrong content.
        kv.put(BROTLI_HELLO, BROTLI_FRAME.replace(b"hello", b"jello"))
        cas = Cas.kv(kv, compression="br")
        cid = Cid.of(b"hello")
        assert cas.size(cid) == 5  # Sizes/ranges do not verify the CID.
        assert cas.get_range(cid, 0, 1) == b"j"
        with pytest.raises(IntegrityError):
            cas.get(cid)
        directory = tmp_path
        output = Path(directory) / "output"
        output.write_bytes(b"keep")
        with pytest.raises(IntegrityError):
            cas.get_file(cid, output)
        assert output.read_bytes() == b"keep"
        assert list(Path(directory).iterdir()) == [output]

    def test_invalid_wrapped_downloads_preserve_the_destination(
        self, tmp_path_factory: pytest.TempPathFactory
    ) -> None:
        for codec, key, encode, _ in WRAPPED_CODECS:
            frame = encode(b"hello")
            checksum = -4 if codec == "deflate" else -8
            wrong_checksum = (
                frame[:checksum] + bytes([frame[checksum] ^ 1]) + frame[checksum + 1 :]
            )
            other_wrapper = (
                gzip.compress(b"hello")
                if codec == "deflate"
                else zlib.compress(b"hello")
            )
            for broken in (
                b"",
                b"not compressed",
                frame[:-1],
                wrong_checksum,
                frame + b"junk",
                frame + frame,
                zlib.compress(b"hello", wbits=-15),
                other_wrapper,
            ):
                directory = tmp_path_factory.mktemp("case")
                root = Path(directory)
                kv = Kv.memory()
                kv.put(key, broken)
                cas = Cas.kv(kv, compression=codec)
                cid = Cid.of(b"hello")
                for operation in (
                    cas.get,
                    cas.size,
                    lambda cid: cas.get_range(cid, 0, 1),
                ):
                    with pytest.raises((IntegrityError, OSError)):
                        operation(cid)
                output = root / "output"
                output.write_bytes(b"keep")
                with pytest.raises((IntegrityError, OSError)):
                    cas.get_file(cid, output)
                assert output.read_bytes() == b"keep"
                assert list(root.iterdir()) == [output]

    def test_legacy_compressed_objects_have_logical_cids_and_separate_raw_keys(
        self,
    ) -> None:
        kv = Kv.memory()
        kv.put(HELLO, LEGACY)
        cas = Cas.kv(kv, compression="zstd")
        cid = Cid.of(b"hello")
        assert cas.get(cid) == b"hello"
        assert cas.size(cid) == 5
        assert cas.get_range(cid, 1, 3) == b"ell"
        assert cas.get_range(cid, 5, 1) == b""
        assert cas.put(b"hello") == cid
        assert not Cas.kv(kv).has(cid)
        assert Cas.kv(kv).put(b"hello") == cid
        assert kv.get(HELLO.removesuffix(b".zst")) == b"hello"
        prefixed = Cas.kv(kv, "p/", compression="zstd", level=0)
        assert prefixed.put(b"hello") == cid
        assert kv.exists(b"p/" + HELLO)
        assert cas.info()["compression"] == "zstd"
        assert cas.info()["level"] == 3
        assert "compression" not in Cas.kv(kv).info()

    @pytest.mark.parametrize("compression", CODECS)
    def test_compressed_files_are_checked_before_publication(
        self, tmp_path: Path, compression
    ) -> None:
        directory = tmp_path
        root = Path(directory)
        kv = Kv.memory()
        cas = Cas.kv(kv, compression=compression)
        source = root / "source"
        source.write_bytes(b"hello" * 100_000)
        cid = cas.put_file(source)
        assert cid == Cid.of(source.read_bytes())
        output = root / "output"
        assert cas.get_file(cid, output) == source.stat().st_size
        assert output.read_bytes() == source.read_bytes()
        assert cas.get_file(Cid.of(b"missing"), output) is None
        assert output.read_bytes() == source.read_bytes()

    @pytest.mark.parametrize(
        "broken, error",
        (
            (b"not zstd", (IntegrityError, OSError)),
            (b"", (IntegrityError, OSError)),
            (LEGACY[:-1], (IntegrityError, OSError)),
            (LEGACY + b"junk", (IntegrityError, OSError)),
            (LEGACY[:-5] + b"wrong", IntegrityError),
        ),
    )
    def test_corrupt_compressed_download_preserves_destination(
        self, tmp_path: Path, broken, error
    ) -> None:
        directory = tmp_path
        root = Path(directory)
        kv = Kv.memory()
        kv.put(HELLO, broken)
        cas = Cas.kv(kv, compression="zstd")
        output = root / "output"
        output.write_bytes(b"keep")
        with pytest.raises(error):
            cas.get_file(Cid.of(b"hello"), output)
        assert output.read_bytes() == b"keep"
        assert list(root.iterdir()) == [output]
