"""One suite for every sandbox provider, whatever language or service it is in.

A new provider needs one more entry in PROVIDERS. The Docker ones run if
COVALENCE_TEST_DOCKER is set, with the image COVALENCE_TEST_IMAGE, by default
alpine:3.22, and the Docker network COVALENCE_TEST_NETWORK, by default bridge.
"""

import json
import math
import os
import threading
import time
import uuid
from collections.abc import Callable, Iterator
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Literal, TypedDict

import pytest
from covalence import Cas
from covalence.sandbox import (
    Gateway,
    Gpu,
    Mount,
    Policy,
    ProviderCapabilities,
    Providers,
    SandboxProvider,
    SandboxRefusedError,
    SandboxSpec,
    SandboxUnavailableError,
    Startup,
    Status,
    UnsupportedOptionsError,
)

IMAGE = os.environ.get("COVALENCE_TEST_IMAGE", "alpine:3.22")


class Access(TypedDict, total=False):
    """Arguments of Policy."""

    https_hosts: list[str]
    internet: bool
    gpu: Gpu
    disk_gib: int
    nested_docker: bool
    mounts: list[Mount]
    idle_seconds: int
    suspend_on_idle: Literal["files", "memory"]
    reuse_setup: bool
    extensions: dict[str, str]


class Fields(TypedDict, total=False):
    """Arguments of SandboxSpec."""

    startup_seconds: int
    cwd: str
    secret_env: dict[str, str]
    secrets: dict[str, str]
    identity_url: str
    ports: list[int]
    labels: dict[str, str]
    caches: list[str]
    startup: Startup


# What asks for each option. asking_for sets the lifetime.
OPTIONS: dict[str, tuple[Access, Fields]] = {
    "caches": ({"reuse_setup": True}, {"caches": ["warm"]}),
    "cwd": ({}, {"cwd": "/tmp"}),
    "deny_egress": ({"internet": False}, {}),
    "disk_gib": ({"disk_gib": 10}, {}),
    "example.com/region": ({"extensions": {"example.com/region": "eu"}}, {}),
    "gpu": ({"gpu": Gpu("H100", 2)}, {}),
    "https_hosts": ({"internet": False, "https_hosts": ["example.com"]}, {}),
    "identity_url": (
        {"internet": True},
        {"identity_url": "https://boot.example.com/start"},
    ),
    "idle_seconds": ({"idle_seconds": 60}, {}),
    "internet": ({"internet": True}, {}),
    "labels": ({}, {"labels": {"team": "tools"}}),
    "lifetime_seconds": ({}, {}),
    "mounts": ({"mounts": [Mount("data", "/data", read_only=True)]}, {}),
    "nested_docker": ({"nested_docker": True}, {}),
    "ports": ({}, {"ports": [8080]}),
    "secret_env": ({}, {"secret_env": {"SESSION": "hidden"}}),
    "secrets": ({}, {"secrets": {"TOKEN": "token"}}),
    "startup": ({}, {"startup": Startup("/tmp/tree", setup=["true"])}),
    "startup_seconds": ({}, {"startup_seconds": 300}),
    "suspend_on_idle": ({"idle_seconds": 60, "suspend_on_idle": "files"}, {}),
    "unbounded": ({}, {}),
}


class Memory:
    """Sandboxes that only exist in memory. sleep runs, anything else ends."""

    def __init__(self) -> None:
        self.sandboxes: dict[str, tuple[float, SandboxSpec]] = {}
        self.asleep: set[str] = set()

    def capabilities(self) -> ProviderCapabilities:
        return ProviderCapabilities(set(OPTIONS), suspend="memory")

    def launch(self, name: str, spec: SandboxSpec, /) -> Status:
        spec.check(self.capabilities())
        self.sandboxes.setdefault(name, (time.monotonic(), spec))
        return self.status(name)

    def status(self, name: str, /) -> Status:
        if name not in self.sandboxes:
            return Status("missing")
        started, spec = self.sandboxes[name]
        over = time.monotonic() - started > (spec.lifetime_seconds or math.inf)
        if spec.command[0] != "sleep" or over:
            return Status("ended")
        if name in self.asleep:
            return Status("suspended")
        urls = {port: f"https://{port}.example.com" for port in spec.ports}
        return Status("up", endpoints=urls)

    def stop(self, name: str, /) -> None:
        self.sandboxes.pop(name, None)
        self.asleep.discard(name)

    def suspend(self, name: str, /) -> Status:
        if self.status(name).health == "up":
            self.asleep.add(name)
        return self.status(name)

    def resume(self, name: str, /) -> Status:
        self.asleep.discard(name)
        return self.status(name)


