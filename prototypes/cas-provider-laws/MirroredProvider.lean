/-!
# Checked reads through mirrored providers

`Mirrored::read` forwards the original query to its first provider. A miss
triggers a second authorization check and may reach the replica. The view
checks the returned evidence against the requested key before returning a
block. The model records the scope at dispatch as proof bookkeeping; Rust
evidence does not carry a scope field.

Providers and authorization are functions of a fixed query here. In
particular, associativity concerns returned outcomes with a stable authority
decision, excluding authorization call counts, work budgets and revocation
between checks.
-/

namespace MirroredProvider

structure Query (Scope Key : Type) where
  scope : Scope
  key : Key

inductive Failure where
  | denied
  | corrupt
  | unavailable

abbrev Reply (Block : Type) := Except Failure (Option Block)
abbrev Provider (Scope Key Block : Type) := Query Scope Key → Reply Block

variable {Scope Key Block : Type}

/-- A miss alone can trigger reauthorization and evaluate the replica. -/
def afterRead (reply : Reply Block) (reauthorized : Bool)
    (replica : Unit → Reply Block) : Reply Block :=
  match reply with
  | .ok none => if reauthorized then replica () else .error .denied
  | outcome => outcome

def mirror (authorized : Query Scope Key → Bool)
    (first replica : Provider Scope Key Block) : Provider Scope Key Block :=
  fun query =>
    if authorized query then afterRead (first query) (authorized query) (fun () => replica query)
    else .error .denied

theorem miss_retries (replica : Unit → Reply Block) :
    afterRead (.ok none) true replica = replica () := rfl

theorem revoked_miss_denies (replica : Unit → Reply Block) :
    afterRead (.ok none) false replica = .error .denied := rfl

theorem hit_terminal (block : Block) (live : Bool) (replica : Unit → Reply Block) :
    afterRead (.ok (some block)) live replica = .ok (some block) := rfl

theorem error_terminal (failure : Failure) (live : Bool) (replica : Unit → Reply Block) :
    afterRead (.error failure) live replica = .error failure := rfl

theorem denied_terminal (live : Bool) (replica : Unit → Reply Block) :
    afterRead (.error .denied) live replica = .error .denied :=
  error_terminal .denied live replica

theorem corrupt_terminal (live : Bool) (replica : Unit → Reply Block) :
    afterRead (.error .corrupt) live replica = .error .corrupt :=
  error_terminal .corrupt live replica

theorem replica_uses_original_query (authorized : Query Scope Key → Bool)
    (first replica : Provider Scope Key Block) (query : Query Scope Key)
    (live : authorized query = true) (miss : first query = .ok none) :
    mirror authorized first replica query = replica query := by
  simp [mirror, live, miss, afterRead]

theorem fallback_associative (authorized : Query Scope Key → Bool)
    (a b c : Provider Scope Key Block) :
    mirror authorized (mirror authorized a b) c = mirror authorized a (mirror authorized b c) := by
  funext query
  cases live : authorized query
  · simp [mirror, live]
  · cases first : a query with
    | error failure => simp [mirror, live, afterRead, first]
    | ok result => cases result <;> simp [mirror, live, afterRead, first]

/-- Successful delivery records the scope of the query that was checked. -/
structure Delivery (Scope Block : Type) where
  dispatchedUnder : Scope
  block : Block

variable [DecidableEq Key]

/-- Check the returned block in the view, including its requested key. -/
def checkedRead (authorized : Query Scope Key → Bool) (name : Block → Key)
    (a b : Provider Scope Key Block) (query : Query Scope Key) : Reply (Delivery Scope Block) :=
  match mirror authorized a b query with
  | .ok (some block) =>
    if name block = query.key then .ok (some ⟨query.scope, block⟩) else .error .corrupt
  | .ok none => .ok none
  | .error failure => .error failure

/-- A bad block returned by the primary fails at the view's check. -/
theorem corrupt_hit_never_falls_back (authorized : Query Scope Key → Bool)
    (name : Block → Key) (first replica : Provider Scope Key Block) (query : Query Scope Key)
    (block : Block) (live : authorized query = true) (hit : first query = .ok (some block))
    (wrongKey : name block ≠ query.key) :
    checkedRead authorized name first replica query = .error .corrupt := by
  simp [checkedRead, mirror, live, hit, afterRead, wrongKey]

def Verified (authorized : Query Scope Key → Bool) (name : Block → Key)
    (query : Query Scope Key) (answer : Delivery Scope Block) : Prop :=
  authorized query = true ∧ answer.dispatchedUnder = query.scope ∧ name answer.block = query.key

theorem returned_block_verified (authorized : Query Scope Key → Bool) (name : Block → Key)
    (a b : Provider Scope Key Block) (query : Query Scope Key) (answer : Delivery Scope Block)
    (read : checkedRead authorized name a b query = .ok (some answer)) :
    Verified authorized name query answer := by
  cases live : authorized query
  · simp [checkedRead, mirror, live] at read
  · unfold checkedRead at read
    split at read
    · rename_i block _
      by_cases sameKey : name block = query.key
      · simp [sameKey] at read
        subst answer
        exact ⟨live, rfl, sameKey⟩
      · simp [sameKey] at read
    · simp at read
    · simp at read

omit [DecidableEq Key] in
theorem scope_substitution_breaks_verification (authorized : Query Scope Key → Bool)
    (name : Block → Key) (query : Query Scope Key) (answer : Delivery Scope Block)
    (checked : Verified authorized name query answer) (other : Scope) (changed : other ≠ query.scope) :
    ¬ Verified authorized name { query with scope := other } answer :=
  fun substituted => changed (substituted.2.1.symm.trans checked.2.1)

end MirroredProvider
