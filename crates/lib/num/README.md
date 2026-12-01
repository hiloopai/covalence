# Exact numeric values

`covalence-lib-num` provides opaque `Nat` and `Int` values backed by `num-bigint`.
The arithmetic representation stays private so storage formats and callers do
not depend on a particular bigint implementation. Arithmetic is exact; there is
no machine-word overflow or implicit truncation.

```rust
use covalence_lib_num::Nat;

let n = Nat::from(2_u8).pow(256);
assert_eq!(n.bits(), 257);
assert!(u128::try_from(&n).is_err());
assert_eq!(Nat::from_canonical_bytes(&n.to_canonical_bytes()).unwrap(), n);
```

The byte formats are independent of `num-bigint`:

| Value | `Nat` bytes | `Int` bytes |
| --- | --- | --- |
| 0 | empty | empty |
| 1 | `01` | `01 01` |
| 128 | `80` | `01 80` |
| 256 | `01 00` | `01 01 00` |
| −1 | not a natural | `02 01` |
| −128 | not a natural | `02 80` |

For `Nat`, nonzero values use minimal unsigned big-endian magnitude bytes. A
leading zero is always rejected, including the single byte `00`. For `Int`,
nonzero values have a sign byte (`01` positive, `02` negative), followed by a
nonempty minimal big-endian magnitude. Both signed zero and a redundant sign or
magnitude byte are rejected. Exactly one encoding represents each value.

`from_canonical_bytes` accepts at most one MiB. Use
`from_canonical_bytes_with_limit` to choose another byte limit, checked before
constructing a bigint. These are input limits, not bounds on mathematical
values. Callers executing untrusted work must also budget arithmetic operations,
result sizes, and decimal input. `pow(u32)` accepts a primitive exponent for
computation; arbitrary-precision values themselves have no primitive upper
bound. `0.pow(0)` is one.

`FromStr` accepts decimal ASCII digits and, for `Int`, an optional leading `-`.
It normalizes leading zeros and `-0`; `Display` emits ordinary minimal decimal
text. Whitespace, plus signs, separators, and non-ASCII digits are rejected.
Primitive conversions return an error when the value is out of range.
Natural subtraction and division by zero likewise return explicit errors.

The opaque-wrapper design and portions of its implementation are adapted from
[Nucleus's numeric crate](https://github.com/imbrem/nucleus/blob/4da27260eab51530c83533598790e49783ce7b55/crates/data/num/src/lib.rs),
at commit `4da27260eab51530c83533598790e49783ce7b55`. That source is dedicated to
the public domain under
[CC0-1.0](https://github.com/imbrem/nucleus/blob/4da27260eab51530c83533598790e49783ce7b55/LICENSE),
with copyright attribution “2026 Nucleus contributors” in
[REUSE.toml](https://github.com/imbrem/nucleus/blob/4da27260eab51530c83533598790e49783ce7b55/REUSE.toml).
This crate deliberately differs in its wire representation: Nucleus's `Num`
encodes zero as `00`, and its `Int` uses shortest two's-complement bytes. Here,
natural zero is empty and signed values use explicit sign and magnitude.
