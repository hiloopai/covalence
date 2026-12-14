# Covalence checker protocol

Describe a check, its reproducible answer and one execution by content.

- A [CID](https://dasl.ing/cid.html) is a content identifier. It names bytes
  by their hash and specifies how to decode them.
- [DASL](https://dasl.ing/) defines linked values. [DRISL](https://dasl.ing/drisl.html)
  is their deterministic binary encoding. [BDASL](https://dasl.ing/bdasl.html)
  allows BLAKE3 links alongside SHA-256.
- A [CAS](https://docs.rs/covalence-cas-trait/) is a content-addressed store.
  It holds blocks under their CIDs.

## Naming a request

```rust
use covalence_cas_checker::{CheckRequest, OciChecker};
use covalence_lib_cid::{Bdasl, Cid, Codec, HashFn};
use covalence_lib_dasl::{DecodeProfile, Value};

let checker = OciChecker::new(format!("sha256:{}", "ab".repeat(32)));
let checker_id = checker.to_value()?.cid()?;
let problem = Value::Integer(221).cid()?;
let proof = Cid::<Bdasl>::of(Codec::Raw, HashFn::Blake3, b"13 * 17");
let request = CheckRequest::theorem(checker_id, problem, None, Some(proof));

let value = request.to_value()?;
let bytes = value.encode()?;
let decoded = Value::decode_with_profile(&bytes, DecodeProfile::Bdasl)?;
assert_eq!(decoded.cid()?, value.cid()?);
assert_eq!(CheckRequest::from_value(decoded)?, request);
# Ok::<(), Box<dyn std::error::Error>>(())
```

For other checks, populate `CheckRequest.inputs` directly. A repository
snapshot, a config record and a raw cache block can be inputs of one check.

## Wire format

Each record is a map of all its public fields and a `type` string set
to its `TAG`. Optional fields use null when absent. CID fields are native
links. `to_value` and `from_value` validate the schema without accessing a
store. Missing or extra fields and unknown versions are errors.

- The checker, request, result and output links require DRISL. The log
  requires the raw codec. Inputs and artifacts allow either codec.
- `OciChecker` pins an [OCI](https://github.com/opencontainers/image-spec/blob/v1.1.1/descriptor.md#digests)
  manifest by SHA-256 digest. An absent argument list keeps the image default.
  An empty one clears it. If the entrypoint has an executable, its name
  cannot be empty. Environment names match `[A-Za-z_][A-Za-z0-9_]*`.
  Arguments and environment values cannot contain NUL. Bounds must be positive.
- `CheckRequest` links the checker specification and the named inputs.
  Input, metric and artifact names match `[A-Za-z0-9_][A-Za-z0-9_.-]{0,254}`.
- `CheckResult` links the request to a verdict and optional structured output.
  Verdicts are `pass`, `fail`, `error`, `timeout` and `inconclusive`.
  Only `pass` establishes acceptance.
- `CheckRun` links the result and records the exit code, elapsed milliseconds,
  optional log and artifacts. Changing these details leaves the result CID
  unchanged.

## Execution

Implement `CheckerRunner` to verify the checker and inputs and execute the
check. An OCI runner must enforce the specified bounds and exclude ambient
host variables or refuse to run. Keep run-dependent data out of the result.
The receipt is unsigned. Its CID alone cannot establish that the checker ran.
