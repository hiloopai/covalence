"""An analysis in Python, stored where the viewer shows it.

    python closeness.py g.sqlite [filter.toml]

Computes closeness centrality on the reversed view (how close each
declaration is to everything that uses it) with NetworkX, and stores it as
analysis `closeness` under scope `python`: `lean-graph serve` lists
`python:closeness.closeness` under "Top" without code changes.
"""

import sys

import networkx as nx

import lean_graph as lg


def closeness(G: nx.DiGraph) -> dict:
    c = nx.closeness_centrality(G.reverse(copy=False))
    return {"scores": {"closeness": c}, "metrics": {"max": max(c.values(), default=0.0)}}


def main() -> None:
    db = lg.open(sys.argv[1])
    view = db.view(sys.argv[2] if len(sys.argv) > 2 else None)
    res = lg.run_networkx_analysis(db, view, "closeness", closeness, scope="python")
    top = sorted(res["scores"]["closeness"].items(), key=lambda kv: -kv[1])[:10]
    print(f"stored run {res['run']} ({len(view)} nodes); most central:")
    for k, x in top:
        print(f"  {x:.4f}  {k}")


if __name__ == "__main__":
    main()
