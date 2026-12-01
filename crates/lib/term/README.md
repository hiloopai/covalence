# Canonical term spelling

`canonicalize` emits the canonical named wire value of one Covalence term.
Lambda, universal and Hilbert-selection binders are renamed by lexical depth to
`_b0`, `_b1`, and so on. Apostrophes are appended until a name is absent from
all free-variable names in that term. Occurrences use the nearest original
typed binder, so shadowing and equal spellings at different types retain their
meaning. Free variables and type annotations are unchanged. The optional `meta`
field on mathematical term/type records is erased, matching the checked
decoder; display metadata has no mathematical identity.

Alpha-equivalent terms therefore have the same encoded Value and CID. Original
names may remain in in-memory checked terms or separate display metadata.
Normalize complete term fields independently; a judgment's premise and
conclusion, for example, are each their own term. A definition wrapper retains
its distinct content domain.

This library supplies no validity or logical authority. It does not fetch or
authenticate bytes, type-check syntax, or construct a Fact or theorem. Malformed
variable and binder records are preserved, and the kernel's checked decoder
still rejects them. Historical CAS blocks remain immutable and retain their
original byte identities; freshly encoded terms and definitions use the
canonical spelling.
