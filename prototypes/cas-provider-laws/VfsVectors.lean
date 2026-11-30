import ModelCheck
import MountedFork
import VfsReplay

namespace VfsVectors
open ModelCheck VfsReplay CasDualCursor

private def cut (q : Nat) : List Event :=
  [.op (.freeze q .hosted), .op (.finalize q), .op (.ack q)]

/-- V3 order: B, reverted A, write before cut, write after cut, successor,
then a no-op after replay. Drop reply 3, hold 4 and 5, return 5/4/3. -/
def series : List Event :=
  [.op (.write 1)] ++ cut 1 ++ [.deliver 0, .op (.write 0)] ++ cut 2 ++
  [.deliver 0, .op (.write 2)] ++ cut 3 ++ [.drop 0] ++ cut 4 ++
  [.op (.write 0)] ++ cut 5 ++ [.deliver 1, .deliver 0, .op (.retry 3), .deliver 0] ++ cut 6

private def forkVector : Json := Id.run do
  let parent : MountedFork.WorkspaceId := 0xd3e400001234567889abcdef00000001
  let a : MountedFork.WorkspaceId := 0xa0000000000000000000000000000001
  let b : MountedFork.WorkspaceId := 0xb0000000000000000000000000000001
  let inp : MountedFork.Input := ⟨.tree 0,1⟩
  let first := MountedFork.run parent .vacant [.request inp a, .ensureChild, .crash,
    .request inp b, .ensureChild, .saveOutcome]
  let response := fun i => (MountedFork.step parent first (.request i b)).2
  return .obj [("parentHex", .str (String.ofList (Nat.toDigits 16 parent.toNat))),
    ("recoveredFirstChild", .bool (decide (response inp = .child a))),
    ("changedBasisRefused", .bool (decide (response ⟨.current,1⟩ = .mismatch))),
    ("changedDestinationRefused", .bool (decide (response ⟨.tree 0,2⟩ = .mismatch)))]

/-- The executable bit changes independently of the content in the B view. -/
private def view (root : Nat) : FsDelta.PathView Bool (Nat × Bool) := fun path =>
  if path then some (7, root == 1) else some (root, false)

private def emptyEdits (fromRoot toRoot : Nat) : Bool :=
  [true,false].all fun p => decide (FsDelta.between (view fromRoot) (view toRoot) p = none)

def document (_ : Nat) : Json :=
  let w := VfsReplay.run series
  let rows := w.journal.hostedResults.reverse.map fun (_,r) =>
    .obj [("request", .num r.cut.request), ("version", .num r.cut.next.generation),
      ("full", .num r.cut.tree), ("previous", .num r.cut.previous.tree),
      ("originEmpty", .bool (emptyEdits 0 r.cut.tree)),
      ("previousEmpty", .bool (emptyEdits r.cut.previous.tree r.cut.tree))]
  .obj [("fork", forkVector), ("cuts", .arr rows),
    ("faultedDeliveries", .arr ((w.received.drop 2).map fun r => .num r.cut.next.generation))]

end VfsVectors
