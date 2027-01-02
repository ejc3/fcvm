import DirectorVerify.Spec

/-!
# There is one VM, and there will be one again
-/

namespace Director

/-- A host would still do this. -/
def Heeded (s : State) (c : Command) : Prop := s.wire c ∧ (s.hosts c.host).look = c.look

structure Inv (s : State) : Prop where
  one : Good s
  /-- No look is ahead of the director's. -/
  asked_le : ∀ h l, s.asked h l → l ≤ s.look
  wire_le : ∀ c, s.wire c → c.look ≤ s.look
  /-- What was sent at the last look was sent after both had answered, as the one thing. -/
  wire_now : ∀ c, s.wire c → c.look = s.look → s.acted = true
  one_each : ∀ c d, s.wire c → s.wire d → c.look = d.look → c = d
  /-- A host that answered is not asked that again. -/
  answered : ∀ h, s.answers h ≠ none → s.asked h s.look = false
  up_answered : ∀ c, s.wire c → c.work = .up → ∀ h, s.asked h c.look = false
  own_answered : ∀ c, s.wire c → s.asked c.host c.look = false
  /-- A command is heeded only until a later look arrives. -/
  heeded : ∀ c, Heeded s c → ∀ l, c.look < l → l ≤ s.look → s.asked c.host l = true
  /-- A host said that it has nothing, and nothing has been sent since. -/
  empty : ∀ h, s.answers h = some true → s.acted = false → (s.hosts h).holds = false
  /-- Nothing that a host would still do is under way while a start is. -/
  quiet : ∀ c, Heeded s c → c.work = .up → ∀ h, (s.hosts h).holds = false

theorem Inv.start : Inv init := by
  constructor <;> simp [init, Good, Host.holds, Heeded]

theorem says_empty {h : Host} (e : h.saysEmpty asDesigned = true) : h.holds = false := by
  revert e; cases h; simp [Host.saysEmpty, Host.holds, asDesigned]

/-- A host that has answered the last look does nothing until the director acts on it. -/
theorem Inv.idle {s : State} (i : Inv s) {h} (told : s.answers h ≠ none) (free : s.acted = false)
    {c} (sent : Heeded s c) : c.host ≠ h := by
  intro at_
  have le := i.wire_le c sent.1
  have now := i.wire_now c sent.1
  have later := i.heeded c sent s.look
  have asked := i.answered h told
  grind

/-- A start leaves no room for another command. -/
theorem Inv.alone {s : State} (i : Inv s) {c d} (hc : Heeded s c) (hd : Heeded s d)
    (up : c.work = .up) (also : d.work = .up) : c = d := by
  have c_le := i.wire_le c hc.1
  have d_le := i.wire_le d hd.1
  have hc' := i.heeded c hc d.look
  have hd' := i.heeded d hd c.look
  have c_up := i.up_answered c hc.1 up d.host
  have d_up := i.up_answered d hd.1 also c.host
  have same := i.one_each c d hc.1 hd.1
  grind

theorem Inv.step {s t : State} (i : Inv s) (st : Step asDesigned s t) : Inv t := by
  have idle := @i.idle
  have alone := @i.alone
  obtain ⟨one, asked_le, wire_le, wire_now, one_each, answered, up_answered, own_answered, heeded,
    empty, quiet⟩ := i
  cases st with
  | looks =>
    constructor <;> simp only [Good, Heeded] at * <;> grind
  | answers told asked =>
    have := @says_empty
    constructor <;> simp only [Good, Heeded, State.set, Host.holds] at * <;> grind
  | starts h free e other none =>
    have free := free rfl
    have other := other rfl
    have all : ∀ x, s.answers x = some true := by
      intro x; cases x <;> cases h <;> simp_all
    constructor <;> simp only [Good, Heeded] at * <;> grind
  | saves h free has =>
    have free := free rfl
    constructor <;> simp only [Good, Heeded] at * <;> grind
  | refuses sent => constructor <;> simp only [Good, Heeded, State.take] at * <;> grind
  | ups sent heeds =>
    have sent' : Heeded s _ := ⟨sent, heeds rfl⟩
    have idle := fun h told free => idle (h := h) told free sent'
    have alone := fun d (hd : Heeded s d) => alone sent' hd rfl
    have quiet' := quiet _ sent' rfl
    constructor <;> simp only [Good, Heeded, State.take, State.set, Host.holds] at * <;> grind
  | begins sent heeds vm =>
    have heeds := heeds rfl
    constructor <;> simp only [Good, Heeded, State.take, State.set, Host.holds] at * <;> grind
  | runs vm => constructor <;> simp only [Good, Heeded, State.set, Host.holds] at * <;> grind
  | ends => constructor <;> simp only [Good, Heeded, State.set, Host.holds] at * <;> grind
  | saved => constructor <;> simp only [Good, Heeded, State.set, Host.holds] at * <;> grind
  | dies => constructor <;> simp only [Good, Heeded, State.set, Host.holds] at * <;> grind

