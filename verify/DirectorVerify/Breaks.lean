import DirectorVerify.Proofs

/-!
# Each rule is needed

For every rule of `Rules`, a run of the model without it that ends with two VMs.
-/

namespace Director

def Broken (r : Rules) : Prop := ∃ s, Reachable r s ∧ ¬ Good s


instance (s : State) : Decidable (Good s) := inferInstanceAs (Decidable (¬ _))

/-- It looks and both answer. -/
theorem Reachable.both {r : Rules} {s : State} (reach : Reachable r s) : ∃ t, Reachable r t ∧
    t.look = s.look + 1 ∧ t.acted = false ∧ t.wire = s.wire ∧
    (∀ h, t.hosts h = { s.hosts h with look := s.look + 1 }) ∧
    ∀ h, t.answers h = some ((s.hosts h).saysEmpty r) := by
  have p := reach.tail (.looks _)
  have p := p.tail (.answers (h := false) (l := s.look + 1) true (by simp))
  have p := p.tail (.answers (h := true) (l := s.look + 1) true (by simp))
  exact ⟨_, p, by simp [State.set], by simp [State.set], by simp [State.set],
    fun h => by cases h <;> simp [State.set], fun h => by cases h <;> simp [State.set]⟩

/-- Two starts that were sent at looks that the hosts heed, or need not heed. -/
theorem Reachable.two {r : Rules} {s : State} (reach : Reachable r s) (l m : Nat)
    (a : s.wire ⟨false, l, .up⟩ = true) (b : s.wire ⟨true, m, .up⟩ = true)
    (ha : r.last → (s.hosts false).look = l) (hb : r.last → (s.hosts true).look = m) : Broken r :=
  ⟨_, (reach.tail (.ups a ha)).tail (.ups (h := true) (l := m) (by simp [State.take, State.set, b])
    (by simpa [State.take, State.set] using hb)), by simp [Good, State.set, State.take, Host.holds]⟩

theorem empty_init (r : Rules) (h : Bool) : (init.hosts h).saysEmpty r = true := by
  simp [init, Host.saysEmpty]

/-- After the first look, the director has host A start the VM, which it does. -/
theorem one_up (r : Rules) : ∃ t, Reachable r t ∧ t.look = 1 ∧
    t.hosts false = { vm := true, look := 1 } ∧ t.hosts true = { look := 1 } := by
  obtain ⟨s, reach, look, acted, wire, hosts, answers⟩ := (Reachable.refl (r := r)).both
  have p := reach.tail (.starts false (fun _ => acted) (by simp [answers, empty_init])
    (fun _ => by simp [answers, empty_init]) (by simp [answers, empty_init]))
  have p := p.tail (.ups (h := false) (l := 1) (by simp [look, init]) (fun _ => by simp [hosts, init]))
  exact ⟨_, p, by simp [State.set, State.take, look, init], by simp [State.set, State.take, hosts, init],
    by simp [State.set, State.take, hosts, init]⟩

/-- A host that is busy with something and says that it has nothing: the other starts a VM. -/
theorem second {r : Rules} {s : State} (reach : Reachable r s) (has : (s.hosts false).holds = true)
    (other : s.hosts true = { look := s.look }) (says : (s.hosts false).saysEmpty r = true) :
    Broken r := by
  obtain ⟨t, p, look, acted, _, hosts, answers⟩ := reach.both
  have e : ∀ h, t.answers h = some true := by
    intro h; cases h
    · rw [answers, says]
    · simp [answers, other, Host.saysEmpty]
  have p := p.tail (.starts true (fun _ => acted) (e _) (fun _ => e _) (by simp [e]))
  have p := p.tail (.ups (h := true) (l := t.look) (by simp) (fun _ => by simp [hosts, look]))
  refine ⟨_, p, ?_⟩
  have has : (t.hosts false).holds = true := by rw [hosts]; exact has
  simp only [Good, State.set, State.take]
  simp only [Host.holds, Bool.or_eq_true] at has ⊢
  grind

