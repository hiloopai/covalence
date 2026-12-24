"""What a gateway is sent, and how covalence.sandbox reports errors.

test_sandbox_conformance.py has what every provider does.
"""

import json
import os
import threading
from collections.abc import Iterator
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path

import pytest
from covalence import Cas, Value
from covalence.sandbox import (
    Gateway,
    Gpu,
    Mount,
    Policy,
    ProviderCapabilities,
    Providers,
    SandboxRefusedError,
    SandboxSpec,
    SandboxUnavailableError,
    Startup,
    Status,
    UnsupportedOptionsError,
    sandbox_name,
)

TOKEN = "bearer-secret"
SECRET = "bootstrap-secret"
OPEN = Policy(cpu_millis=1500, memory_mib=4096, internet=True)


class Server(HTTPServer):
    """Give every request the same answer and keep what was asked."""

    status = 200
    answer = b"{}"

    def __init__(self) -> None:
        super().__init__(("127.0.0.1", 0), Handler)
        self.requests: list[tuple[str, str | None, object]] = []
        self.url = f"http://127.0.0.1:{self.server_port}/base/"

    def reply(self, status: int, answer: object = None) -> None:
        self.status, self.answer = status, json.dumps(answer).encode()


class Handler(BaseHTTPRequestHandler):
    server: Server

    def do_POST(self) -> None:
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.requests.append((self.path, self.headers["Authorization"], body))
        self.send_response(self.server.status)
        self.send_header("Location", "/elsewhere")
        if self.server.status != 204:
            self.send_header("Content-Length", str(len(self.server.answer)))
        self.end_headers()
        if self.server.status != 204:
            self.wfile.write(self.server.answer)

    def log_message(self, format: str, *args: object) -> None:
        """Keep test output quiet."""


@pytest.fixture
def server() -> Iterator[Server]:
    with Server() as server:
        thread = threading.Thread(target=server.serve_forever)
        thread.start()
        try:
            yield server
        finally:
            server.shutdown()
            thread.join()


def spec(policy: Policy = OPEN) -> SandboxSpec:
    return SandboxSpec(
        "registry.example/agent@sha256:0",
        ["agent", "--serve"],
        policy=policy,
        lifetime_seconds=60,
        env={"TOKEN": SECRET},
    )


def test_launch_sends_the_whole_spec_and_reports_the_status(server: Server) -> None:
    gateway = Gateway(server.url, TOKEN)
    server.reply(200, {"name": "run-1", "state": "running", "handle": "ignored"})
    assert gateway.launch("run-1", spec()) == Status("up")
    [(path, authorization, body)] = server.requests
    assert (path, authorization) == ("/base/sandboxes/launch", f"Bearer {TOKEN}")
    assert body == {
        "name": "run-1",
        "spec": {
            "image": "registry.example/agent@sha256:0",
            "command": ["agent", "--serve"],
            "env": {"TOKEN": SECRET},
            "resources": {"cpu": 1.5, "memoryMiB": 4096, "gpu": None},
            "lifetimeS": 60,
            "caches": [],
        },
    }


