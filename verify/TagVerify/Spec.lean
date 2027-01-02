/-!
What a snapshot's tag names while snapshots are made under it. `replace_dir`, `publish_snapshot_dir` and
`create_snapshot_core` in `src/commands/common.rs`, `SnapshotStagingRecord` and `undo_snapshot_staging` in `src/reclaim.rs`.
-/

namespace Tag

/-- The rules that the design rests on. Off, each has a run in `Breaks.lean` that ends badly. -/
structure Rules where
  /-- A new snapshot and the one that it replaces trade names in one step. -/
  swaps : Bool := true
  /-- A create records its staging directory before it makes it. -/
  recordsFirst : Bool := true
  /-- The sweep removes what a record names only under the tag's lock, which a create has until its end. -/
  locks : Bool := true
  /-- The record goes only when there is nothing in the staging directory's place. -/
  forgetsLast : Bool := true
  /-- A create that moves the VM ends it when the snapshot is whole and everything else that can fail is done. -/
  readies : Bool := true
  deriving DecidableEq

def asDesigned : Rules := {}

inductive Dir | none | part | whole
  deriving DecidableEq, Repr

/-- Where the create is that has the tag's lock. -/
inductive At
  /-- Nobody has it. -/
  | idle
  | locked
  /-- It works in the staging directory. -/
  | staging
  /-- Everything is in it, -/
  | whole
  /-- the memory file's record is written for its new name, -/
  | ready
  /-- and the VM has ended for good, in a create that moves it. -/
  | ended
  /-- Without `swaps`: the old one is moved aside, and the new one has no name yet. -/
  | between
  | published
  /-- It is about to drop its record and the lock. -/
  | leaving
  deriving DecidableEq, Repr

structure State where
  /-- What is at the tag, at `<tag>.creating`, and, without `swaps`, at `<tag>.old`. -/
  tag : Dir := .none
  staging : Dir := .none
  old : Dir := .none
  /-- The create at work has recorded the staging directory. No sweep takes the record of a live process. -/
  record : Bool := false
  /-- So had one that ended and left the directory, or may have: that record is the sweep's. -/
  left : Bool := false
  here : At := .idle
  /-- A snapshot was made under the tag and not deleted. -/
  had : Bool := false
  /-- The VM has ended, and its snapshot is all there is of it. -/
  owed : Bool := false
  deriving DecidableEq, Repr

def init : State := {}

inductive Label
  | lock | make | finish | tell | endVM | publish | settle | clean | cleanFails | fail | leave | kill | sweep | sweepCut | delete
  deriving DecidableEq, Repr

/-- One step. -/
def next (r : Rules) (s : State) : Label → Option State
  | .lock => if s.here = .idle then some { s with here := .locked, record := r.recordsFirst } else none
  /- What an earlier create left there is removed first. Without `swaps` so is `<tag>.old`. -/
  | .make => if s.here = .locked then some { s with here := .staging, staging := .part, old := .none } else none
  | .finish => if s.here = .staging then some { s with here := .whole, staging := .whole } else none
  | .tell => if s.here = .whole ∨ (s.here = .ended ∧ r.readies = false) then some { s with here := .ready } else none
  /- Only a create with `--move` does this. -/
  | .endVM =>
    if s.here = .ready ∨ (s.here = .whole ∧ r.readies = false) then some { s with here := .ended, owed := true } else none
  | .publish =>
    if (s.here = .ready ∨ s.here = .ended) ∧ s.staging = .whole then
      if r.swaps then some { s with here := .published, tag := .whole, staging := s.tag, had := true, owed := false }
      else some { s with here := .between, tag := .none, old := s.tag }
    else none
  | .settle =>
    if s.here = .between then
      some { s with here := .published, tag := s.staging, staging := .none, had := true, owed := false }
    else none
  /- The snapshot that was replaced is removed. -/
  | .clean => if s.here = .published then some { s with here := .leaving, staging := .none, old := .none } else none
  | .cleanFails =>
    if s.here = .published ∧ s.staging ≠ .none then some { s with here := .leaving, staging := .part } else none
  /- A step failed, and the create removes its staging directory. When the VM has ended only the publication is left. -/
  | .fail =>
    if s.here = .locked ∨ s.here = .staging ∨ s.here = .whole ∨ s.here = .ready ∨ (s.here = .ended ∧ r.readies = false) then
      some { s with here := .leaving, staging := .none }
    else none
  | .leave =>
    if s.here = .leaving then
      some { s with here := .idle, record := false, left := s.left || (s.record && r.forgetsLast && s.staging != .none) }
    else none
  /- A VM that moves is lost when this comes between its end and the publication: `MoveVerify` has that. -/
  | .kill => if s.here = .idle then none else some { s with here := .idle, record := false, left := s.left || s.record, owed := false }
  /- The next launch removes what a record names. -/
  | .sweep =>
    if s.left ∧ (r.locks → s.here = .idle) then some { s with staging := .none, left := false } else none
  /- The same, killed or failed on the way. -/
  | .sweepCut =>
    if s.left ∧ (r.locks → s.here = .idle) ∧ s.staging ≠ .none then some { s with staging := .part } else none
  | .delete => if s.here = .idle then some { s with tag := .none, had := false } else none

def run (r : Rules) : List Label → State → Option State
  | [], s => some s
  | l :: ls, s => (next r s l).bind (run r ls)

def Reachable (r : Rules) (s : State) : Prop := ∃ ls, run r ls init = some s

/-! ## What must hold -/

/-- A tag that has a snapshot names a whole one, at every moment. -/
def Kept (s : State) : Prop := s.had = true → s.tag = .whole

/-- It never names a part of one. -/
def Whole (s : State) : Prop := s.tag ≠ .part

/-- With no create at work, what is left beside the tag is in a record. -/
def NothingLeaks (s : State) : Prop := s.here = .idle → s.staging ≠ .none ∨ s.old ≠ .none → s.left = true

/-- While the create of a VM that has ended goes on, the whole snapshot is there. Killed then, it loses the VM. -/
def NothingLost (s : State) : Prop := s.owed = true → s.staging = .whole

def Good (s : State) : Prop := Kept s ∧ Whole s ∧ NothingLeaks s ∧ NothingLost s

end Tag
