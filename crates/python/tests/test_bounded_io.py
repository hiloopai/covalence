"""Bounded file-object transfers against the installed native wheel."""

import base64
import hashlib
import io
import os
import tempfile
from collections.abc import Callable
from unittest import mock

import pytest
from covalence import Cas, Cid, IntegrityError, Kv, StoreError

from .http_helpers import MultipartFailureS3

PART_BYTES = 8 << 20
CALLBACK_BYTES = 1 << 20
U64_MAX = (1 << 64) - 1


def key_for(cid):
    digest = base64.b32encode(cid.digest).decode("ascii").lower().rstrip("=")
    return f"blake3/{digest}/bytes".encode("ascii")


class OwnedBytes(io.BytesIO):
    def __init__(self, data=b""):
        super().__init__(data)
        self.flushes = 0
        self.closes = 0

    def flush(self):
        self.flushes += 1
        return super().flush()

    def close(self):
        self.closes += 1
        return super().close()


class ShortSource(OwnedBytes):
    def __init__(self, data, *, mutable=False):
        super().__init__(data)
        self.mutable = mutable
        self.requests = []

    def read(self, count):
        self.requests.append(count)
        result = super().read(min(count, 3))
        return bytearray(result) if self.mutable else result


class MeasuredSource(OwnedBytes):
    def __init__(self, data):
        super().__init__(data)
        self.requests = []
        self.bytes_read = 0

    def read(self, count):
        self.requests.append(count)
        result = super().read(count)
        self.bytes_read += len(result)
        return result


class ChangedOnRewind(OwnedBytes):
    """Change only after the hash pass has observed EOF and seeks to start again."""

    def __init__(self, first, second):
        super().__init__(first)
        self.second = second
        self.saw_eof = False
        self.changed = False
        self.second_reads = 0

    def read(self, count):
        if self.changed:
            self.second_reads += 1
        result = super().read(count)
        if result == b"":
            self.saw_eof = True
        return result

    def seek(self, offset, whence=0):
        if self.saw_eof and not self.changed and offset == 0 and whence == 0:
            self.changed = True
            super().seek(0)
            super().truncate(0)
            super().write(self.second)
        return super().seek(offset, whence)


class PartialSink:
    def __init__(self, count=3):
        self.count = count
        self.data = bytearray()
        self.calls = 0
        self.flushes = 0
        self.closes = 0

    def write(self, data):
        self.calls += 1
        accepted = min(self.count, len(data))
        self.data.extend(data[:accepted])
        return accepted

    def flush(self):
        self.flushes += 1

    def close(self):
        self.closes += 1


class CallbackSink:
    def __init__(self, callback):
        self.callback = callback

    def write(self, data):
        return self.callback(data)


