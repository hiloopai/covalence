"""Controlled loopback HTTP handlers; never a native-provider qualification."""

import socket
import struct
import time
from http.server import BaseHTTPRequestHandler
from urllib.parse import parse_qs, urlsplit


class FakeS3(BaseHTTPRequestHandler):
    """Path-style S3 objects in `server.objects`, recording each request's
    method, path and query in `server.requests`, refusing the methods in
    `server.denied` with 403, and answering a GET's `Range` with its bytes.
    `server.peak` is the most requests it has served at once, each taking at
    least `server.delay` seconds."""

    def handle_request(self, body):
        with self.server.lock:
            self.server.live += 1
            self.server.peak = max(self.server.peak, self.server.live)
        try:
            time.sleep(self.server.delay)
            self.serve(body)
        finally:
            with self.server.lock:
                self.server.live -= 1

    def serve(self, body):
        url = urlsplit(self.path)
        self.server.requests.append((self.command, url.path, parse_qs(url.query)))
        if self.server.failure is not None:
            status, codes, data = self.server.failure
            self.send_response(status)
            for code in codes:
                self.send_header("x-amz-error-code", code)
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            if body:
                self.wfile.write(data)
            return
        if self.command in self.server.denied:
            self.send_response(403)
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
        if self.command == "PUT":
            body = self.rfile.read(int(self.headers["Content-Length"]))
            if self.headers["If-None-Match"] == "*" and url.path in self.server.objects:
                self.send_response(412)
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
            self.server.objects[url.path] = body
            data = b""
        elif url.path in self.server.objects:
            data = self.server.objects[url.path]
        else:
            data = b"<Error><Code>NoSuchKey</Code></Error>" if body else b""
            self.send_response(404)
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            if body:
                self.wfile.write(data)
            return
        status, headers = 200, {}
        if self.command == "GET" and (requested := self.headers["Range"]):
            first, last = (int(n) for n in requested.removeprefix("bytes=").split("-"))
            if first >= len(data):
                status, data = 416, b""
            else:
                size, data = len(data), data[first : last + 1]
                status, headers = 206, {
                    "Content-Range": f"bytes {first}-{first + len(data) - 1}/{size}",
                    "ETag": '"fake"',
                }
        self.send_response(status)
        for name, value in headers.items():
            self.send_header(name, value)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        if body:
            self.wfile.write(data)

    def do_GET(self):
        self.handle_request(True)

    def do_HEAD(self):
        self.handle_request(False)

    def do_PUT(self):
        self.handle_request(True)

    def log_message(self, *args):
        pass


class ResetConnection(BaseHTTPRequestHandler):
    """Read each request, record its method and path in `server.requests`,
    then reset the connection instead of answering."""

    def reset(self):
        self.server.requests.append((self.command, urlsplit(self.path).path))
        # The client has sent the whole request and waits for a response, so
        # it reads the reset. With a zero linger timeout, close() sends RST.
        self.connection.setsockopt(
            socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("ii", 1, 0)
        )
        self.close_connection = True
        self.connection.close()

    do_GET = do_HEAD = do_PUT = reset

    def log_message(self, *args):
        pass


class MultipartFailureS3(BaseHTTPRequestHandler):
    """Create an upload, then record whether its abort succeeds."""

    def log_message(self, *args):
        pass

    def do_POST(self):
        self.server.requests.append((self.command, self.path))
        data = b'<InitiateMultipartUploadResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><UploadId>failed-source-upload</UploadId></InitiateMultipartUploadResult>'
        self.send_response(200)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_DELETE(self):
        self.server.requests.append((self.command, self.path))
        self.send_response(403 if self.server.abort_denied else 204)
        self.send_header("Content-Length", "0")
        self.end_headers()


class RangedS3(FakeS3):
    def serve(self, body):
        # Count the controlled pre-response phase, not handler teardown after the client has
        # already received its bytes and may legitimately issue its next serial request.
        with self.server.lock:
            self.server.pending_headers += 1
            self.server.peak_before_headers = max(
                self.server.peak_before_headers, self.server.pending_headers
            )
        try:
            time.sleep(0.02)
        finally:
            with self.server.lock:
                self.server.pending_headers -= 1
        self.server.headers.append((self.command, self.headers.get("Range")))
        if self.command == "GET" and self.headers.get("Range") is None:
            self.send_response(400)
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
        return super().serve(body)
