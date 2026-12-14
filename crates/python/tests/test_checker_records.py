"""Wire identities and schema boundaries of content-addressed checks."""

import json
from collections.abc import Callable
from pathlib import Path

import pytest
from covalence import Cas, Cid, SchemaError, Value
from covalence.cas import DrislModel, get_typed, put_typed
from covalence.checker import CheckRequest, CheckResult, CheckRun, OciChecker, Verdict

IMAGE = "sha256:" + "01" * 32
RAW = Cid.of(b"x")
DRISL = Value({"x": 1}).cid()


def test_v1_wire_identities(local_cas_factory: Callable[[], Cas]) -> None:
    store = local_cas_factory()
    vectors = json.loads(Path(__file__).with_name("checker-v1.json").read_bytes())

    def round_trip(name: str, record: DrislModel) -> Cid:
        vector = vectors[name]
        cid = put_typed(store, record)
        assert str(cid) == vector["cid"]
        wire = Value.from_json(json.dumps(vector["value"])).encode()
        assert store.get(cid.to_raw()) == wire
        assert get_typed(store, cid, type(record)) == record
        return cid

    checker = round_trip(
        "oci",
        OciChecker(IMAGE, entrypoint=["/check"], command=["--lint"], env={"CI": "1"}),
    )
    repo = store.put_value(["covalence.fs.dir.v1", 0, []])
    cache = store.put(b"cached")
    config = store.put_value({"tests": 3})
    inputs = {"repo": repo, "config": config, "cache": cache}
    request = round_trip("request", CheckRequest(checker, inputs))
    reordered = CheckRequest(checker, dict(reversed(inputs.items())))
    assert put_typed(store, reordered) == request
    result = round_trip(
        "result",
        CheckResult(
            request,
            Verdict.PASS,
            output=store.put_value({"passed": 3}),
            diagnostics="ok",
            metrics={"tests": 3, "delta": -1},
        ),
    )
    receipt = CheckRun(
        result,
        exit_code=0,
        elapsed_ms=12,
        log=store.put(b"ok\n"),
        artifacts={"tree": repo, "cache": cache},
    )
    run = round_trip("run", receipt)
    later = CheckRun(result, 0, 13, receipt.log, receipt.artifacts)
    assert put_typed(store, later) != run


def test_theorem_inputs_are_ordinary_links() -> None:
    store = Cas.memory()
    problem = Value("question").cid("sha256")
    proof = Cid.of(b"derivation", "sha256")
    full = CheckRequest.theorem(DRISL, problem, solution=RAW, proof=proof)
    named = CheckRequest(DRISL, {"proof": proof, "solution": RAW, "problem": problem})
    assert put_typed(store, full) == put_typed(store, named)
    assert CheckRequest.theorem(DRISL, problem).inputs == {"problem": problem}
    assert CheckRequest.theorem(DRISL, problem, proof=proof).inputs == {
        "problem": problem,
        "proof": proof,
    }


@pytest.mark.parametrize("name", ["pass", "fail", "error", "timeout", "inconclusive"])
def test_verdict_decodes_as_an_enum(name: str) -> None:
    store = Cas.memory()
    cid = put_typed(store, CheckResult(DRISL, Verdict(name)))
    result = get_typed(store, cid, CheckResult)
    assert result is not None and result.verdict is Verdict(name)


def test_records_own_their_collections() -> None:
    argv = ["check"]
    env = {"MODE": "fast"}
    links = {"x": RAW}
    metrics = {"x": 1}
    checker = OciChecker(IMAGE, command=argv, env=env)
    request = CheckRequest(DRISL, links)
    result = CheckResult(DRISL, Verdict.FAIL, metrics=metrics)
    run = CheckRun(DRISL, exit_code=1, elapsed_ms=0, artifacts=links)
    argv.clear()
    env.clear()
    links.clear()
    metrics.clear()
    assert checker.command == ("check",)
    for record, field in (
        (checker, "env"),
        (request, "inputs"),
        (result, "metrics"),
        (run, "artifacts"),
    ):
        with pytest.raises(AttributeError):
            setattr(record, field, {})
        mapping = getattr(record, field)
        assert len(mapping) == 1
        with pytest.raises(TypeError):
            mapping["x"] = None
        dumped = record.model_dump(mode="python")[field]
        assert isinstance(dumped, dict)
        dumped.clear()
        assert len(mapping) == 1