theorem inv {s : State} (r : Reachable asDesigned s) : Inv s := by
  induction r with
  | refl => exact .start
  | tail _ st ih => exact ih.step st

/-- There is never more than one VM, in any order of looks, answers, commands that come late or
never, directors that are started again, crashes and machines that are replaced. -/
theorem good {s : State} (r : Reachable asDesigned s) : Good s := (inv r).one

/-- A start that a host would still heed finds nothing on either host: no VM and no save. -/
theorem alone {s : State} (r : Reachable asDesigned s) {h l} (sent : s.wire ⟨h, l, .up⟩ = true)
    (heeds : (s.hosts h).look = l) (x : Bool) : (s.hosts x).holds = false :=
  (inv r).quiet _ ⟨sent, heeds⟩ rfl x

/-! ## There will be one again -/

inductive Path (r : Rules) : State → State → Prop
  | refl (s) : Path r s s
  | tail {s t u} : Path r s t → Step r t u → Path r s u

/-- From any state, looks, answers and a start that get through lead to a VM that runs: the one there
is, or one on whichever host the director chooses. -/
theorem comes_back (s : State) (choice : Bool) :
    ∃ t, Path asDesigned s t ∧ ∃ h, (t.hosts h).vm = true ∧ (t.hosts h).ready = true ∧
      (t.hosts h).saving = false ∧ ((∀ x, (s.hosts x).vm = false) → h = choice) := by
  by_cases has : ∃ h, (s.hosts h).vm = true
  · obtain ⟨h, vm⟩ := has
    exact ⟨_, .tail (.tail (.refl s) (.saved (h := h))) (.runs (h := h) (by simp [State.set, vm])), h,
      by simp [State.set, vm], by simp [State.set], by simp [State.set],
      fun none => by simp [none h] at vm⟩
  · have none : ∀ x, (s.hosts x).vm = false := by simpa using has
    have p := (Path.refl (r := asDesigned) s).tail (.saved (h := false))
    have p := p.tail (.saved (h := true))
    have p := p.tail (.looks _)
    have p := p.tail (.answers (h := false) (l := s.look + 1) true (by simp [State.set]))
    have p := p.tail (.answers (h := true) (l := s.look + 1) true (by simp [State.set]))
    have p := p.tail (.starts choice (fun _ => by simp [State.set])
      (by cases choice <;> simp [State.set, Host.saysEmpty, asDesigned, none])
      (fun _ => by cases choice <;> simp [State.set, Host.saysEmpty, asDesigned, none])
      (by cases choice <;> simp [State.set, Host.saysEmpty, asDesigned, none]))
    have p := p.tail (.ups (h := choice) (l := s.look + 1) (by simp [State.set])
      (fun _ => by cases choice <;> simp [State.set]))
    have p := p.tail (.runs (h := choice) (by simp [State.set]))
    exact ⟨_, p, choice, by simp [State.set, State.take], by simp [State.set, State.take],
      by cases choice <;> simp [State.set, State.take], fun _ => rfl⟩

/-! ## What the director decides is such a step -/

theorem able_base {found prefer h} (m : h ∈ able found prefer) :
    ∃ f, found h = some f ∧ f.base = true := by
  have := (List.mem_filter.mp m).2
  cases f : found h <;> simp_all

theorem mem_able {found prefer h f} (is : found h = some f) (base : f.base = true) :
    h ∈ able found prefer :=
  List.mem_filter.mpr ⟨by cases h <;> cases prefer <;> simp, by simp [is, base]⟩

theorem newest_ge {found tag last x f} (n : newest found = some last) (is : found x = some f)
    (has : tag ∈ f.saved) : tag ≤ last :=
  (List.max?_eq_some_iff.mp n).2 tag
    (List.mem_flatMap.mpr ⟨x, by cases x <;> simp, by simp [is, has]⟩)

theorem of_untried {found spent tag h} (u : untried found spent tag h = true) :
    (∃ f, found h = some f ∧ tag ∈ f.saved) ∧ (tag, h) ∉ spent := by
  simp only [untried, Bool.and_eq_true, Bool.not_eq_true', List.contains_eq_mem,
    decide_eq_false_iff_not] at u
  refine ⟨?_, u.2⟩
  cases is : found h <;> simp_all

theorem of_empty {found x} (e : empty found x = true) :
    ∃ f, found x = some f ∧ f.vm = false ∧ f.busy = false := by
  cases is : found x <;> simp_all [empty]

theorem decide_start {found spent prefer d} (is : decide found spent prefer = d)
    (not_here : ∀ h, d ≠ .here h) (not_wait : d ≠ .wait) :
    (∀ x, empty found x = true) ∧ start found spent prefer = d := by
  unfold decide at is
  split at is; · exact absurd is.symm (not_here _)
  split at is; · exact absurd is.symm (not_here _)
  split at is
  · rename_i e
    simp only [Bool.and_eq_true] at e
    exact ⟨fun x => by cases x <;> simp [e], is⟩
  · exact absurd is.symm not_wait

