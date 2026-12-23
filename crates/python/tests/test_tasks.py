"""Wire identities, schema boundaries and the lifecycle of covalence.tasks."""

import json
from datetime import UTC, datetime, timedelta, timezone
from pathlib import Path
from typing import Protocol, Self, TypedDict

import pytest
from covalence import Cas, Cid, IntegrityError, StoreError, Value
from covalence.cas import DrislModel, get_typed, put_typed
from covalence.sandbox import Environment, Policy, SandboxRoot, Startup
from covalence.tasks import (
    ConflictError,
    Event,
    Harness,
    Item,
    Lifecycle,
    ResolvedTask,
    TaskRoot,
    TaskSpec,
    View,
)


class Vector(TypedDict):
    record: str
    cid: str
    value: object


VECTORS: list[Vector] = json.loads(
    (Path(__file__).resolve().parents[2] / "app/tasks/tests/vectors.json").read_bytes()
)


class Record(DrislModel, Protocol):
    def cid(self) -> Cid: ...
    @classmethod
    def model_validate(cls, obj: object, /, *, strict: bool = True) -> Self: ...


RECORDS: dict[str, type[Record]] = {
    "environment": Environment,
    "event": Event,
    "harness": Harness,
    "item": Item,
    "policy": Policy,
    "sandbox": SandboxRoot,
    "spec": TaskSpec,
    "startup": Startup,
    "task": TaskRoot,
}
ROOT = Value("root").cid()
EXPIRY = datetime(2026, 1, 31, 9, 30, tzinfo=UTC)


@pytest.mark.parametrize("vector", VECTORS, ids=lambda vector: vector["record"])
def test_records_match_the_rust_vectors(vector: Vector) -> None:
    model = RECORDS[vector["record"]]
    fields = Value.from_json(json.dumps(vector["value"])).to_native()
    assert isinstance(fields, dict)
    record = model.model_validate(fields)
    store = Cas.memory()
    cid = put_typed(store, record)
    assert str(cid) == vector["cid"]
    assert record.cid() == cid
    assert get_typed(store, cid, model) == record
    with pytest.raises(ValueError):
        model.model_validate({**fields, "extra": None})
    for other in set(RECORDS.values()) - {model}:
        with pytest.raises(ValueError):
            other.model_validate(fields)


def test_constructors_check_their_arguments() -> None:
    drisl, raw = ROOT, Cid.of(b"x")
    assert Item(drisl, raw).data == raw
    for make in (
        lambda: Item(raw, raw),
        lambda: TaskRoot(Cid.of(b"x", "sha256", "drisl")),
        lambda: TaskRoot(drisl, nonce=b"short"),
        lambda: Startup("work"),
        lambda: Startup("/work", setup=[]),
        lambda: Startup("/work", inputs={"../x": drisl}),
        lambda: Startup("/work", inputs={"a": drisl, "a/b": drisl}),
        lambda: Policy(cpu_millis=0, memory_mib=1),
        lambda: Policy(cpu_millis=1, memory_mib=1, https_hosts=["*.example.com"]),
        lambda: Event.requested(drisl, "closed"),
        lambda: Event.requested(drisl, "ready", reason="lost"),
        lambda: Event.settled("queued"),  # type: ignore[arg-type]
    ):
        with pytest.raises(ValueError):
            make()
    startup = Startup("/work", setup=("make", "deps"), inputs={"b": drisl, "a": drisl})
    assert startup.setup == ("make", "deps")
    assert list(startup.inputs) == ["a", "b"]
    policy = Policy(cpu_millis=1, memory_mib=2, https_hosts=["b.com", "a.com", "a.com"])
    assert policy.https_hosts == ("a.com", "b.com")


def test_event_times_preserve_the_utc_instant() -> None:
    local = (EXPIRY + timedelta(milliseconds=5)).astimezone(timezone(timedelta(hours=2)))
    event = Event.requested(ROOT, "ready", expires_at=local)
    assert event.expires_at == local
    assert event.model_dump()["expiresAt"] == "2026-01-31T09:30:00.005Z"
    with pytest.raises((TypeError, ValueError)):
        Event.requested(ROOT, "ready", expires_at=EXPIRY.replace(tzinfo=None))


