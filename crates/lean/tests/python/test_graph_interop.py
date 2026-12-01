"""The Python API against a small fixture (11 Silmaril.Elgot modules, read
by the Rust reader and stored as `lean-graph.facts.v1`): views, NetworkX
graphs and exports agree with each other and with the Rust analyses."""

import json
import sqlite3
from pathlib import Path

import pytest

nx = pytest.importorskip("networkx")
from covalence import lean_graph as lg  # noqa: E402

FIXTURE = Path(__file__).resolve().parents[2] / "graph/store/tests/fixtures/elgot.facts.json"


@pytest.fixture(scope="module")
def db(tmp_path_factory):
    d = tmp_path_factory.mktemp("lg")
    stats = lg.extract(d / "g.sqlite", facts=FIXTURE, cache=d / "cache")
    assert stats["modules"] == 11 and not stats["failed"]
    again = lg.extract(d / "g.sqlite", facts=FIXTURE, cache=d / "cache")
    assert again["unchanged"] == 11
    return lg.open(d / "g.sqlite")


@pytest.fixture(scope="module")
def view(db):
    return db.view()


@pytest.fixture(scope="module")
def graph(view):
    return view.to_networkx()


def test_columns(view):
    n = view.nodes()
    e = view.edges()
    assert len(view) > 50 and len(n["id"]) == len(view) == len(n["type_tree"])
    assert len(e["source"]) == view.edge_count
    assert (n["type_tree"] >= n["type_size"]).all()
    assert set(n["kind"]) <= {"theorem", "def", "inductive", "ctor", "recursor", "axiom", "opaque", "quot"}
    plain = view.nodes(numpy=False)
    assert list(plain["members"]) == list(n["members"])


def test_degree_matches_rust(db, view, graph):
    rust = db.analyze(view, ["degree"])["degree"]
    ins = rust["decl_scores"]["in_degree"]
    outs = rust["decl_scores"]["out_degree"]
    assert graph.number_of_nodes() == len(view)
    for k in graph:
        assert graph.in_degree(k) == ins[k]
        assert graph.out_degree(k) == outs[k]
    assert rust["metrics"]["degree.max_in"] == max(d for _, d in graph.in_degree())


def test_pagerank_matches_rust(db, view, graph):
    rust = db.analyze(view, ["pagerank"], params={"pagerank": {"iterations": 1000}})["pagerank"]
    ours = rust["decl_scores"]["pagerank"]
    theirs = nx.pagerank(graph, alpha=0.85, weight="weight", tol=1e-12, max_iter=1000)
    assert set(ours) == set(theirs)
    for k, x in theirs.items():
        assert ours[k] == pytest.approx(x, abs=1e-7)


def test_multigraph_splits_kinds(view, graph):
    M = view.to_networkx(multigraph=True)
    assert M.number_of_edges() == sum(len(d["kinds"]) for _, _, d in graph.edges(data=True))
    some = next(iter(M.edges(keys=True, data=True)))
    assert some[2] == some[3]["kind"]


def test_exports_load_in_networkx(view, graph, tmp_path):
    nl = nx.node_link_graph(json.loads(view.export("node-link")), edges="edges")
    assert set(nl.nodes) == set(graph.nodes) and set(nl.edges) == set(graph.edges)
    k = next(iter(graph))
    assert nl.nodes[k]["kind"] == graph.nodes[k]["kind"]
    p = tmp_path / "v.graphml"
    p.write_text(view.export("graphml"))
    gm = nx.read_graphml(p)
    assert set(gm.nodes) == set(graph.nodes) and set(gm.edges) == set(graph.edges)
    assert gm.nodes[k]["type_size"] == graph.nodes[k]["type_size"]
    u, v = next(iter(graph.edges))
    assert gm.edges[u, v]["weight"] == graph.edges[u, v]["weight"]


def test_cones_paths_and_trust(db, view, graph):
    thm = next(k for k, d in graph.nodes(data=True) if d["kind"] == "theorem" and graph.out_degree(k) > 3)
    st = db.cone(thm)
    pr = db.cone(thm, mode="proof")
    assert thm in st and set(st) <= set(pr)
    # Trusting everything but the root leaves only the root and its frontier.
    cut = db.cone(thm, mode="proof", trust=["Silmaril.**", "**"])
    assert thm in cut and len(cut) <= len(pr)
    succ = next(iter(graph.successors(thm)))
    path = db.path_between(thm, succ, view)
    assert path[0] == thm and path[-1] == succ
    rust = db.analyze(view, ["trust"], roots=[thm], trust=["Silmaril.Elgot.**"])["trust"]
    assert rust["metrics"]["trust.surface_decls"] >= 1


def test_python_analysis_is_stored_for_the_viewer(db, view):
    res = lg.run_networkx_analysis(
        db,
        view,
        "closeness",
        lambda G: {"scores": {"closeness": nx.closeness_centrality(G)}, "metrics": {"nodes": G.number_of_nodes()}},
        scope="pytest",
    )
    with sqlite3.connect(db.path) as c:
        n = c.execute(
            "SELECT count(*) FROM analysis_decl WHERE scope = 'pytest' AND analysis = 'closeness'"
        ).fetchone()[0]
        m = c.execute(
            "SELECT value FROM analysis_results WHERE run = ? AND metric = 'closeness.nodes'", (res["run"],)
        ).fetchone()[0]
    assert n == len(view) and m == len(view)
    with pytest.raises(KeyError):
        db.store("pytest", "bad", scores={"x": {"No.such.decl": 1.0}})


def test_meta_and_decl(db, graph):
    assert db.meta()["source"] == "json"
    k = next(iter(graph))
    d = db.decl(k)
    assert d["key"] == k and d["sizes"]["type_tree"] >= d["type_size"]
