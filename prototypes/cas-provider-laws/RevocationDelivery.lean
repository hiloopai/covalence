import ModelCheck

/-! Revocation at a release boundary, not at cache fill or ticket issuance.
`live` is the current decision of the authority, not a cached read lease.
Each FUSE reply is independently authorized after data preparation; Linux may
aggregate replies into one syscall. A native revocable mount with kernel caching
off admits a page-cache fill before its backend read, releases it under the
same live check as a direct request, publishes it before the reply and
invalidates it at the next page sweep, regardless of fork support or write
access. A late invalidation alone never stops the mount; only after an
observed grant change does it fail closed, invalidating before it aborts. The
abort itself evicts nothing. The Linux lock-owner marker identifies direct
requests. A revoked data reply is `EACCES`, like a metadata or control denial.
The syscall error of a failed page-cache fill is the kernel's: Linux 6.19
through 7.3.5 report it as `EIO`. Socket delivery, metadata locks and the
kernel's application of an invalidation are implementation premises. -/

namespace RevocationDelivery

inductive DataOp where
  | read | sendfile | splice
  deriving DecidableEq

/-- A live release is the only way for tentative verified bytes to escape. A
refusal is the denied-access error, whichever syscall issued the read. -/
def dataReply (_op : DataOp) (live : Bool) (prepared : List UInt8) : Except Nat (List UInt8) :=
  if live then .ok prepared else .error 13 -- Linux EACCES

theorem revoked_data_errno (op : DataOp) (prepared : List UInt8) :
    dataReply op false prepared = .error 13 := rfl

/-- Admission can use a lease. Release needs a fresh check of the grant and
its pinned identity, even while that lease remains usable. -/
def release (op : DataOp) (admitted _leaseUsable live identityMatches : Bool)
    (prepared : List UInt8) : Except Nat (List UInt8) :=
  dataReply op (admitted && live && identityMatches) prepared

theorem release_requires_current_grant (op : DataOp)
    (admitted leaseUsable live identityMatches : Bool) (prepared bytes : List UInt8)
    (h : release op admitted leaseUsable live identityMatches prepared = .ok bytes) :
    admitted = true ∧ live = true ∧ identityMatches = true ∧ bytes = prepared := by
  unfold release dataReply at h
  split at h <;> simp_all [and_assoc]

theorem warm_lease_cannot_release_after_removal (op : DataOp) (identityMatches : Bool)
    (prepared : List UInt8) :
    release op true true false identityMatches prepared = .error 13 := rfl

/-- Strict admission is selected by the native cache and authority policy.
Write access and fork support do not affect that decision. -/
def strictGuard (native cacheOff revocable _writable _fork : Bool) : Bool :=
  native && cacheOff && revocable

theorem writable_nonforking_guarded : strictGuard true true true true false = true := rfl

/-- Only uncached direct reads can delegate reply authority to the backend. -/
def delegatedDirect (off guarded lockOwner supported : Bool) : Bool :=
  off && (!guarded || lockOwner) && supported

theorem guarded_fills_use_existing_publication (off supported : Bool) :
    delegatedDirect off true false supported = false := by
  cases off <;> rfl

/-- Delegation still needs a live decision and the same mounted identity.
The denial is observed by the same page sweep as an ordinary authority denial. -/
def delegatedReply (live sameMount withinLength : Bool) (bytes : List UInt8) :
    Except Nat (List UInt8) × Bool :=
  if !live then (.error 13, true)
  else if !sameMount then (.error 116, true)
  else if !withinLength then (.error 5, false)
  else (.ok bytes, false)

theorem delegated_denial_notifies_sweeper (sameMount withinLength : Bool) (bytes : List UInt8) :
    delegatedReply false sameMount withinLength bytes = (.error 13, true) := rfl

theorem delegated_stale_identity_notifies_sweeper (withinLength : Bool) (bytes : List UInt8) :
    delegatedReply true false withinLength bytes = (.error 116, true) := rfl

theorem delegated_reply_is_bound (live sameMount withinLength : Bool) (bytes reply : List UInt8)
    (h : (delegatedReply live sameMount withinLength bytes).1 = .ok reply) :
    live = true ∧ sameMount = true ∧ withinLength = true ∧ reply = bytes := by
  cases live <;> cases sameMount <;> cases withinLength <;> simp_all [delegatedReply]

/-- A file read is released only while live, with or without the direct request
marker. Linux maps private file pages through page-cache fills, which carry none. -/
def nativeRead (_strict _lockOwner live : Bool) (prepared : List UInt8) :
    Except Nat (List UInt8) :=
  dataReply .read live prepared

theorem native_unmarked_live_released (prepared : List UInt8) :
    nativeRead true false true prepared = .ok prepared := rfl

theorem native_revoked_denied (strict lockOwner : Bool) (prepared : List UInt8) :
    nativeRead strict lockOwner false prepared = .error 13 := rfl

/-- A successful cache-fill reply can warm a page. Direct replies leave the cache alone. -/
def cacheAfter (warm lockOwner : Bool) (reply : Except Nat (List UInt8)) : Bool :=
  warm || (!lockOwner && match reply with | .ok _ => true | .error _ => false)

/-- A guarded mount records a successful fill for the page sweep before sending it. -/
def recordsFill (strict lockOwner : Bool) (reply : Except Nat (List UInt8)) : Bool :=
  strict && !lockOwner && match reply with | .ok _ => true | .error _ => false

/-- Every reply that warms the cache of a guarded mount is recorded for the sweep. -/
theorem native_warm_page_recorded (lockOwner live : Bool) (prepared : List UInt8)
    (h : cacheAfter false lockOwner (nativeRead true lockOwner live prepared) = true) :
    recordsFill true lockOwner (nativeRead true lockOwner live prepared) = true := by
  cases lockOwner <;> cases live <;> simp_all [cacheAfter, recordsFill, nativeRead, dataReply]

theorem revocable_mount_warm_page_recorded (writable fork lockOwner live : Bool)
    (prepared : List UInt8)
    (h : cacheAfter false lockOwner
      (nativeRead (strictGuard true true true writable fork) lockOwner live prepared) = true) :
    recordsFill (strictGuard true true true writable fork) lockOwner
      (nativeRead (strictGuard true true true writable fork) lockOwner live prepared) = true :=
  native_warm_page_recorded lockOwner live prepared h

/-- A reply after revocation warms nothing. -/
theorem native_revoked_cache_stays_cold (strict lockOwner : Bool) (prepared : List UInt8) :
    cacheAfter false lockOwner (nativeRead strict lockOwner false prepared) = false := by
  cases lockOwner <;> rfl

/-- How the kernel carries a data syscall to the daemon, a premise of the model.
`direct`: one request per reply, with the reply's errno (direct I/O, a descriptor
with `O_DIRECT`, `sendfile` and `splice` of a direct-I/O file from Linux 7.3.6
and 7.4, gVisor). `fill`: a page-cache fill that returns the reply's errno
(`sendfile` and `splice` of a plain descriptor before 6.19). `fillEio`: a fill
whose failure Linux reports as `EIO` whatever the reply (6.19 through 7.3.5). -/
inductive KernelPath where
  | direct | fill | fillEio
  deriving DecidableEq

/-- The syscall's outcome for one reply on a path. -/
def transfer (path : KernelPath) (reply : Except Nat (List UInt8)) : Except Nat (List UInt8) :=
  match path, reply with
  | .fillEio, .error _ => .error 5 -- Linux EIO
  | _, r => r

