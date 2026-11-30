# Adapter contract

`covalence_cas_set::TypedSet::build(cas: Arc<dyn Cas>, kind: &str, rows:
impl IntoIterator<Item = Bytes>) -> Result<TypedSet, Error>` stores a typed
membership index. `cid() -> Cid<Bdasl>` names that index, `kind() -> &str`
names its versioned row schema, and `rows() -> &BTreeSet<Bytes>` borrows the
canonical keys. Choose distinct kinds for commits, trees, and occurrence rows.
The adapter defines the row encoding: use the full tagged Git OID, not its
digest. Frame occurrence components unambiguously, retaining exact path bytes.

`covalence_cas_set::query_id(operation: &str, inputs: &[Cid<Bdasl>],
parameters: Value) -> Result<Cid<Bdasl>, Error>` names the request, not the
answer. Include the operation version, immutable inputs, path, and traversal
boundaries. Do not mark an incomplete answer exact or reuse its known-set CID
as a coverage certificate.

The set descriptor is a DRISL map with exactly three entries: `"$type":
"vc.cov.set.v1"`, `"kind": <nonempty string>`, and `"members": <link>`.
The link names a canonical Prolly map with byte keys and null values.
`TypedSet::open` verifies the descriptor and the full map before exposing
the rows. This verifies the index, not the existence of the objects it lists.
