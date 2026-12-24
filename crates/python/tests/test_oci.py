"""One suite for every builder, what recipes identify, and how errors are reported.

A new builder needs one more entry in BUILDERS. The one with a real daemon runs
if COVALENCE_TEST_BUILDKIT is its address. It pushes to COVALENCE_TEST_REPOSITORY,
which has to be in a registry on this host, by default 127.0.0.1:5000/app.
"""

import hashlib
import json
import os
import threading
from collections.abc import Callable, Iterator
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

import pytest

if os.name != "posix":
    pytest.skip("image builds need Unix", allow_module_level=True)

from covalence import Cas, Cid, IntegrityError, StoreError
from covalence.cas import CasClient, get_typed, put_typed
from covalence.oci import (
    Build,
    Builder,
    BuilderUnavailableError,
    BuildFailedError,
    BuildKit,
    Builds,
    UnsupportedRecipeError,
    pin_image,
    store_recipe,
)
from covalence.refs import MemoryRefs
from covalence.sandbox import Environment, Policy, SandboxSpec

VERSION = "v0.35.2"
# docker/dockerfile 1.29.
FRONTEND = "sha256:572cebbc2b15e6f84c077742952674889cb63cd5e9b80abdffcbe587b6f19183"
GOOD = "FROM scratch\nCOPY hello /hello\n"
BROKEN = "FROM scratch\nNONSENSE\n"
DIGEST = "sha256:" + hashlib.sha256(b"a manifest").hexdigest()

SCRIPT = """#!/bin/sh
set -eu
case "$3" in
debug)
    echo '[{"platforms":[{"os":"linux","architecture":"amd64"}],"buildkitVersion":{"version":"VERSION"}}]'
    ;;
build)
    test "$(cat context/hello)" = hello
    if grep -q NONSENSE dockerfile/Dockerfile; then
        echo 'error: failed to solve: dockerfile parse error on line 2: unknown instruction: NONSENSE' >&2
        exit 1
    fi
    echo '{"containerimage.descriptor":{"mediaType":"application/vnd.oci.image.manifest.v1+json","digest":"DIGEST","size":1}}' >metadata.json
    ;;
esac
"""


class Memory:
    """Make up an image. No two builds give the same one."""

    def __init__(self) -> None:
        self.count = 0

    def build(self, store: CasClient, recipe: Cid) -> Build:
        if "NONSENSE" in str(store.get(recipe.to_raw())):
            error = BuildFailedError("the recipe did not build")
            error.log = "unknown instruction: NONSENSE"
            raise error
        self.count += 1
        digest = hashlib.sha256(f"{recipe} {self.count}".encode()).hexdigest()
        return Build(recipe, f"registry.example/app@sha256:{digest}", size=1)


def scripted(directory: Path) -> BuildKit:
    """Make a buildctl that reads what it was given and builds nothing."""
    program = directory / "buildctl"
    program.write_text(SCRIPT.replace("VERSION", VERSION).replace("DIGEST", DIGEST))
    program.chmod(0o755)
    address = "tcp://builder.example:1234"
    return BuildKit(address, "registry.example/app", timeout=60, program=program)


def daemon(directory: Path) -> BuildKit:
    address = os.environ.get("COVALENCE_TEST_BUILDKIT")
    if address is None:
        pytest.skip("needs a BuildKit daemon")
    repository = os.environ.get("COVALENCE_TEST_REPOSITORY", "127.0.0.1:5000/app")
    return BuildKit(address, repository, timeout=300, insecure=True)


BUILDERS: dict[str, Callable[[Path], Builder]] = {
    "memory": lambda _: Memory(),
    "scripted": scripted,
    "buildkit": daemon,
}


@pytest.fixture(params=BUILDERS)
def builder(request: pytest.FixtureRequest, tmp_path: Path) -> Builder:
    return BUILDERS[request.param](tmp_path)


@pytest.fixture
def context(tmp_path: Path) -> Path:
    directory = tmp_path / "context"
    directory.mkdir()
    (directory / "hello").write_text("hello\n")
    return directory


