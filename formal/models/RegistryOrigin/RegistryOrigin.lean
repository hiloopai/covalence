import Std

/-!
# Registry destination and credential authority

Origins are canonical scheme, host and port triples. The resolver supplies
the addresses to the connector, so the model uses the selected address
rather than a preliminary DNS lookup. TLS peer authentication and truthful
address classification are premises of the transport.
-/

namespace RegistryOrigin

inductive Scheme where
  | http
  | https
  deriving DecidableEq, Repr

structure Origin where
  scheme : Scheme
  host : String
  port : Nat
  deriving DecidableEq, Repr

inductive Address where
  | publicIp
  | privateIp
  | loopback
  | linkLocal
  | special
  deriving DecidableEq, Repr

structure Peer where
  origin : Origin
  address : Address
  fixtureHost : Bool := false
  deriving DecidableEq, Repr

def socketAllowed (insecure : Bool) (peer : Peer) : Bool :=
  match peer.origin.scheme with
  | .https => decide (peer.address = .publicIp)
  | .http => insecure && peer.fixtureHost && decide (peer.address = .loopback)

structure Policy where
  redirects : List Origin := []
  descriptors : List Origin := []
  insecure : Bool := false

structure Route where
  outbound : Bool
  sendsCredential : Bool
  deriving DecidableEq, Repr

def redirect (policy : Policy) (previous : Origin) (next : Peer) (alreadyOutbound : Bool) :
    Option Route :=
  let cross := decide (previous ≠ next.origin)
  let outbound := alreadyOutbound || cross
  if previous.scheme = .https ∧ next.origin.scheme = .http then none
  else if (cross && !decide (next.origin ∈ policy.redirects)) ||
      (outbound && !socketAllowed policy.insecure next) then none
  else some ⟨outbound, false⟩

def descriptor (policy : Policy) (peer : Peer) : Option Route :=
  if decide (peer.origin ∈ policy.descriptors) && socketAllowed policy.insecure peer
  then some ⟨true, false⟩ else none

def uploadLocation (registry target : Origin) (repositoryPath : Bool) : Bool :=
  decide (registry = target) && repositoryPath

structure Realm where
  origin : Origin
  path : String
  service : String
  deriving DecidableEq, Repr

def tokenExchange (pinned challenge : Realm) : Option Realm :=
  if pinned = challenge then some pinned else none

structure Scope where
  registry : Origin
  repository : String
  action : String
  deriving DecidableEq, Repr

structure Cached where
  scope : Scope
  realm : Realm
  expiry : Nat

def reuse (entry : Cached) (scope : Scope) (realm : Realm) (now : Nat) : Bool :=
  decide (entry.scope = scope ∧ entry.realm = realm ∧ now < entry.expiry)

theorem https_refuses_nonpublic (insecure : Bool) (peer : Peer)
    (tls : peer.origin.scheme = .https) (address : peer.address ≠ .publicIp) :
    socketAllowed insecure peer = false := by
  simp [socketAllowed, tls, address]

theorem descriptor_default_deny (peer : Peer) (policy : Policy)
    (noApproval : policy.descriptors = []) : descriptor policy peer = none := by
  simp [descriptor, noApproval]

theorem descriptor_needs_own_approval (policy : Policy) (peer : Peer) (route : Route)
    (sent : descriptor policy peer = some route) :
    peer.origin ∈ policy.descriptors ∧ socketAllowed policy.insecure peer = true ∧
    route = ⟨true, false⟩ := by
  unfold descriptor at sent
  split at sent
  · rename_i h
    simp at h sent
    exact ⟨h.1, h.2, sent.symm⟩
  · contradiction

theorem descriptor_ignores_redirect_policy (a b : Policy) (peer : Peer)
    (sameDescriptors : a.descriptors = b.descriptors) (sameMode : a.insecure = b.insecure) :
    descriptor a peer = descriptor b peer := by
  simp [descriptor, sameDescriptors, sameMode]

theorem cross_origin_redirect (policy : Policy) (previous : Origin) (next : Peer)
    (outbound : Bool) (route : Route) (cross : previous ≠ next.origin)
    (sent : redirect policy previous next outbound = some route) :
    next.origin ∈ policy.redirects ∧ socketAllowed policy.insecure next = true ∧
    route = ⟨true, false⟩ := by
  by_cases downgrade : previous.scheme = .https ∧ next.origin.scheme = .http
  · simp [redirect, downgrade] at sent
  · by_cases approved : next.origin ∈ policy.redirects
    · cases safe : socketAllowed policy.insecure next <;>
        simp_all [redirect]
    · simp [redirect, downgrade, cross, approved] at sent

theorem redirect_rejects_downgrade (policy : Policy) (previous : Origin) (next : Peer)
    (outbound : Bool) (tls : previous.scheme = .https) (plain : next.origin.scheme = .http) :
    redirect policy previous next outbound = none := by
  simp [redirect, tls, plain]

theorem upload_stays_in_repository (registry target : Origin) (path : Bool)
    (allowed : uploadLocation registry target path = true) : registry = target ∧ path = true := by
  simpa [uploadLocation] using allowed

theorem token_uses_pinned_endpoint_and_audience (pinned challenge used : Realm)
    (accepted : tokenExchange pinned challenge = some used) :
    used = pinned ∧ used.origin = challenge.origin ∧ used.path = challenge.path ∧
    used.service = challenge.service := by
  unfold tokenExchange at accepted
  split at accepted <;> simp_all

theorem cache_requires_exact_scope_realm_and_live_expiry (entry : Cached)
    (scope : Scope) (realm : Realm) (now : Nat)
    (accepted : reuse entry scope realm now = true) :
    entry.scope = scope ∧ entry.realm = realm ∧ now < entry.expiry := by
  simpa [reuse] using accepted

end RegistryOrigin