/-- It restores the newest snapshot there is, on a host that has it, holds the base and has not tried
it, and only when both hosts say that they have nothing (`Step.starts`). -/
theorem decide_restores {found spent prefer tag h} (is : decide found spent prefer = .restore tag h) :
    (∀ x, ∃ f, found x = some f ∧ f.vm = false ∧ f.busy = false) ∧
    (∃ f, found h = some f ∧ f.base = true ∧ tag ∈ f.saved) ∧ (tag, h) ∉ spent ∧
      ∀ x f, found x = some f → ∀ other ∈ f.saved, other ≤ tag := by
  obtain ⟨e, is⟩ := decide_start is (by simp) (by simp)
  refine ⟨fun x => of_empty (e x), ?_⟩
  unfold start at is
  split at is
  · rename_i last n
    obtain ⟨_, top, same⟩ := Option.bind_eq_some_iff.mp n
    obtain ⟨_, _, rfl⟩ := Option.map_eq_some_iff.mp same
    split at is
    · rename_i x to
      simp only [Decision.restore.injEq] at is
      obtain ⟨rfl, rfl⟩ := is
      obtain ⟨f, at_, base⟩ := able_base (List.mem_of_find?_eq_some to)
      obtain ⟨⟨g, at', has⟩, new⟩ := of_untried (List.find?_some to)
      rw [at_] at at'; cases at'
      exact ⟨⟨f, at_, base, has⟩, new, fun y g is other has => newest_ge top is has⟩
    · simp at is
  · split at is <;> simp at is

/-- It gives a VM up, and starts another, only if there is no snapshot, or every host that has the
newest has tried it. An older one is no use: the proxies refuse it (`Move.good`). -/
theorem decide_gives_up {found spent prefer h} (is : decide found spent prefer = .anew h) :
    (∀ x, ∃ f, found x = some f ∧ f.vm = false ∧ f.busy = false) ∧
    (∃ f, found h = some f ∧ f.base = true) ∧
      ∀ x f tag, found x = some f → tag ∈ f.saved → ∃ last, newest found = some last ∧ tag ≤ last ∧
        ∀ y g, found y = some g → last ∈ g.saved → (last, y) ∈ spent := by
  obtain ⟨e, is⟩ := decide_start is (by simp) (by simp)
  refine ⟨fun x => of_empty (e x), ?_⟩
  unfold start at is
  split at is
  · split at is <;> simp at is
  rename_i none
  split at is
  · rename_i eq
    simp only [Decision.anew.injEq] at is
    subst is
    refine ⟨able_base (eq ▸ List.mem_cons_self), fun x f tag at_ has => ?_⟩
    cases n : newest found with
    | none =>
      simp only [newest, List.max?_eq_none_iff] at n
      have : tag ∈ [false, true].flatMap fun h => (found h).elim [] (·.saved) :=
        List.mem_flatMap.mpr ⟨x, by cases x <;> simp, by simp [at_, has]⟩
      simp [n] at this
    | some last =>
      refine ⟨last, rfl, newest_ge n at_ has, fun y g at_ has => ?_⟩
      simp only [n, Option.bind_some, Option.map_eq_none_iff, List.find?_eq_none] at none
      have := none y (by cases y <;> simp)
      simpa [untried, at_, has] using this
  · simp at is

/-- It waits only for a host that does not answer, is busy or lacks the base. -/
theorem decide_waits {found spent prefer} (is : decide found spent prefer = .wait) :
    ∃ x, found x = none ∨ ∃ f, found x = some f ∧ (f.busy = true ∨ f.base = false) := by
  cases hf : found false with
  | none => exact ⟨_, .inl hf⟩
  | some f => cases ht : found true with
    | none => exact ⟨_, .inl ht⟩
    | some t =>
      by_cases ok : f.busy = false ∧ t.busy = false ∧ f.base = true ∧ t.base = true
      · exfalso
        obtain ⟨b, c, d, e⟩ := ok
        have all : ∀ h, h ∈ able found prefer := fun h => by
          cases h <;> exact mem_able (by assumption) (by assumption)
        unfold decide at is
        split at is; · simp at is
        split at is; · simp at is
        split at is
        · unfold start at is
          split at is
          · rename_i last n
            obtain ⟨_, n, same⟩ := Option.bind_eq_some_iff.mp n
            obtain ⟨x, to, rfl⟩ := Option.map_eq_some_iff.mp same
            split at is
            · simp at is
            · rename_i none
              exact List.find?_eq_none.mp none x (all x) (List.find?_some to)
          · split at is
            · simp at is
            · rename_i nobody
              have := all true
              simp [nobody] at this
        · simp_all [runs, empty]
      · simp only [Classical.not_and_iff_not_or_not, Bool.not_eq_false, Bool.not_eq_true] at ok
        rcases ok with h | h | h | h
        · exact ⟨_, .inr ⟨f, hf, .inl h⟩⟩
        · exact ⟨_, .inr ⟨t, ht, .inl h⟩⟩
        · exact ⟨_, .inr ⟨f, hf, .inr h⟩⟩
        · exact ⟨_, .inr ⟨t, ht, .inr h⟩⟩

end Director
