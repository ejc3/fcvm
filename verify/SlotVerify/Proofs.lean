import SlotVerify.Spec

/-!
# With every rule, nothing bad can be reached
-/

namespace Slot

/-- It has not written its record. -/
def At.early : At → Bool
  | .new | .given _ | .second | .ready => true
  | _ => false

/-- What is true of a VM by itself, wherever its process is. -/
def VM.fits (vm : VM) : Bool :=
  (match vm.here with
    | .new | .given _ | .second | .ready | .recorded => !vm.helper && vm.disk == .none && !vm.mark && !vm.owed
    | .short => false
    | .made => !vm.helper && vm.disk == .dir && !vm.owed
    | .runs => vm.disk == .dir && !vm.owed
    | .saving => vm.disk == .dir && vm.mark && !vm.owed
    | .ending => vm.disk == .dir && vm.mark
    | .ended => !vm.helper && vm.disk == .dir && vm.mark
    | .moved => !vm.helper && vm.disk == .staging && vm.mark
    | .published => !vm.helper && vm.disk == .snapshot
    | .stopping | .gone => true)
  && (!vm.helper || vm.disk == .dir)
  && (!vm.owed || vm.disk == .snapshot || (vm.disk != .none && vm.mark))

/-- Nothing of the VM is in the way of the next one in its slot, or needed by it. -/
def VM.settled (vm : VM) : Bool := !vm.helper && (vm.disk == .none || vm.disk == .snapshot || vm.mark)

structure Inv (of : Nat → Option Nat) (s : State) : Prop where
  fits : ∀ v, (s.vms v).fits = true
  /-- Whoever has a slot is at work. -/
  at_work : ∀ v x, s.lock x = some v → (s.vms v).here ≠ .new ∧ (s.vms v).here ≠ .gone
  given : ∀ v x, (s.vms v).here = .given x → s.lock x = some v
  first : ∀ v, both of v = true → (s.vms v).here = .second ∨ (s.vms v).here = .given true → s.lock false = some v
  not_yet : ∀ v, (s.vms v).here = .second ∨ (s.vms v).here = .given false → s.lock true ≠ some v
  pair : ∀ v, both of v = true → s.lock true = some v → s.lock false = some v
  ready : ∀ v, (s.vms v).here = .ready ∨ (s.vms v).here.owns = true → ∃ x, s.lock x = some v
  /-- A record names a VM from the moment that the VM wrote it, -/
  unrecorded : ∀ v x, (s.vms v).here.early = true → s.last x ≠ some v
  /-- and is right for as long as the VM has the slot. -/
  recorded : ∀ v x, (s.vms v).here.owns = true → (s.last x = some v ↔ s.lock x = some v)
  helper : ∀ v x, (s.vms v).helper = true → (s.vms v).cards x = true → s.last x = some v
  plugged : ∀ v, (s.vms v).helper = true → ∃ x, (s.vms v).cards x = true
  one : ∀ u v, (s.vms u).active = true → (s.vms v).active = true → (of u).isSome = true → of u = of v → u = v
  /-- The slot's last VM has been dealt with when its next one is past that. -/
  clean : ∀ v x u, s.lock x = some v → (s.vms v).here.early = true → (s.vms v).here ≠ .given x →
    s.last x = some u → (s.vms u).settled = true
  found : ∀ v, (s.vms v).disk = .dir ∨ (s.vms v).disk = .staging → (s.vms v).mark = true ∨ ∃ x, s.last x = some v

theorem Inv.start (of) : Inv of init := by
  constructor <;> simp [init, VM.fits, At.owns, VM.active]

theorem Inv.good {of s} (i : Inv of s) : Good of s := by
  refine ⟨?_, ?_, ?_, ?_, ?_, ?_, ?_⟩
  · intro u v x hu hv cu cv
    have a := i.helper u x hu cu
    have b := i.helper v x hv cv
    grind
  · intro u v hu hv; exact i.one u v (by simp [VM.active, hu]) (by simp [VM.active, hv])
  · intro v h; have := i.fits v; simp [VM.fits, h] at this; exact this.1.2
  · intro v h e; have := i.fits v; simp [VM.fits, h, e] at this
  · intro v _ h; exact i.found v h
  · intro u v _ hv a b; have := i.pair v hv b; rw [a] at this; exact Option.some.inj this
  · intro v x h; exact (i.at_work v x h).2

