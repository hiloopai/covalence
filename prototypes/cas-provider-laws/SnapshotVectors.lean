import SnapshotLaws
import ModelCheck

/-!
# Test vectors for the snapshot model

Executable checks of the laws in `SnapshotLaws`, the mutants that break them,
and the JSON traces generated from both. A vector is a list of transitions with
the answer and the visible state the *reference* protocol gives after each one.
A counterexample vector also records what the mutant answered and which law
that broke. Nothing here is used by a theorem.
-/

namespace CasSnapshot.Vectors

open ModelCheck

/-! ## Monitors -/

/-- History the checker keeps beside the state, to judge a transition. -/
structure Mon where
  /-- Every receipt answered `ok` so far. -/
  acked : List Receipt
  /-- Replay keys that were expired or forgotten. -/
  voided : List (Nat × Nat)
  /-- Whether the authority was ever rolled back. -/
  rolledBack : Bool
deriving DecidableEq, Hashable

/-- Monitor of the initial state. -/
def Mon.init : Mon := { acked := [], voided := [], rolledBack := false }

/-- Update the monitor after a transition answered `out`. -/
def monitor (m : Mon) (l : Label) (out : Outcome) : Mon :=
  let m :=
    match out with
    | .ok r => if r ∈ m.acked then m else { m with acked := r :: m.acked }
    | _ => m
  match l, out with
  | .expire e q, .done => if (e, q) ∈ m.voided then m else { m with voided := (e, q) :: m.voided }
  | .forget e q, .done => if (e, q) ∈ m.voided then m else { m with voided := (e, q) :: m.voided }
  | .rollback _, .done => { m with rolledBack := true }
  | _, _ => m

/-- A state together with its monitor. -/
abbrev MState := State × Mon

/-- Initial monitored state. -/
def minit : MState := (init, Mon.init)

