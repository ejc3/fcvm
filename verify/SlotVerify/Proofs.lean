import SlotVerify.Spec

/-!
# With every rule, nothing bad can be reached
-/

namespace Slot

/-- It has not written its record. -/
def At.early : At → Bool
  | .new | .given _ | .second | .ready => true
  | _ => false

/-- From its record until it stops. -/
def At.owns : At → Bool
  | .recorded | .made | .runs | .saving | .ended | .moved | .published => true
  | _ => false

/-- What is true of a VM by itself, wherever its process is. -/
def VM.fits (vm : VM) : Bool :=
  (match vm.here with
    | .new | .given _ | .second | .ready | .recorded => !vm.helper && vm.disk == .none && !vm.mark && !vm.owed
    | .short => false
    | .made => !vm.helper && vm.disk == .dir && !vm.owed
    | .runs => vm.disk == .dir && !vm.owed
    | .saving => vm.disk == .dir && vm.mark && !vm.owed
    | .ended => !vm.helper && vm.disk == .dir && vm.mark
    | .moved => !vm.helper && vm.disk == .staging && vm.mark
    | .published => !vm.helper && vm.disk == .snapshot
    | .stopping | .gone => true)
  && (!vm.helper || vm.disk == .dir)
  && (!vm.owed || vm.disk == .snapshot || (vm.disk != .none && vm.mark))

/-- Nothing of the VM is in the way of the next one in its slot, or needed by it. -/
def VM.settled (vm : VM) : Bool := !vm.helper && (vm.disk == .none || vm.disk == .snapshot || vm.mark)

structure Inv (both : Nat → Bool) (s : State) : Prop where
  fits : ∀ v, (s.vms v).fits = true
  /-- Whoever has a slot is at work. -/
  at_work : ∀ v x, s.lock x = some v → (s.vms v).here ≠ .new ∧ (s.vms v).here ≠ .gone
  given : ∀ v x, (s.vms v).here = .given x → s.lock x = some v
  first : ∀ v, both v = true → (s.vms v).here = .second ∨ (s.vms v).here = .given true → s.lock false = some v
  not_yet : ∀ v, (s.vms v).here = .second ∨ (s.vms v).here = .given false → s.lock true ≠ some v
  ready : ∀ v, (s.vms v).here = .ready ∨ (s.vms v).here.owns = true → ∃ x, s.lock x = some v
  /-- A record names a VM from the moment that the VM wrote it, -/
  unrecorded : ∀ v x, (s.vms v).here.early = true → s.last x ≠ some v
  /-- and is right for as long as the VM has the slot. -/
  recorded : ∀ v x, (s.vms v).here.owns = true → (s.last x = some v ↔ s.lock x = some v)
  helper : ∀ v x, (s.vms v).helper = true → (s.vms v).cards x = true → s.last x = some v
  /-- The slot's last VM has been dealt with when its next one is past that. -/
  clean : ∀ v x u, s.lock x = some v → (s.vms v).here.early = true → (s.vms v).here ≠ .given x →
    s.last x = some u → (s.vms u).settled = true
  found : ∀ v, (s.vms v).disk = .dir ∨ (s.vms v).disk = .staging → (s.vms v).mark = true ∨ ∃ x, s.last x = some v
  served : ∀ v, (s.vms v).here = .ready ∨ (s.vms v).here = .stopping ∨ (s.vms v).here.owns = true → s.served = true
  refused : s.refused = true → s.served = true ∨ s.trouble = true ∨ ∃ v x, s.lock x = some v

theorem Inv.start (both) : Inv both init := by
  constructor <;> simp [init, VM.fits, At.owns]

theorem Inv.good {both s} (i : Inv both s) : Good s := by
  refine ⟨?_, ?_, ?_, ?_, ?_⟩
  · intro u v x hu hv cu cv
    have a := i.helper u x hu cu
    have b := i.helper v x hv cv
    grind
  · intro v h; have := i.fits v; simp [VM.fits, h] at this; exact this.1.2
  · intro v h e; have := i.fits v; simp [VM.fits, h, e] at this
  · intro v _ h; exact i.found v h
  · intro h free; have := i.refused h; grind