def test_every_option_has_a_field(server: Server) -> None:
    policy = Policy(
        cpu_millis=1500,
        memory_mib=4096,
        https_hosts=["example.com"],
        gpu=Gpu("H100", 2),
        disk_gib=100,
        nested_docker=True,
        mounts=[Mount("data", "/data")],
        idle_seconds=600,
        suspend_on_idle="memory",
        reuse_setup=True,
        extensions={"example.com/region": "eu"},
    )
    full = SandboxSpec(
        "agent",
        ["agent"],
        policy=policy,
        lifetime_seconds=60,
        startup_seconds=30,
        cwd="/work",
        secret_env={"SESSION": SECRET},
        secrets={"API_TOKEN": "api"},
        identity_url="https://example.com/start",
        ports=[8080],
        labels={"team": "tools"},
        caches=["warm"],
    )
    gateway = Gateway(server.url, TOKEN, options=full.options, suspend="memory")
    assert gateway.capabilities() == ProviderCapabilities(full.options, suspend="memory")
    endpoints = {"8080": "https://run-1.example"}
    server.reply(200, {"name": "run-1", "state": "running", "endpoints": endpoints})
    assert gateway.launch("run-1", full).endpoints == {8080: "https://run-1.example"}
    [(_, _, body)] = server.requests
    assert isinstance(body, dict)
    assert body["spec"] == {
        "image": "agent",
        "command": ["agent"],
        "env": {},
        "resources": {
            "cpu": 1.5,
            "memoryMiB": 4096,
            "gpu": {"type": "H100", "count": 2},
            "diskGiB": 100,
        },
        "lifetimeS": 60,
        "caches": ["warm"],
        "cwd": "/work",
        "docker": True,
        "egress": ["example.com"],
        "extensions": {"example.com/region": "eu"},
        "identityUrl": "https://example.com/start",
        "idleS": 600,
        "suspendOnIdle": "memory",
        "startupS": 30,
        "labels": {"team": "tools"},
        "mounts": [{"volume": "data", "target": "/data", "readOnly": False}],
        "ports": [8080],
        "secretEnv": {"SESSION": SECRET},
        "secrets": {"API_TOKEN": "api"},
    }


def test_status_and_stop_accept_an_absent_sandbox(server: Server) -> None:
    gateway = Gateway(server.url, TOKEN)
    server.reply(200, None)
    assert gateway.status("run-1") == Status("missing")
    server.reply(200, {"name": "run-1", "state": "pending"})
    assert gateway.status("run-1") == Status("starting")
    server.reply(204)
    gateway.stop("run-1")
    paths = [path for path, _, _ in server.requests]
    assert paths == ["/base/sandboxes/get"] * 2 + ["/base/sandboxes/stop"]


def test_an_unbounded_sandbox_has_no_lifetime_field(server: Server) -> None:
    gateway = Gateway(server.url, TOKEN, options={"internet", "unbounded"})
    server.reply(200, {"name": "run-1", "state": "running"})
    gateway.launch("run-1", SandboxSpec("a", ["a"], policy=OPEN, lifetime_seconds=None))
    [(_, _, body)] = server.requests
    assert isinstance(body, dict)
    assert "lifetimeS" not in body["spec"]


def test_suspend_and_resume_are_sent_only_to_a_service_that_has_them(server: Server) -> None:
    for call in (Gateway(server.url, TOKEN).suspend, Gateway(server.url, TOKEN).resume):
        with pytest.raises(SandboxRefusedError):
            call("run-1")
    assert server.requests == []
    gateway = Gateway(server.url, TOKEN, suspend="memory")
    server.reply(200, {"name": "run-1", "state": "suspending"})
    assert gateway.suspend("run-1") == Status("suspending")
    server.reply(200, {"name": "run-1", "state": "starting"})
    assert gateway.resume("run-1") == Status("starting")
    paths = [path for path, _, _ in server.requests]
    assert paths == ["/base/sandboxes/suspend", "/base/sandboxes/resume"]


def test_only_a_definitive_answer_refuses_a_launch(server: Server) -> None:
    gateway = Gateway(server.url, TOKEN)
    server.reply(422, {"detail": f"no such image {SECRET}"})
    with pytest.raises(SandboxRefusedError) as refused:
        gateway.launch("run-1", spec())
    assert "no such image" in refused.value.reason
    assert SECRET not in str(refused.value)
    for call in (gateway.status, gateway.stop):
        with pytest.raises(SandboxUnavailableError):
            call("run-1")
    running = {"name": "run-1", "state": "running"}
    for status in (201, 302, 401, 404, 409, 429, 500, 503):
        server.reply(status, running)
        server.requests.clear()
        with pytest.raises(SandboxUnavailableError, match=str(status)):
            gateway.launch("run-1", spec())
        # Neither repeated nor redirected.
        assert len(server.requests) == 1


@pytest.mark.parametrize(
    "answer",
    [None, [], {"name": "other", "state": "running"}, {"name": "run-1", "state": "new"}],
)
def test_an_unusable_answer_leaves_the_outcome_unknown(server: Server, answer: object) -> None:
    server.reply(200, answer)
    with pytest.raises(SandboxUnavailableError):
        Gateway(server.url, TOKEN).launch("run-1", spec())


