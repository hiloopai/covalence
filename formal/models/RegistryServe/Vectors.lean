import Lean
import RegistryServe

open Lean RegistryServe

def blob : Fact := ⟨1, 1, 5, [104, 101, 108, 108, 111], true⟩
def config : Fact := ⟨2, 2, 2, [123, 125], true⟩
def oldDoc : Fact := ⟨3, 3, 3, [111, 108, 100], true⟩
def newDoc : Fact := ⟨4, 4, 3, [110, 101, 119], true⟩
def grantText : Grant → String
  | .allowed => "allowed"
  | .denied => "denied"
  | .unauthenticated => "anonymous"

def readVector (name : String) (grant : Grant) (repo : Repo) (present : Bool)
    (valid : Bool) (head : Bool := false) (range : Option (Nat × Nat) := none) : Json :=
  let state : State := {
    facts := [{blob with nativeValid := valid}],
    members := if present then [⟨1, 1, false⟩] else [⟨3, 1, false⟩] }
  let reply := readObject state grant ⟨repo, 1, false⟩ head range
  Json.mkObj [("name", toJson name), ("kind", toJson "read"), ("grant", toJson (grantText grant)),
    ("repo", toJson repo), ("present", toJson present), ("valid", toJson valid), ("head", toJson head),
    ("range", toJson (range.map fun (a,b) => [a,b])), ("status", toJson reply.status),
    ("bytes", toJson reply.bytes), ("digestHeader", toJson reply.digest.isSome)]

def mountVector (name : String) (push pull : Grant) (source : Option Repo)
    (member shared : Bool) : Json :=
  let state : State := {
    facts := if shared then [blob] else [],
    members := if member then [⟨1, 1, false⟩] else if shared then [⟨3, 1, false⟩] else [] }
  let (status, next) := mount state push pull 2 source 1
  Json.mkObj [("name", toJson name), ("kind", toJson "mount"), ("push", toJson (grantText push)),
    ("pull", toJson (grantText pull)), ("source", toJson source), ("member", toJson member),
    ("shared", toJson shared), ("status", toJson status),
    ("destMember", toJson (decide ((⟨2, 1, false⟩ : Member) ∈ next.members))),
    ("sessions", toJson next.sessions.length)]

def uploadVector (name : String) (grant : Grant) (valid : Bool) : Json :=
  let start : State := {}
  let incoming := if valid then blob else { blob with observedDigest := 2 }
  let (status, next) := upload start grant 1 incoming
  Json.mkObj [("name", toJson name), ("kind", toJson "upload"), ("grant", toJson (grantText grant)),
    ("valid", toJson valid), ("status", toJson status),
    ("published", toJson (decide ((⟨1, 1, false⟩ : Member) ∈ next.members))),
    ("factsUnchanged", toJson (decide (start.facts = next.facts)))]

def tagVector (name : String) (race : Nat) (child : Bool) : Json :=
  let configMember : Member := ⟨1, 2, false⟩
  let start : State := {
    facts := [config], members := if child then [configMember] else [⟨2, 2, false⟩] }
  let expected := tagVersion start 1 0
  let afterWinner := if race > 0 then (publish start .allowed 1 0 expected oldDoc [configMember]).2 else start
  let before := if race = 2 then (eraseTag afterWinner .allowed 1 0).2 else afterWinner
  let (status, next) := publish before .allowed 1 0 expected newDoc [configMember]
  let tag := (next.tags.find? (fun value => decide (value.repo = 1 ∧ value.tag = 0))).bind (·.digest)
  Json.mkObj [("name", toJson name), ("kind", toJson "tag"), ("race", toJson race), ("child", toJson child),
    ("status", toJson status), ("tagDigest", toJson tag),
    ("published", toJson (decide ((⟨1, 4, true⟩ : Member) ∈ next.members))),
    ("factsUnchanged", toJson (decide (before.facts = next.facts)))]