def recipe(
    store: CasClient,
    context: Path,
    dockerfile: str = GOOD,
    *,
    version: str = VERSION,
    build_args: dict[str, str] | None = None,
    secret_ids: tuple[str, ...] = (),
) -> Cid:
    return store_recipe(
        store,
        dockerfile,
        context,
        buildkit_version=version,
        frontend=FRONTEND,
        platform="linux/amd64",
        build_args=build_args,
        secret_ids=secret_ids,
    )


class Never:
    """Fail the test if anything is built."""

    def build(self, store: CasClient, recipe: Cid) -> Build:
        raise AssertionError("nothing has to be built")


def test_a_recipe_has_one_build(builder: Builder, context: Path) -> None:
    store, refs = Cas.memory(), MemoryRefs()
    builds = Builds(store, refs, "images/")
    good = recipe(store, context)
    assert builds.find(good) is None
    build = builds.ensure(good, builder)
    assert build.recipe == good
    assert "@sha256:" in build.image
    assert builds.ensure(good, Never()) == build == builds.find(good)
    # Rust and Python find each other's builds by this name and record.
    [(name, head)] = refs.list()
    assert name == f"images/{good}"
    assert get_typed(store, head.root, Build) == build
    # Another prefix shares nothing.
    assert Builds(store, refs, "others/").find(good) is None


def test_a_failed_build_leaves_nothing(builder: Builder, context: Path) -> None:
    store, refs = Cas.memory(), MemoryRefs()
    builds = Builds(store, refs, "")
    broken = recipe(store, context, BROKEN)
    for _ in range(2):
        with pytest.raises(BuildFailedError) as caught:
            builds.ensure(broken, builder)
        assert "NONSENSE" in caught.value.log
    assert refs.list() == []


def test_callers_that_race_get_one_build(context: Path) -> None:
    store, refs = Cas.memory(), MemoryRefs()
    builds = Builds(store, refs, "")
    good = recipe(store, context)

    class Overtaken(Memory):
        def build(self, store: CasClient, recipe: Cid) -> Build:
            self.first = builds.ensure(recipe, Memory())
            self.count = 1
            return super().build(store, recipe)

    builder = Overtaken()
    build = builds.ensure(good, builder)
    assert builder.count == 2
    assert build == builder.first


def test_a_build_of_another_recipe_is_not_kept(context: Path) -> None:
    store, refs = Cas.memory(), MemoryRefs()
    builds = Builds(store, refs, "")
    good, other = recipe(store, context), recipe(store, context, "FROM scratch\n")

    class Wrong(Memory):
        def build(self, store: CasClient, recipe: Cid) -> Build:
            return super().build(store, other)

    with pytest.raises(IntegrityError):
        builds.ensure(good, Wrong())
    assert refs.list() == []


def test_a_recipe_covers_every_input_but_not_the_checkout(tmp_path: Path) -> None:
    store = Cas.memory()

    def checkout(name: str, time: int, text: str = "hello\n") -> Path:
        directory = tmp_path / name
        directory.mkdir()
        (directory / "hello").write_text(text)
        os.utime(directory / "hello", (time, time))
        return directory

    first = checkout("first", 1_000)
    good = recipe(store, first)
    assert recipe(store, checkout("second", 2_000)) == good
    others = {
        recipe(store, checkout("third", 1_000, "goodbye\n")),
        recipe(store, first, "FROM scratch\n"),
        recipe(store, first, version="v0.35.1"),
        recipe(store, first, build_args={"DAY": "2026-01-01"}),
        recipe(store, first, secret_ids=("npm",)),
    }
    assert len(others - {good}) == 5


def test_a_requirement_is_refused(tmp_path: Path, context: Path) -> None:
    store, builder = Cas.memory(), scripted(tmp_path)
    foreign = recipe(store, context, version="v0.0.1", secret_ids=("npm",))
    with pytest.raises(UnsupportedRecipeError) as caught:
        builder.build(store, foreign)
    assert caught.value.requirements == {"BuildKit v0.0.1", "secret npm"}
    with pytest.raises(BuilderUnavailableError):
        builder.build(Cas.memory(), foreign)


