/- Observation model: names are represented by their byte-order keys, not inodes.
   Each page is observed at one namespace version. An issued checkpoint names a
   page lower bound and the number of entries already consumed in that page. -/
namespace DirectoryCookies

def resume (names : List Nat) (version issued : Nat) (anchor : Option Nat)
    (consumed : Nat) (recent : Option Nat) : Option (List Nat) :=
  let after := fun (k : Nat) => names.filter (fun n => k < n)
  match recent with
  | some k => some (after k)
  | none => if issued = version then some ((anchor.elim names after).drop consumed) else none

-- Replay midway through a block after its hot names have been evicted.
#guard resume [1,2,3,4,5] 7 7 (some 2) 2 none == some [5]
#guard resume [1,2,3,4,5] 7 7 none 5 none == some []
-- Deleted cursor, inserted keys on either side, possibly recycled inode.
#guard resume [1,2,4,6] 8 7 none 3 (some 3) == some [4,6]
#guard resume [1,2,4,6] 8 7 none 3 none == none
-- A listing that lost names 2 and 4 under the old version would make a
-- checkpoint skip 3, so a change of listing must advance the version, and the
-- checkpoint then fails. A snapshot keeps the listing of a removed directory
-- it cannot fold (`RemovedDirectories`), so it changes neither.
#guard resume [1,2,3,4,5,6] 7 7 none 2 none == some [3,4,5,6]
#guard resume [1,3,5,6] 7 7 none 2 none == some [5,6]
#guard resume [1,3,5,6] 8 7 none 2 none == none

end DirectoryCookies
