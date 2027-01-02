import TagVerify.Spec

namespace Tag

structure Inv (s : State) : Prop where
  kept : s.had = true → s.tag = .whole
  tag : s.tag ≠ .part
  old : s.old = .none
  recorded : s.here ≠ .idle → s.record = true
  left : s.here = .idle → s.staging ≠ .none → s.left = true
  owed : s.owed = true → s.here = .ended
  whole : s.here = .whole ∨ s.here = .ready ∨ s.here = .ended → s.staging = .whole
  between : s.here ≠ .between

theorem Inv.start : Inv init := by constructor <;> simp [init]

theorem Inv.step {s t l} (i : Inv s) (st : next asDesigned s l = some t) : Inv t := by
  obtain ⟨kept, tag, old, recorded, left, owed, whole, between⟩ := i
  cases l <;> simp only [next, asDesigned, Bool.true_eq_false, and_false, or_false] at st <;> (repeat' split at st) <;>
    simp only [Option.some.injEq, reduceCtorEq] at st
  all_goals subst st
  all_goals constructor
  all_goals grind

theorem inv {s} (r : Reachable asDesigned s) : Inv s := by
  obtain ⟨ls, e⟩ := r
  suffices ∀ ls a, Inv a → run asDesigned ls a = some s → Inv s from this ls init .start e
  intro ls
  induction ls with
  | nil => intro a i e; cases e; exact i
  | cons l ls ih =>
    intro a i e
    simp only [run, Option.bind_eq_some_iff] at e
    obtain ⟨b, st, e⟩ := e
    exact ih b (i.step st) e

/-- In any order of creates, failures, kills, sweeps and deletes. -/
theorem good {s} (r : Reachable asDesigned s) : Good s := by
  obtain ⟨kept, tag, old, recorded, left, owed, whole, between⟩ := inv r
  exact ⟨kept, tag, by grind [NothingLeaks], by grind [NothingLost]⟩

/-- Whatever an earlier create left, the next one can go through and leaves nothing. -/
theorem goes_on {s} (r : Reachable asDesigned s) (free : s.here = .idle) :
    ∃ t, run asDesigned [.lock, .make, .finish, .tell, .endVM, .publish, .clean, .leave] s = some t ∧
      t.tag = .whole ∧ t.staging = .none ∧ t.old = .none ∧ t.here = .idle := by
  have := (inv r).old
  simp [run, next, asDesigned, free]

/-- A sweep with no create at work leaves nothing beside the tag. -/
theorem swept {s t} (r : Reachable asDesigned s) (st : next asDesigned s .sweep = some t) :
    t.staging = .none ∧ t.old = .none ∧ t.tag = s.tag := by
  have := (inv r).old
  simp only [next] at st
  split at st <;> simp_all
  subst st; simp_all

end Tag