def test_an_unreachable_gateway_does_not_leak_its_address() -> None:
    with HTTPServer(("127.0.0.1", 0), Handler) as bound:
        port = bound.server_port
    with pytest.raises(SandboxUnavailableError) as lost:
        Gateway(f"http://127.0.0.1:{port}", TOKEN).stop("run-1")
    assert str(port) not in str(lost.value)


def test_an_option_the_service_lacks_is_refused_unsent(server: Server) -> None:
    offline = Policy(cpu_millis=1, memory_mib=1, idle_seconds=60)
    with pytest.raises(UnsupportedOptionsError, match="deny_egress, idle_seconds") as refused:
        Gateway(server.url, TOKEN).launch("run-1", spec(offline))
    assert refused.value.options == {"deny_egress", "idle_seconds"}
    assert isinstance(refused.value, SandboxRefusedError)
    assert server.requests == []


def test_arguments_are_checked() -> None:
    for url in ("http://example.com", "https://user@example.com", "https://example.com?a=b", "x"):
        with pytest.raises(ValueError):
            Gateway(url, TOKEN)
    for token, timeout in (("", 1.0), ("a b", 1.0), (TOKEN, 0.0), (TOKEN, -1.0)):
        with pytest.raises(ValueError):
            Gateway("https://example.com", token, timeout=timeout)
    for name in ("", "-a", "A", "a_b", "a" * 64):
        with pytest.raises(ValueError):
            Gateway("https://example.com", TOKEN).stop(name)
    for make in (
        lambda: SandboxSpec("", ["a"], policy=OPEN, lifetime_seconds=1),
        lambda: SandboxSpec("--privileged", ["a"], policy=OPEN, lifetime_seconds=1),
        lambda: SandboxSpec("a", [], policy=OPEN, lifetime_seconds=1),
        lambda: SandboxSpec("a", ["a"], policy=OPEN, lifetime_seconds=0),
        lambda: SandboxSpec("a", ["a"], policy=OPEN, lifetime_seconds=1, env={"A=B": ""}),
        lambda: SandboxSpec("a", ["a"], policy=OPEN, lifetime_seconds=1, caches=["warm"]),
        lambda: SandboxSpec("a", ["a"], policy=OPEN, lifetime_seconds=1, cwd="tmp"),
        lambda: SandboxSpec("a", ["a"], policy=OPEN, lifetime_seconds=1, ports=[0]),
        lambda: SandboxSpec("a", ["a"], policy=OPEN, lifetime_seconds=1, labels={"": "a"}),
        lambda: SandboxSpec(
            "a", ["a"], policy=OPEN, lifetime_seconds=1, env={"A": "b"}, secrets={"A": "c"}
        ),
        lambda: SandboxSpec(
            "a", ["a"], policy=OPEN, lifetime_seconds=1, env={"A": "b"}, secret_env={"A": "c"}
        ),
        lambda: SandboxSpec(
            "a", ["a"], policy=OPEN, lifetime_seconds=1, identity_url="http://example.com"
        ),
        lambda: Policy(cpu_millis=1, memory_mib=1, https_hosts=["a.com"], internet=True),
        lambda: Policy(cpu_millis=1, memory_mib=1, disk_gib=0),
        lambda: Policy(cpu_millis=1, memory_mib=1, extensions={"region": "eu"}),
        lambda: Gpu("H100", 0),
        lambda: Mount("data", "data"),
        lambda: Status("running"),  # type: ignore[arg-type]
        lambda: Policy(cpu_millis=1, memory_mib=1, suspend_on_idle="files"),
        lambda: SandboxSpec("a", ["a"], policy=OPEN, lifetime_seconds=1, startup_seconds=0),
        lambda: ProviderCapabilities({"gpus"}),
        lambda: Gateway("https://example.com", TOKEN, options={"startup"}),
    ):
        with pytest.raises(ValueError):
            make()


def test_a_name_belongs_to_one_record() -> None:
    first, second = Value("first").cid(), Value("second").cid()
    assert sandbox_name("run", first) == f"run-{first}"
    assert sandbox_name("run", first) != sandbox_name("run", second)
    with pytest.raises(ValueError):
        sandbox_name("long", first)


