/-!
# The two VM slots of fcvm for macOS

`mac/Sources/fcvm`: `Owner.swift` (a VM's process, from its start to its end) and `Files.swift` (`Store`: the slots and
their records). macOS allows two macOS VMs, and each of the two slots has a network card that a saved VM knows. Every VM
runs in a process of its own. A helper process of Apple's framework has the disk open and can outlive it. Any process can
be killed between any two steps, and then nothing of its code runs.

VMs are numbered by the order nobody knows in advance: there is no limit to how many there have been.
-/

namespace Slot

/-- The slot: `false` is slot 1. -/
abbrev Slot := Bool

/-- The rules a counterexample drops one at a time (`Breaks.lean`). All true is the code. -/
structure Rules where
  /-- A VM that needs both slots takes slot 1 first and stops when it is taken. -/
  inOrder : Bool := true
  /-- A VM given a slot waits until nobody has the disk of the slot's last VM open. -/
  waits : Bool := true
  /-- It removes what that VM left, before it writes its own record. -/
  cleans : Bool := true
  /-- A VM writes its record before it makes its directory. -/
  recordsFirst : Bool := true
  /-- A process waits for its own VM's helper before it moves or removes the disk. -/
  ends : Bool := true
  /-- A save marks the VM's directory before it ends the VM. -/
  marksFirst : Bool := true
  /-- Nobody removes what is marked. -/
  heeds : Bool := true
  /-- The mark goes only when the snapshot is there. -/
  unmarksLast : Bool := true
  deriving DecidableEq

def asDesigned : Rules := {}

/-- Where a VM's process is. -/
inductive At
  /-- It has not tried a slot. -/
  | new
  /-- It was given this slot, and its last VM is to be dealt with. -/
  | given (slot : Slot)
  /-- It is done with slot 1, and tries slot 2. -/
  | second
  /-- It needs both, has only slot 2, and will give up. -/
  | short
  /-- It has the slots it needs. -/
  | ready
  /-- Its record is written. -/
  | recorded
  /-- Its directory and disk are there. -/
  | made
  | runs
  /-- A save has begun. -/
  | saving
  /-- The memory is written and the VM has ended, for good. -/
  | ended
  /-- The disk is with the snapshot being made. -/
  | moved
  | published
  /-- It is about to remove its files and go. -/
  | stopping
  /-- It went, or was killed. -/
  | gone
  deriving DecidableEq, Repr

/-- Where a VM's disk is. `staging` is the directory a snapshot is gathered in before its rename. -/
inductive Disk | none | dir | staging | snapshot
  deriving DecidableEq, Repr

structure VM where
  here : At := .new
  /-- The framework's helper has the disk open, and the cards of `cards` plugged in. -/
  helper : Bool := false
  cards : Slot → Bool := fun _ => false
  disk : Disk := .none
  /-- The file `keep` is in its directory. -/
  mark : Bool := false
  /-- A save ended this VM: its files are all there is of it. -/
  owed : Bool := false

structure State where
  vms : Nat → VM := fun _ => {}
  /-- Who has the slot's lock. The system gives it back when that process is gone. -/
  lock : Slot → Option Nat := fun _ => none
  /-- The slot's record: the VM that was last made in it. -/
  last : Slot → Option Nat := fun _ => none
  /-- What has happened so far: a VM gave up because a slot was taken, -/
  refused : Bool := false
  /-- some VM had the slots that it needs, -/
  served : Bool := false
  /-- a process was killed, or waited for a helper in vain. -/
  trouble : Bool := false

def init : State := {}

def State.set (s : State) (v : Nat) (to : VM) : State :=
  { s with vms := fun x => if x = v then to else s.vms x }

/-- Every lock that `v` has is given back. -/
def State.free (s : State) (v : Nat) : State :=
  { s with lock := fun x => if s.lock x = some v then none else s.lock x }

/-- `v` writes itself into the record of every slot that it has. -/
def State.record (s : State) (v : Nat) : State :=
  { s with last := fun x => if s.lock x = some v then some v else s.last x }

/-- A VM's directory and its unfinished snapshot are removed, unless they are marked. -/
def VM.removed (r : Rules) (vm : VM) : VM :=
  if r.heeds && vm.mark then vm
  else { vm with disk := if vm.disk = .snapshot then .snapshot else .none, mark := false }

inductive Label
  | take (v : Nat) | busy (v : Nat) | clean (v : Nat) | tired (v : Nat) | short (v : Nat)
  | record (v : Nat) | make (v : Nat) | start (v : Nat)
  | save (v : Nat) | resume (v : Nat) | endForSave (v : Nat) | unmarkEarly (v : Nat) | move (v : Nat)
  | publish (v : Nat) | unmark (v : Nat) | fail (v : Nat)
  | stop (v : Nat) | leave (v : Nat) | kill (v : Nat) | helperEnds (v : Nat)
  deriving DecidableEq, Repr

