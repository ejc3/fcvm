/-!
# The director of the moves demo

One VM, two hosts that can run it, and a director that looks at both and then has one of them do
one thing (docs/fleet/moves.md). Commands travel over ssh: one that was sent may arrive late, after
the director has given it up or was started again, or never. A host works on after its connection
is gone. A machine may die at any time, and an empty one takes its place.
-/

namespace Director

/-! ## What the director decides -/

/-- What a host says of itself. `vm` is a VM that runs and that nobody is saving. `busy` is a VM that
starts or is being saved. `saved` are its snapshots by number, and `base` is the one that new VMs
start from. -/
structure Found where
  vm : Bool := false
  busy : Bool := false
  saved : List Nat := []
  base : Bool := true
  deriving DecidableEq, Repr

inductive Decision
  | here (host : Bool)
  | wait
  | restore (tag : Nat) (host : Bool)
  | anew (host : Bool)
  deriving DecidableEq, Repr

/-- Where a VM may be started, the preferred host first. -/
def able (found : Bool → Option Found) (prefer : Bool) : List Bool :=
  [prefer, !prefer].filter fun h => (found h).any (·.base)

/-- The newest snapshot, on whichever host it is. -/
def newest (found : Bool → Option Found) : Option Nat :=
  ([false, true].flatMap fun h => (found h).elim [] (·.saved)).max?

/-- The hosts that have it and have not tried it. -/
def untried (found : Bool → Option Found) (spent : List (Nat × Bool)) (tag : Nat) (h : Bool) : Bool :=
  (found h).any (·.saved.contains tag) && !spent.contains (tag, h)

/-- What to start, and where, if there is no VM. -/
def start (found : Bool → Option Found) (spent : List (Nat × Bool)) (prefer : Bool) : Decision :=
  match (newest found).bind fun tag => [false, true].find? (untried found spent tag) |>.map fun _ => tag with
  | some tag => match (able found prefer).find? (untried found spent tag) with
    | some h => .restore tag h
    -- It is on a host that cannot start it now.
    | none => .wait
  | none => match able found prefer with
    | h :: _ => .anew h
    | [] => .wait

def runs (found : Bool → Option Found) (h : Bool) : Bool := (found h).any fun f => f.vm && !f.busy
def empty (found : Bool → Option Found) (h : Bool) : Bool := (found h).any fun f => !f.vm && !f.busy

/-- From both answers, the snapshots that were tried on a host without success, and the host where
the VM should go. -/
def decide (found : Bool → Option Found) (spent : List (Nat × Bool)) (prefer : Bool) : Decision :=
  if runs found false then .here false
  else if runs found true then .here true
  else if empty found false && empty found true then start found spent prefer
  else .wait

/-! ## The machines, the wire, and everybody's steps -/

/-- The rules a counterexample drops one at a time (`Breaks.lean`). All true is the design. -/
structure Rules where
  /-- The director starts a VM only when both hosts have answered its last look. -/
  both : Bool := true
  /-- A host does only what follows from the last look it answered. -/
  last : Bool := true
  /-- After one look the director has one thing done. -/
  once : Bool := true
  /-- A host says that it has a VM from the moment that it starts one. -/
  starting : Bool := true
  /-- A host says that it is busy until a VM that is being saved is a snapshot. -/
  saving : Bool := true

def asDesigned : Rules := {}

structure Host where
  /-- The process of a VM, from its start to its end. -/
  vm : Bool := false
  /-- Its guest runs. -/
  ready : Bool := false
  /-- `snapshot create` is at work. It goes on when the VM has ended, until the snapshot is there. -/
  saving : Bool := false
  /-- The last look that it answered. -/
  look : Nat := 0
  deriving DecidableEq, Repr

/-- It has a VM, or what will be one again. -/
def Host.holds (h : Host) : Bool := h.vm || h.saving

/-- What the host says: that it has nothing. -/
def Host.saysEmpty (r : Rules) (h : Host) : Bool :=
  !((h.vm && (h.ready || r.starting)) || (h.saving && r.saving))

