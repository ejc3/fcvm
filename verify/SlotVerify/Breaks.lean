import SlotVerify.Spec

/-!
# Each rule is needed

For every rule of `Rules`, a run of the model without it that ends badly.
-/

namespace Slot

/-- VM 0 and 1 are to be saved. 2 and 3 are copies of two snapshots, and the later ones of a third. -/
def cast (v : Nat) : Option Nat := if v < 2 then none else some (min v 4)

def Broken (r : Rules) : Prop := ∃ of s, Reachable r of s ∧ ¬ Good of s

/-- The run `ls` is possible, and what it ends in has `bad`. -/
def After (r : Rules) (ls : List Label) (bad : State → Bool) : Bool :=
  ((run r cast ls init).map bad).getD false

theorem After.broken {r : Rules} {ls : List Label} {bad : State → Bool} (h : After r ls bad = true)
    (is : ∀ s, bad s = true → ¬ Good cast s) : Broken r := by
  unfold After at h
  cases e : run r cast ls init with
  | none => simp [e] at h
  | some s => exact ⟨_, s, ⟨ls, e⟩, is s (by simpa [e] using h)⟩

/-- VM `v`, which needs both slots, runs. -/
def up (v : Nat) : List Label := [.take v, .clean v, .take v, .clean v, .record v, .make v, .start v]

/-- VM `v`, a copy, finds slot 1 free and runs. -/
def copy (v : Nat) : List Label := [.take v, .clean v, .record v, .make v, .start v]

/-- VM 0 ended while it was saved, and nothing is left of it. -/
def lost (s : State) : Bool := (s.vms 0).owed && (s.vms 0).disk == .none

theorem lost.bad (s) (h : lost s = true) : ¬ Good cast s := by
  intro ⟨_, _, _, g, _⟩
  simp [lost] at h
  exact g 0 h.1 h.2

/-- VM 2 is gone, and nothing leads to its disk. -/
def leaked (s : State) : Bool :=
  (s.vms 2).here == .gone && (s.vms 2).disk == .dir && !(s.vms 2).mark && s.last false != some 2 && s.last true != some 2

theorem leaked.bad (s) (h : leaked s = true) : ¬ Good cast s := by
  intro ⟨_, _, _, _, g, _⟩
  simp [leaked] at h
  rcases g 2 h.1.1.1.1 (.inl h.1.1.1.2) with m | ⟨x, m⟩
  · simp [h] at m
  · cases x <;> simp [h] at m

/-- Two VMs that need both slots take one each. -/
theorem breaks_inOrder : Broken { inOrder := false } :=
  After.broken (ls := [.take 0, .busy 1, .clean 0, .take 1])
    (bad := fun s => s.lock false == some 0 && s.lock true == some 1)
    (by decide) (by
      intro s h ⟨_, _, _, _, _, g, _⟩
      simp at h
      exact absurd (g 0 1 (by decide) (by decide) h.1 h.2) (by decide))

/-- A killed VM's helper still has slot 1's card when the next VM plugs it in. -/
theorem breaks_waits : Broken { waits := false } :=
  After.broken (ls := copy 2 ++ [.kill 2] ++ copy 3)
    (bad := fun s => (s.vms 2).helper && (s.vms 3).helper && (s.vms 2).cards false && (s.vms 3).cards false)
    (by decide) (by
      intro s h ⟨g, _⟩
      simp at h
      exact absurd (g 2 3 false h.1.1.1 h.1.1.2 h.1.2 h.2) (by decide))

/-- The record of a killed VM is written over. -/
theorem breaks_cleans : Broken { cleans := false } :=
  After.broken (ls := copy 2 ++ [.kill 2, .helperEnds 2] ++ copy 3) (bad := leaked) (by decide) leaked.bad

/-- The same, because its files could not be removed. -/
theorem breaks_insists : Broken { insists := false } :=
  After.broken (ls := copy 2 ++ [.kill 2, .helperEnds 2, .take 3, .cleanFails 3, .record 3]) (bad := leaked) (by decide) leaked.bad

/-- Two copies of one snapshot run, in a slot each. -/
theorem breaks_oneCopy : Broken { oneCopy := false } :=
  After.broken (ls := copy 4 ++ [.busy 5, .take 5, .clean 5, .record 5, .make 5, .start 5])
    (bad := fun s => (s.vms 4).helper && (s.vms 5).helper)
    (by decide) (by
      intro s h ⟨_, g, _⟩
      simp at h
      exact absurd (g 4 5 h.1 h.2 (by decide) (by decide)) (by decide))

/-- A VM is killed after it made its disk and before it wrote its record. -/
theorem breaks_recordsFirst : Broken { recordsFirst := false } :=
  After.broken (ls := [.take 2, .clean 2, .record 2, .make 2, .kill 2]) (bad := leaked) (by decide) leaked.bad

/-- A process that stops removes its disk under the helper. -/
theorem breaks_ends : Broken { ends := false } :=
  After.broken (ls := copy 2 ++ [.stop 2, .leave 2])
    (bad := fun s => (s.vms 2).helper && (s.vms 2).disk == .none)
    (by decide) (by
      intro s h ⟨_, _, g, _⟩
      simp at h
      simpa [h] using g 2 h.1)

/-- A save's process is killed when its VM has ended, and the next VM removes the only copy. -/
theorem breaks_marksFirst : Broken { marksFirst := false } :=
  After.broken (ls := up 0 ++ [.save 0, .helperEnds 0, .endForSave 0, .endsForSave 0, .kill 0, .take 2, .clean 2]) (bad := lost) (by decide) lost.bad

/-- The disk is full: the memory is not written, the VM does not run on, and its process removes its files. -/
theorem breaks_asksFirst : Broken { asksFirst := false } :=
  After.broken (ls := up 0 ++ [.save 0, .saveFails 0, .helperEnds 0, .leave 0]) (bad := lost) (by decide) lost.bad

/-- A save fails after its VM has ended, and one that was waiting for it removes what is left. -/
theorem breaks_once : Broken { once := false } :=
  After.broken (ls := up 0 ++ [.save 0, .helperEnds 0, .endForSave 0, .endsForSave 0, .move 0, .fail 0, .saveAgain 0, .leave 0])
    (bad := lost) (by decide) lost.bad

/-- The disk fills up while the snapshot is put in place, and the process removes the VM's files as it goes. -/
theorem breaks_heeds : Broken { heeds := false } :=
  After.broken (ls := up 0 ++ [.save 0, .helperEnds 0, .endForSave 0, .endsForSave 0, .fail 0, .leave 0]) (bad := lost) (by decide) lost.bad

/-- The mark goes before the snapshot is there, and the process is killed in between. -/
theorem breaks_unmarksLast : Broken { unmarksLast := false } :=
  After.broken (ls := up 0 ++ [.save 0, .helperEnds 0, .endForSave 0, .endsForSave 0, .unmarkEarly 0, .move 0, .kill 0, .take 2, .clean 2])
    (bad := lost) (by decide) lost.bad

/-- A VM that has left still has its slot. -/
theorem breaks_unlocks : Broken { unlocks := false } :=
  After.broken (ls := copy 2 ++ [.helperEnds 2, .stop 2, .leave 2])
    (bad := fun s => s.lock false == some 2 && (s.vms 2).here == .gone)
    (by decide) (by
      intro s h ⟨_, _, _, _, _, _, g⟩
      simp at h
      exact g 2 false h.1 h.2)

end Slot
