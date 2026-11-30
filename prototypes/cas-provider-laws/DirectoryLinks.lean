import ModelCheck

/-!
# Directory link counts

The basis supplies immediate entries. Journal bindings can put or hide a name.
A live directory has one link for its binding, one for `.`, and one for each
immediate child's `..` when that child is a directory. The root uses the same
count. An unlinked directory has zero links. The model assumes each possible
name occurs once in the finite domain and models successful namespace edits,
without assigning inode identities or checking permissions.
-/

namespace DirectoryLinks
open ModelCheck

abbrev Name := String × String
abbrev Basis := Name → Option Bool
abbrev Overlay := Name → Option (Option Bool)

/-- The visible kind: true for a directory, false for any other entry. -/
def visible (basis : Basis) (overlay : Overlay) (name : Name) : Option Bool :=
  (overlay name).getD (basis name)

/-- Contribution of one entry to its immediate parent's count. -/
def contribution (kind : Option Bool) : Nat :=
  if kind == some true then 1 else 0

def links (linked : Bool) (names : List Name) (basis : Basis) (overlay : Overlay) : Nat :=
  if linked then 2 + ((names.map (fun name => contribution (visible basis overlay name))).sum)
  else 0

def bind (overlay : Overlay) (name : Name) (kind : Option Bool) : Overlay :=
  fun other => if name == other then some kind else overlay other

theorem detached_zero (names : List Name) (basis : Basis) (overlay : Overlay) :
    links false names basis overlay = 0 := rfl

theorem empty_two (basis : Basis) (overlay : Overlay) :
    links true [] basis overlay = 2 := rfl

theorem edit_visible (basis : Basis) (overlay : Overlay) (name : Name) (kind : Option Bool) :
    visible basis (bind overlay name kind) name = kind := by
  simp [visible, bind]

private theorem observe_others (basis : Basis) (overlay : Overlay) (name : Name)
    (kind : Option Bool) (rest : List Name) (outside : name ∉ rest) :
    rest.map (fun n => contribution (visible basis (bind overlay name kind) n)) =
      rest.map (fun n => contribution (visible basis overlay n)) := by
  apply List.map_congr_left
  intro n member
  have different : name ≠ n := by
    intro same
    exact outside (same ▸ member)
  simp [visible, bind, different]

/-- An edit replaces exactly the child's previous contribution, even when
that contribution came from the basis. Cross-parent rename applies this law
once in each parent; replacement also subtracts the destination's old entry. -/
theorem edit_delta (basis : Basis) (overlay : Overlay) (name : Name)
    (kind : Option Bool) (rest : List Name) (outside : name ∉ rest) :
    links true (name :: rest) basis (bind overlay name kind) +
        contribution (visible basis overlay name) =
      links true (name :: rest) basis overlay + contribution kind := by
  simp only [links, ite_true, List.map_cons, List.sum_cons, edit_visible,
    observe_others basis overlay name kind rest outside]
  omega

private def basis : Basis
  | ("", "left") | ("", "right") | ("left", "base") | ("left/base", "nested")
  | ("left", "move") => some true
  | ("left", "file") => some false
  | _ => none

private def names (parent : String) : List Name :=
  (["left", "right", "base", "nested", "move", "file", "new", "target"]
    : List String).map (parent, ·)

private inductive Edit where
  | stat
  | mkdir (parent name : String)
  | rmdir (parent name : String)
  | rename (parent name targetParent target : String)

private def step (overlay : Overlay) : Edit → Overlay
  | .stat => overlay
  | .mkdir parent name => bind overlay (parent, name) (some true)
  | .rmdir parent name => bind overlay (parent, name) none
  | .rename parent name targetParent target =>
      bind (bind overlay (parent, name) none) (targetParent, target)
        (visible basis overlay (parent, name))

private def command : Edit → List String
  | .stat => ["stat"]
  | .mkdir parent name => ["mkdir", parent, name]
  | .rmdir parent name => ["rmdir", parent, name]
  | .rename parent name targetParent target => ["rename", parent, name, targetParent, target]

private def trace (overlay : Overlay) : List Edit → List Json
  | [] => []
  | edit :: rest =>
      let updated := step overlay edit
      .obj [
        ("command", .arr ((command edit).map Json.str)),
        ("links", .arr (["", "left", "right", "left/base"].map
          (fun dir => .num (links true (names dir) basis updated))))] :: trace updated rest

/-- Observe basis entries, journal insertions, a move, a replacement and removals. -/
def document (_ : Nat) : Json := .arr (trace (fun _ => none) [
  .stat, .mkdir "right" "new", .rename "left" "move" "right" "target",
  .rename "right" "new" "right" "target", .rmdir "right" "target",
  .rmdir "left/base" "nested"])

end DirectoryLinks