/-! ## Every step keeps it -/

theorem State.set_same {s : State} {v vm} : (s.set v vm).vms v = vm := by simp [State.set]

theorem State.set_other {s : State} {u v vm} (ne : v ≠ u) : (s.set u vm).vms v = s.vms v := by simp [State.set, ne]

theorem State.set_again {s : State} {v a b} : (s.set v a).set v b = s.set v b := by
  simp only [State.set]; congr 1; funext w; split <;> rfl

theorem VM.removed_settles {vm : VM} (fits : vm.fits = true) (off : vm.helper = false)
    (at_ : vm.here = .stopping ∨ vm.here = .gone) :
    (vm.removed asDesigned).here = vm.here ∧ (vm.removed asDesigned).helper = false ∧
      (vm.removed asDesigned).settled = true ∧ (vm.removed asDesigned).fits = true := by
  obtain ⟨h, he, c, d, m, o⟩ := vm
  simp only at off at_
  subst off
  rcases at_ with rfl | rfl <;> cases d <;> cases m <;> cases o <;>
    simp_all [VM.removed, VM.settled, VM.fits, asDesigned]

/-- What a slot's last VM left is removed. That VM's process is gone, or has nothing left to do but go. -/
theorem Inv.sweep {both s u} (i : Inv both s) (off : (s.vms u).helper = false)
    (at_ : (s.vms u).here = .stopping ∨ (s.vms u).here = .gone) :
    Inv both (s.set u ((s.vms u).removed asDesigned)) := by
  obtain ⟨fits, at_work, given, first, not_yet, ready, unrecorded, recorded, helper, clean, found, served, refused⟩ := i
  obtain ⟨same, still, settled, fit⟩ := VM.removed_settles (fits u) off at_
  generalize (s.vms u).removed asDesigned = vm at *
  constructor
  case fits => intro w; simp only [State.set]; split <;> simp_all
  case found =>
    intro w; simp only [State.set]; split
    · simp only [VM.settled] at settled; grind
    · exact found w
  all_goals simp only [State.set]
  all_goals grind [At.owns, At.early]

/-- The VM given a slot goes on when the slot is dealt with. -/
theorem Inv.onward {both s v x} (i : Inv both s) (at_ : (s.vms v).here = .given x)
    (dealt : ∀ u, s.last x = some u → (s.vms u).settled = true) {to : At}
    (is : to = if both v then (if x = false then .second else if s.lock false = some v then .ready else .short) else .ready) :
    Inv both ({ s with served := s.served || to = At.ready }.set v { s.vms v with here := to }) := by
  obtain ⟨fits, at_work, given, first, not_yet, ready, unrecorded, recorded, helper, clean, found, served, refused⟩ := i
  have fv := fits v
  have to_ : to = .second ∧ both v = true ∧ x = false ∨ to = .ready := by
    have := first v
    cases x <;> cases b : both v <;> simp_all
  have fit : ({ s.vms v with here := to } : VM).fits = true := by
    revert fv; rcases to_ with ⟨rfl, _⟩ | rfl <;> simp [VM.fits, at_]
  clear is
  constructor
  case fits => intro w; simp only [State.set]; split <;> simp_all
  all_goals simp only [State.set]
  all_goals rcases to_ with ⟨rfl, _, rfl⟩ | rfl
  all_goals first | grind [At.owns, At.early]

/-- A process with nothing left to do goes, and its locks with it. -/
theorem Inv.goes {both s v} (i : Inv both s) (at_ : (s.vms v).here = .stopping) :
    Inv both ((s.set v { s.vms v with here := .gone }).free v) := by
  obtain ⟨fits, at_work, given, first, not_yet, ready, unrecorded, recorded, helper, clean, found, served, refused⟩ := i
  have fv := fits v
  have fit : ({ s.vms v with here := .gone } : VM).fits = true := by revert fv; simp [VM.fits, at_]
  constructor
  case fits => intro w; simp only [State.set, State.free]; split <;> simp_all
  all_goals simp only [State.set, State.free]
  all_goals grind [VM.settled, At.owns, At.early]