def deleteVector (name : String) (grant : Grant) (manifest : Bool) : Json :=
  let state : State := {
    facts := [blob],
    members := [⟨1, 1, manifest⟩, ⟨2, 1, manifest⟩] }
  let (status, next) := erase state grant ⟨1, 1, manifest⟩
  let contains := fun repo => decide ((⟨repo, 1, manifest⟩ : Member) ∈ next.members)
  Json.mkObj [("name", toJson name), ("kind", toJson "delete"), ("grant", toJson (grantText grant)),
    ("manifest", toJson manifest), ("status", toJson status), ("members", toJson ([1,2].filter contains)),
    ("factsUnchanged", toJson (decide (state.facts = next.facts)))]

def discoveryState : State :=
  {
    members := [⟨1, 3, true⟩, ⟨2, 1, false⟩, ⟨3, 4, true⟩],
    manifests := [⟨1, 3, some 1, some 5⟩, ⟨3, 4, some 1, some 5⟩] }

def discoverVector (name : String) (repo : Repo) (grant : Grant)
    (subject artifact : Option Nat) : Json :=
  let (status, found) := referrers discoveryState grant repo subject artifact
  Json.mkObj [("name", toJson name), ("kind", toJson "referrers"), ("repo", toJson repo),
    ("grant", toJson (grantText grant)), ("subject", toJson subject), ("artifact", toJson artifact),
    ("status", toJson status), ("found", toJson found)]

def tagsVector (name : String) (repo : Repo) (grant : Grant) : Json :=
  let (status, found) := tags discoveryState grant repo
  Json.mkObj [("name", toJson name), ("kind", toJson "tags"), ("repo", toJson repo),
    ("grant", toJson (grantText grant)), ("status", toJson status), ("found", toJson found)]

def main : IO Unit := IO.println <| (toJson [
  uploadVector "publish verified blob" .allowed true,
  uploadVector "unverified digest cannot publish" .allowed false,
  uploadVector "denied upload" .denied true,
  readVector "unauthenticated existing" .unauthenticated 1 true true,
  readVector "unauthenticated absent" .unauthenticated 2 true true,
  readVector "denied existing" .denied 1 true true,
  readVector "denied absent" .denied 2 true true,
  readVector "shared CAS is not repository membership" .allowed 2 true true,
  readVector "verified full body" .allowed 1 true true,
  readVector "verified slice" .allowed 1 true true false (some (1,3)),
  readVector "verified whole-object range" .allowed 1 true true false (some (0,4)),
  readVector "unsatisfiable range" .allowed 1 true true false (some (8,9)),
  readVector "HEAD ignores unsatisfiable range" .allowed 1 true true true (some (8,9)),
  readVector "native verification failure" .allowed 1 true false false (some (0,1)),
  mountVector "missing destination permission" .unauthenticated .allowed (some 1) true true,
  mountVector "denied destination permission" .denied .allowed (some 1) true true,
  mountVector "successful scoped cross-mount" .allowed .allowed (some 1) true true,
  mountVector "hidden existing source" .allowed .denied (some 1) true true,
  mountVector "hidden missing source" .allowed .denied (some 1) false false,
  mountVector "unscoped CAS presence" .allowed .allowed (some 1) false true,
  mountVector "missing source parameter" .allowed .allowed none true true,
  tagVector "publish all required members" 0 true,
  tagVector "required member exists only elsewhere" 0 false,
  tagVector "losing tag writer rolls back" 1 true,
  tagVector "created and deleted tag still fences stale writer" 2 true,
  deleteVector "remove only first blob membership" .allowed false,
  deleteVector "remove only first manifest membership" .allowed true,
  deleteVector "denied delete" .denied false,
  discoverVector "subject need not be a member" 1 .allowed (some 1) none,
  discoverVector "referrer held only in another repository" 2 .allowed (some 1) none,
  discoverVector "filter matching artifact" 1 .allowed (some 1) (some 5),
  discoverVector "filter away artifact" 1 .allowed (some 1) (some 6),
  discoverVector "authorized malformed digest" 1 .allowed none none,
  discoverVector "denied malformed digest" 1 .denied none none,
  tagsVector "existing untagged repository" 2 .allowed,
  tagsVector "absent repository" 4 .allowed
]).pretty
