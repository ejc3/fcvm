/-!
# The two VM slots of fcvm for macOS

`mac/Sources/fcvm`: `Owner.swift` (a VM's process, from its start to its end), `Save.swift` and `Files.swift` (`Store`: the
slots and their records). macOS allows two macOS VMs, and each of the two slots has a network card that a saved VM knows. A
snapshot also holds its VM's identity key, which one VM at a time can use. Every VM runs in a process of its own. A helper
process of Apple's framework has the disk open and can outlive it. Any process can be killed between any two steps, and
then nothing of its code runs. Every call to the system can fail.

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
  /-- It does not go on in a slot when that fails. -/
  insists : Bool := true
  /-- A copy starts only when no other copy with its key runs, or has left a helper. -/
  oneCopy : Bool := true
  /-- A VM writes its record before it makes its directory. -/
  recordsFirst : Bool := true
  /-- A process waits for its own VM's helper before it moves or removes the disk. -/
  ends : Bool := true
  /-- A save marks the VM's directory before it ends the VM. -/
  marksFirst : Bool := true
  /-- When the memory cannot be written, the mark goes only if the VM runs on. -/
  asksFirst : Bool := true
  /-- A VM that has ended takes no other save. -/
  once : Bool := true
  /-- Nobody removes what is marked. -/
  heeds : Bool := true
  /-- The mark goes only when the snapshot is there. -/
  unmarksLast : Bool := true
  /-- A lock that is given back is free at once. Closing its file is not enough: a program being started has a copy. -/
  unlocks : Bool := true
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
  /-- The memory is written and the VM has ended, for good. Its helper may still be there. -/
  | ending
  /-- The helper is gone too. -/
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
  /-- It ended while it was being saved: its files are all there is of it. -/
  owed : Bool := false

structure State where
  vms : Nat → VM := fun _ => {}
  /-- Who has the slot's lock. The system gives it back when that process is gone. -/
  lock : Slot → Option Nat := fun _ => none
  /-- The slot's record: the VM that was last made in it. -/
  last : Slot → Option Nat := fun _ => none

def init : State := {}

def State.set (s : State) (v : Nat) (to : VM) : State :=
  { s with vms := fun x => if x = v then to else s.vms x }

/-- Every lock that `v` has is given back. -/
def State.free (s : State) (v : Nat) : State :=
  { s with lock := fun x => if s.lock x = some v then none else s.lock x }

/-- `v` gives its slots back. -/
def State.give (r : Rules) (s : State) (v : Nat) : State := if r.unlocks then s.free v else s

/-- `v` writes itself into the record of every slot that it has. -/
def State.record (s : State) (v : Nat) : State :=
  { s with last := fun x => if s.lock x = some v then some v else s.last x }

/-! ## The decisions, which `Table.lean` writes out for the Swift to be compared with -/

inductive Left | wait | keep | remove
  deriving DecidableEq, Repr

/-- What to do with what a slot's last VM left. `files`: its disk or an unfinished snapshot is there. -/
def dealWith (r : Rules) (helper mark files : Bool) : Left :=
  if r.waits && helper then .wait else if r.heeds && mark && files then .keep else .remove

inductive Turn | go | wait | refuse
  deriving DecidableEq, Repr

/-- Whether a copy may start, by another VM that a record names. -/
def mayStart (r : Rules) (sameKey runs helper : Bool) : Turn :=
  if !(r.oneCopy && sameKey) then .go else if runs then .refuse else if helper then .wait else .go

/-- What a VM's process says of it. -/
inductive Status | starting | ready | saving | ended
  deriving DecidableEq, Repr

inductive Event
  /-- The guest takes commands, a save is asked for, -/
  | answers | save
  /-- the snapshot is made, there is none and the VM runs on, there is none and the VM has ended. -/
  | made | runsOn | lost
  deriving DecidableEq, Repr

def Status.after : Status → Event → Option Status
  | .starting, .answers => some .ready
  | .ready, .save => some .saving
  | .saving, .made => some .ended
  | .saving, .runsOn => some .ready
  | .saving, .lost => some .ended
  | _, _ => none

def At.status : At → Status
  | .runs => .ready
  | .saving | .ending | .ended | .moved | .published => .saving
  | .stopping | .gone => .ended
  | _ => .starting