/-- `up` starts a VM, from a snapshot or anew: for how many there are it is the same. -/
inductive Work | up | save
  deriving DecidableEq, Repr

structure Command where
  host : Bool
  look : Nat
  work : Work
  deriving DecidableEq, Repr

structure State where
  hosts : Bool → Host := fun _ => {}
  /-- Looks are counted from 1, over every director there has been. -/
  look : Nat := 0
  /-- Questions that have not arrived. -/
  asked : Bool → Nat → Bool := fun _ _ => false
  /-- Commands that have not arrived. -/
  wire : Command → Bool := fun _ => false
  /-- To its last look: that the host has nothing, or that it has something. -/
  answers : Bool → Option Bool := fun _ => none
  /-- It has had something done since its last look. -/
  acted : Bool := false

def init : State := {}

def State.set (s : State) (h : Bool) (to : Host) : State :=
  { s with hosts := fun x => if x = h then to else s.hosts x }

/-- A command arrives once. -/
def State.take (s : State) (c : Command) : State :=
  { s with wire := fun x => x != c && s.wire x }

inductive Step (r : Rules) : State → State → Prop
  /-- The director, or one that was started in its place, looks. -/
  | looks (s) : Step r s { s with
      look := s.look + 1, answers := fun _ => none, acted := false,
      asked := fun h l => l == s.look + 1 || s.asked h l }
  /-- A host answers, perhaps to nobody. -/
  | answers {s} {h l} (told : Bool) (asked : s.asked h l) : Step r s
      { s.set h { s.hosts h with look := l } with
        asked := fun x y => !(x == h && y == l) && s.asked x y
        answers := fun x =>
          if x = h ∧ l = s.look ∧ told then some ((s.hosts h).saysEmpty r) else s.answers x }
  /-- The director has a host start a VM. -/
  | starts {s} (h : Bool) (free : r.once → s.acted = false)
      (empty : s.answers h = some true) (other : r.both → s.answers (!h) = some true)
      (none : s.answers (!h) ≠ some false) : Step r s
      { s with acted := true, wire := fun c => c == ⟨h, s.look, .up⟩ || s.wire c }
  /-- The director has the host of the VM save it. -/
  | saves {s} (h : Bool) (free : r.once → s.acted = false) (has : s.answers h = some false) :
      Step r s { s with acted := true, wire := fun c => c == ⟨h, s.look, .save⟩ || s.wire c }
  /-- A command arrives that the host no longer heeds, or that is lost on the way. -/
  | refuses {s} {c} (sent : s.wire c) : Step r s (s.take c)
  | ups {s} {h l} (sent : s.wire ⟨h, l, .up⟩) (heeds : r.last → (s.hosts h).look = l) :
      Step r s ((s.take ⟨h, l, .up⟩).set h { s.hosts h with vm := true, ready := false })
  | begins {s} {h l} (sent : s.wire ⟨h, l, .save⟩) (heeds : r.last → (s.hosts h).look = l)
      (vm : (s.hosts h).vm) : Step r s ((s.take ⟨h, l, .save⟩).set h { s.hosts h with saving := true })
  | runs {s} {h} (vm : (s.hosts h).vm) : Step r s (s.set h { s.hosts h with ready := true })
  /-- A VM ends: it crashed, was refused by the proxies, or is being saved. -/
  | ends {s} {h} : Step r s (s.set h { s.hosts h with vm := false, ready := false })
  /-- The snapshot is there, or has failed. -/
  | saved {s} {h} : Step r s (s.set h { s.hosts h with saving := false })
  /-- A machine dies, with all that was on its way to it. Its successor has nothing. -/
  | dies {s} {h} : Step r s { s.set h {} with
      asked := fun x l => x != h && s.asked x l
      wire := fun c => c.host != h && s.wire c }

inductive Reachable (r : Rules) : State → Prop
  | refl : Reachable r init
  | tail {s t} : Reachable r s → Step r s t → Reachable r t

/-- One VM at most, whether it starts, runs or is being saved. -/
def Good (s : State) : Prop := ¬ ((s.hosts false).holds ∧ (s.hosts true).holds)

end Director
