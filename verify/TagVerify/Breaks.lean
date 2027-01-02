import TagVerify.Spec

/-! Each rule off, and a run that ends badly. -/

namespace Tag

/-- `rules` has a reachable state that is not good. -/
def Broken (rules : Rules) : Prop := ∃ s, Reachable rules s ∧ ¬Good s

theorem broken {r : Rules} {ls : List Label} {s : State} (e : run r ls init = some s) (bad : ¬Good s) : Broken r :=
  ⟨s, ⟨ls, e⟩, bad⟩

def made : List Label := [.lock, .make, .finish, .tell, .publish, .clean, .leave]

/-- Killed between the two renames, a create leaves the tag without a snapshot. The old one is at `<tag>.old`, where
nothing looks for it, and the next create removes it. -/
theorem breaks_swaps : Broken { swaps := false } :=
  broken (ls := [.lock, .make, .finish, .tell, .publish, .settle, .clean, .leave, .lock, .make, .finish, .tell, .publish, .kill])
    (s := { old := .whole, staging := .whole, left := true, had := true }) (by decide) (by simp [Good, Kept])

/-- A killed create leaves a directory that no record names. -/
theorem breaks_recordsFirst : Broken { recordsFirst := false } :=
  broken (ls := [.lock, .make, .kill]) (s := { staging := .part }) (by decide) (by simp [Good, NothingLeaks])

/-- One create is killed. The sweep takes its record while the next one is about to publish from the same directory, and
the VM of that one has ended. -/
theorem breaks_locks : Broken { locks := false } :=
  broken (ls := [.lock, .make, .kill, .lock, .make, .finish, .tell, .endVM, .sweep]) (s := { record := true, here := .ended, owed := true })
    (by decide) (by simp [Good, NothingLost])

/-- The old snapshot cannot be removed, and nobody knows of it any more. -/
theorem breaks_forgetsLast : Broken { forgetsLast := false } :=
  broken (ls := made ++ [.lock, .make, .finish, .tell, .publish, .cleanFails, .leave])
    (s := { tag := .whole, staging := .part, had := true }) (by decide) (by simp [Good, NothingLeaks])

/-- The VM has ended, the next step fails, and the create removes the only copy. -/
theorem breaks_readies : Broken { readies := false } :=
  broken (ls := [.lock, .make, .finish, .endVM, .fail]) (s := { record := true, here := .leaving, owed := true })
    (by decide) (by simp [Good, NothingLost])

end Tag