/-- The VMs that the records name are the only ones a copy has to ask about. -/
theorem Inv.alone {of s v} (i : Inv of s) (lets : s.lets asDesigned of v = true) (u) (ne : u ≠ v) (copy : (of v).isSome = true)
    (same : of u = of v) : (s.vms u).active = false := by
  cases a : (s.vms u).active with
  | false => rfl
  | true =>
    have ⟨x, h⟩ : ∃ x, s.last x = some u := by
      simp only [VM.active, Bool.or_eq_true] at a
      rcases a with a | a
      · obtain ⟨x, h⟩ := i.ready u (.inr a)
        exact ⟨x, (i.recorded u x a).mpr h⟩
      · obtain ⟨x, h⟩ := i.plugged u a
        exact ⟨x, i.helper u x a h⟩
    have f : mayStart asDesigned (u != v && (of v).isSome && of u == of v) (s.vms u).here.owns (s.vms u).helper = .go := by
      simp only [State.lets, List.all_cons, List.all_nil, Bool.and_true, Bool.and_eq_true] at lets
      cases x
      · have := lets.1; rw [h] at this; simpa using this
      · have := lets.2; rw [h] at this; simpa using this
    simp only [VM.active] at a
    simp [mayStart, asDesigned, ne, copy, same] at f
    cases o : (s.vms u).here.owns <;> cases h : (s.vms u).helper <;> simp_all

/-! ## Every step keeps it -/

theorem State.set_same {s : State} {v vm} : (s.set v vm).vms v = vm := by simp [State.set]

theorem State.set_other {s : State} {u v vm} (ne : v ≠ u) : (s.set u vm).vms v = s.vms v := by simp [State.set, ne]

theorem State.set_again {s : State} {v a b} : (s.set v a).set v b = s.set v b := by
  simp only [State.set]; congr 1; funext w; split <;> rfl

/-- Only a record makes a copy active. -/
theorem one_other {of : Nat → Option Nat} {s : State} {v : Nat} {to : VM} (one : ∀ a b, (s.vms a).active = true → (s.vms b).active = true → (of a).isSome = true → of a = of b → a = b)
    (h : to.active = true → (s.vms v).active = true) :
    ∀ a b, ((s.set v to).vms a).active = true → ((s.set v to).vms b).active = true → (of a).isSome = true → of a = of b → a = b := by
  intro a b
  simp only [State.set]
  split <;> split <;> intro ha hb
  · simp_all
  · subst_vars; exact one _ _ (h ha) hb
  · subst_vars; exact one _ _ ha (h hb)
  · exact one _ _ ha hb

theorem plugged_other {s : State} {v : Nat} {to : VM} (plugged : ∀ a, (s.vms a).helper = true → ∃ x, (s.vms a).cards x = true)
    (h : to.helper = true → ∃ x, to.cards x = true) : ∀ a, ((s.set v to).vms a).helper = true → ∃ x, ((s.set v to).vms a).cards x = true := by
  intro a
  simp only [State.set]
  split
  · exact h
  · exact plugged a

theorem VM.removed_settles {vm : VM} (fits : vm.fits = true) (off : vm.helper = false)
    (at_ : vm.here = .stopping ∨ vm.here = .gone) :
    (vm.removed asDesigned).here = vm.here ∧ (vm.removed asDesigned).helper = false ∧
      (vm.removed asDesigned).settled = true ∧ (vm.removed asDesigned).fits = true := by
  obtain ⟨h, he, c, d, m, o⟩ := vm
  simp only at off at_
  subst off
  rcases at_ with rfl | rfl <;> cases d <;> cases m <;> cases o <;>
    simp_all [VM.removed, VM.settled, VM.fits, VM.files, dealWith, asDesigned]

/-- What a slot's last VM left is removed. That VM's process is gone, or has nothing left to do but go. -/
theorem Inv.sweep {of s u} (i : Inv of s) (off : (s.vms u).helper = false)
    (at_ : (s.vms u).here = .stopping ∨ (s.vms u).here = .gone) :
    Inv of (s.set u ((s.vms u).removed asDesigned)) := by
  obtain ⟨fits, at_work, given, first, not_yet, pair, ready, unrecorded, recorded, helper, plugged, one, clean, found⟩ := i
  obtain ⟨same, still, settled, fit⟩ := VM.removed_settles (fits u) off at_
  have act : ((s.vms u).removed asDesigned).active = (s.vms u).active := by simp [VM.active, same, still, off]
  generalize (s.vms u).removed asDesigned = vm at *
  constructor
  case fits => intro w; simp only [State.set]; split <;> simp_all
  case one => exact one_other one (by simp [act])
  case plugged => exact plugged_other plugged (by simp [still])
  case found =>
    intro w; simp only [State.set]; split
    · simp only [VM.settled] at settled; grind
    · exact found w
  all_goals simp only [State.set]
  all_goals grind [At.owns, At.early]