/-- After revocation no path delivers a byte; only a direct request or a fill
that keeps the reply's errno reports the denial as `EACCES`. -/
theorem revoked_transfer_refused (path : KernelPath) (op : DataOp) (prepared : List UInt8) :
    transfer path (dataReply op false prepared) =
      .error (if path = .fillEio then 5 else 13) := by
  cases path <;> rfl

theorem revoked_direct_denied (op : DataOp) (prepared : List UInt8) :
    transfer .direct (dataReply op false prepared) = .error 13 := rfl

theorem live_transfer_delivers (path : KernelPath) (op : DataOp) (prepared : List UInt8) :
    transfer path (dataReply op true prepared) = .ok prepared := by
  cases path <;> rfl

/-! ## Page sweep

A fill is a READ that puts a page in the kernel page cache: an mmap fault or
readahead. Here each inode has one page, and `resident` is the kernel's cache.

- Fills are admitted only once the sweeper runs (`arm`).
- A fill takes a slot before its backend read and final live check (`admit`);
  all waiting happens there. Slots are the distinct inodes admitted or recorded,
  at most `cap`, and a fill of another inode is refused while they are full.
- A fill whose final live check passes records its inode under the publication
  gate and replies (`publish`). The gate covers no backend work.
- A drain takes every record and invalidates the page of each recorded inode
  except one being filled again: that inode has no cached page, and its new
  page is recorded when published. The kernel applies the invalidations later
  (`ack`).
- Availability first: invalidations that miss their deadline (`late`) close
  nothing until a live check observes a grant change (`observe`).
- Then, and on a revocation or a stop (`close`), the mount shuts: it refuses and
  cancels fills and invalidates every recorded or pending inode whole. After a
  wait for the kernel the daemon may abort the connection (`abort`), which
  rejects later notifications but evicts nothing. -/

/-- The sweep state of a mount, with the kernel's cached pages. -/
structure Pages where
  /-- The sweeper runs. -/
  armed : Bool
  /-- Fills are refused: the mount shut. -/
  closed : Bool
  /-- A live check observed a grant change. -/
  changed : Bool
  /-- A pending invalidation missed its deadline. -/
  late : Bool
  /-- The FUSE connection was aborted. -/
  aborted : Bool
  /-- Admitted fills not yet published, by inode. -/
  flights : List Nat
  /-- Distinct inodes published since the last drain. -/
  recorded : List Nat
  /-- Distinct inodes whose invalidation was sent and not yet applied. -/
  pending : List Nat
  /-- Inodes whose published page may be in the kernel's cache. -/
  resident : List Nat
  deriving DecidableEq

def Pages.empty : Pages :=
  { armed := false, closed := false, changed := false, late := false, aborted := false,
    flights := [], recorded := [], pending := [], resident := [] }

inductive PageOp where
  /-- The sweeper is confirmed running. -/
  | arm
  /-- The kernel reads the uncached page of `ino`; its fill takes a slot. -/
  | admit (ino : Nat)
  /-- The fill of `ino` passed its final live check and replies. -/
  | publish (ino : Nat)
  /-- The backend read of the fill of `ino` failed, so it replies `EIO`. A fill
  whose final live check fails is abandoned the same way and replies with
  `dataReply`'s `EACCES`; the sweep is the same. -/
  | abandon (ino : Nat)
  /-- A live check observed a grant change. -/
  | observe
  /-- The sweeper takes every record and sends invalidations. -/
  | drain
  /-- The kernel applied every pending invalidation, on time or late. -/
  | ack
  /-- The deadline passed with invalidations pending. -/
  | late
  /-- A revocation or a stop. -/
  | close
  /-- After shutting and a wait for the kernel, the daemon aborts the connection. -/
  | abort
  deriving DecidableEq

/-- What a step sends. -/
structure Out where
  /-- The errno of a fill: 0, or 5 (Linux EIO). Other steps give 0. -/
  errno : Nat := 0
  /-- Inodes whose filled range is invalidated. -/
  sent : List Nat := []
  /-- Inodes invalidated whole. -/
  whole : List Nat := []
  /-- Admitted fills answered with EIO. -/
  cancelled : List Nat := []
  deriving DecidableEq

/-- The distinct elements of `l`. -/
def dedup : List Nat → List Nat
  | [] => []
  | x :: xs => if x ∈ xs then dedup xs else x :: dedup xs

theorem mem_dedup {x : Nat} {l : List Nat} : x ∈ dedup l ↔ x ∈ l := by
  induction l with
  | nil => simp [dedup]
  | cons y ys ih => by_cases h : y ∈ ys <;> simp [dedup, h, ih] <;> grind

theorem nodup_dedup (l : List Nat) : (dedup l).Nodup := by
  induction l with
  | nil => exact List.nodup_nil
  | cons y ys ih =>
    by_cases h : y ∈ ys
    · simpa [dedup, h] using ih
    · simpa [dedup, h, mem_dedup] using ih

/-- The number of distinct elements of `l`. -/
def card (l : List Nat) : Nat := (dedup l).length

theorem card_le_length {l₁ l₂ : List Nat} (h : l₁ ⊆ l₂) : card l₁ ≤ l₂.length :=
  (nodup_dedup l₁).length_le_of_subset fun _ hx => h (mem_dedup.1 hx)

theorem card_le {l₁ l₂ : List Nat} (h : l₁ ⊆ l₂) : card l₁ ≤ card l₂ :=
  card_le_length fun _ hx => mem_dedup.2 (h hx)

/-- Slots in use: the distinct inodes admitted or recorded. -/
def slots (s : Pages) : Nat := card (s.flights ++ s.recorded)

/-- Shut: refuse fills from now on, cancel the admitted ones and invalidate every
recorded or pending inode whole, once each. Failing closed is a shut. It aborts
nothing and evicts nothing by itself. -/
def shut (s : Pages) : Pages × Out :=
  let whole := dedup (s.pending ++ s.recorded)
  ({ s with closed := true, late := false, flights := [], recorded := [], pending := whole },
    { whole, cancelled := s.flights })

/-- Apply one operation with `cap` slots. -/
def pageStep (cap : Nat) (s : Pages) : PageOp → Pages × Out
  | .arm => ({ s with armed := true }, {})
  | .admit ino =>
    -- The kernel reads only a page it does not cache.
    let resident := s.resident.filter (· ≠ ino)
    if s.armed ∧ s.closed = false ∧ (ino ∈ s.flights ∨ ino ∈ s.recorded ∨ slots s < cap) then
      ({ s with flights := s.flights ++ [ino], resident }, {})
    else ({ s with resident }, { errno := 5 })
  | .publish ino =>
    if ino ∈ s.flights ∧ s.closed = false then
      ({ s with
          flights := s.flights.erase ino,
          recorded := if ino ∈ s.recorded then s.recorded else s.recorded ++ [ino],
          resident := if ino ∈ s.resident then s.resident else s.resident ++ [ino] }, {})
    else ({ s with flights := s.flights.erase ino }, { errno := 5 })
  | .abandon ino => ({ s with flights := s.flights.erase ino }, { errno := 5 })
  | .observe =>
    if s.late then shut { s with changed := true } else ({ s with changed := true }, {})
  | .drain =>
    if s.closed then (s, {})
    else
      -- An inode being filled again has no cached page.
      let sent := s.recorded.filter (· ∉ s.flights)
      ({ s with recorded := [], pending := dedup (s.pending ++ sent) }, { sent })
  | .ack =>
    ({ s with resident := s.resident.filter (· ∉ s.pending), pending := [], late := false }, {})
  | .late =>
    if s.pending = [] then (s, {})
    else if s.changed then shut s
    else ({ s with late := true }, {})
  | .close => shut s
  | .abort =>
    -- The daemon aborts only after shutting. Linux then rejects every notification.
    if s.closed then ({ s with aborted := true, pending := [] }, {}) else (s, {})

