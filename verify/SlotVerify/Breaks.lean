import SlotVerify.Spec

/-!
# Each rule is needed

For every rule of `Rules`, a run of the model without it that ends badly. VM 0 and 1 need both slots, later ones one.
-/

namespace Slot

def firstTwo (v : Nat) : Bool := v < 2

def Broken (r : Rules) : Prop := ∃ both s, Reachable r both s ∧ ¬ Good s

/-- The run `ls` is possible, and what it ends in has `bad`. -/
def After (r : Rules) (ls : List Label) (bad : State → Bool) : Bool :=
  ((run r firstTwo ls init).map bad).getD false

theorem After.broken {r : Rules} {ls : List Label} {bad : State → Bool} (h : After r ls bad = true)
    (is : ∀ s, bad s = true → ¬ Good s) : Broken r := by
  unfold After at h
  cases e : run r firstTwo ls init with
  | none => simp [e] at h
  | some s => exact ⟨_, s, ⟨ls, e⟩, is s (by simpa [e] using h)⟩

/-- VM `v`, which needs both slots, runs. -/
def up (v : Nat) : List Label := [.take v, .clean v, .take v, .clean v, .record v, .make v, .start v]

/-- VM `v`, a copy, finds slot 1 free and runs. -/
def copy (v : Nat) : List Label := [.take v, .clean v, .record v, .make v, .start v]

/-- Two VMs take a slot each, and both give up. -/
theorem breaks_inOrder : Broken { inOrder := false } :=
  After.broken (ls := [.take 0, .busy 1, .clean 0, .take 1, .busy 0, .clean 1, .short 1])
    (bad := fun s => s.refused && s.lock false == none && s.lock true == none && !s.served && !s.trouble)
    (by decide) (by
      intro s h ⟨_, _, _, _, g⟩
      simp at h
      have := g h.1.1.1.1 (by intro x; cases x <;> simp [h])
      simp [h] at this)

/-- A killed VM's helper still has slot 1's card when the next VM plugs it in. -/
theorem breaks_waits : Broken { waits := false } :=
  After.broken (ls := copy 2 ++ [.kill 2] ++ copy 3)
    (bad := fun s => (s.vms 2).helper && (s.vms 3).helper && (s.vms 2).cards false && (s.vms 3).cards false)
    (by decide) (by
      intro s h ⟨g, _⟩
      simp at h
      exact absurd (g 2 3 false h.1.1.1 h.1.1.2 h.1.2 h.2) (by decide))

/-- The record of a killed VM is written over, and nothing leads to its disk. -/
theorem breaks_cleans : Broken { cleans := false } :=
  After.broken (ls := copy 2 ++ [.kill 2, .helperEnds 2] ++ copy 3)
    (bad := fun s => (s.vms 2).here == .gone && (s.vms 2).disk == .dir && !(s.vms 2).mark
      && s.last false == some 3 && s.last true == none)
    (by decide) (by
      intro s h ⟨_, _, _, g, _⟩
      simp at h
      rcases g 2 h.1.1.1.1 (.inl h.1.1.1.2) with m | ⟨x, m⟩
      · simp [h] at m
      · cases x <;> simp [h] at m)

/-- A VM is killed after it made its disk and before it wrote its record. -/
theorem breaks_recordsFirst : Broken { recordsFirst := false } :=
  After.broken (ls := [.take 2, .clean 2, .record 2, .make 2, .kill 2])
    (bad := fun s => (s.vms 2).here == .gone && (s.vms 2).disk == .dir && !(s.vms 2).mark
      && s.last false == none && s.last true == none)
    (by decide) (by
      intro s h ⟨_, _, _, g, _⟩
      simp at h
      rcases g 2 h.1.1.1.1 (.inl h.1.1.1.2) with m | ⟨x, m⟩
      · simp [h] at m
      · cases x <;> simp [h] at m)

/-- A process that stops removes its disk under the helper. -/
theorem breaks_ends : Broken { ends := false } :=
  After.broken (ls := copy 2 ++ [.stop 2, .leave 2])
    (bad := fun s => (s.vms 2).helper && (s.vms 2).disk == .none)
    (by decide) (by
      intro s h ⟨_, g, _⟩
      simp at h
      simpa [h] using g 2 h.1)

/-- A save's process is killed when its VM has ended, and the next VM removes the only copy. -/
theorem breaks_marksFirst : Broken { marksFirst := false } :=
  After.broken (ls := up 0 ++ [.save 0, .helperEnds 0, .endForSave 0, .kill 0, .take 2, .clean 2])
    (bad := fun s => (s.vms 0).owed && (s.vms 0).disk == .none)
    (by decide) (by
      intro s h ⟨_, _, g, _⟩
      simp at h
      exact g 0 h.1 h.2)

/-- The disk fills up while the snapshot is put in place, and the process removes the VM's files as it goes. -/
theorem breaks_heeds : Broken { heeds := false } :=
  After.broken (ls := up 0 ++ [.save 0, .helperEnds 0, .endForSave 0, .fail 0, .leave 0])
    (bad := fun s => (s.vms 0).owed && (s.vms 0).disk == .none)
    (by decide) (by
      intro s h ⟨_, _, g, _⟩
      simp at h
      exact g 0 h.1 h.2)

/-- The mark goes before the snapshot is there, and the process is killed in between. -/
theorem breaks_unmarksLast : Broken { unmarksLast := false } :=
  After.broken (ls := up 0 ++ [.save 0, .helperEnds 0, .endForSave 0, .unmarkEarly 0, .move 0, .kill 0, .take 2, .clean 2])
    (bad := fun s => (s.vms 0).owed && (s.vms 0).disk == .none)
    (by decide) (by
      intro s h ⟨_, _, g, _⟩
      simp at h
      exact g 0 h.1 h.2)

end Slot
