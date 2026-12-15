"""Exercise the native HTTP block client over loopback."""

from collections.abc import Callable
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import pytest
from covalence import (
    Cas,
    Cid,
    DeniedError,
    IntegrityError,
    StoreError,
    UnavailableError,
    UnsupportedError,
    Value,
)
from covalence.cache import MemoryLruCache
from covalence.cas import CachedCas


def test_block_transport(
    http_server: Callable[[type[BaseHTTPRequestHandler]], ThreadingHTTPServer],
) -> None:
    requests: list[tuple[str, str, str | None]] = []
    blocks: dict[str, bytes] = {}
    status: int | None = None
    encoding = "identity"
    chunked = False
    corrupt = False

    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def serve(self) -> None:
            self.close_connection = True
            requests.append(
                (self.command, self.path, self.headers.get("Authorization"))
            )
            if self.command == "PUT":
                body = self.rfile.read(int(self.headers["Content-Length"]))
                blocks[self.path] = b"bad" if corrupt else body
                self.send_response(201)
                self.send_header("Connection", "close")
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
            data = blocks.get(self.path)
            self.send_response(status or (404 if data is None else 200))
            self.send_header("Connection", "close")
            self.send_header("Content-Encoding", encoding)
            if status == 302:
                self.send_header("Location", "/redirected")
            if chunked:
                self.send_header("Transfer-Encoding", "chunked")
            elif data is not None:
                self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            if data and self.command == "GET":
                if chunked:
                    data = f"{len(data):x}\r\n".encode() + data + b"\r\n0\r\n\r\n"
                self.wfile.write(data)

        do_GET = do_HEAD = do_PUT = serve

        def log_message(self, format: str, *args: object) -> None:
            pass

    server = http_server(Handler)
    url = f"http://127.0.0.1:{server.server_port}/v1/cas/"
    client = Cas.http(url, bearer="fixture", max_bytes=4)
    value = Value("abc")
    key = value.cid()
    path = f"/v1/cas/{key.to_raw()}"
    assert client.get(key) is None
    assert client.put_value(value) == key
    assert client.size(key) == 4
    assert client.get(key) == value.encode()
    assert requests == [
        (method, path, "Bearer fixture")
        for method in ("GET", "PUT", "GET", "HEAD", "GET")
    ]
    assert blocks == {path: value.encode()}
    assert client.get(client.put(b"")) == b""
    assert client.put_from(key, [value.encode()], 4) == key.to_raw()
    requests.clear()
    with pytest.raises(IntegrityError):
        client.put_from(key, [b"oops"], 4)
    with pytest.raises(StoreError):
        client.put_from(Cid.of(b"large"), [b"large"], 5)
    with pytest.raises(StoreError):
        client.put(b"large")
    with pytest.raises(UnsupportedError):
        client.get(Cid.of(b"", "sha256"))
    with pytest.raises(UnsupportedError):
        client.get(Cid.of(b"", codec="git-raw"))
    assert not requests

    for status, error in (
        (401, DeniedError),
        (403, DeniedError),
        (429, UnavailableError),
        (503, UnavailableError),
        (302, StoreError),
    ):
        with pytest.raises(error) as exc:
            client.get(key)
        assert "fixture" not in str(exc.value)
    assert len(requests) == 5
    status = None
    encoding = "gzip"
    with pytest.raises(IntegrityError):
        client.get(key)
    encoding = "identity"
    blocks[path] = b"large"
    for chunked in (False, True):
        with pytest.raises(StoreError, match="limit"):
            client.get(key)
    blocks[path] = b"oops"
    with pytest.raises(IntegrityError):
        client.get(key)
    with pytest.raises(IntegrityError):
        client.get_range(key, 0, 1)
    status = 404
    with pytest.raises(UnavailableError):
        client.put(b"new")
    status = None
    corrupt = True
    with pytest.raises(IntegrityError):
        client.put(b"new")

    cache = MemoryLruCache[Cid, bytes](4)
    cached = CachedCas(cache, client)
    with pytest.raises(IntegrityError):
        cached.put(value.encode())
    assert cache.get(key.to_raw()) is None
    corrupt = False
    requests.clear()
    assert cached.put(value.encode()) == key.to_raw()
    assert cached.get(key) == value.encode()
    with pytest.raises(UnsupportedError):
        cached.get(Cid.of(value.encode(), codec="git-raw"))
    assert [method for method, _, _ in requests] == ["PUT", "GET"]


@pytest.mark.parametrize(
    ("url", "token"),
    [
        ("http://example.org", "secret"),
        ("https://user@example.org", "secret"),
        ("https://example.org?query", "secret"),
        ("https://example.org/#fragment", "secret"),
        ("https://example.org", ""),
        ("https://example.org", "secret\r\nX: injected"),
    ],
)
def test_reject_invalid_configuration(url: str, token: str) -> None:
    with pytest.raises(ValueError) as exc:
        Cas.http(url, bearer=token)
    assert "secret" not in str(exc.value)
