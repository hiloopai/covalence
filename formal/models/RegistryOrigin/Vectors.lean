import Lean
import RegistryOrigin

open Lean RegistryOrigin

def registry : Origin := ⟨.https, "registry.example", 443⟩
def cdn : Origin := ⟨.https, "cdn.example", 443⟩
def payload : Origin := ⟨.https, "payload.example", 443⟩
def fixture : Origin := ⟨.http, "127.0.0.1", 8081⟩
def fixtureRegistry : Origin := ⟨.http, "127.0.0.1", 8080⟩

def originText (origin : Origin) : String :=
  let scheme := if origin.scheme = .https then "https" else "http"
  s!"{scheme}://{origin.host}:{origin.port}"

def addressText : Address → String
  | .publicIp => "1.1.1.1"
  | .privateIp => "10.1.2.3"
  | .loopback => "127.0.0.1"
  | .linkLocal => "169.254.169.254"
  | .special => "100.64.0.1"

def routeJson : Option Route → Json
  | none => Json.null
  | some route => Json.mkObj [
      ("outbound", toJson route.outbound), ("credential", toJson route.sendsCredential)]

def routeVector (name : String) (kind : String) (previous : Origin) (peer : Peer)
    (policy : Policy) (alreadyOutbound : Bool := false) : Json :=
  let result := if kind = "redirect" then redirect policy previous peer alreadyOutbound
    else descriptor policy peer
  Json.mkObj [("name", toJson name), ("kind", toJson kind),
    ("registry", toJson (originText previous)), ("destination", toJson (originText peer.origin)),
    ("redirects", toJson (policy.redirects.map originText)),
    ("descriptors", toJson (policy.descriptors.map originText)),
    ("insecure", toJson policy.insecure), ("alreadyOutbound", toJson alreadyOutbound),
    ("ip", toJson (addressText peer.address)), ("result", routeJson result)]

def pinned : Realm := ⟨⟨.https, "auth.example", 443⟩, "/token", "registry-service"⟩

def realmText (realm : Realm) : String := originText realm.origin ++ realm.path

def realmVector (name : String) (challenge : Realm) : Json :=
  Json.mkObj [("name", toJson name), ("kind", toJson "realm"),
    ("pinned", toJson (realmText pinned)), ("service", toJson pinned.service),
    ("challenge", toJson (realmText challenge)), ("challengedService", toJson challenge.service),
    ("allowed", toJson (tokenExchange pinned challenge).isSome)]

def baseScope : Scope := ⟨registry, "team/demo", "pull"⟩

def cacheVector (name : String) (scope : Scope) (realm : Realm) (now : Nat) : Json :=
  Json.mkObj [("name", toJson name), ("kind", toJson "cache"),
    ("registry", toJson (originText scope.registry)), ("repository", toJson scope.repository),
    ("action", toJson scope.action), ("realm", toJson (realmText realm)), ("service", toJson realm.service),
    ("now", toJson now), ("allowed", toJson (reuse ⟨baseScope, pinned, 10⟩ scope realm now))]

def uploadVector (name : String) (origin : Origin) (path : Bool) : Json :=
  Json.mkObj [("name", toJson name), ("kind", toJson "upload"),
    ("destination", toJson (originText origin)), ("repositoryPath", toJson path),
    ("allowed", toJson (uploadLocation registry origin path))]

def main : IO Unit := IO.println <| (toJson [
  routeVector "same registry redirect" "redirect" registry ⟨registry, .publicIp, false⟩ {},
  routeVector "unapproved redirect" "redirect" registry ⟨cdn, .publicIp, false⟩ {},
  routeVector "approved redirect" "redirect" registry ⟨cdn, .publicIp, false⟩ { redirects := [cdn] },
  routeVector "approved redirect with private DNS" "redirect" registry ⟨cdn, .privateIp, false⟩ { redirects := [cdn] },
  routeVector "approved redirect with loopback DNS" "redirect" registry ⟨cdn, .loopback, false⟩ { redirects := [cdn] },
  routeVector "approved redirect with link-local DNS" "redirect" registry ⟨cdn, .linkLocal, false⟩ { redirects := [cdn] },
  routeVector "approved redirect with shared address DNS" "redirect" registry ⟨cdn, .special, false⟩ { redirects := [cdn] },
  routeVector "subsequent CDN hop still filters addresses" "redirect" cdn ⟨cdn, .privateIp, false⟩ {} true,
  routeVector "TLS downgrade is refused" "redirect" registry ⟨fixture, .loopback, true⟩
    { redirects := [fixture], insecure := true },
  routeVector "explicit HTTP loopback fixture" "redirect" fixtureRegistry ⟨fixture, .loopback, true⟩
    { redirects := [fixture], insecure := true },
  routeVector "explicit HTTP loopback descriptor fixture" "descriptor" fixtureRegistry ⟨fixture, .loopback, true⟩
    { descriptors := [fixture], insecure := true },
  routeVector "descriptor default deny even with redirect approval" "descriptor" registry ⟨payload, .publicIp, false⟩
    { redirects := [payload] },
  routeVector "descriptor authority does not approve redirects" "redirect" registry ⟨payload, .publicIp, false⟩
    { descriptors := [payload] },
  routeVector "explicit anonymous descriptor" "descriptor" registry ⟨payload, .publicIp, false⟩
    { descriptors := [payload] },
  routeVector "descriptor with private DNS" "descriptor" registry ⟨payload, .privateIp, false⟩
    { descriptors := [payload] },
  realmVector "exact realm and audience" pinned,
  realmVector "wrong realm origin" { pinned with origin := cdn },
  realmVector "wrong realm path" { pinned with path := "/proxy" },
  realmVector "wrong service" { pinned with service := "another-service" },
  cacheVector "same live token binding" baseScope pinned 9,
  cacheVector "expired token" baseScope pinned 10,
  cacheVector "other repository" { baseScope with repository := "team/other" } pinned 9,
  cacheVector "other action" { baseScope with action := "pull,push" } pinned 9,
  cacheVector "other origin" { baseScope with registry := cdn } pinned 9,
  cacheVector "other realm" baseScope { pinned with path := "/proxy" } 9,
  cacheVector "other audience" baseScope { pinned with service := "another-service" } 9,
  uploadVector "same repository upload session" registry true,
  uploadVector "wrong upload repository" registry false,
  uploadVector "wrong upload origin" cdn true
]).pretty