def test_a_spec_does_not_show_its_secrets() -> None:
    private = SandboxSpec(
        "a", ["a"], policy=OPEN, lifetime_seconds=1, secret_env={"SESSION": SECRET}
    )
    assert SECRET not in repr(private) + repr(spec())
    assert private.secret_env == {"SESSION": SECRET}
    assert spec().env == {"TOKEN": SECRET}
    assert spec() == spec()


def test_only_declared_extensions_are_taken(server: Server) -> None:
    region, zone = "example.com/region", "example.com/zone"
    asked = Policy(
        cpu_millis=1, memory_mib=1, internet=True, extensions={region: "eu", zone: "a"}
    )
    options = {"internet", "lifetime_seconds", region}
    with pytest.raises(UnsupportedOptionsError) as refused:
        Gateway(server.url, TOKEN, options=options).launch("run-1", spec(asked))
    assert refused.value.options == {zone}
    assert server.requests == []


def test_policy_options_survive_a_store() -> None:
    policy = Policy(cpu_millis=1, memory_mib=1, gpu=Gpu("H100"), mounts=[Mount("data", "/data")])
    assert Policy.model_validate(policy.model_dump()) == policy
    assert policy.gpu == Gpu("H100", 1)
    assert policy.mounts == (Mount("data", "/data", read_only=False),)


@pytest.mark.skipif(os.name != "posix", reason="Docker needs Unix")
def test_docker_can_do_only_what_was_granted() -> None:
    from covalence.sandbox import Docker

    plain = {
        "cwd",
        "deny_egress",
        "labels",
        "lifetime_seconds",
        "secret_env",
        "startup_seconds",
        "unbounded",
    }
    assert Docker().capabilities() == ProviderCapabilities(plain, suspend="files")
    granted = Docker(
        network="bridge", volumes={"data": "volume"}, secrets={"a": "b"}, store=Cas.memory()
    )
    more = {"internet", "mounts", "ports", "secrets", "startup"}
    assert granted.capabilities().options == plain | more
    for grant in (
        {"network": "host"},
        {"volumes": {"data": "/etc"}},
        {"setup_timeout": -1.0},
        {"cap_add": ["ALL"]},
        {"cap_add": ["SYS_ADMIN"]},
        {"cap_add": ["CAP_SETUID"]},
    ):
        with pytest.raises(ValueError):
            Docker(store=Cas.memory(), **grant)
    startup = SandboxSpec(
        "a", ["a"], policy=OPEN, lifetime_seconds=1, startup=Startup("/work", setup=["true"])
    )
    assert startup.cwd == "/work"
    startup.check(granted.capabilities())


@pytest.mark.skipif(os.name != "posix", reason="Docker needs Unix")
@pytest.mark.parametrize("cap_add", [[], ["SETUID", "SETGID"]])
def test_a_container_has_only_the_capabilities_that_were_added(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, cap_add: list[str]
) -> None:
    from covalence.sandbox import Docker

    # A docker command that only notes how it was called.
    command, calls = tmp_path / "docker", tmp_path / "calls"
    command.write_text(f"#!/bin/sh\nprintf '%s\\n' \"$@\" >> '{calls}'\n")
    command.chmod(0o755)
    monkeypatch.setenv("PATH", str(tmp_path), prepend=os.pathsep)
    offline = Policy(cpu_millis=1, memory_mib=1)
    spec = SandboxSpec("a", ["a"], policy=offline, lifetime_seconds=1)
    Docker(cap_add=cap_add).launch("run-1", spec)
    given = {line for line in calls.read_text().splitlines() if line.startswith("--cap-")}
    assert given == {"--cap-drop=ALL", *(f"--cap-add={name}" for name in cap_add)}


def test_a_provider_that_is_not_installed_refuses(server: Server) -> None:
    gateway = Gateway(server.url, TOKEN)
    providers = Providers({"hosted": gateway})
    assert providers.select("hosted") is gateway
    assert "other" not in providers
    with pytest.raises(SandboxRefusedError):
        providers.select("other")
