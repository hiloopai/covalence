# covalence-git-gix

An optional native reader for Git object databases, backed by
[gitoxide](https://github.com/GitoxideLabs/gitoxide).

`Odb` implements the existing content-addressed store (CAS) `Get` trait for
Git content identifiers (CIDs). A CID names bytes by a hash and codec; see
[the CID specification](https://dasl.ing/cid.html). Git object bytes include
their `kind length\0` header, so checked `GetExt::get_fact` verifies the same
bytes Git hashes.

```rust,no_run
use std::sync::Arc;
use covalence_cas_trait::Get;
use covalence_git_gix::Odb;
use covalence_lib_cid::{Cid, GitSha1};

let objects: Arc<dyn Get<Cid<GitSha1>> + Send + Sync> =
    Arc::new(Odb::open("/path/to/repository/.git/objects")?);
# let _ = objects;
# Ok::<(), std::io::Error>(())
```

The adapter reads loose and packed objects without invoking the Git command.
It takes an object-directory path explicitly; it does not discover repositories,
resolve revision names, read refs, or choose a default backend for callers.
`open_sha256` selects a SHA-256 database. A query with the other object format
returns `None`, as does an absent object. Storage failures retain their cause as
CAS backend errors. Reads on one adapter are synchronous and serialized.

Gitoxide also reads configured alternate object directories. This adapter is
an ordinary path-based reader, not a filesystem capability boundary.