/-- Run operations from `s`, collecting each output. -/
def pageRun (cap : Nat) : Pages → List PageOp → Pages × List Out
  | s, [] => (s, [])
  | s, op :: ops => ((pageRun cap (pageStep cap s op).1 ops).1,
      (pageStep cap s op).2 :: (pageRun cap (pageStep cap s op).1 ops).2)

/-- Fills are admitted only once the sweeper runs. -/
theorem unarmed_refuses (cap : Nat) (s : Pages) (ino : Nat) (h : s.armed = false) :
    (pageStep cap s (.admit ino)).2.errno = 5 := by
  simp [pageStep, h]

/-- Backpressure: a fill of a new inode is refused while every slot is in use. -/
theorem full_refuses_new_inode (cap : Nat) (s : Pages) (ino : Nat) (hfull : cap ≤ slots s)
    (hf : ino ∉ s.flights) (hr : ino ∉ s.recorded) :
    pageStep cap s (.admit ino) =
      ({ s with resident := s.resident.filter (· ≠ ino) }, { errno := 5 }) := by
  have : ¬ slots s < cap := by omega
  simp [pageStep, hf, hr, this]

/-- Bounded work: no step uses more than `cap` slots. -/
theorem slots_bounded (cap : Nat) (s : Pages) (op : PageOp) (h : slots s ≤ cap) :
    slots (pageStep cap s op).1 ≤ cap := by
  have drop : ∀ t : Pages, t.flights ++ t.recorded ⊆ s.flights ++ s.recorded → slots t ≤ cap :=
    fun t ht => Nat.le_trans (card_le ht) h
  have hshut : ∀ t : Pages, slots (shut t).1 ≤ cap := fun _ => Nat.zero_le _
  cases op with
  | arm => exact h
  | admit ino =>
    simp only [pageStep]
    split
    · next hc =>
      by_cases hin : ino ∈ s.flights ∨ ino ∈ s.recorded
      · apply drop
        intro x hx
        simp only [List.mem_append, List.mem_singleton] at hx ⊢
        rcases hx with (hx | rfl) | hx <;> simp_all
      · have hlt : slots s < cap := by simp_all
        have : slots { s with flights := s.flights ++ [ino] } ≤ slots s + 1 := by
          apply card_le_length (l₂ := ino :: dedup (s.flights ++ s.recorded))
          intro x hx
          simp only [List.mem_append, List.mem_singleton] at hx
          simp only [List.mem_cons, mem_dedup, List.mem_append]
          rcases hx with (hx | rfl) | hx <;> simp_all
        exact Nat.le_trans this hlt
    · exact h
  | publish ino =>
    simp only [pageStep]
    split
    · next hc =>
      apply drop
      intro x hx
      simp only [List.mem_append] at hx ⊢
      rcases hx with hx | hx
      · exact .inl (List.mem_of_mem_erase hx)
      · split at hx
        · exact .inr hx
        · simp only [List.mem_append, List.mem_singleton] at hx
          rcases hx with hx | rfl
          · exact .inr hx
          · exact .inl hc.1
    · exact drop _ fun x hx => by
        simp only [List.mem_append] at hx ⊢
        exact hx.imp_left List.mem_of_mem_erase
  | abandon ino =>
    exact drop _ fun x hx => by
      simp only [List.mem_append] at hx ⊢
      exact hx.imp_left List.mem_of_mem_erase
  | observe => simp only [pageStep]; split; exact hshut _; exact h
  | drain =>
    simp only [pageStep]
    split
    · exact h
    · exact drop _ fun x hx => by simp_all
  | ack => exact h
  | late =>
    simp only [pageStep]
    split
    · exact h
    · split; exact hshut _; exact h
  | close => exact hshut _
  | abort => simp only [pageStep]; split <;> exact h

