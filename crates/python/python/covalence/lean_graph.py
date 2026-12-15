"""Dependency graphs of Lean 4 developments, read from `.olean` files.

Open a database written by ``lean-graph extract``. The CLI and Python
share filter configuration, analyses, cones and paths. Views expose columns,
NetworkX graphs and Arrow tables. Save results from Python for the viewer.

    import networkx as nx
    from covalence import lean_graph as lg
    db = lg.open("g.sqlite")
    v = db.view(packages=["silmaril"], modules=["Silmaril.Compile"])
    G = v.to_networkx()                      # nx.DiGraph, node ids = declaration keys
    rust = db.analyze(v, ["pagerank"])["pagerank"]
    db.store("mine", "closeness", scores={"closeness": nx.closeness_centrality(G)})

The declaration key is the Lean name, or ``name@Module`` when
several modules define the name.
"""

from __future__ import annotations

import array
import importlib
import json
import sys
import typing as _typing
from pathlib import Path

from ._native import LeanGraphDatabase as _Database
from ._native import LeanGraphView as _View
from ._native import __version__
from ._native import lean_graph_extract as _extract

__all__ = [
    "Database",
    "View",
    "__version__",
    "analyses",
    "extract",
    "open",
    "run_networkx_analysis",
    "to_networkx",
]


def _columns(cols: dict[str, _typing.Any], numpy: bool) -> dict[str, _typing.Any]:
    """Adapt little-endian Rust numeric columns to Python arrays."""
    np = None
    if numpy:
        try:
            np = importlib.import_module("numpy")
        except ImportError:  # pragma: no cover - depends on the environment
            pass
    typecodes = {"<u1": "B", "<u4": "I", "<u8": "Q", "<i8": "q"}
    for name, raw in cols.items():
        if not isinstance(raw, tuple):
            continue
        data, dtype = raw
        if np is not None:
            cols[name] = np.frombuffer(data, dtype=np.dtype(dtype))
        else:
            values = array.array(typecodes[dtype], data)
            if sys.byteorder != "little":
                values.byteswap()
            cols[name] = values
    return cols


class View:
    """A filtered, folded view of the graph: nodes, edges and their attributes."""

    def __init__(self, db: Database, native: _View) -> None:
        self.db = db
        self._v = native

    def __len__(self) -> int:
        return len(self._v)

    def __repr__(self) -> str:
        return f"<lean_graph.View {len(self)} nodes, {self.edge_count} edges>"

    @property
    def edge_count(self) -> int:
        return self._v.edge_count()

    @property
    def config(self) -> dict[str, _typing.Any]:
        """The filter configuration (as in a filter TOML file)."""
        return _typing.cast(dict[str, _typing.Any], json.loads(self._v.config()))

    def keys(self) -> list[str]:
        """Node keys, in the order of the columns."""
        return self._v.keys()

    def nodes(self, numpy: bool = True) -> dict[str, _typing.Any]:
        """Node columns: ``id`` (key), ``name``, ``kind``, ``subkind``,
        ``module``, ``package``, ``aux`` (lists) and ``members``,
        ``type_size``/``value_size`` (DAG nodes), ``type_tree``/``value_tree``,
        ``type_depth``/``value_depth``, ``type_consts``/``value_consts``,
        ``lines`` and ``src_bytes`` (-1 when unknown), as NumPy arrays (or
        ``array.array`` without NumPy)."""
        return _columns(self._v.node_columns(), numpy)

    def edges(self, numpy: bool = True) -> dict[str, _typing.Any]:
        """Edge columns: ``source`` and ``target`` (row numbers in
        :meth:`nodes`), ``kinds`` (a bit mask; bit *i* is ``kind_names[i]``)
        and ``weight`` (declaration edges merged by folding)."""
        return _columns(self._v.edge_columns(), numpy)

    def export(self, format: str = "node-link") -> str:
        """The view as text: ``node-link`` (``nx.node_link_graph(json.loads(s),
        edges="edges")``), ``graphml`` (``nx.read_graphml``), ``json``
        (``lean-graph.subgraph.v1``) or ``sil-graph`` (``sil graph model``)."""
        return self._v.export(format)

    def to_networkx(self, multigraph: bool = False, attributes: bool = True) -> _typing.Any:
        """See :func:`to_networkx`."""
        return to_networkx(self, multigraph=multigraph, attributes=attributes)

    def to_arrow(self) -> tuple[_typing.Any, _typing.Any]:
        """Return Arrow tables of nodes and edges with named endpoints and kinds."""
        pa = importlib.import_module("pyarrow")
        edges = _columns(self._v.edge_columns(named=True), numpy=True)
        return pa.table(self.nodes()), pa.table(edges)