def states(task: Lifecycle) -> tuple[object, ...]:
    return task.state, task.is_settled, task.reason


def test_lifecycle_refuses_a_late_start() -> None:
    task = Lifecycle(ROOT)
    assert task.state is None
    assert task.admit("ready")
    with pytest.raises(ConflictError):
        task.admit("suspended")
    task.apply(Event.requested(ROOT, "ready", expires_at=EXPIRY))
    assert states(task) == ("queued", False, None)
    assert task.expires_at == EXPIRY
    assert not task.admit("ready")
    task.apply(Event.requested(ROOT, "closed", reason="stopped"))
    with pytest.raises(ConflictError):
        task.apply(Event.settled("ready"))
    assert states(task) == ("closed", False, "stopped")
    task.apply(Event.settled("closed"))
    assert states(task) == ("closed", True, "stopped")


def test_views_round_trip_as_json() -> None:
    view = View(
        ROOT,
        "ready",
        expires_at=EXPIRY,
        can_suspend=False,
        services=[("acp", ["wt", "ws", "webrtc"])],
        head=Value("event").cid(),
        position=3,
    )
    data = json.loads(view.to_json())
    assert data["id"] == str(ROOT)
    assert data["services"] == [{"name": "acp", "transports": ["wt", "ws", "webrtc"]}]
    assert view.services == [("acp", ["wt", "ws", "webrtc"])]
    assert View.from_json(view.to_json()) == view
    with pytest.raises(ValueError):
        View.from_json(json.dumps({**data, "extra": 1}))


def test_resolving_a_task_reads_its_whole_specification() -> None:
    store = Cas.memory()
    content = store.put(b"content")
    environment = put_typed(
        store,
        Environment(
            store.put_value("image"),
            put_typed(store, Startup("/work")),
            put_typed(store, Policy(cpu_millis=1000, memory_mib=512)),
        ),
    )
    harness = put_typed(store, Harness(content, content))
    item = put_typed(store, Item(store.put_value("schema"), content))
    spec = TaskSpec(environment, harness, {"notes.md": item})
    root = TaskRoot(put_typed(store, spec))
    task = ResolvedTask.load(store, put_typed(store, root))
    assert (task.root, task.spec, task.startup) == (root, spec, Startup("/work"))
    assert task.sandbox == root.sandbox(environment)
    assert task.sandbox.task == root.cid()

    swapped = TaskRoot(put_typed(store, TaskSpec(environment, environment)))
    with pytest.raises(IntegrityError):
        ResolvedTask.load(store, put_typed(store, swapped))
    with pytest.raises(StoreError):
        ResolvedTask.load(store, TaskRoot(spec.cid()).cid())


def test_task_history_uses_the_shared_index() -> None:
    from covalence.events import EventIndex
    from covalence.tasks import TaskHistory

    store = Cas.memory()
    log = TaskHistory(store, ROOT)
    log.append(Event.requested(ROOT, "ready", expires_at=EXPIRY))
    log.append(Event.settled("ready"))
    item = put_typed(store, Item(ROOT, store.put(b"prompt")))
    head = log.append(Event.began(1, item))
    with pytest.raises(ConflictError):
        log.append(Event.finished(2))
    assert log.head == head
    assert TaskHistory(store, ROOT, head).lifecycle.active == 1
    log.append(Event.finished(1, item))
    log.append(Event.renewed(EXPIRY + timedelta(days=1)))
    assert EventIndex(store, log.head).position == 5
    assert log.lifecycle.turns == 1
    assert log.lifecycle.active is None


def test_gpu_and_volume_grants_are_addressed() -> None:
    basic = Policy(cpu_millis=1000, memory_mib=2048)
    requirements = {
        "extensions": {"example.com/region": "eu"},
        "gpu": {"model": "H100", "count": 1},
        "mounts": [{"volume": "input", "target": "/input", "read_only": True}],
    }
    extended = Policy.model_validate({**basic.model_dump(), "requirements": requirements})
    assert extended.model_dump()["requirements"] == requirements
    assert extended.cid() != basic.cid()