set_option maxHeartbeats 4000000 in
theorem Inv.step {both s t l} (i : Inv both s) (st : next asDesigned both s l = some t) : Inv both t := by
  cases l
  case clean v =>
    simp only [next] at st
    split at st
    · rename_i x at_
      split at st
      · rename_i none_
        simp only [Option.some.injEq] at st
        subst st
        exact i.onward at_ (by simp [none_]) rfl
      · rename_i u last
        split at st
        · simp at st
        · rename_i off
          have off : (s.vms u).helper = false := by simpa [asDesigned] using off
          have has := i.given v x at_
          have other : u ≠ v := by rintro rfl; exact i.unrecorded u x (by simp [At.early, at_]) last
          have gone : (s.vms u).here = .stopping ∨ (s.vms u).here = .gone := by
            have a := i.unrecorded u x
            have b := i.recorded u x
            have c := i.fits u
            cases h : (s.vms u).here <;> simp_all [At.early, At.owns, VM.fits]
          have j := i.sweep off gone
          have set := (VM.removed_settles (i.fits u) off gone).2.2.1
          simp only [Option.some.injEq] at st
          have k := j.onward (v := v) (x := x) (by simp [State.set, Ne.symm other, at_])
            (by intro w e; simp only [State.set] at e ⊢; rw [last] at e; cases e; simpa using set) rfl
          subst st
          rw [State.set_other (Ne.symm other)] at k
          exact k
    · simp at st
  case leave v =>
    simp only [next] at st
    split at st
    · rename_i h
      have off : (s.vms v).helper = false := h.2 rfl
      have same := (VM.removed_settles (i.fits v) off (.inl h.1)).1
      have j := (i.sweep off (.inl h.1)).goes (v := v) (by simp [State.set, same, h.1])
      simp only [Option.some.injEq] at st
      subst st
      rw [State.set_same, State.set_again] at j
      exact j
    · simp at st
  all_goals
    rename_i v
    obtain ⟨fits, at_work, given, first, not_yet, ready, unrecorded, recorded, helper, clean, found, served, refused⟩ := i
    have fv := fits v
    have who : ∀ x, s.lock x ≠ none → ∃ w, s.lock x = some w := fun x h => Option.ne_none_iff_exists'.mp h
    simp only [next, asDesigned, Bool.and_true] at st
    repeat' split at st
    all_goals simp at st
    all_goals subst st
    all_goals constructor
    all_goals try (case' fits => (intro w; have fw := fits w; simp only [State.set, State.free, State.record]; split <;> simp_all [VM.fits]))
    all_goals try simp only [State.set, State.free, State.record]
    all_goals first | grind [At.owns, At.early] | grind [VM.settled, VM.fits, At.owns, At.early]

theorem inv {both s} (r : Reachable asDesigned both s) : Inv both s := by
  obtain ⟨ls, e⟩ := r
  suffices ∀ ls a, Inv both a → run asDesigned both ls a = some s → Inv both s from this ls init (.start both) e
  intro ls
  induction ls with
  | nil => intro a i e; cases e; exact i
  | cons l ls ih =>
    intro a i e
    simp only [run, Option.bind_eq_some_iff] at e
    obtain ⟨b, st, e⟩ := e
    exact ih b (i.step st) e

/-- In any order of starts, saves, stops, kills and helpers that end late, for any number of VMs. -/
theorem good {both s} (r : Reachable asDesigned both s) : Good s := (inv r).good

/-! ## And a VM can start again -/

theorem run_append {r both a b c ms ns} (h : run r both ms a = some b) (k : run r both ns b = some c) :
    run r both (ms ++ ns) a = some c := by
  induction ms generalizing a with
  | nil => simp only [run, Option.some.injEq] at h; subst h; exact k
  | cons m ms ih =>
    simp only [run, Option.bind_eq_some_iff, List.cons_append] at h ⊢
    obtain ⟨d, st, h⟩ := h
    exact ⟨d, st, ih h⟩

/-- `v` is at `here` with the locks `lock`, and no helper is left. -/
structure Alone (s : State) (v : Nat) (here : At) (lock : Slot → Option Nat) : Prop where
  here : (s.vms v).here = here
  lock : s.lock = lock
  still : ∀ u, (s.vms u).helper = false

theorem Alone.clean {both s v x lock} (a : Alone s v (.given x) lock) : ∃ t, next asDesigned both s (.clean v) = some t ∧
    Alone t v (if both v then (if x = false then .second else if lock false = some v then .ready else .short) else .ready) lock := by
  obtain ⟨here, rfl, still⟩ := a
  cases h : s.last x with
  | none =>
    refine ⟨_, by simp only [next, here, h]; rfl, by simp [State.set], by rfl, fun u => ?_⟩
    simp only [State.set]; split <;> simp [still]
  | some u =>
    refine ⟨_, by simp only [next, here, h, still, Bool.and_false, Bool.false_eq_true, ite_false]; rfl, by simp [State.set], by rfl, fun w => ?_⟩
    simp only [State.set, asDesigned, ite_true]; split
    · simp
    · split
      · simp only [VM.removed]; split <;> simp [still]
      · exact still w

/-- However the earlier VMs ended, once their processes and helpers are gone a VM that has not tried yet can run, whether it
needs one slot or both. -/
theorem starts_again {both s} (r : Reachable asDesigned both s) {v} (new : (s.vms v).here = .new)
    (free : ∀ x, s.lock x = none) (still : ∀ u, (s.vms u).helper = false) :
    ∃ t, Reachable asDesigned both t ∧ (t.vms v).here = .runs ∧ (t.vms v).helper = true := by
  -- It gets what it needs,
  have ready : ∃ ls t lock, run asDesigned both ls s = some t ∧ Alone t v .ready lock := by
    have one : ∃ t, next asDesigned both s (.take v) = some t ∧ Alone t v (.given false) (fun x => if x = false then some v else none) := by
      refine ⟨_, by simp [next, new, free]; rfl, by simp [State.set], by simp, fun u => ?_⟩
      simp only [State.set]; split <;> simp [still]
    obtain ⟨a, ha, one⟩ := one
    obtain ⟨b, hb, two⟩ := one.clean (both := both)
    cases needs : both v
    · simp only [needs] at two
      exact ⟨[.take v, .clean v], b, _, by simp [run, ha, hb], two⟩
    · simp only [needs, ite_true] at two
      have three : ∃ t, next asDesigned both b (.take v) = some t ∧ Alone t v (.given true) (fun _ => some v) := by
        obtain ⟨here, lock, still⟩ := two
        refine ⟨_, by simp [next, here, lock]; rfl, by simp [State.set], by funext x; cases x <;> simp, fun u => ?_⟩
        simp only [State.set]; split <;> simp [still]
      obtain ⟨c, hc, three⟩ := three
      obtain ⟨d, hd, four⟩ := three.clean (both := both)
      simp only [needs, ite_true] at four
      exact ⟨[.take v, .clean v, .take v, .clean v], d, _, by simp [run, ha, hb, hc, hd], by simpa using four⟩
  -- and then nothing is in its way.
  obtain ⟨ls, t, lock, e, here, -, -⟩ := ready
  obtain ⟨ms, e₀⟩ := r
  have rest : ∃ w, run asDesigned both [.record v, .make v, .start v] t = some w ∧ (w.vms v).here = .runs ∧ (w.vms v).helper = true := by
    simp [run, next, here, State.set, State.record, asDesigned]
  obtain ⟨w, e', here, helper⟩ := rest
  exact ⟨w, ⟨_, run_append (run_append e₀ e) e'⟩, here, helper⟩

end Slot