class Database:
    """An opened lean-graph database and its graph (loaded once)."""

    def __init__(self, path: str | Path) -> None:
        self._db = _Database(Path(path))

    def __repr__(self) -> str:
        decls, _, edges, modules = self._db.counts()
        return f"<lean_graph.Database {self.path}: {decls} declarations, {edges} edges, {modules} modules>"

    @property
    def path(self) -> Path:
        return Path(self._db.path)

    def meta(self) -> dict[str, str]:
        """Provenance: project, commit, toolchain, Lean versions, roots."""
        return dict(self._db.meta())

    def counts(self) -> dict[str, int]:
        decls, nodes, edges, modules = self._db.counts()
        return {"decls": decls, "nodes": nodes, "edges": edges, "modules": modules}

    def view(
        self,
        filter: str | Path | None = None,
        *,
        toml: str | None = None,
        **keys: bool | str | list[str] | tuple[str, ...],
    ) -> View:
        """Apply a filter file, TOML text and keyword overrides in that order."""
        native = self._db.view(toml=toml, file=Path(filter) if filter else None, set=keys)
        return View(self, native)

    def analyze(
        self,
        view: View | None = None,
        analyses: _typing.Iterable[str] = (),
        roots: _typing.Iterable[str] = (),
        params: _typing.Mapping[str, _typing.Mapping[str, _typing.Any]] | None = None,
        trust: _typing.Iterable[str] = (),
        trust_profile: str | Path | None = None,
        top: int = 15,
    ) -> dict[str, dict[str, _typing.Any]]:
        """Runs Rust analyses on a view (default: the default filter). Returns
        ``{analysis: {"metrics", "decl_scores", "module_scores", "groups", "notes"}}``
        with scores keyed by declaration key (or module name)."""
        view = view or self.view()
        out = self._db.analyze(
            view._v,
            analyses=list(analyses),
            roots=list(roots),
            params=json.dumps(params) if params else None,
            trust=list(trust),
            trust_profile=Path(trust_profile) if trust_profile else None,
            top=top,
        )
        return _typing.cast(dict[str, dict[str, _typing.Any]], json.loads(out))

    def cone(
        self,
        *roots: str,
        mode: str = "statement",
        subjects: _typing.Iterable[str] = (),
        trust: _typing.Iterable[str] = (),
        trust_profile: str | Path | None = None,
        reverse: bool = False,
    ) -> list[str]:
        """The keys of a cone on the raw graph (helpers not folded): the
        statement cone (reading surface) or proof cone of the roots, cut at
        subjects' bodies and at a trusted base; ``reverse`` gives the users."""
        return self._db.cone(
            list(roots),
            mode=mode,
            subjects=list(subjects),
            trust=list(trust),
            trust_profile=Path(trust_profile) if trust_profile else None,
            reverse=reverse,
        )

    def path_between(self, a: str, b: str, view: View | None = None) -> list[str] | None:
        """A shortest dependency path from ``a`` to ``b`` within a view."""
        view = view or self.view(drop_core=False)
        return self._db.path_between(view._v, a, b)

    def decl(self, key: str) -> dict[str, _typing.Any]:
        """One declaration: kind, module, sizes, direct uses."""
        return _typing.cast(dict[str, _typing.Any], json.loads(self._db.decl(key)))

    def store(
        self,
        scope: str,
        analysis: str,
        *,
        scores: _typing.Mapping[str, _typing.Mapping[str, float]] | None = None,
        metrics: _typing.Mapping[str, float] | None = None,
        module_scores: _typing.Mapping[str, _typing.Mapping[str, float]] | None = None,
        groups: _typing.Iterable[tuple[str, str, str, float]] = (),
        params: _typing.Mapping[str, _typing.Any] | None = None,
        filter: str | None = None,
    ) -> int:
        """Writes an analysis's results, as Rust analyses do: ``metrics``
        (``{name: value}``, stored as ``analysis.name`` in ``analysis_results``),
        per-declaration ``scores`` (``{metric: {key: value}}``, in
        ``analysis_decl`` under ``scope``, replacing that scope and analysis's
        previous scores), ``module_scores`` and ``groups``. The viewer lists
        the scores under "Top" and the metrics under "Metrics". Returns the
        run id."""
        output = {
            "metrics": dict(metrics or {}),
            "decl_scores": {
                m: {k: float(x) for k, x in rows.items()} for m, rows in (scores or {}).items()
            },
            "module_scores": {m: dict(rows) for m, rows in (module_scores or {}).items()},
            "groups": [list(g) for g in groups],
        }
        return self._db.store(
            scope,
            analysis,
            json.dumps(output),
            params=json.dumps(params) if params else None,
            filter=filter,
        )