/-- A fill took its slot when admitted: publication checks no capacity. -/
theorem publish_ignores_capacity (cap cap' : Nat) (s : Pages) (ino : Nat) :
    pageStep cap s (.publish ino) = pageStep cap' s (.publish ino) := rfl

/-- A fill is published only if it was admitted and fills are open. -/
theorem publish_requires_flight (cap : Nat) (s : Pages) (ino : Nat)
    (h : (pageStep cap s (.publish ino)).2.errno = 0) : ino ∈ s.flights ∧ s.closed = false := by
  simp only [pageStep] at h
  split at h
  · assumption
  · simp at h

/-- A published fill records its inode before the reply, and its page may be cached. -/
theorem published_fill_recorded (cap : Nat) (s : Pages) (ino : Nat) (hf : ino ∈ s.flights)
    (hc : s.closed = false) :
    ino ∈ (pageStep cap s (.publish ino)).1.recorded ∧
      ino ∈ (pageStep cap s (.publish ino)).1.resident ∧
      (pageStep cap s (.publish ino)).2.errno = 0 := by
  simp only [pageStep, hf, hc, and_self, ↓reduceIte]
  refine ⟨?_, ?_, trivial⟩ <;> split <;> simp_all

/-- A repeated fill of a recorded inode records nothing new: records stay distinct. -/
theorem repeated_fill_recorded_once (cap : Nat) (s : Pages) (ino : Nat) (h : ino ∈ s.recorded) :
    (pageStep cap s (.publish ino)).1.recorded = s.recorded := by
  simp only [pageStep]
  split <;> simp_all

/-- Without an observed grant change, every step but `observe` and `close` keeps
fills open and the connection unaborted. -/
theorem step_stays_open (cap : Nat) (s : Pages) (op : PageOp) (hc : s.closed = false)
    (hch : s.changed = false) (hop : op ≠ .observe ∧ op ≠ .close) :
    (pageStep cap s op).1.closed = false ∧ (pageStep cap s op).1.changed = false ∧
      (pageStep cap s op).1.aborted = s.aborted := by
  cases op <;> simp only [pageStep] <;> (try split) <;> (try split) <;> simp_all

/-- Availability first: unless it observes a grant change or is closed, a mount
stays open and unaborted, however slow the backend or late the kernel. -/
theorem no_change_never_closes (cap : Nat) (s : Pages) (ops : List PageOp)
    (hc : s.closed = false) (hch : s.changed = false)
    (hops : ∀ op ∈ ops, op ≠ .observe ∧ op ≠ .close) :
    (pageRun cap s ops).1.closed = false ∧ (pageRun cap s ops).1.aborted = s.aborted := by
  induction ops generalizing s with
  | nil => exact ⟨hc, rfl⟩
  | cons op ops ih =>
    have ⟨hc', hch', ha'⟩ := step_stays_open cap s op hc hch (hops op List.mem_cons_self)
    have := ih _ hc' hch' fun o ho => hops o (List.mem_cons_of_mem _ ho)
    exact ⟨this.1, this.2.trans ha'⟩

/-- Missed deadlines fail closed only after a grant change was observed. -/
theorem late_closes_only_after_change (cap : Nat) (s : Pages) (hc : s.closed = false)
    (h : (pageStep cap s .late).1.closed = true) : s.changed = true ∧ s.pending ≠ [] := by
  simp only [pageStep] at h
  split at h
  · simp_all
  · split at h
    · exact ⟨‹_›, ‹_›⟩
    · simp_all

/-- A grant change fails closed only once a deadline was missed. -/
theorem observe_closes_only_when_late (cap : Nat) (s : Pages) (hc : s.closed = false)
    (h : (pageStep cap s .observe).1.closed = true) : s.late = true := by
  cases hl : s.late <;> simp_all [pageStep]

/-- Failing closed invalidates every recorded or pending inode whole, once each,
cancels every admitted fill and refuses later ones, before any abort: it neither
aborts nor evicts by itself. -/
theorem fail_closed_invalidates_before_abort (s : Pages) :
    (shut s).2.whole = dedup (s.pending ++ s.recorded) ∧
      (∀ i, i ∈ s.recorded ∨ i ∈ s.pending → i ∈ (shut s).2.whole) ∧
      (shut s).2.whole.Nodup ∧ (shut s).2.cancelled = s.flights ∧ (shut s).1.flights = [] ∧
      (shut s).1.closed = true ∧ (shut s).1.aborted = s.aborted ∧
      (shut s).1.resident = s.resident := by
  refine ⟨rfl, fun i hi => ?_, nodup_dedup _, rfl, rfl, rfl, rfl, rfl⟩
  simp only [shut, mem_dedup, List.mem_append]
  exact hi.symm

theorem closed_stays_closed (cap : Nat) (s : Pages) (op : PageOp) (h : s.closed = true) :
    (pageStep cap s op).1.closed = true := by
  cases op <;> simp only [pageStep] <;> (try split) <;> (try split) <;> simp_all [shut]

theorem closed_refuses (cap : Nat) (s : Pages) (ino : Nat) (h : s.closed = true) :
    (pageStep cap s (.admit ino)).2.errno = 5 ∧ (pageStep cap s (.publish ino)).2.errno = 5 := by
  simp [pageStep, h]

/-- The fail-closed rule: once shut, every later fill is refused. -/
theorem closed_run_refuses (cap : Nat) (s : Pages) (ops : List PageOp) (h : s.closed = true)
    (i ino : Nat) (hi : ops[i]? = some (.admit ino) ∨ ops[i]? = some (.publish ino)) :
    ((pageRun cap s ops).2[i]?).map Out.errno = some 5 := by
  induction ops generalizing s i with
  | nil => simp at hi
  | cons op ops ih =>
    cases i with
    | zero =>
      simp only [List.getElem?_cons_zero, Option.some.injEq] at hi
      have := closed_refuses cap s ino h
      rcases hi with rfl | rfl <;> simp [pageRun, this]
    | succ i =>
      simp only [List.getElem?_cons_succ] at hi
      simp only [pageRun, List.getElem?_cons_succ]
      exact ih _ (closed_stays_closed cap s op h) i hi

/-- The kernel locks a page while it is filled, so it never reads a page whose
fill is admitted. -/
def kernelOk (s : Pages) : PageOp → Prop
  | .admit ino => ino ∉ s.flights
  | _ => True

/-- Every cached page is recorded or pending, and admitted fills are of distinct
inodes with no cached page. -/
def inv (s : Pages) : Prop :=
  (∀ i ∈ s.resident, i ∈ s.recorded ∨ i ∈ s.pending) ∧ s.flights.Nodup ∧
    ∀ i ∈ s.flights, i ∉ s.resident

theorem inv_empty : inv Pages.empty := by
  simp [inv, Pages.empty]

theorem inv_shut (s : Pages) (h : inv s) : inv (shut s).1 := by
  refine ⟨fun i hi => .inr (mem_dedup.2 ?_), List.nodup_nil, fun _ h => nomatch h⟩
  simpa [or_comm] using h.1 i hi

/-- Every step but an abort keeps each cached page recorded or pending. -/
theorem inv_preserved (cap : Nat) (s : Pages) (op : PageOp) (h : inv s) (hk : kernelOk s op)
    (hop : op ≠ .abort) : inv (pageStep cap s op).1 := by
  obtain ⟨htr, hnd, hfl⟩ := h
  cases op with
  | arm => exact ⟨htr, hnd, hfl⟩
  | admit ino =>
    simp only [kernelOk] at hk
    simp only [pageStep]
    split
    · refine ⟨fun i hi => htr i (List.mem_filter.1 hi).1, ?_, fun i hi => ?_⟩
      · exact List.nodup_append.2 ⟨hnd, List.nodup_cons.2 ⟨by simp, List.nodup_nil⟩,
          fun a ha b hb => by simp at hb; subst hb; exact fun e => hk (e ▸ ha)⟩
      · simp only [List.mem_append, List.mem_singleton] at hi
        simp only [List.mem_filter, decide_eq_true_eq, not_and, Decidable.not_not]
        rcases hi with hi | rfl
        · exact fun hr => absurd hr (hfl i hi)
        · exact fun _ => rfl
    · exact ⟨fun i hi => htr i (List.mem_filter.1 hi).1, hnd,
        fun i hi hr => hfl i hi (List.mem_filter.1 hr).1⟩
  | publish ino =>
    simp only [pageStep]
    split
    · next hc =>
      refine ⟨fun i hi => ?_, hnd.erase ino, fun i hi => ?_⟩
      · by_cases hii : i = ino
        · subst hii; left; split <;> simp_all
        · have : i ∈ s.resident := by split at hi <;> simp_all
          rcases htr i this with h | h
          · left; split <;> simp_all
          · exact .inr h
      · have hne : i ≠ ino := fun e => hnd.not_mem_erase (e ▸ hi)
        have := hfl i (List.mem_of_mem_erase hi)
        split <;> simp_all
    · exact ⟨htr, hnd.erase ino, fun i hi => hfl i (List.mem_of_mem_erase hi)⟩
  | abandon ino => exact ⟨htr, hnd.erase ino, fun i hi => hfl i (List.mem_of_mem_erase hi)⟩
  | observe =>
    simp only [pageStep]
    split
    · exact inv_shut _ ⟨htr, hnd, hfl⟩
    · exact ⟨htr, hnd, hfl⟩
  | drain =>
    simp only [pageStep]
    split
    · exact ⟨htr, hnd, hfl⟩
    · refine ⟨fun i hi => .inr (mem_dedup.2 ?_), hnd, hfl⟩
      rcases htr i hi with h | h
      · have : i ∉ s.flights := fun hf => hfl i hf hi
        simp [h, this]
      · simp [h]
  | ack =>
    simp only [pageStep]
    refine ⟨fun i hi => ?_, hnd, fun i hf hr => hfl i hf (List.mem_filter.1 hr).1⟩
    simp only [List.mem_filter, decide_eq_true_eq] at hi
    rcases htr i hi.1 with h | h
    · exact .inl h
    · exact absurd h hi.2
  | late =>
    simp only [pageStep]
    split
    · exact ⟨htr, hnd, hfl⟩
    · split
      · exact inv_shut _ ⟨htr, hnd, hfl⟩
      · exact ⟨htr, hnd, hfl⟩
  | close => exact inv_shut _ ⟨htr, hnd, hfl⟩
  | abort => exact absurd rfl hop

/-- An acknowledgement evicts every pending inode. -/
theorem ack_evicts_pending (cap : Nat) (s : Pages) :
    (pageStep cap s .ack).1.resident = s.resident.filter (· ∉ s.pending) := rfl

/-- Once the kernel applies a shut's invalidations, nothing is cached. -/
theorem shut_then_ack_empties (cap : Nat) (s : Pages) (h : inv s) :
    (pageStep cap (shut s).1 .ack).1.resident = [] := by
  simp only [pageStep, shut, List.filter_eq_nil_iff, decide_eq_true_eq, Classical.not_not,
    mem_dedup, List.mem_append]
  exact fun i hi => (h.1 i hi).symm

/-- An abort is not an eviction. -/
theorem abort_not_eviction (cap : Nat) (s : Pages) :
    (pageStep cap s .abort).1.resident = s.resident := by
  simp only [pageStep]
  split <;> rfl

/-- A close followed by an abort, with nothing applied between, leaves a cached
page cached, and nothing pending will evict it. -/
theorem abort_residual (cap : Nat) (s : Pages) (ino : Nat) (h : ino ∈ s.resident) :
    ino ∈ (pageRun cap s [.close, .abort]).1.resident ∧
      (pageRun cap s [.close, .abort]).1.pending = [] ∧
      (pageRun cap s [.close, .abort]).1.aborted = true := by
  simp [pageRun, pageStep, shut, h]

/-! With acknowledged sweeps at `0, S, 2S, …`, a page released at `d` is resident
at `t` only if no sweep falls in `[d, t]`. A fill at a sweep's instant counts
as after its drain, the later of the two orders the gate allows. -/

/-- The last sweep at or before `t`. -/
def lastSweep (period t : Nat) : Nat := t / period * period

/-- Pages resident at `t`: inode and release time of each live fill since the last sweep. -/
def residentAt (period t : Nat) (fills : List (Nat × Nat × Bool)) : List (Nat × Nat) :=
  (fills.filter fun (_, d, live) => live && lastSweep period t ≤ d && d ≤ t).map
    fun (ino, d, _) => (ino, d)

theorem resident_released_live (period t ino d : Nat) (fills : List (Nat × Nat × Bool))
    (h : (ino, d) ∈ residentAt period t fills) : (ino, d, true) ∈ fills := by
  simp only [residentAt, List.mem_map, List.mem_filter, Bool.and_eq_true,
    decide_eq_true_eq] at h
  obtain ⟨⟨ino', d', live⟩, ⟨hmem, ⟨hlive, _⟩, _⟩, heq⟩ := h
  simp only [Prod.mk.injEq] at heq
  obtain ⟨rfl, rfl⟩ := heq
  subst hlive
  exact hmem

/-- A resident page was released less than one period ago. -/
theorem resident_within_period (period t ino d : Nat) (fills : List (Nat × Nat × Bool))
    (hp : 0 < period) (h : (ino, d) ∈ residentAt period t fills) : d ≤ t ∧ t < d + period := by
  simp only [residentAt, List.mem_map, List.mem_filter, Bool.and_eq_true,
    decide_eq_true_eq] at h
  obtain ⟨⟨ino', d', live⟩, ⟨_, ⟨_, hlast⟩, hle⟩, heq⟩ := h
  simp only [Prod.mk.injEq] at heq
  obtain ⟨rfl, rfl⟩ := heq
  refine ⟨hle, ?_⟩
  have := Nat.lt_div_mul_add (a := t) hp
  simp only [lastSweep] at hlast
  omega

/-- No page survives one period past revocation: if no fill is live from `r` on,
nothing is resident at any `t ≥ r + period`. -/
theorem revoked_pages_gone (period r t : Nat) (fills : List (Nat × Nat × Bool))
    (hp : 0 < period) (hr : ∀ ino d live, (ino, d, live) ∈ fills → r ≤ d → live = false)
    (ht : r + period ≤ t) : residentAt period t fills = [] := by
  match h : residentAt period t fills with
  | [] => rfl
  | (ino, d) :: _ =>
    have hmem : (ino, d) ∈ residentAt period t fills := by rw [h]; exact List.mem_cons_self
    have hlive := resident_released_live period t ino d fills hmem
    have ⟨_, hlt⟩ := resident_within_period period t ino d fills hp hmem
    have := hr ino d true hlive (by omega)
    contradiction

/-! ### Delayed and failed sweeps

The theorems above assume punctual, acknowledged sweeps. Here ticks are not
punctual. Tick `k` drains at `drain` and resolves at `done`: the kernel applied
every invalidation (`acked`), or the mount failed closed. An acknowledged tick
evicts every page released before its drain (`ack_evicts_pending`). A failed
tick evicts every page released before it resolves only if the kernel applied
its whole-inode invalidations before the abort (`applied`,
`shut_then_ack_empties`); the abort itself evicts nothing (`abort_not_eviction`,
`abort_residual`). A fill at a drain's or a failure's instant counts as after
it.

A tick may also resolve after `drain + D` without failing: with no grant change
observed the mount stays open (availability first, `no_change_never_closes`).
The bounds below then hold only for punctual ticks, and a late tick keeps its
pages until it resolves (`resident_until_resolved`). -/

structure Tick where
  drain : Nat
  done : Nat
  acked : Bool
  /-- A failed tick's whole-inode invalidations were applied before the abort. -/
  applied : Bool

/-- Whether tick `k` has evicted, by `t`, a page released at `d`. -/
def Tick.evicts (k : Tick) (d t : Nat) : Bool :=
  decide (k.done ≤ t) &&
    ((k.acked && decide (d < k.drain)) || (!k.acked && k.applied && decide (d < k.done)))

/-- Tick `k` resolves no earlier than it drains, and the kernel applied its
invalidations: it was acknowledged, or failed with them applied before the abort. -/
def Tick.effective (k : Tick) : Prop :=
  k.drain ≤ k.done ∧ (k.acked = true ∨ k.applied = true)

/-- Pages resident at `t`: live fills at or before `t` that no tick has evicted. -/
def residentAfter (ticks : List Tick) (t : Nat) (fills : List (Nat × Nat × Bool)) :
    List (Nat × Nat) :=
  (fills.filter fun (_, d, live) => live && decide (d ≤ t) && !ticks.any (·.evicts d t)).map
    fun (ino, d, _) => (ino, d)

/-- A resident page was released live, and no effective tick draining after it
has resolved. -/
theorem resident_until_resolved (ticks : List Tick) (t ino d : Nat)
    (fills : List (Nat × Nat × Bool)) (h : (ino, d) ∈ residentAfter ticks t fills) :
    (ino, d, true) ∈ fills ∧ d ≤ t ∧ ∀ k ∈ ticks, k.effective → d < k.drain → t < k.done := by
  simp only [residentAfter, List.mem_map, List.mem_filter, Bool.and_eq_true,
    Bool.not_eq_true', decide_eq_true_eq] at h
  obtain ⟨⟨ino', d', live⟩, ⟨hmem, ⟨hlive, hle⟩, hany⟩, heq⟩ := h
  simp only [Prod.mk.injEq] at heq
  obtain ⟨rfl, rfl⟩ := heq
  subst hlive
  refine ⟨hmem, hle, fun k hk ⟨hdone, happ⟩ hd => ?_⟩
  rw [List.any_eq_false] at hany
  have := hany k hk
  simp only [Tick.evicts, Bool.and_eq_true, decide_eq_true_eq, Bool.or_eq_true,
    Bool.not_eq_true'] at this
  cases ha : k.acked <;> cases hp : k.applied <;> simp_all <;> omega

/-- With effective drains at most `P` after a record and resolutions at most `D`
after a drain, a page released at `d` is gone from `d + P + D` on. -/
theorem delayed_resident_bound (P D t ino d : Nat) (ticks : List Tick)
    (fills : List (Nat × Nat × Bool))
    (hdrain : ∀ ino d, (ino, d, true) ∈ fills →
      ∃ k ∈ ticks, k.effective ∧ d < k.drain ∧ k.drain ≤ d + P)
    (hdeadline : ∀ k ∈ ticks, k.done ≤ k.drain + D)
    (h : (ino, d) ∈ residentAfter ticks t fills) : d ≤ t ∧ t < d + P + D := by
  obtain ⟨hmem, hle, hres⟩ := resident_until_resolved ticks t ino d fills h
  obtain ⟨k, hk, heff, hd, hp⟩ := hdrain ino d hmem
  have := hres k hk heff hd
  have := hdeadline k hk
  omega

/-- If no fill is live from `r` on, nothing is resident from `r + P + D` on. -/
theorem delayed_revoked_pages_gone (P D r t : Nat) (ticks : List Tick)
    (fills : List (Nat × Nat × Bool))
    (hdrain : ∀ ino d, (ino, d, true) ∈ fills →
      ∃ k ∈ ticks, k.effective ∧ d < k.drain ∧ k.drain ≤ d + P)
    (hdeadline : ∀ k ∈ ticks, k.done ≤ k.drain + D)
    (hr : ∀ ino d live, (ino, d, live) ∈ fills → r ≤ d → live = false)
    (ht : r + P + D ≤ t) : residentAfter ticks t fills = [] := by
  match h : residentAfter ticks t fills with
  | [] => rfl
  | (ino, d) :: _ =>
    have hmem : (ino, d) ∈ residentAfter ticks t fills := by rw [h]; exact List.mem_cons_self
    have ⟨hlive, _, _⟩ := resident_until_resolved ticks t ino d fills hmem
    have ⟨_, hlt⟩ := delayed_resident_bound P D t ino d ticks fills hdrain hdeadline hmem
    have := hr ino d true hlive (by omega)
    contradiction

/-- Fail closed: after a failed tick whose invalidations were applied resolves,
nothing is resident, given that closed fills release nothing (`closed_run_refuses`). -/
theorem failed_tick_empties (ticks : List Tick) (t : Nat) (fills : List (Nat × Nat × Bool))
    (k : Tick) (hk : k ∈ ticks) (hfail : k.acked = false) (happlied : k.applied = true)
    (hdone : k.done ≤ t)
    (hclosed : ∀ ino d live, (ino, d, live) ∈ fills → k.done ≤ d → live = false) :
    residentAfter ticks t fills = [] := by
  match h : residentAfter ticks t fills with
  | [] => rfl
  | (ino, d) :: _ =>
    have hmem : (ino, d) ∈ residentAfter ticks t fills := by rw [h]; exact List.mem_cons_self
    have hin := hmem
    simp only [residentAfter, List.mem_map, List.mem_filter, Bool.and_eq_true,
      Bool.not_eq_true', decide_eq_true_eq] at hin
    obtain ⟨⟨ino', d', live⟩, ⟨hfmem, ⟨hlive, _⟩, hany⟩, heq⟩ := hin
    simp only [Prod.mk.injEq] at heq
    obtain ⟨rfl, rfl⟩ := heq
    subst hlive
    rw [List.any_eq_false] at hany
    have hev := hany k hk
    simp only [Tick.evicts, Bool.and_eq_true, decide_eq_true_eq, Bool.or_eq_true, hfail,
      happlied, Bool.not_false, Bool.true_and, Bool.false_and, hdone, true_and] at hev
    have := hclosed ino' d' true hfmem (by omega)
    contradiction

/-- Ticks (ms) of a mount that failed closed and aborted before the kernel
applied its whole-inode invalidations. -/
def abortTicks : List Tick := [{ drain := 100, done := 200, acked := false, applied := false }]

/-- Fills (inode, release time in ms, live) before that abort. -/
def abortFills : List (Nat × Nat × Bool) := [(7, 0, true), (8, 150, true)]

/-- Without its invalidations applied, a failure evicts nothing: pages released
before it stay resident after it. -/
theorem unapplied_failure_may_persist :
    residentAfter abortTicks 300 abortFills = [(7, 0), (8, 150)] := by decide

/-- Model the Linux short-count rule across two direct-I/O replies. -/
def splitRead (first second : Except Nat (List UInt8)) : Except Nat (List UInt8) :=
  match first, second with
  | .error e, _ => .error e
  | .ok start, .ok suffix => .ok (start ++ suffix)
  | .ok [], .error e => .error e
  | .ok (b :: bs), .error _ => .ok (b :: bs)

theorem split_at_revoke (b : UInt8) (bs suffix : List UInt8) :
    splitRead (dataReply .read true (b :: bs)) (dataReply .read false suffix) =
      .ok (b :: bs) := rfl

theorem no_release_after_revoke (first second : List UInt8) :
    splitRead (dataReply .read false first) (dataReply .read false second) = .error 13 := rfl

/-- The result is (ticket still outstanding, descriptor released). -/
def redeem (outstanding childLive parentLive : Bool) : Bool × Bool :=
  if outstanding && childLive && parentLive then (false, true) else (outstanding, false)

theorem revoked_redeem_atomic (outstanding childLive : Bool) :
    redeem outstanding childLive false = (outstanding, false) := by
  simp [redeem]

theorem redeemed_only_once (childLive parentLive : Bool) :
    redeem (redeem true true true).1 childLive parentLive = (false, false) := rfl

/-- The check precedes reading either the head, its size, or its existence. -/
def receipt (read write : Bool) (headAndSize : Option (Nat × Nat)) : Except Nat (Option (Nat × Nat)) :=
  if read && write then .ok headAndSize else .error 13 -- Linux EACCES

theorem receipt_noninterference (write : Bool) (a b : Option (Nat × Nat)) :
    receipt false write a = receipt false write b := rfl

theorem receipt_revoked_read_denied (write : Bool) (headAndSize : Option (Nat × Nat)) :
    receipt false write headAndSize = .error 13 := rfl

theorem receipt_revoked_write_denied (read : Bool) (headAndSize : Option (Nat × Nat)) :
    receipt read false headAndSize = .error 13 := by
  cases read <;> rfl

/-- A workspace-head response exposes the committed tree, cursor and receipt
identity only with both grants. The check precedes head lookup. -/
def workspaceHead (read write : Bool) (head : Option (Nat × Nat × Option Nat)) :
    Except Nat (Option (Nat × Nat × Option Nat)) :=
  if read && write then .ok head else .error 13

theorem workspace_head_write_only_noninterference (a b : Option (Nat × Nat × Option Nat)) :
    workspaceHead false true a = workspaceHead false true b := rfl

theorem workspace_head_requires_both (read write : Bool) (head returned : Option (Nat × Nat × Option Nat))
    (h : workspaceHead read write head = .ok returned) : read = true ∧ write = true ∧ returned = head := by
  unfold workspaceHead at h
  split at h <;> simp_all

/-- Project the encoded receipt length as a separate observable. -/
def visibleReceiptSize (read write : Bool) (headAndSize : Option (Nat × Nat)) : Option Nat :=
  match receipt read write headAndSize with
  | .ok pair => pair.map Prod.snd
  | .error _ => none

theorem denied_receipt_size_hidden (read write : Bool) (headAndSize : Option (Nat × Nat))
    (denied : read = false ∨ write = false) : visibleReceiptSize read write headAndSize = none := by
  cases denied <;> simp_all [visibleReceiptSize, receipt]

theorem authorized_receipt_size_exact (head size : Nat) :
    visibleReceiptSize true true (some (head, size)) = some size := rfl

inductive ForkReceiptPath where
  | parent | basis

inductive ForkReservationReply where
  | reserved (seed : Nat)
  | denied
  | gone

/-- Model a syntactically valid reservation with current timestamps and a valid
writable-parent fence when applicable. A stored seed represents a matching
reservation. An explicit basis is validated only when first reserving it. -/
def reserveFork (read write : Bool) (path : ForkReceiptPath) (receiptExists : Bool)
    (storedSeed : Option Nat) (newSeed : Nat) : ForkReservationReply :=
  if read && write then
    match path with
    | .parent =>
      if receiptExists then .reserved (storedSeed.getD newSeed) else .denied
    | .basis =>
      match storedSeed with
      | some seed => .reserved seed
      | none => if receiptExists then .reserved newSeed else .gone
  else .denied

theorem fork_reservation_denied_without_both (read write : Bool)
    (path : ForkReceiptPath) (receiptExists : Bool) (storedSeed : Option Nat) (newSeed : Nat)
    (denied : read = false ∨ write = false) :
    reserveFork read write path receiptExists storedSeed newSeed = .denied := by
  cases denied <;> simp_all [reserveFork]

theorem fork_reservation_write_only_noninterference (path : ForkReceiptPath)
    (a b : Bool) (priorA priorB : Option Nat) (newSeed : Nat) :
    reserveFork false true path a priorA newSeed =
      reserveFork false true path b priorB newSeed := rfl

theorem fork_reservation_after_regrant (path : ForkReceiptPath) (seed newSeed : Nat) :
    reserveFork true true path true (some seed) newSeed = .reserved seed := by
  cases path <;> rfl

theorem fork_basis_replay_without_receipt (seed newSeed : Nat) :
    reserveFork true true .basis false (some seed) newSeed = .reserved seed := rfl

open ModelCheck (Json)

def ticketRows : List Json :=
  [(true, true, false), (true, false, true), (true, true, true), (false, true, true)].map
    fun (outstanding, childLive, parentLive) =>
      let (remains, released) := redeem outstanding childLive parentLive
      Json.obj [("outstanding", .bool outstanding), ("child_live", .bool childLive),
        ("parent_live", .bool parentLive), ("remains", .bool remains), ("released", .bool released)]

def errnoOf (r : Except Nat (List UInt8)) : Nat :=
  match r with | .error e => e | .ok _ => 0

def dataRows : List Json :=
  [("read", DataOp.read), ("sendfile", DataOp.sendfile), ("splice", DataOp.splice)].map
    fun (name, op) => Json.obj [("op", .str name),
      ("revoked_errno", .num (errnoOf (dataReply op false [1]))),
      ("revoked_errno_by_path", .obj
        [("direct", .num (errnoOf (transfer .direct (dataReply op false [1])))),
         ("fill", .num (errnoOf (transfer .fill (dataReply op false [1])))),
         ("fill_eio", .num (errnoOf (transfer .fillEio (dataReply op false [1]))))])]

def nativeReadRows : List Json :=
  [true, false].flatMap fun strict =>
    [true, false].flatMap fun lockOwner =>
      [true, false].map fun live =>
        let errno := match nativeRead strict lockOwner live [1] with
          | .ok _ => 0
          | .error e => e
        Json.obj [("strict", .bool strict), ("lock_owner", .bool lockOwner),
          ("live", .bool live), ("errno", .num errno),
          ("fill", .bool (recordsFill strict lockOwner (nativeRead strict lockOwner live [1])))]

/-- Slots in the vectors. -/
def sweepCap : Nat := 2

/-- Operation traces from the empty state; each row is a step's output and the
state after it. -/
def sweepTraces : List (List PageOp) :=
  [[.arm, .admit 7, .publish 7, .admit 9, .publish 9, .drain, .ack, .drain, .ack],
   [.admit 7, .arm, .admit 7, .abandon 7, .drain, .ack],
   [.arm, .admit 7, .admit 9, .admit 11, .publish 9, .admit 11, .drain, .ack, .admit 11,
     .publish 7, .publish 11],
   [.arm, .admit 7, .publish 7, .admit 7, .drain, .late, .publish 7, .drain, .ack],
   [.arm, .admit 7, .publish 7, .admit 9, .publish 9, .drain, .late, .ack, .admit 11],
   [.arm, .admit 7, .publish 7, .drain, .admit 9, .publish 9, .admit 11, .late, .observe, .ack,
     .abort, .admit 7],
   [.arm, .admit 7, .publish 7, .observe, .drain, .late, .abort, .admit 9],
   [.arm, .admit 7, .publish 7, .drain, .admit 7, .publish 7, .close, .ack, .admit 9],
   [.arm, .admit 7, .admit 9, .publish 9, .close, .publish 7, .ack]]

def opJson : PageOp → Json
  | .arm => .obj [("op", .str "arm")]
  | .admit ino => .obj [("op", .str "admit"), ("ino", .num ino)]
  | .publish ino => .obj [("op", .str "publish"), ("ino", .num ino)]
  | .abandon ino => .obj [("op", .str "abandon"), ("ino", .num ino)]
  | .observe => .obj [("op", .str "observe")]
  | .drain => .obj [("op", .str "drain")]
  | .ack => .obj [("op", .str "ack")]
  | .late => .obj [("op", .str "late")]
  | .close => .obj [("op", .str "close")]
  | .abort => .obj [("op", .str "abort")]

/-- Inodes in ascending order. -/
def inodesJson (inodes : List Nat) : Json := .arr (inodes.mergeSort.map .num)

def sweepRows : List Json :=
  sweepTraces.map fun ops => Id.run do
    let mut s := Pages.empty
    let mut steps := []
    for op in ops do
      let (t, out) := pageStep sweepCap s op
      steps := steps ++ [Json.obj [("step", opJson op), ("errno", .num out.errno),
        ("sent", inodesJson out.sent), ("whole", inodesJson out.whole),
        ("cancelled", inodesJson out.cancelled), ("armed", .bool t.armed),
        ("closed", .bool t.closed), ("changed", .bool t.changed), ("late", .bool t.late),
        ("aborted", .bool t.aborted), ("flights", inodesJson t.flights),
        ("recorded", inodesJson t.recorded), ("pending", inodesJson t.pending),
        ("resident", inodesJson t.resident)]]
      s := t
    return .arr steps

/-- Delayed ticks (ms): a late acknowledgement, then a missed deadline after a grant
change, with the whole-inode invalidations applied before the abort. -/
def delayedTicks : List Tick :=
  [{ drain := 100, done := 130, acked := true, applied := true },
   { drain := 230, done := 330, acked := false, applied := true }]

def delayedFills : List (Nat × Nat × Bool) :=
  [(7, 0, true), (8, 100, true), (9, 120, true), (7, 250, false)]

/-- Ticks, fills, and the pages resident at each sample time (ms). -/
def delayedJson (ticks : List Tick) (fills : List (Nat × Nat × Bool)) (samples : List Nat) :
    Json :=
  .obj [("ticks", .arr (ticks.map fun k =>
      .obj [("drain_ms", .num k.drain), ("done_ms", .num k.done), ("acked", .bool k.acked),
        ("applied", .bool k.applied)])),
    ("fills", .arr (fills.map fun (ino, d, live) =>
      .obj [("ino", .num ino), ("t_ms", .num d), ("live", .bool live)])),
    ("samples", .arr (samples.map fun t =>
      .obj [("t_ms", .num t),
        ("resident", .arr ((residentAfter ticks t fills).map fun (ino, d) =>
          .arr [.num ino, .num d]))]))]

def receiptRows : List Json :=
  [true, false].flatMap fun read =>
    [true, false].flatMap fun write =>
      [some (42, 4096), none].map fun headAndSize =>
        let metadata := match headAndSize with
          | some (head, size) => Json.obj [("head", .num head), ("size", .num size)]
          | none => .null
        let errno := match receipt read write headAndSize with
          | .ok _ => 0
          | .error e => e
        Json.obj [("read", .bool read), ("write", .bool write),
          ("head_and_size", metadata), ("errno", .num errno)]

def releaseRows : List Json :=
  [true, false].flatMap fun admitted =>
    [true, false].flatMap fun leaseUsable =>
      [true, false].flatMap fun live =>
        [true, false].map fun identityMatches =>
          let errno := match release .read admitted leaseUsable live identityMatches [1] with
            | .ok _ => 0
            | .error e => e
          Json.obj [("admitted", .bool admitted), ("lease_usable", .bool leaseUsable),
            ("live", .bool live), ("identity_matches", .bool identityMatches), ("errno", .num errno)]

def cacheGuardRows : List Json :=
  [true, false].flatMap fun native =>
    [true, false].flatMap fun cacheOff =>
      [true, false].flatMap fun revocable =>
        [true, false].flatMap fun writable =>
          [true, false].map fun fork =>
            Json.obj [("native", .bool native), ("cache_off", .bool cacheOff),
              ("revocable", .bool revocable), ("writable", .bool writable), ("fork", .bool fork),
              ("strict", .bool (strictGuard native cacheOff revocable writable fork))]

def workspaceHeadRows : List Json :=
  [true, false].flatMap fun read =>
    [true, false].flatMap fun write =>
      [true, false].map fun committed =>
        let head := some (1, 2, if committed then some 3 else none)
        let errno := match workspaceHead read write head with | .ok _ => 0 | .error e => e
        Json.obj [("read", .bool read), ("write", .bool write), ("committed", .bool committed),
          ("errno", .num errno)]

def forkReservationRows : List Json :=
  [true, false].flatMap fun read =>
    [true, false].flatMap fun write =>
      [("parent", ForkReceiptPath.parent), ("basis", ForkReceiptPath.basis)].flatMap fun (name, path) =>
        [true, false].map fun receiptExists =>
          let outcome := match reserveFork read write path receiptExists none 1 with
            | .reserved _ => "reserved"
            | .denied => "denied"
            | .gone => "gone"
          Json.obj [("read", .bool read), ("write", .bool write), ("receipt_path", .str name),
            ("receipt_exists", .bool receiptExists), ("outcome", .str outcome)]

/-! ## Online resource and peer admission

The model admits a single read output, a control request, or a serialized spool
append. The Bao verifier supplies the integrity and extent decisions. A spool
measurement is the sum of existing layers under the workspace lock. -/

def checkedRangeReply (requested cap : Nat) (verified sameExtent live : Bool)
    (bytes : List UInt8) : Except Nat (List UInt8) :=
  if requested > cap then .error 12 -- Linux ENOMEM
  else if !live then dataReply .read false bytes -- Linux EACCES
  else if !verified || !sameExtent then .error 5 -- Linux EIO
  else dataReply .read true bytes

theorem checked_range_bounded_and_verified (requested cap : Nat)
    (verified sameExtent live : Bool) (bytes out : List UInt8)
    (h : checkedRangeReply requested cap verified sameExtent live bytes = .ok out) :
    requested ≤ cap ∧ verified = true ∧ sameExtent = true ∧ live = true ∧ out = bytes := by
  unfold checkedRangeReply dataReply at h
  split at h
  · simp at h
  · split at h
    · simp at h
    · split at h <;> simp_all [Nat.not_lt]

theorem checked_range_over_cap_returns_enomem (requested cap : Nat)
    (verified sameExtent live : Bool) (bytes : List UInt8)
    (hover : cap < requested) :
    checkedRangeReply requested cap verified sameExtent live bytes = .error 12 := by
  simp [checkedRangeReply, hover]

theorem checked_range_denied_returns_eacces (requested cap : Nat)
    (verified sameExtent : Bool) (bytes : List UInt8)
    (hcap : requested ≤ cap) :
    checkedRangeReply requested cap verified sameExtent false bytes = .error 13 := by
  simp [checkedRangeReply, dataReply, Nat.not_lt_of_ge hcap]

theorem checked_range_integrity_or_extent_returns_eio (requested cap : Nat)
    (verified sameExtent : Bool) (bytes : List UInt8)
    (hcap : requested ≤ cap) (hbad : verified = false ∨ sameExtent = false) :
    checkedRangeReply requested cap verified sameExtent true bytes = .error 5 := by
  unfold checkedRangeReply
  simp [Nat.not_lt_of_ge hcap]
  rcases hbad with rfl | rfl <;> simp

def checkedRangeRows : List Json :=
  [(true, 4, 4), (false, 5, 4)].flatMap fun (withinCap, requested, cap) =>
    [true, false].flatMap fun verified =>
      [true, false].flatMap fun sameExtent =>
        [true, false].map fun live =>
          let errno := errnoOf (checkedRangeReply requested cap verified sameExtent live [1])
          Json.obj [("within_cap", .bool withinCap), ("verified", .bool verified),
            ("same_extent", .bool sameExtent), ("live", .bool live),
            ("errno", .num errno)]

def peerMayReceive (owner connectionUid packetUid : Nat) (rootMatches : Bool) : Bool :=
  (owner == connectionUid) && (owner == packetUid) && rootMatches

theorem peer_requires_both_uids_and_root (owner connectionUid packetUid : Nat)
    (rootMatches : Bool) (h : peerMayReceive owner connectionUid packetUid rootMatches = true) :
    owner = connectionUid ∧ owner = packetUid ∧ rootMatches = true := by
  simpa [peerMayReceive, and_assoc] using h

def spoolAppend (used additional cap : Nat) : Option Nat :=
  if used + additional ≤ cap then some (used + additional) else none

theorem spool_admitted_within_cap (used additional cap next : Nat)
    (h : spoolAppend used additional cap = some next) :
    next = used + additional ∧ next ≤ cap := by
  unfold spoolAppend at h
  split at h <;> simp_all

theorem spool_excess_preserves_usage (used additional cap : Nat)
    (h : cap < used + additional) :
    (spoolAppend used additional cap).getD used = used := by
  simp [spoolAppend, Nat.not_le_of_lt h]

def spoolRows : List Json :=
  [(0, 1, 0), (0, 1, 1), (3, 2, 5), (3, 3, 5), (5, 1, 4), (1, 2, 7)].map
    fun (used, additional, cap) =>
      Json.obj [("used", .num used), ("additional", .num additional), ("cap", .num cap),
        ("admitted", .bool (spoolAppend used additional cap).isSome),
        ("next", .num ((spoolAppend used additional cap).getD used))]

def document (_depth : Nat) : Json :=
  .obj [("ticket", .arr ticketRows), ("data", .arr dataRows),
    ("native_read", .arr nativeReadRows), ("page_sweep", .arr sweepRows),
    ("page_sweep_capacity", .num sweepCap), ("page_sweep_ms", .num 100),
    ("sweep_deadline_ms", .num 100),
    ("page_residency_delayed",
      delayedJson delayedTicks delayedFills [0, 120, 129, 130, 229, 329, 330]),
    ("page_residency_abort", delayedJson abortTicks abortFills [0, 150, 199, 200, 300]),
    ("receipt", .arr receiptRows),
    ("release", .arr releaseRows), ("cache_guard", .arr cacheGuardRows),
    ("workspace_head", .arr workspaceHeadRows), ("fork_reservation", .arr forkReservationRows),
    ("checked_range", .arr checkedRangeRows),
    ("spool_admission", .arr spoolRows)]

end RevocationDelivery
