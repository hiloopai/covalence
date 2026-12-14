"""A caller-defined check that compares a repository file with a reference blob."""

import os
from pathlib import Path
from tempfile import TemporaryDirectory
from time import monotonic_ns

import pytest
from covalence import Cas, StoreError, Value
from covalence.cas import (
    CasClient,
    VerifiedCas,
    export_snapshot,
    get_typed,
    import_snapshot,
    put_typed,
)
from covalence.checker import (
    CheckerRunner,
    CheckRequest,
    CheckResult,
    CheckRun,
    Verdict,
)

SPEC = Value({"algorithm": "compare-version-bytes.v1"})


class CompareVersion:
    def run(self, request: CheckRequest, cas: CasClient, /) -> CheckRun:
        if request.checker != SPEC.cid():
            raise ValueError("unknown checker")
        start = monotonic_ns()
        expected = VerifiedCas(cas).get(request.inputs["expected"])
        if expected is None:
            raise StoreError("missing reference blob")
        with TemporaryDirectory() as tmp:
            repo = Path(tmp).resolve() / "repo"
            export_snapshot(cas, request.inputs["repo"], repo)
            matches = (repo / "version").read_bytes() == expected
            verdict = Verdict.PASS if matches else Verdict.FAIL
            (repo / "verdict").write_text(verdict.value)
            checked = import_snapshot(cas, repo)

        result = CheckResult(put_typed(cas, request), verdict)
        return CheckRun(
            put_typed(cas, result),
            exit_code=0 if matches else 1,
            elapsed_ms=(monotonic_ns() - start) // 1_000_000,
            artifacts={"checked": checked},
        )


@pytest.mark.skipif(os.name != "posix", reason="Unix directory snapshots")
def test_run_on_a_snapshot(tmp_path: Path) -> None:
    cas = Cas.memory()
    source = tmp_path / "source"
    source.mkdir()
    (source / "version").write_bytes(b"1.0")
    repo = import_snapshot(cas, source)
    request = CheckRequest(
        cas.put_value(SPEC), {"repo": repo, "expected": cas.put(b"1.0")}
    )

    runner: CheckerRunner = CompareVersion()
    run = runner.run(request, cas)
    assert get_typed(cas, put_typed(cas, run), CheckRun) == run
    assert run.result == runner.run(request, cas).result
    result = get_typed(cas, run.result, CheckResult)
    assert result is not None and result.verdict is Verdict.PASS
    assert get_typed(cas, result.request, CheckRequest) == request

    export_snapshot(cas, run.artifacts["checked"], tmp_path / "checked")
    assert (tmp_path / "checked" / "verdict").read_text() == "pass"
    assert import_snapshot(cas, source) == repo