def test_arguments_do_not_have_secret_values(context: Path) -> None:
    store = Cas.memory()
    builder = BuildKit(
        "tcp://builder.example:1234",
        "ghcr.io/acme/app",
        timeout=60,
        secrets={"npm": "hunter2"},
    )
    arguments = builder.arguments(store, recipe(store, context, secret_ids=("npm",)))
    assert "--secret=id=npm,src=secret-npm" in arguments
    assert "hunter2" not in str(arguments)


@pytest.mark.parametrize(
    "call",
    [
        lambda: BuildKit("builder.example", "ghcr.io/acme/app", timeout=60),
        lambda: BuildKit("tcp://b:1", "ghcr.io/acme/app:v1", timeout=60),
        lambda: BuildKit("tcp://b:1", "ghcr.io/acme/app", timeout=-1),
        lambda: BuildKit("tcp://b:1", "ghcr.io/acme/app", timeout=60, tls="relative"),
        lambda: Build(Cid.of(b"", codec="drisl"), "ghcr.io/acme/app:v1", size=1),
    ],
)
def test_settings_that_cannot_work_are_refused(call: Callable[[], object]) -> None:
    with pytest.raises(ValueError):
        call()


@contextmanager
def registry(manifest: bytes) -> Iterator[str]:
    """Serve one manifest for every tag, and for its digest."""

    class Handler(BaseHTTPRequestHandler):
        # As registries do. HTTP/1.0 closes a connection that the client may
        # already be using again.
        protocol_version = "HTTP/1.1"

        def do_GET(self) -> None:
            self.send_response(200)
            self.send_header("Content-Type", "application/vnd.oci.image.manifest.v1+json")
            self.send_header("Content-Length", str(len(manifest)))
            self.end_headers()
            self.wfile.write(manifest)

        def log_message(self, format: str, *args: object) -> None:
            """Keep test output quiet."""

    with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
        thread = threading.Thread(target=server.serve_forever)
        thread.start()
        try:
            yield f"127.0.0.1:{server.server_port}"
        finally:
            server.shutdown()
            thread.join()


def test_a_tag_is_pinned_before_it_is_a_base(
    context: Path, monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    monkeypatch.setenv("DOCKER_CONFIG", str(tmp_path))
    config = {"mediaType": "application/vnd.oci.image.config.v1+json", "digest": DIGEST, "size": 1}
    manifest = json.dumps({"schemaVersion": 2, "config": config, "layers": []}).encode()
    store = Cas.memory()

    def with_base(base: str, bases: list[str]) -> Cid:
        return store_recipe(
            store,
            f"FROM {base}\n",
            context,
            buildkit_version=VERSION,
            frontend=FRONTEND,
            platform="linux/amd64",
            bases=bases,
            insecure=True,
        )

    with registry(manifest) as host:
        pinned = pin_image(f"{host}/base:v1", insecure=True)
        assert pinned == f"{host}/base@sha256:{hashlib.sha256(manifest).hexdigest()}"
        assert pin_image(pinned, insecure=True) == pinned
        with_base(pinned, [pinned])
        with pytest.raises(ValueError):
            with_base(f"{host}/base:v1", [f"{host}/base:v1"])
        with pytest.raises(ValueError):
            with_base(pinned, [])
        with pytest.raises(StoreError):
            pin_image(f"{host}/base@{DIGEST}", insecure=True)


def test_a_build_is_the_image_of_a_sandbox(context: Path) -> None:
    store = Cas.memory()
    build = Memory().build(store, recipe(store, context))
    policy = Policy(cpu_millis=500, memory_mib=512)
    spec = SandboxSpec(build.image, ["true"], policy=policy, lifetime_seconds=60)
    assert spec.image == build.image
    startup = Cid.of(b"", codec="drisl")
    environment = Environment(put_typed(store, build), startup, policy.cid())
    assert get_typed(store, environment.image, Build) == build
