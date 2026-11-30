import DualCursor
import ModelCheck

/-! Deterministic boundary traces, generated from the same `step` used by the proofs. -/

namespace CasDualCursor.Vectors

open ModelCheck (Json)

private def modeName : Mode → String
  | .local => "local"
  | .hosted => "hosted"

private def cursorJson (cursor : Cursor) : Json :=
  .obj [("generation", .num cursor.generation), ("tree", .num cursor.tree)]

private def cutFields (cut : Cut) : List (String × Json) :=
  [("request", .num cut.request), ("cut", .num cut.rank), ("revision", .num cut.revision),
    ("previous", cursorJson cut.previous), ("tree", .num cut.tree)]

private def receiptJson (receipt : Receipt) : Json :=
  .obj (cutFields receipt.cut ++ [("generation", .num receipt.cut.next.generation),
    ("stamp", .num receipt.stamp)])

private def stateJson (state : State) : Json :=
  .obj [("local", cursorJson state.localCursor), ("hosted", cursorJson state.hostedCursor),
    ("live", .num state.live),
    ("pending", match state.phase.pending with
      | none => .null
      | some cut => .obj (cutFields cut ++ [("successor", .num (cut.rank + 1))]))]

private def requestOp (name : String) (request : Nat) : List (String × Json) :=
  [("op", .str name), ("request", .num request)]

private def opFields : Op → List (String × Json)
  | .write value => [("op", .str "write"), ("value", .num value)]
  | .freeze request mode => requestOp "freeze" request ++ [("durability", .str (modeName mode))]
  | .finalize request => requestOp "finalize" request
  | .retry request => requestOp "retry" request
  | .ack request => requestOp "ack" request
  | .crash => [("op", .str "crash")]

private def outcomeName : Outcome → String
  | .written => "written"
  | .frozen => "frozen"
  | .localCommitted _ => "local_committed"
  | .hostedCommitted _ => "hosted_committed"
  | .replayed _ => "replayed"
  | .acknowledged _ => "acknowledged"
  | .reopened => "reopened"
  | .busy => "busy"
  | .modeDenied => "mode_denied"
  | .cursorConflict => "cursor_conflict"
  | .missing => "missing"
  | .requestMismatch => "request_mismatch"

private def receiptFields : Outcome → List (String × Json)
  | .localCommitted receipt | .hostedCommitted receipt | .replayed receipt | .acknowledged receipt =>
    [("receipt", receiptJson receipt)]
  | _ => []

private def renderSteps (config : Config) (state : State) : List Op → List Json
  | [] => []
  | op :: rest =>
    let (next, outcome) := step config state op
    .obj (opFields op ++ [("outcome", .str (outcomeName outcome)), ("state", stateJson next)] ++
      receiptFields outcome) :: renderSteps config next rest

private def scenario (name : String) (config : Config) (ops : List Op) : Json :=
  .obj [("name", .str name), ("mode", .str (modeName config.mode)),
    ("allow_mixed", .bool config.allowMixed), ("steps", .arr (renderSteps config init ops))]

/-- A stable JSON projection for the journal and hosted service replayers. -/
def document (_depth : Nat) : Json :=
  .obj [("schema", .num 1), ("cases", .arr [
    scenario "lost-hosted-ack-and-successor-write" hostedOnly
      [.freeze 90 .local, .write 11, .freeze 1 .hosted, .write 22, .freeze 1 .hosted,
        .freeze 2 .hosted, .crash, .finalize 1, .crash, .retry 1, .ack 1, .ack 1,
        .freeze 2 .hosted, .finalize 2, .ack 2, .retry 1],
    scenario "two-hosted-cuts-at-one-revision" hostedOnly
      [.write 11, .freeze 1 .hosted, .finalize 1, .ack 1, .freeze 2 .hosted, .finalize 2,
        .ack 2, .retry 1],
    scenario "local-reopen-and-replay" ⟨.local, false⟩
      [.write 11, .freeze 1 .local, .crash, .freeze 1 .local, .write 22, .freeze 2 .local],
    scenario "mixed-local-noop-blocks-hosted" ⟨.hosted, true⟩
      [.freeze 1 .local, .freeze 2 .hosted, .finalize 2, .crash, .retry 2]
    ])]

end CasDualCursor.Vectors
