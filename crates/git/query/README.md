# Git set queries

Evaluate commit and directory queries against a checked Git object view. Each
call has its own read cache and budgets. The caller supplies the input commits
and a [content-addressed store (CAS)](https://dasl.ing/) for the resulting rows.
A [CID](https://github.com/multiformats/cid) is a content identifier. Result
descriptors use [DRISL](https://dasl.ing/drisl.html), a deterministic binary
encoding, and link to a canonical sorted Prolly map.

- `roots` needs only commit headers. `history` follows every parent, not trees.
- `dirs` and `directory_occurrences` include roots and follow only directories.
  A verified incoming edge establishes a positive fact even if its target
  body is unavailable. The unseen descendants remain unresolved.
- `trees_at` reads only headers and the trees needed to check exact path
  components. An empty path selects roots. File, symlink and gitlink entries
  are not directories. A negative is exact only after complete evaluation.
- `Complete` names the full set or relation. `Partial` names **only the known
  facts** and describes the work left open in this query and object view.
  A budget stop records an inclusive input suffix: retry with a larger limit
  and union the results. Missing-object gaps survive unrelated successful reads.

The byte allowance bounds bytes parsed, not bytes a whole-object backend may
allocate for a single lookup. Apply transport and allocation limits in that
backend as well.

## Request identity

[`query_id`] names the question; [`Facts::cid`] names the rows. For example,
`roots` and `trees_at` with an empty path can return the same result CID but
have different request IDs. A request binds the operation version, Git hash
format, canonical input commit set, exact path components (for `trees_at`),
and both names in [`RequestScope`]. Supply the view and snapshot used for
evaluation; change the view ID when its grant scope or semantic boundaries
(such as shallow history) change.

[`Limits`] are execution budgets, not semantic boundaries. Retrying with more
reads, rows, steps, body bytes or path bytes does not change the question.
Keep coverage with the answer: a partial answer is not proof of absence.
Neither a request ID nor a result ID authorizes a read; check the caller's
grants before serving even a cached answer.