/-- One step. `both v`: `v` is made from an image, to be saved, and needs both slots. A copy of a snapshot needs one. -/
def next (r : Rules) (both : Nat → Bool) (s : State) : Label → Option State
  /- The slot it tries is free. -/
  | .take v =>
    let vm := s.vms v
    if vm.here = .new ∧ s.lock false = none then
      some { s.set v { vm with here := .given false } with lock := fun x => if x = false then some v else s.lock x }
    else if vm.here = .second ∧ s.lock true = none then
      some { s.set v { vm with here := .given true } with lock := fun x => if x = true then some v else s.lock x }
    else none
  /- The slot it tries is taken. -/
  | .busy v =>
    let vm := s.vms v
    if vm.here = .new ∧ s.lock false ≠ none then
      if both v && r.inOrder then some { s.set v { vm with here := .gone } with refused := true }
      else some (s.set v { vm with here := .second })
    else if vm.here = .second ∧ s.lock true ≠ none then
      some { (s.set v { vm with here := .gone }).free v with refused := true }
    else none
  | .clean v =>
    let vm := s.vms v
    match vm.here with
    | .given slot =>
      let to : At := if both v then
          (if slot = false then .second else if s.lock false = some v then .ready else .short) else .ready
      let done := { s with served := s.served || to = At.ready }
      match s.last slot with
      | none => some (done.set v { vm with here := to })
      | some u =>
        if r.waits && (s.vms u).helper then none
        else some ((if r.cleans then done.set u ((s.vms u).removed r) else done).set v { vm with here := to })
    | _ => none
  /- The helper of the slot's last VM did not end in time. -/
  | .tired v =>
    match (s.vms v).here with
    | .given _ => some { (s.set v { s.vms v with here := .gone }).free v with trouble := true }
    | _ => none
  | .short v =>
    if (s.vms v).here = .short then some { (s.set v { s.vms v with here := .gone }).free v with refused := true }
    else none
  | .record v =>
    if (s.vms v).here = .ready then
      let t := s.set v { s.vms v with here := .recorded }
      some (if r.recordsFirst then t.record v else t)
    else none
  | .make v =>
    if (s.vms v).here = .recorded then some (s.set v { s.vms v with here := .made, disk := .dir }) else none
  | .start v =>
    if (s.vms v).here = .made then
      let t := s.set v { s.vms v with here := .runs, helper := true, cards := fun x => s.lock x = some v }
      some (if r.recordsFirst then t else t.record v)
    else none
  | .save v =>
    if (s.vms v).here = .runs ∧ both v then
      some (s.set v { s.vms v with here := .saving, mark := r.marksFirst })
    else none
  /- The save failed before the VM had ended, and the VM runs on. -/
  | .resume v =>
    if (s.vms v).here = .saving then some (s.set v { s.vms v with here := .runs, mark := false }) else none
  | .endForSave v =>
    if (s.vms v).here = .saving ∧ (r.ends → (s.vms v).helper = false) then
      some (s.set v { s.vms v with here := .ended, owed := true })
    else none
  | .unmarkEarly v =>
    if (s.vms v).here = .ended ∧ r.unmarksLast = false then some (s.set v { s.vms v with mark := false }) else none
  | .move v =>
    if (s.vms v).here = .ended then some (s.set v { s.vms v with here := .moved, disk := .staging }) else none
  | .publish v =>
    if (s.vms v).here = .moved then some (s.set v { s.vms v with here := .published, disk := .snapshot }) else none
  /- It also gives the slots back, which a VM that leaves does later. -/
  | .unmark v =>
    if (s.vms v).here = .published then
      some ((s.set v { s.vms v with here := .stopping, mark := false }).free v)
    else none
  /- The save failed after the VM had ended. -/
  | .fail v =>
    if (s.vms v).here = .ended ∨ (s.vms v).here = .moved then
      some (s.set v { s.vms v with here := .stopping, mark := (s.vms v).mark || !r.marksFirst })
    else none
  /- Its command is done, its guest shut down, it was told to stop, or a step before this failed. -/
  | .stop v =>
    if (s.vms v).here = .ready ∨ (s.vms v).here = .recorded ∨ (s.vms v).here = .made ∨ (s.vms v).here = .runs then
      some (s.set v { s.vms v with here := .stopping })
    else none
  | .leave v =>
    if (s.vms v).here = .stopping ∧ (r.ends → (s.vms v).helper = false) then
      some ((s.set v { (s.vms v).removed r with here := .gone }).free v)
    else none
  | .kill v =>
    if (s.vms v).here = .new ∨ (s.vms v).here = .gone then none
    else some { (s.set v { s.vms v with here := .gone }).free v with trouble := true }
  | .helperEnds v => if (s.vms v).helper then some (s.set v { s.vms v with helper := false }) else none

def run (r : Rules) (both : Nat → Bool) : List Label → State → Option State
  | [], s => some s
  | l :: ls, s => (next r both s l).bind (run r both ls)

def Reachable (r : Rules) (both : Nat → Bool) (s : State) : Prop := ∃ ls, run r both ls init = some s

/-! ## What must hold -/

/-- No card is plugged into two VMs. -/
def OneEach (s : State) : Prop :=
  ∀ u v x, (s.vms u).helper → (s.vms v).helper → (s.vms u).cards x → (s.vms v).cards x → u = v

/-- Nobody moves or removes a disk that is in use. -/
def DiskStays (s : State) : Prop := ∀ v, (s.vms v).helper → (s.vms v).disk = .dir

/-- A VM that was ended to be saved is a snapshot, or its files are there. -/
def NothingLost (s : State) : Prop := ∀ v, (s.vms v).owed → (s.vms v).disk ≠ .none

/-- The files of a VM whose process is gone were kept on purpose, or a slot's record leads to them. -/
def NothingLeaks (s : State) : Prop :=
  ∀ v, (s.vms v).here = .gone → (s.vms v).disk = .dir ∨ (s.vms v).disk = .staging →
    (s.vms v).mark ∨ ∃ x, s.last x = some v

/-- VMs do not turn each other away with nobody served. -/
def SomeoneServed (s : State) : Prop :=
  s.refused → (∀ x, s.lock x = none) → s.served ∨ s.trouble

def Good (s : State) : Prop :=
  OneEach s ∧ DiskStays s ∧ NothingLost s ∧ NothingLeaks s ∧ SomeoneServed s

end Slot
