/-!
# `snapshot create --move`, call by call

`Spec.lean` has a VM's death and its snapshot's publication as steps that anybody may take. This is
the one program that takes them (`Departure::leave` in `src/proxy/mod.rs`, and the publication after
it), with what each of its calls can answer. The VM is saved and paused when it begins. At any moment
its VMM may end by itself, and somebody may interrupt the program.
-/

namespace Depart

/-- The next call. -/
inductive Pc | mark | term | wait | kill | waitKilled | publish | published | failed
  deriving DecidableEq, Repr

inductive Word | open | moves | over
  deriving DecidableEq, Repr

/-- The rules a counterexample drops one at a time. All true is the design. -/
structure Rules where
  /-- A VMM that has ended before it could be killed is as good as killed. -/
  goneIsKilled : Bool := true
  /-- From the mark on no signal ends the program but SIGKILL. -/
  deaf : Bool := true

def asDesigned : Rules := {}

structure State where
  pc : Pc := .mark
  word : Word := .open
  /-- The VMM's process. -/
  alive : Bool := true
  deriving DecidableEq, Repr

inductive Step (r : Rules) : State → State → Prop
  /-- By itself, or because its fcvm was asked to stop it. -/
  | exits {s} : Step r s { s with alive := false }
  /-- The VM's own fcvm marks it when it has ended. -/
  | says {s} (gone : s.alive = false) (first : s.word = .open) : Step r s { s with word := .over }
  | marks {s} (at_ : s.pc = .mark) (first : s.word = .open) :
      Step r s { s with word := .moves, pc := .term }
  /-- The VM ended while it was being saved, and its session with it. -/
  | late {s} (at_ : s.pc = .mark) (said : s.word = .over) : Step r s { s with pc := .failed }
  /-- Whether the signal arrives does not matter. -/
  | terms {s} (at_ : s.pc = .term) : Step r s { s with pc := .wait }
  | hears {s} (at_ : s.pc = .wait) (gone : s.alive = false) : Step r s { s with pc := .publish }
  /-- The five seconds are over, also if the VMM has ended just now. -/
  | patience {s} (at_ : s.pc = .wait) : Step r s { s with pc := .kill }
  | kills {s} (at_ : s.pc = .kill) (there : s.alive = true) :
      Step r s { s with alive := false, pc := .waitKilled }
  /-- `ESRCH`. -/
  | misses {s} (at_ : s.pc = .kill) (gone : s.alive = false) :
      Step r s { s with pc := if r.goneIsKilled then .waitKilled else .failed }
  | hearsKilled {s} (at_ : s.pc = .waitKilled) (gone : s.alive = false) :
      Step r s { s with pc := .publish }
  | publishes {s} (at_ : s.pc = .publish) : Step r s { s with pc := .published }
  | interrupted {s} (runs : s.pc ≠ .published) (hears : r.deaf → s.pc = .mark) :
      Step r s { s with pc := .failed }

inductive Reachable (r : Rules) : State → Prop
  | refl : Reachable r {}
  | tail {s t} : Reachable r s → Step r s t → Reachable r t

/-- If the program gives up, the VM does not move: its host ends its session, as if nobody had saved
it. And what is published is a VM that is marked and dead. -/
def Good (s : State) : Prop :=
  (s.pc = .failed → s.word ≠ .moves) ∧ (s.pc = .published → s.word = .moves ∧ s.alive = false)

theorem good {s : State} (r : Reachable asDesigned s) : Good s := by
  have inv : Good s ∧ (s.pc ∉ [.mark, .failed] → s.word = .moves) ∧
      (s.pc = .mark → s.word ≠ .moves) ∧ (s.pc = .publish → s.alive = false) := by
    induction r with
    | refl => simp [Good]
    | tail _ st ih => cases st <;> simp_all [Good, asDesigned]
  exact inv.1

/-- Once the VM is marked, the program's own calls lead to a snapshot that is there, whatever state
it is in. -/
theorem gets_there {s : State} (r : Reachable asDesigned s) (marked : s.word = .moves) :
    ∃ t, Reachable asDesigned t ∧ t.pc = .published ∧ t.word = .moves := by
  have pub : ∀ {u}, Reachable asDesigned u → u.word = .moves → u.pc = .publish →
      ∃ t, Reachable asDesigned t ∧ t.pc = .published ∧ t.word = .moves :=
    fun p m at_ => ⟨_, p.tail (.publishes at_), rfl, m⟩
  have killed : ∀ {u}, Reachable asDesigned u → u.word = .moves → u.pc = .waitKilled →
      ∃ t, Reachable asDesigned t ∧ t.pc = .published ∧ t.word = .moves :=
    fun p m at_ => pub ((p.tail .exits).tail (.hearsKilled at_ rfl)) m rfl
  have kill : ∀ {u}, Reachable asDesigned u → u.word = .moves → u.pc = .kill →
      ∃ t, Reachable asDesigned t ∧ t.pc = .published ∧ t.word = .moves := by
    intro u p m at_
    cases there : u.alive with
    | true => exact killed (p.tail (.kills at_ there)) m rfl
    | false => exact killed (p.tail (.misses at_ there)) m rfl
  have wait : ∀ {u}, Reachable asDesigned u → u.word = .moves → u.pc = .wait →
      ∃ t, Reachable asDesigned t ∧ t.pc = .published ∧ t.word = .moves :=
    fun p m at_ => kill (p.tail (.patience at_)) m rfl
  have inv : s.pc ≠ .mark ∧ s.pc ≠ .failed := by
    have g := good r
    refine ⟨?_, fun f => g.1 f marked⟩
    intro at_
    have : ∀ {u}, Reachable asDesigned u → u.pc = .mark → u.word ≠ .moves := by
      intro u p
      induction p with
      | refl => simp
      | tail _ st ih => cases st <;> simp_all [asDesigned]
    exact this r at_ marked
  cases at_ : s.pc with
  | mark => exact absurd at_ inv.1
  | failed => exact absurd at_ inv.2
  | term => exact wait (r.tail (.terms at_)) marked rfl
  | wait => exact wait r marked at_
  | kill => exact kill r marked at_
  | waitKilled => exact killed r marked at_
  | publish => exact pub r marked at_
  | published => exact ⟨s, r, at_, marked⟩

/-! ## Each rule is needed -/

def Broken (r : Rules) : Prop := ∃ s, Reachable r s ∧ ¬ Good s

/-- The VMM ends just as the five seconds are over, the kill fails, and the snapshot is deleted. The
VM is marked as moving, so nobody ends its session, and it is nowhere. -/
theorem breaks_goneIsKilled : Broken { goneIsKilled := false } :=
  ⟨_, (((((Reachable.refl.tail (.marks rfl rfl)).tail (.terms rfl)).tail (.patience rfl)).tail
    .exits).tail (.misses rfl rfl)), by simp [Good]⟩

/-- Somebody presses Ctrl-C when the VM has stopped and its snapshot is not there yet. -/
theorem breaks_deaf : Broken { deaf := false } :=
  ⟨_, ((((Reachable.refl.tail (.marks rfl rfl)).tail (.terms rfl)).tail .exits).tail
    (.hears rfl rfl)).tail (.interrupted (by simp) (by simp)), by simp [Good]⟩

end Depart
