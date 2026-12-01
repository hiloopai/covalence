# covalence-lean-project

Silmaril's proof-policy gate, health audit, statement locks and replay ledger,
ported as an experimental compatibility library. These report source patterns,
statement changes, dependencies and workflow state; they do not check proofs.

The gate can scan a supplied Git project root. The audit, spec dumper and replay
ledger retain Silmaril's library names, scripts, policy paths and Lake targets.
Run them only against an explicitly selected Silmaril checkout with its pinned
Lean toolchain. They do not build Lean inside the Covalence workspace. The replay
ledger records trusted prior execution; it is not a portable check certificate.
A generic project configuration will replace these compatibility assumptions
before this API is promoted. Nothing here should authorize pruning another
project's build directory.