class Plain(SandboxProvider):
    """A provider that has nothing but the calls it must."""

    def __init__(self) -> None:
        self.memory = Memory()

    def capabilities(self) -> ProviderCapabilities:
        return ProviderCapabilities({"internet", "unbounded"})

    def launch(self, name: str, spec: SandboxSpec, /) -> Status:
        spec.check(self.capabilities())
        return self.memory.launch(name, spec)

    def status(self, name: str, /) -> Status:
        return self.memory.status(name)

    def stop(self, name: str, /) -> None:
        self.memory.stop(name)


def decode(request: bytes) -> SandboxSpec:
    """Read a spec back from a gateway request."""
    spec = json.loads(request)["spec"]
    resources = spec["resources"]
    gpu = resources["gpu"]
    mounts = [
        Mount(mount["volume"], mount["target"], read_only=mount["readOnly"])
        for mount in spec.get("mounts", [])
    ]
    policy = Policy(
        cpu_millis=round(resources["cpu"] * 1000),
        memory_mib=resources["memoryMiB"],
        https_hosts=spec.get("egress", []),
        internet="egress" not in spec,
        gpu=gpu and Gpu(gpu["type"], gpu["count"]),
        disk_gib=resources.get("diskGiB"),
        nested_docker=spec.get("docker", False),
        mounts=mounts,
        idle_seconds=spec.get("idleS"),
        suspend_on_idle=spec.get("suspendOnIdle"),
        reuse_setup=bool(spec["caches"]),
        extensions=spec.get("extensions"),
    )
    return SandboxSpec(
        spec["image"],
        spec["command"],
        policy=policy,
        lifetime_seconds=spec.get("lifetimeS"),
        startup_seconds=spec.get("startupS"),
        cwd=spec.get("cwd"),
        env=spec["env"],
        secret_env=spec.get("secretEnv"),
        secrets=spec.get("secrets"),
        identity_url=spec.get("identityUrl"),
        ports=spec.get("ports"),
        labels=spec.get("labels"),
        caches=spec["caches"],
    )


@contextmanager
def behind_a_gateway(provider: SandboxProvider) -> Iterator[SandboxProvider]:
    """Serve a provider over the gateway protocol and yield a client for it."""

    class Handler(BaseHTTPRequestHandler):
        def do_POST(self) -> None:
            request = self.rfile.read(int(self.headers["Content-Length"]))
            name = json.loads(request)["name"]
            answer: object = None
            try:
                if self.path == "/sandboxes/stop":
                    provider.stop(name)
                    self.send_response(204)
                    self.end_headers()
                    return
                if self.path == "/sandboxes/launch":
                    status = provider.launch(name, decode(request))
                else:
                    verb = self.path.removeprefix("/sandboxes/")
                    ask = {"suspend": provider.suspend, "resume": provider.resume}
                    status = ask.get(verb, provider.status)(name)
                code = 200
                if status.health != "missing":
                    state = {"up": "running"}.get(status.health, status.health)
                    answer = {"name": name, "state": state, "endpoints": status.endpoints}
            except SandboxRefusedError as error:
                code, answer = 422, error.reason or str(error)
            except SandboxUnavailableError as error:
                code, answer = 502, str(error)
            data = json.dumps(answer).encode()
            self.send_response(code)
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

        def log_message(self, format: str, *args: object) -> None:
            """Keep test output quiet."""

    with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
        thread = threading.Thread(target=server.serve_forever)
        thread.start()
        try:
            url = f"http://127.0.0.1:{server.server_port}"
            capabilities = provider.capabilities()
            options = capabilities.options - {"startup"}
            yield Gateway(
                url, "token", options=options, suspend=capabilities.suspend, timeout=60
            )
        finally:
            server.shutdown()
            thread.join()


def docker() -> SandboxProvider:
    if "COVALENCE_TEST_DOCKER" not in os.environ:
        pytest.skip("COVALENCE_TEST_DOCKER is not set")
    from covalence.sandbox import Docker

    return Docker(
        network=os.environ.get("COVALENCE_TEST_NETWORK", "bridge") or None,
        volumes={"data": "covalence-conformance"},
        secrets={"token": "hidden"},
        store=Cas.memory(),
    )


PROVIDERS: dict[str, Callable[[], SandboxProvider]] = {
    "python": Memory,
    "plain": Plain,
    "docker": docker,
}


@pytest.fixture(params=[*PROVIDERS, *(f"gateway to {name}" for name in PROVIDERS)])
def provider(request: pytest.FixtureRequest) -> Iterator[SandboxProvider]:
    inner = PROVIDERS[request.param.removeprefix("gateway to ")]()
    if request.param in PROVIDERS:
        yield inner
    else:
        with behind_a_gateway(inner) as gateway:
            yield gateway


@pytest.fixture
def name(provider: SandboxProvider) -> Iterator[str]:
    name = f"test-{uuid.uuid4()}"
    yield name
    provider.stop(name)