/-- Host B's answer is missing, because it has the VM and does not answer, and A starts another. -/
theorem breaks_both : Broken { both := false } := by
  have p := (Reachable.refl (r := { both := false })).both
  obtain ⟨s, reach, look, acted, wire, hosts, answers⟩ := p
  have p := reach.tail (.starts true (fun _ => acted) (by simp [answers, empty_init])
    (fun _ => by simp [answers, empty_init]) (by simp [answers, empty_init]))
  have p := p.tail (.ups (h := true) (l := 1) (by simp [look, init]) (fun _ => by simp [hosts, init]))
  have p := p.tail (.looks _)
  have p := p.tail (.answers (h := false) (l := 2) true (by simp [State.set, State.take, look, init]))
  have p := p.tail (.starts false (by simp [State.set, State.take])
    (by simp [State.set, State.take, look, init, hosts, Host.saysEmpty]) (by simp)
    (by simp [State.set, State.take]))
  have p := p.tail (.ups (h := false) (l := 2) (by simp [State.set, State.take, look, init])
    (by simp [State.set, State.take]))
  exact ⟨_, p, by simp [Good, State.set, State.take, Host.holds]⟩

/-- A start is late, and the director looks again and has the other host start the VM. Both arrive. -/
theorem breaks_last : Broken { last := false } := by
  obtain ⟨s, reach, look, acted, wire, hosts, answers⟩ := (Reachable.refl (r := { last := false })).both
  have p := reach.tail (.starts false (fun _ => acted) (by simp [answers, empty_init])
    (fun _ => by simp [answers, empty_init]) (by simp [answers, empty_init]))
  obtain ⟨t, p, look', acted', wire', hosts', answers'⟩ := p.both
  have e : ∀ h, t.answers h = some true := by
    intro h; rw [answers']; simp [hosts, init, Host.saysEmpty]
  have p := p.tail (.starts true (fun _ => acted') (e _) (fun _ => e _) (by simp [e]))
  exact p.two 1 t.look (by simp [wire', look, init]) (by simp) (by simp) (by simp)

/-- After one look the director has both hosts start the VM. -/
theorem breaks_once : Broken { once := false } := by
  obtain ⟨s, reach, look, acted, wire, hosts, answers⟩ := (Reachable.refl (r := { once := false })).both
  have e : ∀ h, s.answers h = some true := by intro h; rw [answers]; simp [empty_init]
  have p := reach.tail (.starts false (by simp) (e _) (fun _ => e _) (by simp [e]))
  have p := p.tail (.starts true (by simp) (e _) (fun _ => e _) (by simp [e]))
  exact p.two 1 1 (by simp [look, init]) (by simp [look, init]) (by simp [hosts, init])
    (by simp [hosts, init])

/-- A host starts a VM and says that it has none until the guest runs. -/
theorem breaks_starting : Broken { starting := false } := by
  obtain ⟨s, reach, look, a, b⟩ := one_up { starting := false }
  exact second reach (by simp [a, Host.holds]) (by simp [b, look]) (by simp [a, Host.saysEmpty])

/-- A VM has been ended to be moved and its snapshot is not there yet, and a new VM is started in its
place. -/
theorem breaks_saving : Broken { saving := false } := by
  obtain ⟨s, reach, look, a, b⟩ := one_up { saving := false }
  obtain ⟨t, p, look', acted, _, hosts, answers⟩ := reach.both
  have p := p.tail (.saves false (fun _ => acted) (by simp [answers, a, Host.saysEmpty]))
  have p := p.tail (.begins (h := false) (l := t.look) (by simp) (by simp [hosts, look'])
    (by simp [hosts, a]))
  have p := p.tail (.ends (h := false))
  refine second p ?_ ?_ ?_ <;>
    simp [State.set, State.take, hosts, a, b, look', Host.holds, Host.saysEmpty]

end Director