/-! ## The steps -/

/-- From its record until it stops. -/
def At.owns : At → Bool
  | .recorded | .made | .runs | .saving | .ending | .ended | .moved | .published => true
  | _ => false

def VM.files (vm : VM) : Bool := vm.disk = .dir || vm.disk = .staging

/-- A VM's directory and its unfinished snapshot are removed, unless they are to be kept. -/
def VM.removed (r : Rules) (vm : VM) : VM :=
  if dealWith r false vm.mark vm.files = .keep then vm
  else { vm with disk := if vm.disk = .snapshot then .snapshot else .none, mark := false }

/-- It uses its key, or is about to. -/
def VM.active (vm : VM) : Bool := vm.here.owns || vm.helper

/-- Every record lets the copy `v` start. -/
def State.lets (s : State) (r : Rules) (of : Nat → Option Nat) (v : Nat) : Bool :=
  [false, true].all fun x => match s.last x with
    | none => true
    | some u => mayStart r (u != v && (of v).isSome && of u == of v) (s.vms u).here.owns (s.vms u).helper = .go

inductive Label
  | take (v : Nat) | busy (v : Nat) | clean (v : Nat) | cleanFails (v : Nat) | tired (v : Nat) | short (v : Nat)
  | record (v : Nat) | make (v : Nat) | start (v : Nat)
  | save (v : Nat) | resume (v : Nat) | saveFails (v : Nat) | endForSave (v : Nat) | endsForSave (v : Nat) | unmarkEarly (v : Nat) | move (v : Nat)
  | publish (v : Nat) | unmark (v : Nat) | fail (v : Nat) | saveAgain (v : Nat)
  | stop (v : Nat) | leave (v : Nat) | kill (v : Nat) | helperEnds (v : Nat)
  deriving DecidableEq, Repr

/-- It is made from an image, to be saved, and has both cards plugged in. -/
def both (of : Nat → Option Nat) (v : Nat) : Bool := (of v).isNone

/-- Where a VM goes from a slot that is dealt with. -/
def onward (of : Nat → Option Nat) (s : State) (v : Nat) (slot : Slot) : At :=
  if both of v then (if slot = false then .second else if s.lock false = some v then .ready else .short) else .ready

