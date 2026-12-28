------------------------------ MODULE SearchSegments ------------------------------
(* Appends, deletes, moves and merges of an index of immutable segments.           *)
(*                                                                                 *)
(* `log` is the caller's ordered history. `Replay` applies it to a plain map and   *)
(* is the specification. A root holds a position and a list of segments, and must  *)
(* answer as `Replay` does at its position (`Exact`).                              *)
(*                                                                                 *)
(* - A segment is [docs, dead]: its documents never change, and `dead` holds the   *)
(*   numbers of the deleted ones. Segments are values: two with equal documents    *)
(*   are the same block, as in a content-addressed store.                          *)
(* - Writers and mergers read the head, work for as long as they like, and publish *)
(*   by compare-and-swap. `fresh[p]` says that the head has not moved since p read *)
(*   it, which is what comparing a version that is never reused decides.           *)
(* - A crash is a process that takes no more steps. Safety covers it.              *)
(* - `aud` is any exact term that callers filter by. The index gives it no meaning.*)
EXTENDS Naturals, Sequences, FiniteSets, TLC

CONSTANTS
    Ids, Texts, Auds,       \* finite sets of model values
    MaxLog,                 \* length of the history
    Writers, Mergers,       \* process names
    Fence,                  \* publish only if the head has not moved
    Rebase,                 \* "carry" | "forget" | "base": the later deletes and segments a merge keeps
    Match,                  \* "covered" | "content": how a merge finds its inputs
    MoveReads,              \* "base" | "older": the root a move copies documents from
    Shrink                  \* a merge must remove a segment or a deleted document

VARIABLES
    log,        \* operations so far
    head,       \* the published root: [pos, segs]
    older,      \* some root published earlier, which a slow reader may still hold
    fresh,      \* process -> has the head stayed still since it read it?
    next,       \* writer -> the root it will publish, or None
    merge,      \* merger -> [inputs, docs, others]: a finished merge, or None
    rebased     \* merger -> the root it will publish, or None

vars == <<log, head, older, fresh, next, merge, rebased>>
None == [none |-> TRUE]
Procs == Writers \cup Mergers
Doc == [id : Ids, text : Texts, aud : Auds]

(* ---------------------------- The specification ------------------------------- *)

\* All ids belong to one subject, so a move changes every document's audience.
Ops ==      [op : {"put"},    ids : SUBSET Ids \ {{}}, text : Texts, aud : Auds]
       \cup [op : {"delete"}, ids : {{i} : i \in Ids}]
       \cup [op : {"move"},   aud : Auds]

Put(o) == {[id |-> i, text |-> o.text, aud |-> o.aud] : i \in o.ids}

Apply(docs, o) ==
    CASE o.op = "put"    -> {d \in docs : d.id \notin o.ids} \cup Put(o)
      [] o.op = "delete" -> {d \in docs : d.id \notin o.ids}
      [] o.op = "move"   -> {[d EXCEPT !.aud = o.aud] : d \in docs}

RECURSIVE Replay(_)
Replay(n) == IF n = 0 THEN {} ELSE Apply(Replay(n - 1), log[n])

(* ---------------------------------- Roots -------------------------------------- *)

Numbers(s) == DOMAIN s.docs
AliveAt(s) == Numbers(s) \ s.dead
Alive(root) == {<<i, n>> \in (1..Len(root.segs)) \X (1..(Cardinality(Ids) * MaxLog)) :
                    n \in AliveAt(root.segs[i])}
At(root, a) == root.segs[a[1]].docs[a[2]]
Live(root) == {At(root, a) : a \in Alive(root)}

RECURSIVE Listed(_)
\* A set of documents in some fixed order.
Listed(set) == IF set = {} THEN <<>>
               ELSE LET d == CHOOSE d \in set : TRUE IN <<d>> \o Listed(set \ {d})

RECURSIVE Concat(_)
Concat(ss) == IF ss = <<>> THEN <<>> ELSE Head(ss) \o Concat(Tail(ss))

\* `append`: mark the replaced and deleted documents, then add at most one segment. It keeps
\* segments with nothing left alive: only merges remove segments, so an input that is missing
\* was taken by another merge.
Append1(root, gone, adds) ==
    LET marked == [i \in DOMAIN root.segs |->
                    [root.segs[i] EXCEPT !.dead =
                        @ \cup {n \in Numbers(root.segs[i]) : root.segs[i].docs[n].id \in gone}]]
        new == IF adds = {} THEN <<>> ELSE <<[docs |-> Listed(adds), dead |-> {}]>>
    IN [pos |-> root.pos + 1, segs |-> marked \o new]

(* ---------------------------------- Merges ------------------------------------- *)

Pruned(segs) == SelectSeq(segs, LAMBDA s : AliveAt(s) # {})

\* The live documents of one segment, in order.
Kept(s) == LET RECURSIVE From(_)
               From(n) == IF n > Len(s.docs) THEN <<>>
                          ELSE (IF n \in s.dead THEN <<>> ELSE <<s.docs[n]>>) \o From(n + 1)
           IN From(1)

\* Where a document that was live in input i ends up in the merged segment.
Rank(inputs, i, n) ==
    LET before == [j \in 1..(i - 1) |-> Cardinality(AliveAt(inputs[j]))]
        RECURSIVE Sum(_)
        Sum(j) == IF j = 0 THEN 0 ELSE before[j] + Sum(j - 1)
    IN Sum(i - 1) + Cardinality({m \in AliveAt(inputs[i]) : m <= n})

\* Is segment s of the newer root this input, perhaps with more deletes?
IsInput(input, s) == /\ s.docs = input.docs
                     /\ Match = "covered" => input.dead \subseteq s.dead

RECURSIVE Find(_, _, _)
\* The first unused segment for each input in turn, or <<>> if one is gone.
Find(segs, inputs, used) ==
    IF inputs = <<>> THEN used
    ELSE LET ok == {i \in DOMAIN segs : IsInput(Head(inputs), segs[i])
                                        /\ \A k \in DOMAIN used : used[k] # i}
         IN IF ok = {} THEN <<>>
            ELSE Find(segs, Tail(inputs), Append(used, CHOOSE i \in ok : \A j \in ok : i <= j))

\* `Merge::apply`: swap the inputs for the output and keep everything else.
Rebased(m, root) ==
    LET at == Find(root.segs, m.inputs, <<>>) IN
    IF at = <<>> THEN None
    ELSE LET late == {Rank(m.inputs, i, n) :
                        <<i, n>> \in {p \in (DOMAIN at) \X (1..(Cardinality(Ids) * MaxLog)) :
                            /\ p[2] \in AliveAt(m.inputs[p[1]])
                            /\ p[2] \in root.segs[at[p[1]]].dead}}
             out == [docs |-> m.docs, dead |-> IF Rebase = "carry" THEN late ELSE {}]
             rest == [i \in DOMAIN root.segs |->
                        IF \E k \in DOMAIN at : at[k] = i
                        THEN [docs |-> <<>>, dead |-> {}] ELSE root.segs[i]]
                      kept == IF Rebase = "base" THEN m.others ELSE rest
         IN [pos |-> root.pos, segs |-> Pruned(kept \o <<out>>)]

(* ---------------------------------- Actions ------------------------------------ *)

Init == /\ log = <<>>
        /\ head = [pos |-> 0, segs |-> <<>>] /\ older = head
        /\ fresh = [p \in Procs |-> FALSE]
        /\ next = [w \in Writers |-> None]
        /\ merge = [m \in Mergers |-> None] /\ rebased = [m \in Mergers |-> None]

Emit == /\ Len(log) < MaxLog
        /\ \E o \in Ops : log' = Append(log, o)
        /\ UNCHANGED <<head, older, fresh, next, merge, rebased>>

\* Read the head and prepare the next operation on it. A writer that lost starts here again.
Prepare(w) ==
    /\ next[w] = None /\ head.pos < Len(log)
    /\ LET o == log[head.pos + 1] IN
       \E source \in IF o.op = "move" /\ MoveReads = "older" THEN {head, older} ELSE {head} :
         LET moved == {[d EXCEPT !.aud = o.aud] : d \in Live(source)}
             adds == CASE o.op = "put" -> Put(o) [] o.op = "move" -> moved [] OTHER -> {}
             gone == IF o.op = "move" THEN Ids ELSE o.ids
         IN next' = [next EXCEPT ![w] = Append1(head, gone, adds)]
    /\ fresh' = [fresh EXCEPT ![w] = TRUE]
    /\ UNCHANGED <<log, head, older, merge, rebased>>

Swap(root) == /\ older' \in (IF MoveReads = "older" THEN {older, head} ELSE {older})
              /\ head' = root /\ fresh' = [p \in Procs |-> FALSE]

Publish(w) ==
    /\ next[w] # None /\ next' = [next EXCEPT ![w] = None]
    /\ IF Fence => fresh[w] THEN Swap(next[w]) ELSE UNCHANGED <<head, older, fresh>>
    /\ UNCHANGED <<log, merge, rebased>>

\* Any choice of segments, so the result holds for every compaction policy.
Merge(m) ==
    /\ merge[m] = None
    /\ \E chosen \in SUBSET DOMAIN head.segs \ {{}} :
         LET Pick(set) == LET at == SelectSeq([i \in DOMAIN head.segs |-> i], LAMBDA i : i \in set)
                          IN [k \in DOMAIN at |-> head.segs[at[k]]]
             inputs == Pick(chosen)
         IN /\ Shrink => Cardinality(chosen) > 1 \/ \E i \in chosen : head.segs[i].dead # {}
            /\ merge' = [merge EXCEPT ![m] =
                 [inputs |-> inputs, docs |-> Concat([i \in DOMAIN inputs |-> Kept(inputs[i])]),
                  others |-> IF Rebase = "base" THEN Pick(DOMAIN head.segs \ chosen) ELSE <<>>]]
    /\ UNCHANGED <<log, head, older, fresh, next, rebased>>

\* Read the head again, however far it has moved, and edit its list of segments.
Meet(m) ==
    /\ merge[m] # None /\ ~fresh[m]
    /\ LET r == Rebased(merge[m], head) IN
       IF r = None
       THEN /\ merge' = [merge EXCEPT ![m] = None] /\ rebased' = [rebased EXCEPT ![m] = None]
            /\ UNCHANGED fresh
       ELSE /\ rebased' = [rebased EXCEPT ![m] = r] /\ fresh' = [fresh EXCEPT ![m] = TRUE]
            /\ UNCHANGED merge
    /\ UNCHANGED <<log, head, older, next>>

\* A lost swap leaves the merge in hand: `fresh` is false, so `Meet` runs again.
PublishMerge(m) ==
    /\ merge[m] # None /\ rebased[m] # None /\ (Fence => fresh[m])
    /\ Swap(rebased[m])
    /\ merge' = [merge EXCEPT ![m] = None] /\ rebased' = [rebased EXCEPT ![m] = None]
    /\ UNCHANGED <<log, next>>

Done == /\ Len(log) = MaxLog /\ head.pos = MaxLog /\ UNCHANGED vars

Next == \/ Emit \/ Done
        \/ \E w \in Writers : Prepare(w) \/ Publish(w)
        \/ \E m \in Mergers : Merge(m) \/ Meet(m) \/ PublishMerge(m)

Fair == /\ WF_vars(Emit)
        /\ \A w \in Writers : WF_vars(Prepare(w)) /\ WF_vars(Publish(w))
        /\ \A m \in Mergers : WF_vars(Meet(m)) /\ WF_vars(PublishMerge(m))
Safety == Init /\ [][Next]_vars
Spec == Safety /\ Fair

(* --------------------------------- Properties ---------------------------------- *)

\* The published root answers as the log does, and holds each document once.
Exact == /\ Live(head) = Replay(head.pos)
         /\ Cardinality(Alive(head)) = Cardinality(Live(head))
\* A merge is only ever lost to another merge, however many appends it met.
Lands == Cardinality(Mergers) = 1 =>
            \A m \in Mergers : merge[m] # None => Rebased(merge[m], head) # None
Forward == [][head'.pos >= head.pos]_vars
\* Merges never keep the log from being indexed.
CatchesUp == <>(head.pos = MaxLog)

\* Only processes: `Listed` picks an order of documents, which a permutation would change.
Symmetry == Permutations(Writers) \cup Permutations(Mergers)
===================================================================================