def asking_for(
    option: str, options: frozenset[str], command: str = "sleep 300"
) -> SandboxSpec:
    """A spec that uses this option, and else only network access and an end the provider has."""
    internet = "deny_egress" not in options
    if option == "ports":
        internet |= "internet" in options
    access, fields = OPTIONS[option]
    access = {"internet": internet, **access}
    ends = option != "unbounded" and "lifetime_seconds" in {option, *options}
    policy = Policy(cpu_millis=500, memory_mib=64, **access)
    spec = SandboxSpec(
        IMAGE,
        command.split(),
        policy=policy,
        lifetime_seconds=300 if ends else None,
        **fields,
    )
    assert option in spec.options
    return spec


def plain(provider: SandboxProvider, command: str = "sleep 300") -> SandboxSpec:
    options = provider.capabilities().options
    network = "deny_egress" if "deny_egress" in options else "internet"
    return asking_for(network, options, command)


def becomes(provider: SandboxProvider, name: str, health: str) -> Status:
    deadline = time.monotonic() + 60
    while (status := provider.status(name)).health != health:
        assert time.monotonic() < deadline, f"{status} never became {health}"
        time.sleep(0.05)
    return status


def test_a_name_has_one_sandbox_until_it_is_stopped(provider: SandboxProvider, name: str) -> None:
    assert provider.status(name) == Status("missing")
    provider.stop(name)
    spec, brief = plain(provider), plain(provider, command="true")
    with ThreadPoolExecutor(4) as pool:
        list(pool.map(lambda _: provider.launch(name, spec), range(4)))
    becomes(provider, name, "up")
    # A repeated launch returns the first one, whatever it asks for.
    assert provider.launch(name, brief).health == "up"
    provider.stop(name)
    provider.stop(name)
    assert provider.status(name) == Status("missing")

    provider.launch(name, brief)
    becomes(provider, name, "ended")
    assert provider.launch(name, spec).health == "ended"


def test_a_sandbox_ends_at_its_lifetime(provider: SandboxProvider, name: str) -> None:
    if "lifetime_seconds" not in provider.capabilities().options:
        pytest.skip("the provider has no lifetime")
    spec = plain(provider)
    brief = SandboxSpec(IMAGE, spec.command, policy=spec.policy, lifetime_seconds=2)
    provider.launch(name, brief)
    becomes(provider, name, "ended")


def test_a_suspended_sandbox_waits_to_be_resumed(provider: SandboxProvider, name: str) -> None:
    provider.launch(name, plain(provider))
    becomes(provider, name, "up")
    if provider.capabilities().suspend is None:
        for call in (provider.suspend, provider.resume):
            with pytest.raises(SandboxRefusedError):
                call(name)
        assert provider.status(name).health == "up"
        return
    for call in (provider.suspend, provider.resume):
        assert call(f"{name}-absent") == Status("missing")
    assert provider.resume(name).health == "up"
    for _ in range(2):
        provider.suspend(name)
        becomes(provider, name, "suspended")
    assert provider.launch(name, plain(provider)).health == "suspended"
    for _ in range(2):
        provider.resume(name)
        becomes(provider, name, "up")
    provider.suspend(name)
    provider.stop(name)
    assert provider.status(name) == Status("missing")


@pytest.mark.parametrize("option", OPTIONS)
def test_an_option_works_or_is_refused_by_name(
    provider: SandboxProvider, name: str, option: str
) -> None:
    options = provider.capabilities().options
    spec = asking_for(option, options)
    if spec.options <= options:
        provider.launch(name, spec)
        assert tuple(becomes(provider, name, "up").endpoints) == spec.ports
        return
    with pytest.raises(UnsupportedOptionsError) as refused:
        provider.launch(name, spec)
    assert refused.value.options == spec.options - options
    assert provider.status(name) == Status("missing")


def test_a_caller_chooses_by_what_a_provider_can_do() -> None:
    gateway = Gateway("https://sandboxes.example", "token")
    providers = Providers({"remote": gateway, "local": Memory()})
    bounded = frozenset({"lifetime_seconds"})
    gpu, offline = (asking_for(option, bounded) for option in ("gpu", "deny_egress"))
    assert list(providers.supporting(gpu)) == ["remote", "local"]
    assert list(providers.supporting(offline)) == ["local"]


def test_keeping_files_is_not_enough_for_a_sandbox_that_needs_its_memory() -> None:
    policy = Policy(
        cpu_millis=500, memory_mib=64, idle_seconds=60, suspend_on_idle="memory"
    )
    spec = SandboxSpec(IMAGE, ["sleep"], policy=policy, lifetime_seconds=None)
    files = ProviderCapabilities(spec.options, suspend="files")
    memory = ProviderCapabilities(spec.options, suspend="memory")
    assert files.missing(spec) == {"suspend_on_idle"}
    assert memory.missing(spec) == frozenset()
