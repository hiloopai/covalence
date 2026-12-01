The initial subtype constructor accepts a closed predicate `P : A -> Bool`, a
closed witness term `w : A`, and an opaque checked theorem whose exact sequent
is `all[] |- P w`. The source type, complete predicate syntax, and complete
witness syntax must be monomorphic, including internal binder types and all
transitive constant definition bodies. Checking only the exposed source type
would allow a fixed subtype's characteristic law to change under hidden type
instantiation. Arbitrary judgment data,
authenticated descriptor bytes, and proof CIDs cannot stand in for that theorem.

The constructor is an explicit conservative HOL type-definition rule. It
returns the assumption-free laws `forall x. abs(rep x) = x` and
`forall y. P y = (rep(abs y) = y)`. The second law restricts the representation
identity to the predicate's satisfying values. It never provides that identity
unconditionally for all source values.

The nominal type CID hashes a `vc.cov.def#subtype` descriptor with `source`,
`predicate`, and `witness` syntax fields. The witness field contains the term,
not its proof. Two checked proofs of the same witness instance therefore give
the same subtype identity. Changing the witness term or canonical binder
spelling can change that identity. Separate monomorphic declaration records
name the functions `subtype:<descriptor CID>:abs` and
`subtype:<descriptor CID>:rep` and specify their checked function types. These
records refer to the descriptor through their types; the descriptor never
refers back to them. Creating or loading those declarations supplies syntax,
and has no theorem authority.

Certificate replay must retain the nonemptiness proof dependency and invoke
the checked constructor before returning either law. A descriptor/name index
alone does not authenticate an inference. This increment does not define
natural numbers as a subtype: an infinite source type, appropriate existence
axiom, successor construction, and induction development are further work.
