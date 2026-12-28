import PoolVerify.Spec

/-!
# Each rule matters

The code as written has no counterexample (`Proofs.lean`). Dropping one rule gives one, checked
here by the kernel.
-/

namespace Pool

def view (r : Rules) (n keep : Nat) (es : List Event) : Option (List (St × Bool)) :=
  (run r (init n keep) es).map fun s => s.slots.map fun x => (x.st, x.dirty)

/-! ## Reset and verify before a returned namespace is ready -/

/-- One namespace is built, lent and given back. -/
def returned : List Event := [.tryBuild 0, .buildOk 0, .claimArrive, .release 0 1]

/-- Without the reset it is ready while still as the tenant left it, and the next claim gets it. -/
theorem breaks_noReset :
    view { resetFirst := false } 1 1 returned = some [(.ready, true)] ∧
    view { resetFirst := false } 1 1 (returned ++ [.claimArrive]) = some [(.leased 2, true)] := by
  decide

theorem design_resets : view asWritten 1 1 returned = some [(.resetting, true)] := by decide

/-! ## A slot that starts a build wakes the next -/

/-- Four slots, two kept free. Two claims come before either parked slot runs, so their two
wakes of `lent` are one. -/
def twoClaims : List Event :=
  [.tryBuild 0, .tryBuild 1, .tryBuild 2, .tryBuild 3, .buildOk 0, .buildOk 1,
   .claimArrive, .claimArrive, .tryBuild 2, .buildOk 2]

/-- Without the second wake the pool comes to rest with one free where two are kept, and a slot
parked that would build the other. -/
theorem breaks_noRearm :
    ∃ s, run { rearm := false } (init 4 2) twoClaims = some s ∧
      (∀ e : Event, e.own = true → step { rearm := false } s e = none) ∧
      s.slots.countP isReady = 1 ∧ s.keep = 2 ∧ s.slots.countP isLeased = 2 := by
  refine ⟨_, rfl, fun e he => ?_, by decide, rfl, by decide⟩
  cases e with
  | tryBuild i => match i with
    | 0 | 1 | 2 | 3 => decide
    | _ + 4 => rfl
  | buildOk i => match i with
    | 0 | 1 | 2 | 3 => decide
    | _ + 4 => rfl
  | resetOk i => match i with
    | 0 | 1 | 2 | 3 => decide
    | _ + 4 => rfl
  | destroyed i => match i with
    | 0 | 1 | 2 | 3 => decide
    | _ + 4 => rfl
  | wake => decide
  | claimArrive => cases he
  | giveUp => cases he
  | release => cases he
  | fail => cases he
  | rekey => cases he

theorem design_rearms :
    ∃ s, run asWritten (init 4 2) twoClaims = some s ∧
      (step asWritten s (.tryBuild 3)).isSome = true := ⟨_, rfl, by decide⟩

/-! ## A returned namespace past twice what is kept is destroyed -/

/-- Three slots, one kept free: all three are lent, then given back and reset. -/
def threeReturned : List Event :=
  [.tryBuild 0, .buildOk 0, .claimArrive, .tryBuild 1, .buildOk 1, .claimArrive,
   .tryBuild 2, .buildOk 2, .claimArrive,
   .release 0 1, .resetOk 0, .release 1 2, .resetOk 1, .release 2 3]

theorem breaks_noSurplus :
    view { surplus := false } 3 1 (threeReturned ++ [.resetOk 2]) =
      some [(.ready, false), (.ready, false), (.ready, false)] := by
  decide

theorem design_destroys_the_third :
    view asWritten 3 1 threeReturned =
      some [(.ready, false), (.ready, false), (.destroying, true)] := by
  decide

end Pool