/-- The VM given a slot goes on when the slot is dealt with. -/
theorem Inv.onward {of s v x} (i : Inv of s) (at_ : (s.vms v).here = .given x)
    (dealt : ∀ u, s.last x = some u → (s.vms u).settled = true) :
    Inv of (s.set v { s.vms v with here := Slot.onward of s v x }) := by
  obtain ⟨fits, at_work, given, first, not_yet, pair, ready, unrecorded, recorded, helper, plugged, one, clean, found⟩ := i
  have fv := fits v
  have off : (s.vms v).active = false := by revert fv; simp [VM.fits, VM.active, At.owns, at_]; grind
  have to_ : Slot.onward of s v x = .second ∧ both of v = true ∧ x = false ∨ Slot.onward of s v x = .ready := by
    have := first v
    simp only [Slot.onward]
    cases x <;> cases b : both of v <;> simp_all
  generalize Slot.onward of s v x = to at *
  have fit : ({ s.vms v with here := to } : VM).fits = true := by
    revert fv; rcases to_ with ⟨rfl, _⟩ | rfl <;> simp [VM.fits, at_]
  have off' : ({ s.vms v with here := to } : VM).active = false := by
    revert off; rcases to_ with ⟨rfl, _⟩ | rfl <;> simp [VM.active, At.owns, at_]
  constructor
  case fits => intro w; simp only [State.set]; split <;> simp_all
  case one => exact one_other one (by simp [off'])
  case plugged => exact plugged_other plugged (by simpa using plugged v)
  all_goals simp only [State.set]
  all_goals rcases to_ with ⟨rfl, _, rfl⟩ | rfl
  all_goals grind [At.owns, At.early]

/-- A process with nothing left to do goes, and its locks with it. -/
theorem Inv.goes {of s v} (i : Inv of s) (at_ : (s.vms v).here = .stopping) :
    Inv of ((s.set v { s.vms v with here := .gone }).free v) := by
  obtain ⟨fits, at_work, given, first, not_yet, pair, ready, unrecorded, recorded, helper, plugged, one, clean, found⟩ := i
  have fv := fits v
  have fit : ({ s.vms v with here := .gone } : VM).fits = true := by revert fv; simp [VM.fits, at_]
  have act : ({ s.vms v with here := .gone } : VM).active = (s.vms v).active := by simp [VM.active, At.owns, at_]
  constructor
  case fits => intro w; simp only [State.set, State.free]; split <;> simp_all
  case one => exact one_other one (by simp [act])
  case plugged => exact plugged_other plugged (by simpa using plugged v)
  all_goals simp only [State.set, State.free]
  all_goals grind [VM.settled, At.owns, At.early]

set_option maxHeartbeats 4000000 in
theorem Inv.step {of s t l} (i : Inv of s) (st : next asDesigned of s l = some t) : Inv of t := by
  cases l
  case clean v =>
    simp only [next] at st
    split at st
    · rename_i x at_
      split at st
      · rename_i none_
        simp only [Option.some.injEq] at st
        subst st
        exact i.onward at_ (by simp [none_])
      · rename_i u last
        split at st
        · simp at st
        · rename_i off
          have off : (s.vms u).helper = false := by
            cases h : (s.vms u).helper <;> simp_all [dealWith, asDesigned]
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
            (by intro w e; simp only [State.set] at e ⊢; rw [last] at e; cases e; simpa using set)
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
  case record v =>
    have al := i.alone (v := v)
    obtain ⟨fits, at_work, given, first, not_yet, pair, ready, unrecorded, recorded, helper, plugged, one, clean, found⟩ := i
    have fv := fits v
    simp only [next] at st
    split at st
    · rename_i h
      have al := al h.2
      simp only [Option.some.injEq] at st
      subst st
      constructor
      case fits =>
        intro w
        by_cases e : w = v
        · subst e; revert fv; simp [State.set, State.record, asDesigned, VM.fits, h.1]
        · simpa [State.set, State.record, asDesigned, e] using fits w
      case plugged => exact plugged_other plugged (by simpa using plugged v)
      case one => intro a b; have := al a; have := al b; simp only [State.set, State.record, asDesigned]; grind
      all_goals simp only [State.set, State.record, asDesigned]
      all_goals first | grind [At.owns, At.early] | grind [VM.settled, VM.fits, At.owns, At.early]
    · simp at st
  case unmarkEarly v => simp [next, asDesigned] at st
  case saveAgain v => simp [next, asDesigned] at st
  all_goals
    rename_i v
    obtain ⟨fits, at_work, given, first, not_yet, pair, ready, unrecorded, recorded, helper, plugged, one, clean, found⟩ := i
    have fv := fits v
    have who : ∀ x, s.lock x ≠ none → ∃ w, s.lock x = some w := fun x h => Option.ne_none_iff_exists'.mp h
    simp only [next, asDesigned, State.give, Bool.and_true] at st
    repeat' split at st
    all_goals try simp only [Option.some.injEq, reduceCtorEq] at st
    all_goals subst st
    all_goals constructor
    all_goals try (case' one => exact one_other one (by revert fv; simp_all [VM.active, At.owns, VM.fits]))
    all_goals try (case' plugged => exact plugged_other plugged (by have := plugged v; have := ready v; simp_all [At.owns]))
    all_goals try (case' fits => (intro w; have fw := fits w; simp only [State.set, State.free, State.record]; split <;> simp_all [VM.fits]))
    all_goals try simp only [State.set, State.free, State.record]
    all_goals first | grind [At.owns, At.early, VM.active] | grind [VM.settled, VM.fits, At.owns, At.early, VM.active]

theorem inv {of s} (r : Reachable asDesigned of s) : Inv of s := by
  obtain ⟨ls, e⟩ := r
  suffices ∀ ls a, Inv of a → run asDesigned of ls a = some s → Inv of s from this ls init (.start of) e
  intro ls
  induction ls with
  | nil => intro a i e; cases e; exact i
  | cons l ls ih =>
    intro a i e
    simp only [run, Option.bind_eq_some_iff] at e
    obtain ⟨b, st, e⟩ := e
    exact ih b (i.step st) e

/-- In any order of starts, saves, stops, kills, failures and helpers that end late, for any number of VMs. -/
theorem good {of s} (r : Reachable asDesigned of s) : Good of s := (inv r).good

/-! ## The table's decisions are the model's -/

/-- What a step says of its VM, if it is something that the process decides by. -/
def Label.event : Label → Option (Nat × Event)
  | .start v => some (v, .answers)
  | .save v => some (v, .save)
  | .resume v => some (v, .runsOn)
  | .saveFails v | .fail v => some (v, .lost)
  | .unmark v => some (v, .made)
  | _ => none

/-- A save is asked for, ends well or fails only where `Status.after` says so, and the VM's status is then what it says. -/
theorem follows {of s t l v e} (st : next asDesigned of s l = some t) (is : l.event = some (v, e)) :
    (s.vms v).here.status.after e = some (t.vms v).here.status := by
  cases l <;> simp only [Label.event, reduceCtorEq, Option.some.injEq, Prod.mk.injEq] at is
  all_goals obtain ⟨rfl, rfl⟩ := is
  all_goals simp only [next, asDesigned, State.give] at st
  all_goals split at st
  all_goals simp only [Option.some.injEq, reduceCtorEq] at st
  all_goals subst st
  all_goals rename_i h
  all_goals simp_all [At.status, Status.after, State.set, State.free]
  all_goals rcases h with h | h | h <;> simp [h]

/-! ## And a VM can start again -/

theorem run_append {r of a b c ms ns} (h : run r of ms a = some b) (k : run r of ns b = some c) :
    run r of (ms ++ ns) a = some c := by
  induction ms generalizing a with
  | nil => simp only [run, Option.some.injEq] at h; subst h; exact k
  | cons m ms ih =>
    simp only [run, Option.bind_eq_some_iff, List.cons_append] at h ⊢
    obtain ⟨d, st, h⟩ := h
    exact ⟨d, st, ih h⟩

/-- `v` is at `here` with the locks `lock`, and nobody else is active. -/
structure Alone (s : State) (v : Nat) (here : At) (lock : Slot → Option Nat) : Prop where
  here : (s.vms v).here = here
  lock : s.lock = lock
  still : ∀ u, (s.vms u).helper = false
  idle : ∀ u, u ≠ v → (s.vms u).here.owns = false

theorem Alone.clean {of s v x lock} (a : Alone s v (.given x) lock) : ∃ t, next asDesigned of s (.clean v) = some t ∧
    Alone t v (if both of v then (if x = false then .second else if lock false = some v then .ready else .short) else .ready) lock := by
  obtain ⟨here, rfl, still, idle⟩ := a
  cases h : s.last x with
  | none =>
    refine ⟨s.set v { s.vms v with here := Slot.onward of s v x }, by simp [next, here, h], by simp [State.set, Slot.onward], rfl, ?_, ?_⟩
    · intro u; simp only [State.set]; split <;> simp [still]
    · intro u ne; simp [State.set, ne, idle u ne]
  | some u =>
    have go : dealWith asDesigned (s.vms u).helper (s.vms u).mark (s.vms u).files ≠ .wait := by
      simp only [still, dealWith, asDesigned]; grind
    refine ⟨(s.set u ((s.vms u).removed asDesigned)).set v { s.vms v with here := Slot.onward of s v x },
      by simp [next, here, h, go]; simp [asDesigned], by simp [State.set, Slot.onward], rfl, ?_, ?_⟩
    · intro w; simp only [State.set, VM.removed]; split
      · simp [still]
      · split
        · split <;> simp [still]
        · exact still w
    · intro w ne; simp only [State.set, VM.removed, ne, ite_false]; split
      · rename_i e; subst e; split <;> simp [idle w ne]
      · exact idle w ne

/-- However the earlier VMs ended, once their processes and helpers are gone a VM that has not tried yet can run from there,
whether it needs one slot or both. -/
theorem starts_again {of s} (r : Reachable asDesigned of s) {v} (new : (s.vms v).here = .new)
    (free : ∀ x, s.lock x = none) (still : ∀ u, (s.vms u).helper = false) :
    ∃ ls t, run asDesigned of ls s = some t ∧ (t.vms v).here = .runs ∧ (t.vms v).helper = true := by
  have idle : ∀ u, (s.vms u).here.owns = false := by
    intro u
    cases h : (s.vms u).here.owns with
    | false => rfl
    | true => obtain ⟨x, l⟩ := (inv r).ready u (.inr h); simp [free] at l
  -- It gets what it needs,
  have ready : ∃ ls t lock, run asDesigned of ls s = some t ∧ Alone t v .ready lock := by
    have one : ∃ t, next asDesigned of s (.take v) = some t ∧ Alone t v (.given false) (fun x => if x = false then some v else none) := by
      refine ⟨_, by simp [next, new, free]; rfl, by simp [State.set], by simp, ?_, ?_⟩
      · intro u; simp only [State.set]; split <;> simp [still]
      · intro u ne; simp [State.set, ne, idle]
    obtain ⟨a, ha, one⟩ := one
    obtain ⟨b, hb, two⟩ := one.clean (of := of)
    cases needs : both of v
    · simp only [needs] at two
      exact ⟨[.take v, .clean v], b, _, by simp [run, ha, hb], two⟩
    · simp only [needs, ite_true] at two
      have three : ∃ t, next asDesigned of b (.take v) = some t ∧ Alone t v (.given true) (fun _ => some v) := by
        obtain ⟨here, lock, still, idle⟩ := two
        refine ⟨_, by simp [next, here, lock]; rfl, by simp [State.set], by funext x; cases x <;> simp, ?_, ?_⟩
        · intro u; simp only [State.set]; split <;> simp [still]
        · intro u ne; simp [State.set, ne, idle u ne]
      obtain ⟨c, hc, three⟩ := three
      obtain ⟨d, hd, four⟩ := three.clean (of := of)
      simp only [needs, ite_true] at four
      exact ⟨[.take v, .clean v, .take v, .clean v], d, _, by simp [run, ha, hb, hc, hd], by simpa using four⟩
  -- and then nothing is in its way.
  obtain ⟨ls, t, lock, e, here, -, still, idle⟩ := ready
  have lets : t.lets asDesigned of v = true := by
    have go : ∀ u, mayStart asDesigned (u != v && (of v).isSome && of u == of v) (t.vms u).here.owns (t.vms u).helper = .go := by
      intro u
      by_cases ne : u = v
      · simp [ne, mayStart]
      · simp [still, idle u ne, mayStart]
    simp only [State.lets, List.all_cons, List.all_nil, Bool.and_true, Bool.and_eq_true]
    constructor <;> split <;> simp [go]
  have rest : ∃ w, run asDesigned of [.record v, .make v, .start v] t = some w ∧ (w.vms v).here = .runs ∧ (w.vms v).helper = true := by
    have lets : t.lets {} of v = true := lets
    simp [run, next, here, lets, State.set, State.record, asDesigned]
  obtain ⟨w, e', here, helper⟩ := rest
  exact ⟨_, w, run_append e e', here, helper⟩

end Slot