/-- One step. `of v`: the VM made from an image whose key `v` has, for a copy. A snapshot of a copy passes that key on. -/
def next (r : Rules) (of : Nat → Option Nat) (s : State) : Label → Option State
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
      if both of v && r.inOrder then some (s.set v { vm with here := .gone })
      else some (s.set v { vm with here := .second })
    else if vm.here = .second ∧ s.lock true ≠ none then
      some ((s.set v { vm with here := .gone }).free v)
    else none
  | .clean v =>
    match (s.vms v).here with
    | .given slot =>
      match s.last slot with
      | none => some (s.set v { s.vms v with here := onward of s v slot })
      | some u =>
        if dealWith r (s.vms u).helper (s.vms u).mark (s.vms u).files = .wait then none
        else some ((if r.cleans then s.set u ((s.vms u).removed r) else s).set v { s.vms v with here := onward of s v slot })
    | _ => none
  /- What is there cannot be removed, and it goes on. -/
  | .cleanFails v =>
    match (s.vms v).here with
    | .given slot => if r.insists then none else some (s.set v { s.vms v with here := onward of s v slot })
    | _ => none
  /- The helper of the slot's last VM did not end in time, or what that VM left cannot be read or removed. A copy tries
  the other slot. -/
  | .tired v =>
    match (s.vms v).here with
    | .given slot => some ((s.set v { s.vms v with here := if !both of v && slot = false then .second else .gone }).free v)
    | _ => none
  | .short v => if (s.vms v).here = .short then some ((s.set v { s.vms v with here := .gone }).free v) else none
  /- Under a lock that every VM takes for this. -/
  | .record v =>
    if (s.vms v).here = .ready ∧ s.lets r of v then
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
    if (s.vms v).here = .runs then
      some (s.set v { s.vms v with here := .saving, mark := r.marksFirst })
    else none
  /- The memory was not written, and the VM runs on. -/
  | .resume v =>
    if (s.vms v).here = .saving then some (s.set v { s.vms v with here := .runs, mark := false }) else none
  /- The memory was not written, and the VM does not run on. -/
  | .saveFails v =>
    if (s.vms v).here = .saving then
      some (s.set v { s.vms v with here := .stopping, owed := true, mark := (s.vms v).mark && r.asksFirst })
    else none
  | .endForSave v =>
    if (s.vms v).here = .saving then some (s.set v { s.vms v with here := .ending, owed := true }) else none
  | .endsForSave v =>
    if (s.vms v).here = .ending ∧ (r.ends → (s.vms v).helper = false) then
      some (s.set v { s.vms v with here := .ended })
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
      some ((s.set v { s.vms v with here := .stopping, mark := false }).give r v)
    else none
  /- The save failed after the VM had ended, or its helper did not end in time. -/
  | .fail v =>
    if (s.vms v).here = .ending ∨ (s.vms v).here = .ended ∨ (s.vms v).here = .moved then
      some (s.set v { s.vms v with here := .stopping })
    else none
  /- Another save of a VM that has ended fails, and removes what it takes for its own. -/
  | .saveAgain v =>
    if (s.vms v).here = .stopping ∧ (s.vms v).owed ∧ r.once = false then some (s.set v { s.vms v with mark := false }) else none
  /- Its command is done, its guest shut down, it was told to stop, or a step before this failed. -/
  | .stop v =>
    if (s.vms v).here = .ready ∨ (s.vms v).here = .recorded ∨ (s.vms v).here = .made ∨ (s.vms v).here = .runs then
      some (s.set v { s.vms v with here := .stopping })
    else none
  /- When its files cannot be removed it is as if it was killed here. -/
  | .leave v =>
    if (s.vms v).here = .stopping ∧ (r.ends → (s.vms v).helper = false) then
      some ((s.set v { (s.vms v).removed r with here := .gone }).give r v)
    else none
  | .kill v =>
    if (s.vms v).here = .new ∨ (s.vms v).here = .gone then none else some ((s.set v { s.vms v with here := .gone }).free v)
  | .helperEnds v => if (s.vms v).helper then some (s.set v { s.vms v with helper := false }) else none

def run (r : Rules) (of : Nat → Option Nat) : List Label → State → Option State
  | [], s => some s
  | l :: ls, s => (next r of s l).bind (run r of ls)

def Reachable (r : Rules) (of : Nat → Option Nat) (s : State) : Prop := ∃ ls, run r of ls init = some s

/-! ## What must hold -/

/-- No card is plugged into two VMs. -/
def OneEach (s : State) : Prop :=
  ∀ u v x, (s.vms u).helper → (s.vms v).helper → (s.vms u).cards x → (s.vms v).cards x → u = v

/-- No two VMs use one key. -/
def OneKey (of : Nat → Option Nat) (s : State) : Prop :=
  ∀ u v, (s.vms u).helper → (s.vms v).helper → (of u).isSome → of u = of v → u = v

/-- Nobody moves or removes a disk that is in use. -/
def DiskStays (s : State) : Prop := ∀ v, (s.vms v).helper → (s.vms v).disk = .dir

/-- A VM that ended while it was saved is a snapshot, or its files are there. -/
def NothingLost (s : State) : Prop := ∀ v, (s.vms v).owed → (s.vms v).disk ≠ .none

/-- The files of a VM whose process is gone were kept on purpose, or a slot's record leads to them. -/
def NothingLeaks (s : State) : Prop :=
  ∀ v, (s.vms v).here = .gone → (s.vms v).disk = .dir ∨ (s.vms v).disk = .staging →
    (s.vms v).mark ∨ ∃ x, s.last x = some v

/-- Of two VMs that need both slots, neither has the slot that the other one waits for. -/
def NoStandoff (of : Nat → Option Nat) (s : State) : Prop :=
  ∀ u v, both of u → both of v → s.lock false = some u → s.lock true = some v → u = v

/-- Nobody is turned away by a VM that is gone. -/
def NoGhost (s : State) : Prop := ∀ v x, s.lock x = some v → (s.vms v).here ≠ .gone

def Good (of : Nat → Option Nat) (s : State) : Prop :=
  OneEach s ∧ OneKey of s ∧ DiskStays s ∧ NothingLost s ∧ NothingLeaks s ∧ NoStandoff of s ∧ NoGhost s

end Slot