def open(path: str | Path) -> Database:
    """Opens a database written by ``lean-graph extract``."""
    return Database(path)


def extract(
    db: str | Path,
    *,
    facts: str | Path | None = None,
    roots: _typing.Iterable[str] = (),
    cache: str | Path | None = None,
    only: _typing.Iterable[str] = (),
    force: bool = False,
) -> dict[str, _typing.Any]:
    """Brings a database up to date, as ``lean-graph extract``: from a
    ``lean-graph.facts.v1`` file (``facts=``) or from search-path roots
    (``roots=["silmaril=/path/.lake/build/lib/lean", …]``). The facts cache
    (``cache=``, default ``$XDG_CACHE_HOME/lean-graph``) is shared by every
    project and commit. Returns the statistics (cache hit rate, counts)."""
    result = _extract(
        Path(db),
        facts=Path(facts) if facts else None,
        roots=list(roots),
        cache=Path(cache) if cache else None,
        only=list(only),
        force=force,
    )
    return _typing.cast(dict[str, _typing.Any], json.loads(result))


def analyses() -> list[tuple[str, str, bool]]:
    """The built-in analyses: ``(name, description, needs_roots)``."""
    return _Database.analyses()


def to_networkx(view: View, multigraph: bool = False, attributes: bool = True) -> _typing.Any:
    """The view as a NetworkX graph whose node ids are declaration keys.

    Node attributes are the columns of :meth:`View.nodes` (``name``,
    ``kind``, ``module``, ``package``, sizes, …; missing values omitted).
    In an ``nx.DiGraph`` each edge has ``kinds`` (a list of edge kinds:
    ``type``, ``value``, ``ctor``, ``induct``, …), ``kind`` (the first) and
    ``weight``; with ``multigraph=True`` an ``nx.MultiDiGraph`` has one edge
    per kind, keyed by the kind name.
    """
    nx = importlib.import_module("networkx")

    G = nx.MultiDiGraph() if multigraph else nx.DiGraph()
    G.graph.update(name="lean-graph view", config=view.config)
    if attributes:
        nodes = view.nodes(numpy=False)
        for i, key in enumerate(nodes.pop("id")):
            attrs = {k: v[i] for k, v in nodes.items() if v[i] is not None}
            if attrs["src_bytes"] < 0:
                del attrs["src_bytes"]
            G.add_node(key, **attrs)
    else:
        G.add_nodes_from(view.keys())
    e = _columns(view._v.edge_columns(named=True), numpy=False)
    for source, target, kinds, weight in zip(
        e["source"], e["target"], e["kinds"], e["weight"], strict=True
    ):
        if multigraph:
            for k in kinds:
                G.add_edge(source, target, key=k, kind=k, weight=weight)
        else:
            G.add_edge(source, target, kinds=kinds, kind=kinds[0], weight=weight)
    return G


def run_networkx_analysis(
    db: Database,
    view: View,
    name: str,
    fn: _typing.Callable[[_typing.Any], _typing.Mapping[str, _typing.Any]],
    scope: str = "default",
    params: _typing.Mapping[str, _typing.Any] | None = None,
) -> dict[str, _typing.Any]:
    """The quick path for an analysis in Python: ``fn(G)`` gets the view as an
    ``nx.DiGraph`` and returns ``{"scores": {metric: {key: value}},
    "metrics": {name: value}}`` (either may be omitted); the results are
    stored under ``scope`` as analysis ``name``, where the viewer shows them.
    Returns ``fn``'s result with the run id under ``"run"``."""
    G = to_networkx(view)
    res = dict(fn(G))
    res["run"] = db.store(
        scope,
        name,
        scores=res.get("scores"),
        metrics=res.get("metrics"),
        module_scores=res.get("module_scores"),
        groups=res.get("groups", ()),
        params=params,
        filter=json.dumps(view.config),
    )
    return res