@pytest.mark.parametrize(
    "name", ["", ".", "..", "/abs", "a/b", r"a\b", "x\0", "a" * 256]
)
def test_input_and_artifact_names_are_single_components(name: str) -> None:
    with pytest.raises(ValueError):
        CheckRequest(DRISL, {name: RAW})
    with pytest.raises(ValueError):
        CheckRun(DRISL, exit_code=0, elapsed_ms=0, artifacts={name: RAW})


@pytest.mark.parametrize(
    "image", ["latest", "repo@" + IMAGE, IMAGE[:-1], "sha256:" + "A" * 64]
)
def test_only_manifest_digests_name_images(image: str) -> None:
    with pytest.raises(ValueError):
        OciChecker(image)


def test_constructors_enforce_drisl_ranges() -> None:
    with pytest.raises(ValueError):
        CheckRequest(DRISL, {"bad": Cid.from_parts("raw", "blake3", b"short")})
    with pytest.raises(ValueError):
        OciChecker(IMAGE, timeout_ms=1 << 63)
    with pytest.raises(ValueError):
        CheckResult(DRISL, Verdict.PASS, metrics={"bad": -(1 << 63) - 1})


def test_python_bools_are_not_drisl_integers() -> None:
    with pytest.raises(ValueError):
        OciChecker(IMAGE, timeout_ms=True)
    with pytest.raises(ValueError):
        CheckResult(DRISL, Verdict.PASS, metrics={"count": True})
    with pytest.raises(ValueError):
        CheckRun(DRISL, exit_code=False, elapsed_ms=1)


@pytest.mark.parametrize(
    ("record", "field", "value"),
    [
        (OciChecker(IMAGE), "entrypoint", "check"),
        (OciChecker(IMAGE), "command", ["nul\0"]),
        (OciChecker(IMAGE), "env", {"A=B": "1"}),
        (OciChecker(IMAGE), "env", {"A": "nul\0"}),
        (OciChecker(IMAGE), "timeout_ms", False),
        (OciChecker(IMAGE), "memory_bytes", 0),
        (OciChecker(IMAGE), "cpu_millicores", -1),
        (OciChecker(IMAGE), "pids", 0),
        (OciChecker(IMAGE), "output_bytes", 0),
        (CheckRequest(DRISL, {}), "checker", RAW),
        (CheckRequest(DRISL, {}), "inputs", {"x": str(RAW)}),
        (CheckResult(DRISL, Verdict.PASS), "type", "covalence.check.result.v2"),
        (CheckResult(DRISL, Verdict.PASS), "extra", None),
        (CheckResult(DRISL, Verdict.PASS), "request", RAW),
        (CheckResult(DRISL, Verdict.PASS), "verdict", "unknown"),
        (CheckResult(DRISL, Verdict.PASS), "output", RAW),
        (CheckResult(DRISL, Verdict.PASS), "metrics", {"x": True}),
        (CheckRun(DRISL, 0, 0), "result", RAW),
        (CheckRun(DRISL, 0, 0), "log", DRISL),
        (CheckRun(DRISL, 0, 0), "elapsed_ms", -1),
        (CheckRun(DRISL, 0, 0), "exit_code", True),
    ],
)
def test_invalid_stored_fields_raise_schema_error(
    record: DrislModel, field: str, value: object
) -> None:
    store = Cas.memory()
    fields = record.model_dump(mode="python")
    fields[field] = value
    cid = store.put_value(fields, profile="bdasl")
    with pytest.raises(SchemaError):
        get_typed(store, cid, type(record))


def test_wire_defaults_must_be_explicit() -> None:
    store = Cas.memory()
    fields = CheckResult(DRISL, Verdict.FAIL).model_dump(mode="python")
    assert fields.pop("output") is None
    cid = store.put_value(fields, profile="bdasl")
    with pytest.raises(SchemaError):
        get_typed(store, cid, CheckResult)