class TestFileObjectCid:
    def test_hashes_one_complete_pass_from_zero_without_storage_or_source_ownership(
        self,
    ) -> None:
        data = b"\x00known raw BLAKE3 bytes\xff"
        source = MeasuredSource(data)
        source.seek(7)
        # This operation needs neither a CAS instance nor storage configuration.
        with mock.patch.dict(os.environ, {}, clear=True):
            cid = Cid.of_fileobj(source, max_bytes=len(data), expected_length=len(data))
        assert cid == Cid.of(data)
        assert (cid.codec.name, cid.hash.name, len(cid.digest)) == ("raw", "blake3", 32)
        assert source.bytes_read == len(data)
        assert source.tell() == len(data)
        assert (source.closed, source.closes, source.flushes) == (False, 0, 0)

    def test_large_source_hashes_one_pass_in_bounded_read_callbacks(self) -> None:
        data = bytes(range(256)) * (2 * CALLBACK_BYTES // 256) + b"tail"
        source = MeasuredSource(data)
        assert Cid.of_fileobj(source, max_bytes=len(data)) == Cid.of(data)
        assert source.bytes_read == len(data)
        assert len(source.requests) >= 3
        assert all((0 < count <= CALLBACK_BYTES for count in source.requests))
        assert source.tell() == len(data)

    def test_short_bytes_and_bytearray_reads_have_the_same_raw_cid(self) -> None:
        data = bytes(range(256)) * 17 + b"tail"
        for mutable in (False, True):
            source = ShortSource(data, mutable=mutable)
            assert Cid.of_fileobj(
                source, max_bytes=len(data), expected_length=len(data)
            ) == Cid.of(data)
            assert source.tell() == len(data)
            assert (source.closed, source.closes, source.flushes) == (False, 0, 0)

    @pytest.mark.parametrize(
        "data, maximum, expected",
        (
            (b"", 0, None),
            (b"", 0, 0),
            (b"payload", 7, 7),
            (b"payload", 8, 7),
            (b"", U64_MAX, 0),
        ),
    )
    def test_empty_zero_cap_and_exact_expected_lengths(
        self, data, maximum, expected
    ) -> None:
        source = OwnedBytes(data)
        assert Cid.of_fileobj(
            source, max_bytes=maximum, expected_length=expected
        ) == Cid.of(data)
        assert source.tell() == len(data)
        assert not source.closed

    @pytest.mark.parametrize(
        "data, maximum, expected",
        (
            (b"payload", 0, None),
            (b"payload", 6, None),
            (b"payload", 7, 6),
            (b"payload", 8, 8),
            (b"", 1, 1),
        ),
    )
    def test_too_long_or_short_sources_fail_without_closing_the_caller(
        self, data, maximum, expected
    ) -> None:
        source = OwnedBytes(data)
        with pytest.raises(ValueError):
            Cid.of_fileobj(source, max_bytes=maximum, expected_length=expected)
        assert (source.closed, source.closes, source.flushes) == (False, 0, 0)

    def test_invalid_bound_relationship_precedes_seek_and_read(self) -> None:
        class Uncalled:
            def read(self, count):
                raise AssertionError("read must not run")

            def seek(self, offset, whence=0):
                raise AssertionError("seek must not run")

        with pytest.raises(ValueError):
            Cid.of_fileobj(Uncalled(), max_bytes=2, expected_length=3)

    def test_hash_read_and_seek_exceptions_preserve_identity(self) -> None:
        class FailingSource(OwnedBytes):
            def __init__(self, phase, failure):
                super().__init__(b"bytes")
                self.phase = phase
                self.failure = failure

            def read(self, count):
                if self.phase == "read":
                    raise self.failure
                return super().read(count)

            def seek(self, offset, whence=0):
                if self.phase == "seek":
                    raise self.failure
                return super().seek(offset, whence)

        for phase in ("read", "seek"):
            failure = RuntimeError("hash source disconnected")
            source = FailingSource(phase, failure)
            with pytest.raises(RuntimeError) as raised:
                Cid.of_fileobj(source, max_bytes=5)
            assert raised.value is failure
            assert (source.closed, source.closes, source.flushes) == (False, 0, 0)

    def test_hash_reader_rejects_wrong_types_and_oversized_callback_results(
        self,
    ) -> None:
        class BadSource(OwnedBytes):
            def __init__(self, result):
                super().__init__()
                self.result = result

            def read(self, count):
                return self.result(count)

        for result in (
            lambda _n: None,
            lambda _n: "bytes",
            lambda _n: True,
            lambda _n: memoryview(b"x"),
            lambda n: b"x" * (n + 1),
        ):
            source = BadSource(result)
            with pytest.raises((TypeError, ValueError)):
                Cid.of_fileobj(source, max_bytes=10)
            assert not source.closed

    @pytest.mark.parametrize("field", ("max_bytes", "expected_length"))
    @pytest.mark.parametrize("invalid", (-1, 1 << 64))
    def test_hash_bounds_are_keyword_only_unsigned_64_bit_values(
        self, field, invalid
    ) -> None:
        with pytest.raises(OverflowError):
            Cid.of_fileobj(io.BytesIO(), **{"max_bytes": U64_MAX, field: invalid})
        for invalid in ("1", 1.5):
            with pytest.raises(TypeError):
                Cid.of_fileobj(io.BytesIO(), **{"max_bytes": U64_MAX, field: invalid})
        with pytest.raises(TypeError):
            Cid.of_fileobj(io.BytesIO(), 0)


class TestBoundedFileObject:

    def test_upload_resets_source_to_zero_and_leaves_it_open_at_eof(
        self, local_cas_factory: Callable[[], Cas]
    ) -> None:
        data = b"\x00binary\xff evidence"
        cas = local_cas_factory()
        source = OwnedBytes(data)
        source.seek(5)
        cid = cas.put_fileobj(source, max_bytes=len(data), expected_length=len(data))
        assert cid == Cid.of(data)
        assert cas.get(cid) == data
        assert source.tell() == len(data)
        assert (source.closed, source.closes, source.flushes) == (False, 0, 0)

    def test_upload_accepts_short_bytes_and_bytearray_reads(
        self, local_cas_factory: Callable[[], Cas]
    ) -> None:
        data = bytes(range(256)) * 31 + b"tail"
        for mutable in (False, True):
            cas = local_cas_factory()
            source = ShortSource(data, mutable=mutable)
            assert cas.put_fileobj(source, max_bytes=len(data)) == Cid.of(data)
            assert cas.get(Cid.of(data)) == data
            assert source.requests
            assert all((count > 0 for count in source.requests))
            assert source.tell() == len(data)
            assert (source.closed, source.closes, source.flushes) == (False, 0, 0)

    def test_source_read_callbacks_are_bounded_to_one_mib(
        self, local_cas_factory: Callable[[], Cas]
    ) -> None:
        data = b"x" * (2 * CALLBACK_BYTES + 7)
        cas = local_cas_factory()
        source = MeasuredSource(data)
        assert cas.put_fileobj(source, max_bytes=len(data)) == Cid.of(data)
        assert source.requests
        assert all((0 < count <= CALLBACK_BYTES for count in source.requests))
        assert source.tell() == len(data)

        sink = PartialSink(CALLBACK_BYTES)
        requests: list[int] = []

        def write(chunk: bytes) -> int:
            requests.append(len(chunk))
            return sink.write(chunk)

        assert cas.get_to(
            Cid.of(data), CallbackSink(write), max_bytes=len(data)
        ) == len(data)
        assert sink.data == data
        assert requests
        assert all((0 < count <= CALLBACK_BYTES for count in requests))
        assert (sink.flushes, sink.closes) == (0, 0)

    def test_real_binary_files_keep_caller_ownership_and_sink_position(self) -> None:
        data = b"native file bytes\x00\xff"
        cas = Cas.memory()
        with tempfile.TemporaryFile("w+b") as source, tempfile.TemporaryFile(
            "w+b"
        ) as target:
            source.write(data)
            source.seek(3)
            cid = cas.put_fileobj(
                source, max_bytes=len(data), expected_length=len(data)
            )
            target.write(b"prefix/")
            assert cas.get_to(cid, target, max_bytes=len(data)) == len(data)
            assert not source.closed
            assert not target.closed
            assert source.tell() == len(data)
            target.seek(0)
            assert target.read() == b"prefix/" + data

    def test_missing_and_empty_are_distinct_and_neither_writes(
        self, local_cas_factory: Callable[[], Cas]
    ) -> None:
        cas = local_cas_factory()
        source = OwnedBytes()
        empty = cas.put_fileobj(source, max_bytes=0, expected_length=0)
        assert empty == Cid.of(b"")
        sink = PartialSink()
        assert cas.get_to(empty, sink, max_bytes=0, expected_length=0) == 0
        assert (
            cas.get_to(Cid.of(b"missing"), sink, max_bytes=3, expected_length=3) is None
        )
        assert (sink.calls, sink.data, sink.flushes, sink.closes) == (0, b"", 0, 0)
        assert not source.closed

    def test_download_handles_partial_writes(
        self, local_cas_factory: Callable[[], Cas]
    ) -> None:
        data = bytes(range(256)) * 33
        cas = local_cas_factory()
        cid = cas.put(data)
        sink = PartialSink()
        assert cas.get_to(
            cid, sink, max_bytes=len(data), expected_length=len(data)
        ) == len(data)
        assert sink.data == data
        assert sink.calls > 1
        assert (sink.flushes, sink.closes) == (0, 0)

    def test_download_never_flushes_or_closes_owned_writer(self) -> None:
        cas = Cas.memory()
        data = b"verified"
        sink = OwnedBytes(b"prefix/")
        sink.seek(0, io.SEEK_END)
        assert cas.get_to(cas.put(data), sink, max_bytes=len(data)) == len(data)
        assert sink.getvalue() == b"prefix/" + data
        assert (sink.closed, sink.closes, sink.flushes) == (False, 0, 0)

    def test_actual_download_limit_and_exact_expected_length_are_enforced(
        self, local_cas_factory: Callable[[], Cas]
    ) -> None:
        data = b"some bytes"
        cas = local_cas_factory()
        cid = cas.put(data)
        for maximum, expected in (
            (4, None),
            (len(data), len(data) - 1),
            (len(data) + 1, len(data) + 1),
        ):
            sink = PartialSink()
            with pytest.raises(ValueError):
                cas.get_to(cid, sink, max_bytes=maximum, expected_length=expected)
            assert len(sink.data) <= maximum
            assert bytes(sink.data) == data[: len(sink.data)]
            assert (sink.flushes, sink.closes) == (0, 0)

    def test_invalid_write_counts_are_rejected_without_implicit_success(self) -> None:
        cas = Cas.memory()
        cid = cas.put(b"payload")
        for result in (None, True, False, -1, 0, 8, 1.5, "7"):
            calls = []

            def write(data, calls=calls, result=result):
                calls.append(data)
                return result

            with pytest.raises((TypeError, ValueError, OSError)):
                cas.get_to(cid, CallbackSink(write), max_bytes=7)
            assert len(calls) == 1

    def test_writer_exception_identity_survives_native_io(
        self, local_cas_factory: Callable[[], Cas]
    ) -> None:
        data = b"partial progress"
        cas = local_cas_factory()
        failure = RuntimeError("writer disconnected")
        sink = PartialSink(2)

        def write(chunk, sink=sink, failure=failure):
            if sink.calls:
                raise failure
            return sink.write(chunk)

        with pytest.raises(RuntimeError) as raised:
            cas.get_to(cas.put(data), CallbackSink(write), max_bytes=len(data))
        assert raised.value is failure
        assert sink.data == data[:2]
        assert (sink.flushes, sink.closes) == (0, 0)
        assert cas.get(Cid.of(data)) == data

    def test_invalid_bound_relationship_precedes_every_callback(self) -> None:
        class Uncalled:
            def read(self, count):
                raise AssertionError("read must not run")

            def seek(self, offset, whence=0):
                raise AssertionError("seek must not run")

            def write(self, data):
                raise AssertionError("write must not run")

        cas = Cas.memory()
        with pytest.raises(ValueError):
            cas.put_fileobj(Uncalled(), max_bytes=2, expected_length=3)
        with pytest.raises(ValueError):
            cas.get_to(Cid.of(b"data"), Uncalled(), max_bytes=2, expected_length=3)

    def test_bounds_are_keyword_only_unsigned_64_bit_values(self) -> None:
        cas = Cas.memory()
        cid = cas.put(b"")
        for field in ("max_bytes", "expected_length"):
            for invalid in (-1, 1 << 64):
                arguments = {"max_bytes": U64_MAX, field: invalid}
                with pytest.raises(OverflowError):
                    cas.put_fileobj(io.BytesIO(), **arguments)
                with pytest.raises(OverflowError):
                    cas.get_to(cid, io.BytesIO(), **arguments)
            for invalid in ("1", 1.5):
                arguments = {"max_bytes": U64_MAX, field: invalid}
                with pytest.raises(TypeError):
                    cas.put_fileobj(io.BytesIO(), **arguments)
                with pytest.raises(TypeError):
                    cas.get_to(cid, io.BytesIO(), **arguments)
        assert (
            cas.put_fileobj(io.BytesIO(), max_bytes=U64_MAX, expected_length=0) == cid
        )
        assert cas.get_to(cid, io.BytesIO(), max_bytes=U64_MAX, expected_length=0) == 0
        with pytest.raises(TypeError):
            cas.put_fileobj(io.BytesIO(), 0)
        with pytest.raises(TypeError):
            cas.get_to(cid, io.BytesIO(), 0)

    def test_source_limit_and_expected_length_publish_no_block(
        self, local_cas_factory: Callable[[], Cas]
    ) -> None:
        data = b"payload"
        for maximum, expected in (
            (0, None),
            (len(data) - 1, None),
            (len(data), len(data) - 1),
            (len(data) + 1, len(data) + 1),
        ):
            cas = local_cas_factory()
            source = OwnedBytes(data)
            with pytest.raises(ValueError):
                cas.put_fileobj(source, max_bytes=maximum, expected_length=expected)
            assert not cas.has(Cid.of(data))
            assert (source.closed, source.closes, source.flushes) == (False, 0, 0)

    def test_bad_read_returns_are_rejected_before_publication(self) -> None:
        class BadSource(OwnedBytes):
            def __init__(self, result):
                super().__init__()
                self.result = result

            def read(self, count):
                return self.result(count)

        for result in (
            lambda _n: None,
            lambda _n: "bytes",
            lambda _n: True,
            lambda _n: 3,
            lambda _n: memoryview(b"x"),
            lambda n: b"x" * (n + 1),
        ):
            cas = Cas.memory()
            source = BadSource(result)
            with pytest.raises((TypeError, ValueError)):
                cas.put_fileobj(source, max_bytes=10)
            assert cas.stats() == {"blocks": 0, "bytes": 0}
            assert (source.closed, source.closes, source.flushes) == (False, 0, 0)

    @pytest.mark.parametrize("phase", ("read", "seek"))
    def test_read_and_seek_exception_identity_is_preserved(self, phase) -> None:
        failure = OSError("source unavailable")

        class FailingSource(OwnedBytes):
            def __init__(self, data, phase, failure):
                super().__init__(data)
                self.phase = phase
                self.failure = failure

            def read(self, count):
                if self.phase == "read":
                    raise self.failure
                return super().read(count)

            def seek(self, offset, whence=0):
                if self.phase == "seek":
                    raise self.failure
                return super().seek(offset, whence)

        cas = Cas.memory()
        source = FailingSource(b"bytes", phase, failure)
        with pytest.raises(OSError) as raised:
            cas.put_fileobj(source, max_bytes=5)
        assert raised.value is failure
        assert cas.stats() == {"blocks": 0, "bytes": 0}
        assert (source.closed, source.closes, source.flushes) == (False, 0, 0)

    def test_invalid_seek_results_are_rejected_before_reading(self) -> None:
        class InvalidSeek(OwnedBytes):
            def __init__(self, result):
                super().__init__(b"payload")
                self.result = result
                self.reads = 0

            def seek(self, offset, whence=0):
                super().seek(offset, whence)
                return self.result

            def read(self, count):
                self.reads += 1
                return super().read(count)

        for result in (None, True, False, 1, -1, 0.0, "0"):
            cas = Cas.memory()
            source = InvalidSeek(result)
            with pytest.raises((TypeError, ValueError, OverflowError)):
                cas.put_fileobj(source, max_bytes=7)
            assert source.reads == 0
            assert cas.stats() == {"blocks": 0, "bytes": 0}

    def test_second_rewind_exception_is_preserved_before_publication(self) -> None:
        failure = RuntimeError("second rewind failed")

        class FailingRewind(ChangedOnRewind):
            def seek(self, offset, whence=0):
                if self.saw_eof:
                    raise failure
                return super().seek(offset, whence)

        cas = Cas.memory()
        source = FailingRewind(b"payload", b"payload")
        with pytest.raises(RuntimeError) as raised:
            cas.put_fileobj(source, max_bytes=7)
        assert raised.value is failure
        assert cas.stats() == {"blocks": 0, "bytes": 0}
        assert not source.closed

    def test_second_pass_changes_never_publish_a_new_block(
        self, local_cas_factory: Callable[[], Cas]
    ) -> None:
        first = b"first content"
        for second in (b"other content", first + b"!", first[:-1], b""):
            cas = local_cas_factory()
            source = ChangedOnRewind(first, second)
            with pytest.raises((IntegrityError, ValueError, OSError)):
                cas.put_fileobj(
                    source, max_bytes=len(first) + 1, expected_length=len(first)
                )
            assert source.changed
            assert source.second_reads > 0
            assert not cas.has(Cid.of(first))
            assert not cas.has(Cid.of(second))
            assert (source.closed, source.closes, source.flushes) == (False, 0, 0)

    def test_deduplication_still_checks_the_entire_second_pass(
        self, local_cas_factory: Callable[[], Cas]
    ) -> None:
        first = b"already present"
        for second in (b"changed content", first + b"!", first[:-1]):
            cas = local_cas_factory()
            cid = cas.put(first)
            source = ChangedOnRewind(first, second)
            with pytest.raises((IntegrityError, ValueError, OSError)):
                cas.put_fileobj(
                    source, max_bytes=len(first) + 1, expected_length=len(first)
                )
            assert source.changed
            assert source.second_reads > 0
            assert cas.get(cid) == first
            assert not cas.has(Cid.of(second))

    @pytest.mark.parametrize("present", (False, True))
    def test_empty_first_pass_cannot_grow_before_storage_or_deduplication(
        self, local_cas_factory: Callable[[], Cas], present
    ) -> None:
        cas = local_cas_factory()
        empty = Cid.of(b"")
        if present:
            cas.put(b"")
        source = ChangedOnRewind(b"", b"grew")
        with pytest.raises(ValueError):
            cas.put_fileobj(source, max_bytes=4, expected_length=0)
        assert source.changed
        assert cas.has(empty) == present
        if present:
            assert cas.get(empty) == b""
        assert not cas.has(Cid.of(b"grew"))
        assert not source.closed

    def test_deduplicated_source_callback_failure_is_not_skipped(
        self, local_cas_factory: Callable[[], Cas]
    ) -> None:
        cas = local_cas_factory()
        data = b"already present"
        cid = cas.put(data)
        failure = RuntimeError("second pass disconnected")

        class FailingSecondPass(ChangedOnRewind):
            def read(self, count, failure=failure):
                if self.changed:
                    raise failure
                return super().read(count)

        source = FailingSecondPass(data, data)
        with pytest.raises(RuntimeError) as raised:
            cas.put_fileobj(source, max_bytes=len(data))
        assert raised.value is failure
        assert cas.get(cid) == data
        assert not source.closed

    def test_valid_deduplication_finishes_the_second_source_pass(
        self, local_cas_factory: Callable[[], Cas]
    ) -> None:
        data = b"already present"
        cas = local_cas_factory()
        cid = cas.put(data)
        source = ChangedOnRewind(data, data)
        assert cas.put_fileobj(source, max_bytes=len(data)) == cid
        assert source.changed
        assert source.second_reads > 0
        assert source.tell() == len(data)
        assert (source.closed, source.closes, source.flushes) == (False, 0, 0)

    def test_corrupt_existing_kv_bytes_are_never_overwritten_or_trusted(self) -> None:
        kv = Kv.memory()
        cas = Cas.kv(kv)
        data = b"valid bytes"
        cid = Cid.of(data)
        key = key_for(cid)
        kv.put(key, b"wrong bytes")
        assert cas.put_fileobj(io.BytesIO(data), max_bytes=len(data)) == cid
        assert kv.get(key) == b"wrong bytes"
        sink = OwnedBytes()
        with pytest.raises(IntegrityError):
            cas.get_to(cid, sink, max_bytes=len(data), expected_length=len(data))
        assert (sink.closed, sink.closes, sink.flushes) == (False, 0, 0)


class DigestSink:
    def __init__(self):
        self.length = 0
        self.chunks = []
        self.digest = hashlib.sha256()
        self.flushes = 0
        self.closes = 0

    def write(self, data):
        self.length += len(data)
        self.chunks.append(len(data))
        self.digest.update(data)
        return len(data)

    def close(self):
        self.closes += 1

    def flush(self):
        self.flushes += 1


@pytest.mark.usefixtures("ranged_s3")
class TestS3BoundedDownload:

    def test_s3_streams_bounded_chunks_over_signed_serial_ranges(
        self, ranged_s3, s3_cas
    ) -> None:
        data = bytes(range(256)) * (3 * PART_BYTES // 256) + b"tail"
        cid = seed(ranged_s3, data)
        sink = DigestSink()
        assert s3_cas.get_to(
            cid, sink, max_bytes=len(data), expected_length=len(data)
        ) == len(data)
        assert sink.length == len(data)
        assert sink.digest.digest() == hashlib.sha256(data).digest()
        assert len(sink.chunks) >= 4
        assert max(sink.chunks) <= CALLBACK_BYTES
        assert (sink.flushes, sink.closes) == (0, 0)
        assert [value for _method, value in ranged_s3.headers] == [
            f"bytes={index * PART_BYTES}-{(index + 1) * PART_BYTES - 1}"
            for index in range(4)
        ]
        assert_ranged_only(ranged_s3)

    def test_s3_actual_bytes_cannot_exceed_the_caller_sink_limit(
        self, ranged_s3, s3_cas
    ) -> None:
        data = b"x" * (2 * PART_BYTES + 11)
        cid = seed(ranged_s3, data)
        maximum = PART_BYTES + 5
        sink = DigestSink()
        with pytest.raises(ValueError):
            s3_cas.get_to(cid, sink, max_bytes=maximum)
        assert sink.length <= maximum
        assert all((length <= CALLBACK_BYTES for length in sink.chunks))
        assert (sink.flushes, sink.closes) == (0, 0)
        assert_ranged_only(ranged_s3)

    def test_s3_corrupt_or_truncated_existing_object_fails_integrity(
        self, ranged_s3, s3_cas
    ) -> None:
        expected = b"valid content"
        cid = Cid.of(expected)
        for data in (b"wrong content", expected[:-1]):
            seed(ranged_s3, data, cid=cid)
            sink = DigestSink()
            with pytest.raises(IntegrityError):
                s3_cas.get_to(
                    cid,
                    sink,
                    max_bytes=len(expected),
                    expected_length=len(expected),
                )
            assert (sink.flushes, sink.closes) == (0, 0)
        assert_ranged_only(ranged_s3)

    def test_s3_invalid_bound_relationship_performs_no_http_or_callback(
        self, ranged_s3, s3_cas
    ) -> None:
        sink = DigestSink()
        with pytest.raises(ValueError):
            s3_cas.get_to(Cid.of(b"unused"), sink, max_bytes=1, expected_length=2)
        assert sink.length == 0
        assert ranged_s3.requests == []
        assert ranged_s3.headers == []

    def test_s3_empty_and_missing_never_invoke_the_writer(
        self, ranged_s3, s3_cas
    ) -> None:
        empty = seed(ranged_s3, b"")
        sink = DigestSink()
        assert s3_cas.get_to(empty, sink, max_bytes=0, expected_length=0) == 0
        missing = Cid.of(b"missing")
        assert s3_cas.get_to(missing, sink, max_bytes=0) is None
        assert s3_cas.get_to(missing, sink, max_bytes=7, expected_length=7) is None
        assert (sink.length, sink.chunks, sink.flushes, sink.closes) == (0, [], 0, 0)
        assert_ranged_only(ranged_s3)

    def test_s3_second_pass_source_error_retains_multipart_cleanup_failure(
        self, http_server
    ) -> None:
        server = http_server(MultipartFailureS3)
        os.environ["AWS_ENDPOINT_URL"] = f"http://127.0.0.1:{server.server_address[1]}"
        cas = Cas.kv(Kv.s3("s3://bucket/p", region="us-east-1", concurrency=1))
        data = b"x" * (PART_BYTES + 1)
        for denied in (False, True):
            server.requests.clear()
            server.abort_denied = denied
            failure = RuntimeError("file-object source disconnected")

            class FailingSecondPass(ChangedOnRewind):
                def read(self, count, failure=failure):
                    if self.changed:
                        raise failure
                    return super().read(count)

            source = FailingSecondPass(data, data)
            with pytest.raises(StoreError if denied else RuntimeError) as raised:
                cas.put_fileobj(source, max_bytes=len(data), expected_length=len(data))
            if denied:
                assert raised.value.__cause__ is failure
                assert "failed-source-upload" in str(raised.value)
                assert "403" in str(raised.value)
            else:
                assert raised.value is failure
            assert [method for method, _path in server.requests] == ["POST", "DELETE"]
            assert (source.closed, source.flushes, source.closes) == (False, 0, 0)

    def test_s3_file_object_upload_never_replaces_existing_corrupt_bytes(
        self, ranged_s3, s3_cas
    ) -> None:
        data = b"valid content"
        cid = Cid.of(data)
        seed(ranged_s3, b"wrong content", cid=cid)
        source = OwnedBytes(data)
        assert s3_cas.put_fileobj(source, max_bytes=len(data)) == cid
        assert source.tell() == len(data)
        assert not source.closed
        assert list(ranged_s3.objects.values()) == [b"wrong content"]
        with pytest.raises(IntegrityError):
            s3_cas.get_to(
                cid, DigestSink(), max_bytes=len(data), expected_length=len(data)
            )


def seed(server, data, *, cid=None):
    key = Cid.of(data) if cid is None else cid
    path = "/bucket/p/" + key_for(key).decode("ascii")
    server.objects[path] = data
    return key


def assert_ranged_only(server):
    assert server.headers
    assert all(
        (method == "GET" and value is not None for method, value in server.headers)
    )
    for method, _path, query in server.requests:
        assert method == "GET"
        assert "range" in query["X-Amz-SignedHeaders"][0].split(";")
    assert server.peak_before_headers == 1
