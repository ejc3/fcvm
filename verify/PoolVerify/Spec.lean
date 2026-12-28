/-!
# The network pool's bookkeeping

`src/netpool/slots.rs` (the table) and the rules by which `src/netpool/server.rs` drives it. The
table half below (`State.startBuild` to `State.destroyed`, without their wakes) is compared with
the Rust `Table` by `table.txt`; the rest is the server.

The server runs on one thread, so each step is what it does between two awaits.

Not modelled: the pool stopping, the lessee's grant, epochs as numbers (a rekey is `rekey` for the
ready namespaces and `fail` for the others), and time (a claim's 500 ms bound is `giveUp`).
-/

namespace Pool

/-- `slots::State`. -/
inductive St
  | idle | building | ready | leased (lease : Nat) | resetting | destroying
  deriving DecidableEq, Repr

structure Slot where
  st : St := .idle
  /-- A tenant has had the namespace since it was last built or reset and verified. Not in the
  Rust: it is what "never a dirty one" is about. -/
  dirty : Bool := false
  /-- The slot's task is idle and waits in `may_build` for `lent`. -/
  parked : Bool := false
  deriving DecidableEq, Repr

structure State where
  slots : List Slot
  /-- `Table::ready`: the ready namespaces, the one ready longest first. -/
  queue : List Nat := []
  nextLease : Nat := 1
  waiting : Nat := 0
  keep : Nat
  /-- A wake of `Pool::lent` that no idle slot has taken yet. -/
  permit : Bool := false
  /-- A wake of `Pool::freed` that no waiting claim has acted on yet. -/
  woken : Bool := false
  deriving DecidableEq, Repr

/-- The rules a counterexample drops one at a time (`Breaks.lean`). All true is the code. -/
structure Rules where
  /-- A returned namespace is reset and verified before it is ready. -/
  resetFirst : Bool := true
  /-- A slot that starts a build wakes the next while another is wanted (`may_build`). -/
  rearm : Bool := true
  /-- A returned namespace past twice what is kept free is destroyed (`SURPLUS`). -/
  surplus : Bool := true

def asWritten : Rules := {}

def init (n keep : Nat) : State := { slots := List.replicate n {}, keep }

def isReady (x : Slot) : Bool := x.st == .ready
def isResetting (x : Slot) : Bool := x.st == .resetting
def isLeased (x : Slot) : Bool := match x.st with | .leased _ => true | _ => false
/-- `Counts::supply`: free or about to be. -/
def isSupply (x : Slot) : Bool :=
  match x.st with | .building | .ready | .resetting => true | _ => false

namespace State

def supply (s : State) : Nat := s.slots.countP isSupply
def leased (s : State) : Nat := s.slots.countP isLeased

/-- `Table::wants_a_build`. -/
def wantsBuild (s : State) : Bool := decide (s.supply < s.keep)
/-- `Table::has_too_many`. -/
def tooMany (s : State) : Bool := decide (s.supply > 2 * s.keep)

def put (s : State) (i : Nat) (x : Slot) : State := { s with slots := s.slots.set i x }

/-- `Table::start_build`. -/
def startBuild (s : State) (i : Nat) : Option State :=
  match s.slots[i]? with
  | some x =>
    if x.st = .idle ∧ s.wantsBuild then some (s.put i { x with st := .building, parked := false })
    else none
  | none => none

/-- Put slot `i`, which is `x`, at the back of the ready queue. -/
def queued (s : State) (i : Nat) (x : Slot) : State :=
  { s.put i { x with st := .ready } with queue := s.queue ++ [i] }

/-- `Table::built`: a fresh namespace. -/
def built (s : State) (i : Nat) : Option State :=
  match s.slots[i]? with
  | some x => if x.st = .building then some (s.queued i { x with dirty := false }) else none
  | none => none

/-- `Table::claim`: the namespace ready longest, if one is. -/
def claim (s : State) : Option State :=
  match s.queue with
  | i :: rest =>
    match s.slots[i]? with
    | some x =>
      if x.st = .ready then
        some { s.put i { x with st := .leased s.nextLease, dirty := true } with
          queue := rest, nextLease := s.nextLease + 1 }
      else none
    | none => none
  | [] => none

/-- `Table::wait` admits one more waiting claim. -/
def room (s : State) : Bool :=
  decide (s.waiting < s.slots.countP isReady + s.slots.countP isResetting)

/-- `Table::released`: refused for any lease but the one the slot has. -/
def released (s : State) (i l : Nat) : Option State :=
  match s.slots[i]? with
  | some x => if x.st = .leased l then some (s.put i { x with st := .resetting }) else none
  | none => none

/-- `Table::reset_done`. -/
def resetDone (s : State) (i : Nat) : Option State :=
  match s.slots[i]? with
  | some x => if x.st = .resetting then some (s.queued i { x with dirty := false }) else none
  | none => none

/-- `Table::condemn`. -/
def condemn (s : State) (i : Nat) : Option State :=
  match s.slots[i]? with
  | some x =>
    if x.st = .idle ∨ x.st = .destroying then none
    else some { s.put i { x with st := .destroying } with queue := s.queue.erase i }
  | none => none

def condemnSlot (x : Slot) : Slot := if x.st = .ready then { x with st := .destroying } else x

/-- `Table::condemn_ready`. -/
def condemnReady (s : State) : State :=
  { s with slots := s.slots.map condemnSlot, queue := [] }

/-- `Table::destroyed`. The slot's task goes back to `may_build`, which tries at once. -/
def destroyed (s : State) (i : Nat) : Option State :=
  match s.slots[i]? with
  | some x =>
    if x.st = .destroying then some (s.put i { x with st := .idle, parked := false }) else none
  | none => none

end State

open State

inductive Event
  /-- One pass of `may_build`'s loop for slot `i`. -/
  | tryBuild (i : Nat)
  /-- A build finishes. One that fails leaves the slot `building` and is tried again. -/
  | buildOk (i : Nat)
  /-- A claim arrives: served, counted as waiting, or refused. -/
  | claimArrive
  /-- A waiting claim acts on a wake of `freed`. -/
  | wake
  /-- A waiting claim's bound passes, or its claimer leaves. -/
  | giveUp
  /-- Lease `l` of slot `i` ends. -/
  | release (i l : Nat)
  | resetOk (i : Nat)
  /-- The namespace is not to be lent again: it died, or its reset or grant failed. -/
  | fail (i : Nat)
  /-- The host changed. -/
  | rekey
  | destroyed (i : Nat)
  deriving DecidableEq, Repr

/-- The pool's own work, which needs nothing from outside it. -/
def Event.own : Event → Bool
  | .tryBuild _ | .buildOk _ | .resetOk _ | .destroyed _ | .wake => true
  | _ => false

/-- `Pool::claim`: lend, and wake an idle slot to build another. -/
def lend (s : State) : Option State := s.claim.map fun t => { t with permit := true }

/-- `Pool::wake_a_claim`, after a namespace became ready. -/
def wakeClaim (s : State) : State := { s with woken := s.woken || decide (0 < s.waiting) }

def step (r : Rules) (s : State) : Event → Option State
  | .tryBuild i =>
    match s.slots[i]? with
    | some x =>
      if x.st = .idle ∧ (x.parked = true → s.permit = true) then
        let s1 := { s with permit := if x.parked then false else s.permit }
        match s1.startBuild i with
        | some t => some { t with permit := t.permit || (r.rearm && t.wantsBuild) }
        | none => some (s1.put i { x with parked := true })
      else none
    | none => none
  | .buildOk i => (s.built i).map wakeClaim
  | .claimArrive =>
    if s.waiting = 0 ∧ s.queue ≠ [] then lend s
    else if s.room then some { s with waiting := s.waiting + 1 }
    else some s
  | .wake =>
    if s.woken = false then none
    else if s.waiting = 0 then some { s with woken := false }
    else
      match lend s with
      | some t =>
        some { t with waiting := s.waiting - 1
                      woken := decide (0 < s.waiting - 1) && !t.queue.isEmpty }
      | none => some { s with woken := false }
  | .giveUp =>
    if s.waiting = 0 then none
    else some { s with waiting := s.waiting - 1
                       woken := decide (0 < s.waiting - 1) && !s.queue.isEmpty }
  | .release i l =>
    match s.released i l with
    | some t =>
      if r.surplus && t.tooMany then t.condemn i
      else if r.resetFirst then some t
      else (t.slots[i]?).map fun x => wakeClaim (t.queued i x)
    | none => none
  | .resetOk i => (s.resetDone i).map wakeClaim
  | .fail i =>
    match s.slots[i]? with
    | some x => if x.st = .building then none else s.condemn i
    | none => none
  | .rekey => some s.condemnReady
  | .destroyed i => s.destroyed i

/-- The states any order of events reaches from a pool that has built nothing. -/
inductive Reachable (r : Rules) (n keep : Nat) : State → Prop
  | init : Reachable r n keep (init n keep)
  | step {s t : State} (e : Event) : Reachable r n keep s → step r s e = some t →
      Reachable r n keep t

def run (r : Rules) : State → List Event → Option State
  | s, [] => some s
  | s, e :: es => (step r s e).bind fun t => run r t es

end Pool