/-- One monitored transition. -/
def mstep (cfg : Config) (sm : MState) (l : Label) : MState × Outcome :=
  let (s', out) := step cfg sm.1 l
  ((s', monitor sm.2 l out), out)

/-- The cut a finalization label sends in state `s`, if it applies. -/
def sentCut (s : State) : Label → Option Cut
  | .commit _ =>
    match s.alive, s.pending with
    | true, some (c, .sealed) => some c
    | _, _ => none
  | .resend i => s.sent[i]?
  | _ => none

/-- Whether some pair of distinct list members satisfies `p`. -/
def existsPair {α : Type} [DecidableEq α] (l : List α) (p : α → α → Bool) : Bool :=
  l.any fun a => l.any fun b => a != b && p a b

/-- `Chained` as a check. -/
def chained (origin : Nat) : List Receipt → Bool
  | [] => true
  | r :: rest => r.cut.previous == headTree origin rest && chained origin rest

/-- A law of the snapshot model as an executable check on one transition. -/
structure Property where
  /-- Short name used in vectors. -/
  name : String
  /-- The theorem in `SnapshotLaws` that proves it for the reference protocol. -/
  theorem_ : String
  /-- The law in one sentence. -/
  statement : String
  /-- True when the transition from the first state to the second, answering the
  outcome, violates the law. -/
  bad : MState → Label → MState → Outcome → Bool

/-- The laws checked on every transition. -/
def properties : List Property :=
  [ { name := "one-receipt-per-cut"
      theorem_ := "CasSnapshot.one_receipt_per_cut"
      statement := "No two different receipts finalize the same cut."
      bad := fun _ _ post _ =>
        existsPair post.1.committed fun a b => a.cut.cutSeq == b.cut.cutSeq },
    { name := "one-cut-per-request"
      theorem_ := "CasSnapshot.receipt_identifies_one_cut"
      statement := "A request ID, and a cut sequence number, names exactly one cut."
      bad := fun _ _ post _ =>
        existsPair post.1.cuts fun a b => a.request == b.request || a.cutSeq == b.cutSeq },
    { name := "cursor-never-goes-backwards"
      theorem_ := "CasSnapshot.cursor_never_goes_backwards"
      statement :=
        "The authority epoch never decreases, and within an epoch the cursor version never decreases."
      bad := fun pre _ post _ =>
        post.1.hosted.epoch < pre.1.hosted.epoch ||
          (post.1.hosted.epoch == pre.1.hosted.epoch && post.1.hosted.cursor < pre.1.hosted.cursor) },
    { name := "request-advances-cursor-once"
      theorem_ := "CasSnapshot.retry_cannot_advance_twice"
      statement := "No request ID is committed, and so advances the cursor, more than once."
      bad := fun _ _ post _ =>
        existsPair post.1.committed fun a b => a.cut.request == b.cut.request },
    { name := "same-receipt-for-same-request"
      theorem_ := "CasSnapshot.same_receipt_for_same_request"
      statement := "Two successful answers for one request ID carry the same receipt."
      bad := fun _ _ post _ =>
        existsPair post.2.acked fun a b => a.cut.request == b.cut.request },
    { name := "lost-ack-retry-returns-receipt"
      theorem_ := "CasSnapshot.lost_ack_retry_returns_receipt"
      statement :=
        "Sending a committed cut again while authorized, with its replay record not expired, " ++
          "forgotten or rolled back, answers its original receipt."
      bad := fun pre l _ out =>
        match sentCut pre.1 l with
        | some c =>
          match pre.1.committed.find? (fun r => r.cut == c) with
          | some r =>
            pre.1.hosted.authorized && !pre.2.rolledBack &&
              !pre.2.voided.contains (c.epoch, c.request) && out != .ok r
          | none => false
        | none => false },
    { name := "previous-is-last-committed"
      theorem_ := "CasSnapshot.previous_is_last_committed"
      statement :=
        "Each receipt's PREVIOUS basis is the tree committed just before it, or the origin; " ++
          "the cursor version counts the receipts."
      bad := fun _ _ post _ =>
        !chained post.1.origin post.1.hosted.receipts ||
          post.1.hosted.root != headTree post.1.origin post.1.hosted.receipts ||
          post.1.hosted.cursor != post.1.hosted.receipts.length },
    { name := "receipt-is-for-request"
      theorem_ := "CasSnapshot.ok_answer"
      statement :=
        "A receipt is only ever answered for the request that was asked: same request ID, " ++
          "same options, same cut."
      bad := fun pre l _ out =>
        match out with
        | .ok r =>
          match l with
          | .snapshot q o => r.cut.request != q || r.cut.options != o
          | .reuse _ _ => true
          | .query e q => r.cut.epoch != e || r.cut.request != q
          | _ =>
            match sentCut pre.1 l with
            | some c => r.cut != c
            | none => true
        | _ => false },
    { name := "unfinished-cut-is-ready"
      theorem_ := "CasSnapshot.pending_cut_is_ready"
      statement :=
        "In the current epoch every cut is committed or is the single unfinished one, and the " ++
          "unfinished one expects exactly the authority's cursor version."
      bad := fun _ _ post _ =>
        let s := post.1
        let isCommitted := fun (c : Cut) => s.committed.any fun r => r.cut == c
        let pendingCut := s.pending.map (·.1)
        s.cuts.any fun c =>
          c.epoch == s.hosted.epoch && !isCommitted c &&
            (pendingCut != some c || c.previousVersion != s.hosted.cursor) },
    { name := "revision-names-one-tree"
      theorem_ := "CasSnapshot.revision_names_one_tree"
      statement := "Two cuts at the same workspace revision captured the same tree."
      bad := fun _ _ post _ =>
        existsPair post.1.cuts fun a b => a.revision == b.revision && a.tree != b.tree },
    { name := "no-receipt-without-authorization"
      theorem_ := "CasSnapshot.finalize_ok"
      statement := "The authority answers no receipt, replayed or new, to an unauthorized principal."
      bad := fun pre l _ out =>
        match out, l with
        | .ok _, .commit _ => !pre.1.hosted.authorized
        | .ok _, .resend _ => !pre.1.hosted.authorized
        | .ok _, .reuse _ _ => !pre.1.hosted.authorized
        | .ok _, .query _ _ => !pre.1.hosted.authorized
        | _, _ => false } ]

/-! ## Mutants -/

/-- The protocol with one safeguard switched off, and where to look for the damage. -/
structure Mutant where
  /-- Short name used in vectors. -/
  name : String
  /-- The safeguard that is switched off, in one sentence. -/
  safeguard : String
  /-- The configuration. -/
  cfg : Config
  /-- Labels the search tries, in order. -/
  alphabet : List Label
  /-- Search depth. -/
  depth : Nat

/-- A snapshot of request `q` up to the sealed stage, then the given labels. -/
def flow (q o : Nat) : List Label := [.snapshot q o, .upload, .issueSeal]

/-- The mutants, each with an alphabet that is enough to expose it. -/
def mutants : List Mutant :=
  [ { name := "no-replay-lookup"
      safeguard := "The authority consults the replay table before executing a request."
      cfg := { replayLookup := false }
      alphabet := [.write 1] ++ flow 1 0 ++ [.commit false, .commit true]
      depth := 7 },
    { name := "replay-after-preconditions"
      safeguard :=
        "The replay table is consulted before the epoch and cursor preconditions, so a retry " ++
          "still gets its receipt after later snapshots moved the cursor."
      cfg := { replayFirst := false }
      alphabet := [.write 1] ++ flow 1 0 ++ [.commit false, .commit true]
      depth := 7 },
    { name := "request-id-not-bound"
      safeguard := "A request ID is bound to the complete canonical request."
      cfg := { bindRequest := false }
      alphabet := flow 1 0 ++ [.commit true, .reuse 0 1]
      depth := 6 },
    { name := "options-not-checked-locally"
      safeguard := "The workspace refuses a repeated request ID whose options changed."
      cfg := { checkOptions := false }
      alphabet := flow 1 0 ++ [.commit true, .snapshot 1 1]
      depth := 6 },
    { name := "no-epoch-check"
      safeguard := "A request must address the authority's current epoch."
      cfg := { checkEpoch := false }
      alphabet := [.checkpoint] ++ flow 1 0 ++ [.commit true, .rollback 0, .resend 0]
      depth := 8 },
    { name := "no-cursor-check"
      safeguard := "The authority checks the expected cursor version before committing."
      cfg := { checkCursor := false }
      alphabet := flow 1 0 ++ [.commit true, .forget 0 1, .resend 0]
      depth := 7 },
    { name := "fresh-cut-on-retry"
      safeguard := "A repeated request ID resumes its recorded cut; it never takes a new one."
      cfg := { resumeCut := false }
      alphabet := [.write 1, .snapshot 1 0]
      depth := 4 },
    { name := "concurrent-finalizations"
      safeguard := "A workspace has at most one unfinished finalization."
      cfg := { singleFinalization := false }
      alphabet := [.write 1, .snapshot 1 0, .snapshot 2 0, .upload, .issueSeal, .commit true]
      depth := 6 },
    { name := "cut-without-sync"
      safeguard := "Taking a cut makes everything through the barrier durable before it is acknowledged."
      cfg := { syncAtCut := false }
      alphabet :=
        [.write 1, .write 2, .snapshot 1 0, .snapshot 2 0, .crash, .upload, .issueSeal, .commit true]
      depth := 9 },
    { name := "rollback-keeps-epoch"
      safeguard := "A rollback of acknowledged history changes the authority epoch."
      cfg := { rollbackEpoch := .keep }
      alphabet := [.checkpoint] ++ flow 1 0 ++ [.commit true, .rollback 0, .resend 0]
      depth := 8 },
    { name := "rollback-epoch-plus-one"
      safeguard :=
        "The epoch after a rollback is one never used before, taken from a source that " ++
          "survives the restore, not from the restored data."
      cfg := { rollbackEpoch := .backupPlusOne }
      alphabet := [.checkpoint, .rollback 0, .resync] ++ flow 1 0 ++ [.commit true]
      depth := 9 },
    { name := "no-authorization-check"
      safeguard := "Current authorization is checked before a recorded outcome is replayed."
      cfg := { checkAuthorization := false }
      alphabet := flow 1 0 ++ [.commit false, .commit true, .revoke]
      depth := 7 } ]

/-- Labels of the bounded check of the reference protocol. -/
def referenceAlphabet : List Label :=
  [ .write 1, .write 0, .sync, .snapshot 1 0, .snapshot 2 0, .snapshot 1 1, .upload, .issueSeal,
    .expireSeal, .commit true, .commit false, .resend 0, .resend 1, .reuse 0 1, .query 0 1,
    .crash, .loseHost, .resync, .revoke, .grant, .expire 0 1, .forget 0 1, .checkpoint,
    .rollback 0 ]

/-- Whether an answer means the label did not apply. -/
def isDisabled : Outcome → Bool
  | .disabled => true
  | _ => false

/-- Search one configuration for a shortest trace violating one property. -/
def find (cfg : Config) (alphabet : List Label) (depth : Nat) (p : Property) : Found Label :=
  search minit (mstep cfg) alphabet isDisabled p.bad depth

/-- Search the reference protocol for a violation of any property. -/
def checkReference (depth : Nat) : Found Label :=
  search minit (mstep .reference) referenceAlphabet isDisabled
    (fun pre l post out => properties.any fun p => p.bad pre l post out) depth

/-! ## JSON -/

/-- Shorthand for a JSON object. -/
def o (fields : List (String × Json)) : Json := .obj fields

/-- A cut's fields. -/
def cutFields (c : Cut) : List (String × Json) :=
  [ ("request", .num c.request), ("options", .num c.options), ("epoch", .num c.epoch),
    ("cut_seq", .num c.cutSeq), ("revision", .num c.revision), ("tree", .num c.tree),
    ("origin", .num c.origin), ("previous", .num c.previous),
    ("previous_version", .num c.previousVersion) ]

/-- A receipt. -/
def receiptJson (r : Receipt) : Json :=
  o (cutFields r.cut ++ [("cursor", .num r.cursor), ("stamp", .num r.stamp)])

/-- A stage name. -/
def stageName : Stage → String
  | .captured => "captured"
  | .uploaded => "uploaded"
  | .sealed => "sealed"

/-- A label, with the request ID it refers to resolved in state `s`. -/
def labelJson (s : State) : Label → Json
  | .write t => o [("op", .str "write"), ("tree", .num t)]
  | .sync => o [("op", .str "sync")]
  | .snapshot q opts => o [("op", .str "snapshot"), ("request", .num q), ("options", .num opts)]
  | .upload => o [("op", .str "upload")]
  | .issueSeal => o [("op", .str "issue_seal")]
  | .expireSeal => o [("op", .str "expire_seal")]
  | .commit deliver => o [("op", .str "commit"), ("deliver", .bool deliver)]
  | .resend i =>
    o ([("op", .str "resend"), ("sent", .num i)] ++
      match s.sent[i]? with
      | some c => [("request", .num c.request)]
      | none => [])
  | .reuse i opts =>
    o ([("op", .str "reuse"), ("sent", .num i), ("options", .num opts)] ++
      match s.sent[i]? with
      | some c => [("request", .num c.request)]
      | none => [])
  | .query e q => o [("op", .str "query"), ("epoch", .num e), ("request", .num q)]
  | .crash => o [("op", .str "crash")]
  | .loseHost => o [("op", .str "lose_host")]
  | .resync => o [("op", .str "resync")]
  | .revoke => o [("op", .str "revoke")]
  | .grant => o [("op", .str "grant")]
  | .expire e q => o [("op", .str "expire"), ("epoch", .num e), ("request", .num q)]
  | .forget e q => o [("op", .str "forget"), ("epoch", .num e), ("request", .num q)]
  | .checkpoint => o [("op", .str "checkpoint")]
  | .rollback i => o [("op", .str "rollback"), ("checkpoint", .num i)]

/-- An answer. -/
def outcomeJson : Outcome → Json
  | .disabled => o [("outcome", .str "disabled")]
  | .done => o [("outcome", .str "done")]
  | .ticket n => o [("outcome", .str "ticket"), ("cut_seq", .num n)]
  | .ok r => o [("outcome", .str "ok"), ("receipt", receiptJson r)]
  | .busy => o [("outcome", .str "busy")]
  | .keyReuse => o [("outcome", .str "key_reuse")]
  | .abandoned => o [("outcome", .str "abandoned")]
  | .denied => o [("outcome", .str "denied")]
  | .expired => o [("outcome", .str "expired")]
  | .staleEpoch => o [("outcome", .str "stale_epoch")]
  | .conflict n => o [("outcome", .str "conflict"), ("observed_cursor", .num n)]
  | .unfinished => o [("outcome", .str "unfinished")]

/-- The state an implementation can observe. -/
def stateJson (s : State) : Json :=
  o [ ("workspace",
        o [ ("alive", .bool s.alive), ("tree", .num s.tree), ("revision", .num s.revision),
            ("durable_revision", .num s.durableRevision), ("epoch", .num s.localEpoch),
            ("previous", .num s.previous), ("previous_version", .num s.previousVersion),
            ("unfinished",
              match s.pending with
              | some (c, st) =>
                o [("request", .num c.request), ("cut_seq", .num c.cutSeq), ("stage", .str (stageName st))]
              | none => .null) ]),
      ("authority",
        o [ ("epoch", .num s.hosted.epoch), ("cursor", .num s.hosted.cursor),
            ("root", .num s.hosted.root), ("receipts", .num s.hosted.receipts.length),
            ("authorized", .bool s.hosted.authorized) ]) ]

/-- The steps of a trace under the reference protocol, each with its answer and
the state after it. With `mutant`, a step also shows the mutant's answer where
it differs, and the last step shows the mutant's state. -/
def stepsJson (ls : List Label) (mutant : Option Config) : List Json :=
  let rec go (ref : State) (other : Option State) : List Label → List Json
    | [] => []
    | l :: rest =>
      let (ref', out) := step .reference ref l
      let (other', differs, last) :=
        match mutant, other with
        | some cfg, some m =>
          let (m', mout) := step cfg m l
          (some m', if mout == out then [] else [("mutant", outcomeJson mout)],
            if rest.isEmpty then [("mutant_after", stateJson m')] else [])
        | _, _ => (none, [], [])
      o ([("do", labelJson ref l), ("expect", outcomeJson out)] ++ differs ++
          [("after", stateJson ref')] ++ last) ::
        go ref' other' rest
  go init (mutant.map fun _ => init) ls

/-- A hand-written scenario: a trace whose reference answers are the vector. -/
structure Scenario where
  /-- Short name. -/
  name : String
  /-- What the scenario shows. -/
  title : String
  /-- The transitions. -/
  labels : List Label

/-- Send the unfinished cut after uploading and sealing it. -/
def finish (deliver : Bool) : List Label := [.upload, .issueSeal, .commit deliver]

/-- Scenarios taken from the design's own examples and acceptance steps. -/
def scenarios : List Scenario :=
  [ { name := "revert-table"
      title :=
        "The design's table: set the file to B and snapshot, restore A and snapshot. The second " ++
          "receipt has the origin tree, origin basis unchanged, previous basis the first tree."
      labels := [.write 1, .snapshot 1 0] ++ finish true ++ [.write 0, .snapshot 2 0] ++ finish true },
    { name := "lost-ack-then-later-snapshot"
      title :=
        "The acknowledgement of request 1 is lost. Its retry, and a late duplicate after request 2 " ++
          "committed, both return the original receipt; the cursor advances once per request."
      labels :=
        [.write 1, .snapshot 1 0] ++ finish false ++ [.commit true, .write 2, .snapshot 2 0] ++
          finish true ++ [.resend 0, .snapshot 1 0] },
    { name := "noop-snapshots"
      title :=
        "Three snapshots with no edit between them. The cursor version advances each time. The " ++
          "second and third receipts have the same tree, bases and workspace revision; only the " ++
          "cut sequence number and the cursor version tell the cuts apart."
      labels := noopSnapshots },
    { name := "restart-at-each-stage"
      title :=
        "The daemon restarts after each durable transition of one cut. The same cut is resumed " ++
          "every time, and it gets one receipt."
      labels :=
        [ .write 1, .snapshot 1 0, .crash, .snapshot 1 0, .upload, .crash, .issueSeal, .crash,
          .commit false, .crash, .snapshot 1 0, .commit true, .snapshot 1 0 ] },
    { name := "changed-options-fail"
      title :=
        "A request ID repeated with different options fails at the workspace before and after " ++
          "the commit, and at the authority once it has recorded the request."
      labels := [.snapshot 1 0, .snapshot 1 1] ++ finish true ++ [.snapshot 1 1, .reuse 0 1, .snapshot 1 0] },
    { name := "one-unfinished-finalization"
      title :=
        "A second request is refused as busy while the first is unfinished, and takes its own " ++
          "cut once the first is reconciled."
      labels := [.snapshot 1 0, .write 1, .snapshot 2 0] ++ finish true ++ [.snapshot 2 0] ++ finish true },
    { name := "writes-after-the-cut"
      title :=
        "Edits completed after the cut belong to the successor: the receipt has the tree at the " ++
          "cut, and the next snapshot's previous basis is that tree."
      labels :=
        [.write 1, .snapshot 1 0, .write 2] ++ finish true ++ [.snapshot 2 0] ++ finish true },
    { name := "replay-needs-authorization"
      title :=
        "A lost acknowledgement is retried after the principal's authorization was revoked: " ++
          "denied. After it is granted again the retry returns the original receipt."
      labels :=
        [.snapshot 1 0] ++ finish false ++ [.revoke, .commit true, .query 0 1, .grant, .commit true] },
    { name := "expired-then-forgotten"
      title :=
        "The replay record expires, then is dropped. A late retry answers expired, then a " ++
          "conflict. It never commits again and the cursor does not move."
      labels :=
        [.snapshot 1 0] ++ finish false ++
          [.expire 0 1, .commit true, .query 0 1, .forget 0 1, .commit true, .resend 0, .query 0 1] },
    { name := "rollback-invalidates-stale-requests"
      title :=
        "The authority is restored to a recovery point under a new epoch. A retry addressed to " ++
          "the old epoch is refused, the workspace resyncs, and its next snapshot commits in the " ++
          "new epoch on the restored predecessor."
      labels :=
        [.checkpoint, .write 1, .snapshot 1 0] ++ finish true ++
          [.rollback 0, .resend 0, .query 0 1, .write 2, .snapshot 2 0] ++ finish true ++
          [.resync, .snapshot 2 0, .snapshot 3 0] ++ finish true },
    { name := "host-loss-after-commit"
      title :=
        "The writer host is lost after the authority committed but before the answer arrived. " ++
          "The outcome is still recoverable by request ID; no new cut is ever taken for it."
      labels := [.write 1, .snapshot 1 0] ++ finish false ++ [.loseHost, .query 0 1, .resend 0, .snapshot 1 0] },
    { name := "host-loss-before-commit"
      title :=
        "The writer host is lost before the authority committed. The request is reported " ++
          "unfinished, and the cursor is where it was."
      labels := [.write 1, .snapshot 1 0, .upload, .issueSeal, .loseHost, .query 0 1, .commit true] },
    { name := "seal-expires"
      title := "The seal's claim expires before the commit and is reacquired under the same cut."
      labels := [.snapshot 1 0, .upload, .issueSeal, .expireSeal, .commit true, .issueSeal, .commit true] },
    { name := "power-cycle-keeps-the-cut"
      title :=
        "Unsynced edits made after a cut are lost by a power cycle. Everything the cut captured " ++
          "survives, and the receipt has the tree at the cut."
      labels := [.write 1, .snapshot 1 0, .write 2, .crash] ++ finish true ++ [.write 3, .sync, .crash] } ]

/-- A list of labels as JSON, resolved against the initial state. -/
def alphabetJson (ls : List Label) : Json := .arr (ls.map (labelJson init))

/-- All vectors of the snapshot model. `depth` bounds the reference check. -/
def document (depth : Nat) : Json :=
  let reference := checkReference depth
  let scenarioVectors := scenarios.map fun sc =>
    o [ ("name", .str sc.name), ("title", .str sc.title),
        ("steps", .arr (stepsJson sc.labels none)) ]
  let counterexamples := mutants.foldr (init := []) fun m acc =>
    -- one vector per distinct trace, listing every property that trace is a shortest witness for
    let found := properties.filterMap fun p =>
      (find m.cfg m.alphabet m.depth p).trace.map fun t => (p.name, t)
    let traces := found.foldl (init := ([] : List (List Label))) fun ts (_, t) =>
      if ts.contains t then ts else ts ++ [t]
    let vectors := traces.map fun t =>
      o [ ("mutant", .str m.name), ("safeguard", .str m.safeguard),
          ("violates", .arr ((found.filter fun (_, t') => t' == t).map fun (n, _) => .str n)),
          ("search", o [("alphabet", alphabetJson m.alphabet), ("depth", .num m.depth)]),
          ("steps", .arr (stepsJson t (some m.cfg))) ]
    (if vectors.isEmpty then
      [o [ ("mutant", .str m.name), ("safeguard", .str m.safeguard), ("violates", .arr []),
           ("search", o [("alphabet", alphabetJson m.alphabet), ("depth", .num m.depth)]),
           ("steps", .arr []) ]]
    else vectors) ++ acc
  o [ ("schema", .str "cas-formal-vectors/v1"),
      ("model", .str "CasSnapshot"),
      ("source", .str "prototypes/cas-provider-laws/SnapshotLaws.lean"),
      ("properties",
        .arr (properties.map fun p =>
          o [("name", .str p.name), ("theorem", .str p.theorem_), ("statement", .str p.statement)])),
      ("reference_check",
        o [ ("alphabet", alphabetJson referenceAlphabet), ("depth", .num reference.depth),
            ("states", .num reference.states), ("exhausted", .bool reference.exhausted),
            ("violation",
              match reference.trace with
              | some t => .arr (stepsJson t none)
              | none => .null) ]),
      ("scenarios", .arr scenarioVectors),
      ("counterexamples", .arr counterexamples) ]

end CasSnapshot.Vectors
