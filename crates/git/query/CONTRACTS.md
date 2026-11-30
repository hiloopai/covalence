# Git row schemas

The five free functions take `objects: &dyn Objects`, `cas: Arc<dyn Cas>`,
`commits: &BTreeSet<Oid>` and `limits: Limits`. `trees_at` takes an additional
`path: &[&[u8]]` before `limits`. Each returns `Result<Answer<Row>, Error>`.
`Answer::Complete(Facts { cid, rows })` establishes coverage;
`Answer::Partial { known, frontier }` does not. Re-running a query on a new
view must not reuse another view's coverage or hidden metadata.

`Facts::cid` is the `covalence_cas_set::TypedSet` descriptor. The row kinds are:

- `git.commit.v1`: full binary Git CID, including the hash format.
- `git.tree.v1`: same encoding, distinct schema even when empty.
- `git.directory-occurrence.v1`: binary commit CID, slash-joined raw path,
  NUL, binary tree CID. The CID header specifies the digest length. Slash
  and NUL are forbidden in component bytes; the empty path denotes the root.

Roots, directory closure and path lookup share the tree schema: equal results
have equal CIDs. No query parameters or coverage assertions enter the row key.
