import ExecVerify.Spec

/-!
# What `ACK2` and `GO` give, for any number of attempts, clones and snapshots
-/

namespace Exec

/-- The guest holds `GO` or has acted on it. -/
def Holds (c : Conn) : Prop := c = .goQ ∨ c = .go ∨ c = .started

/-- A guest holds `GO` only for the attempt the client wrote it on. -/
def Only (g : Guest) (o : Option Nat) : Prop := ∀ n, Holds (g n) → o = some n

/-- What the source has spawned: one command, on the attempt `GO` was written on, or none. -/
def spawned (s : State) : Nat :=
  match s.goOn with
  | some n => if s.src n = .started then 1 else 0
  | none => 0

theorem spawned_le (s : State) : spawned s ≤ 1 := by
  unfold spawned
  cases s.goOn with
  | none => exact Nat.zero_le _
  | some n => dsimp only; split <;> omega

structure Inv (r : Rules) (s : State) : Prop where
  src : Only s.src s.goOn
  clones : ∀ c ∈ s.clones, Only c s.goOn
  before : (∀ n, s.client = .waiting n → s.goOn = none) ∧ (s.client = .notStarted → s.goOn = none)
  during : ∀ n, s.client = .sent n → s.goOn = some n
  once : s.srcStarts = spawned s
  unsent : s.goOn = none → s.cloneStarts = 0
  finished : s.client = .done → s.srcStarts = 1
  /-- under `quiet` no clone holds a `GO` it can still act on -/
  still : r.quiet = true → (∀ c ∈ s.clones, ∀ n, c n ≠ .goQ ∧ c n ≠ .go) ∧ s.cloneStarts = 0

theorem inv_init (r : Rules) : Inv r {} where
  src := by intro n h; simp [Holds] at h
  clones := by simp
  before := by simp
  during := by simp
  once := rfl
  unsent := by simp
  finished := by simp
  still := by simp

/-- What one step of a guest's own does, with two phases. -/
theorem own_step {r : Rules} (h2 : r.twoPhase = true) {g g' : Guest} {e : Own} {ran : Bool}
    (h : own r g e = some (g', ran)) :
    ∃ n c, g' = g.set n c ∧
      ((ran = false ∧ g n = .reqQ ∧ c = .acked) ∨ (ran = false ∧ g n = .goQ ∧ c = .go) ∨
       (ran = true ∧ g n = .go ∧ c = .started) ∨
       (ran = false ∧ c = .closed ∧ g n ≠ .go ∧ g n ≠ .started)) := by
  cases e with
  | read n =>
    simp only [own, h2, ite_true] at h
    split at h <;> simp at h
    exact ⟨n, .acked, h.1.symm, .inl ⟨h.2, ‹_›, rfl⟩⟩
  | readGo n =>
    simp only [own] at h
    split at h <;> simp at h
    exact ⟨n, .go, h.1.symm, .inr (.inl ⟨h.2, ‹_›, rfl⟩)⟩
  | spawn n =>
    simp only [own] at h
    split at h <;> simp at h
    exact ⟨n, .started, h.1.symm, .inr (.inr (.inl ⟨h.2, ‹_›, rfl⟩))⟩
  | reset n =>
    simp only [own] at h
    split at h <;> simp at h
    rename_i hn
    exact ⟨n, .closed, h.1.symm,
      .inr (.inr (.inr ⟨h.2, rfl, fun e => hn (.inl e), fun e => hn (.inr e)⟩))⟩

/-- A guest's own step keeps `Only`: it takes no `GO` it did not hold. -/
theorem only_own {r : Rules} (h2 : r.twoPhase = true) {g g' : Guest} {e : Own} {ran : Bool}
    {o : Option Nat} (hg : Only g o) (h : own r g e = some (g', ran)) : Only g' o := by
  obtain ⟨n, c, rfl, hc⟩ := own_step h2 h
  intro m hm
  by_cases hmn : m = n
  · subst hmn
    simp [Guest.set, Holds] at hm
    rcases hc with ⟨_, hn, rfl⟩ | ⟨_, hn, rfl⟩ | ⟨_, hn, rfl⟩ | ⟨_, rfl, _⟩
    · simp at hm
    · exact hg m (.inl hn)
    · exact hg m (.inr (.inl hn))
    · simp at hm
  · exact hg m (by simpa [Guest.set, hmn] using hm)

theorem inv_step {r : Rules} (h2 : r.twoPhase = true) (h1 : r.once = true) {s t : State} {e : Event}
    (v : Inv r s) (h : step r s e = some t) : Inv r t := by
  cases e with
  | source e =>
    simp only [step, Option.map_eq_some_iff] at h
    obtain ⟨⟨g, ran⟩, ho, rfl⟩ := h
    have only := only_own h2 v.src ho
    obtain ⟨n, c, rfl, hc⟩ := own_step h2 ho
    -- the count moves exactly when the command of the attempt with `GO` is spawned
    have once : s.srcStarts + ran.toNat = spawned { s with src := s.src.set n c } := by
      have old := v.once
      unfold spawned at old ⊢
      rcases hc with ⟨rfl, hn, rfl⟩ | ⟨rfl, hn, rfl⟩ | ⟨rfl, hn, rfl⟩ | ⟨rfl, rfl, hn, hn'⟩
      case inr.inr.inl =>
        have hg := v.src n (.inr (.inl hn))
        simp [hg, hn, Guest.set] at old ⊢
        omega
      all_goals
        cases hg : s.goOn with
        | none => simpa [hg] using old
        | some m =>
          by_cases hmn : m = n
          · subst hmn; simp_all [Guest.set]
          · simp_all [Guest.set]
    exact { v with
      src := only, once := once
      finished := fun hd => by
        have h1 := v.finished hd
        have := spawned_le { s with src := s.src.set n c }
        show s.srcStarts + ran.toNat = 1
        omega }
  | clone i e =>
    simp only [step, Option.bind_eq_some_iff, Option.map_eq_some_iff] at h
    obtain ⟨c, hi, ⟨g, ran⟩, ho, rfl⟩ := h
    have hc := List.mem_of_getElem? hi
    have only := only_own h2 (v.clones c hc) ho
    obtain ⟨n, x, rfl, hx⟩ := own_step h2 ho
    exact { v with
      clones := fun d hd => by
        rcases List.mem_or_eq_of_mem_set hd with hd | rfl
        · exact v.clones d hd
        · exact only
      unsent := fun hg => by
        dsimp only at hg ⊢
        rcases hx with ⟨rfl, _⟩ | ⟨rfl, _⟩ | ⟨_, hn, _⟩ | ⟨rfl, _⟩
        case inr.inr.inl => simp [v.clones c hc n (.inr (.inl hn))] at hg
        all_goals simpa using v.unsent hg
      still := fun q => by
        dsimp only
        obtain ⟨hcl, h0⟩ := v.still q
        rcases hx with ⟨rfl, _, rfl⟩ | ⟨_, hn, _⟩ | ⟨_, hn, _⟩ | ⟨rfl, rfl, _⟩
        case inr.inl => exact absurd hn (hcl c hc n).1
        case inr.inr.inl => exact absurd hn (hcl c hc n).2
        all_goals
          refine ⟨fun d hd m => ?_, by simpa using h0⟩
          rcases List.mem_or_eq_of_mem_set hd with hd | rfl
          · exact hcl d hd m
          · by_cases hmn : m = n
            · simp [Guest.set, hmn]
            · simpa [Guest.set, hmn] using hcl c hc m }
  | deliver =>
    simp only [step] at h
    split at h <;> try contradiction
    rename_i n hcl
    split at h <;> simp at h
    rename_i hn
    subst h
    have hg := (v.before.1 n hcl)
    exact { v with
      src := fun m hm => by
        by_cases hmn : m = n
        · simp [Guest.set, Holds, hmn] at hm
        · exact v.src m (by simpa [Guest.set, hmn] using hm)
      once := by simpa [spawned, hg] using v.once }
  | ack =>
    simp only [step] at h
    split at h <;> try contradiction
    rename_i n hcl
    split at h <;> simp at h
    rename_i hn
    replace hn := hn.1
    subst h
    have hg := v.before.1 n hcl
    have none : ∀ (g : Guest), Only g s.goOn → Only g (some n) := fun g o m hm => by
      exact absurd (o m hm) (by simp [hg])
    exact {
      src := none _ v.src
      clones := fun c hc => none c (v.clones c hc)
      before := by simp
      during := by simp
      once := by
        have := v.once
        simpa [spawned, hg, hn] using this
      unsent := by simp
      finished := by simp
      still := v.still }
  | deliverGo =>
    simp only [step] at h
    split at h <;> try contradiction
    rename_i n hcl
    split at h <;> simp at h
    rename_i hn
    subst h
    have hg := v.during n hcl
    exact { v with
      src := fun m hm => by
        by_cases hmn : m = n
        · simpa [hmn] using hg
        · exact v.src m (by simpa [Guest.set, hmn] using hm)
      once := by
        have := v.once
        simpa [spawned, hg, hn, Guest.set] using this }
  | finish =>
    simp only [step] at h
    split at h <;> try contradiction
    all_goals
      rename_i n hcl
      split at h <;> simp at h
      rename_i hn
      replace hn := hn.1
      subst h
      have hg := v.src n (.inr (.inr hn))
      exact { v with
        before := by simp
        during := by simp
        finished := fun _ => by
          have := v.once
          simpa [spawned, hg, hn] using this }
  | lose =>
    simp only [step, h1, ite_true] at h
    split at h
    · rename_i n hcl
      simp at h
      subst h
      exact { v with
        before := ⟨fun _ _ => v.before.1 n hcl, by simp⟩, during := by simp, finished := by simp }
    · split at h <;> simp at h
      subst h
      exact { v with before := by simp, during := by simp, finished := by simp }
    · simp at h
  | giveUp =>
    simp only [step, h2, ite_true] at h
    split at h <;> simp at h
    subst h
    rename_i n hcl
    exact { v with
      before := ⟨by simp, fun _ => v.before.1 n hcl⟩, during := by simp, finished := by simp }
  | snapshot =>
    simp only [step] at h
    split at h <;> simp at h
    rename_i hq
    subst h
    exact { v with
      clones := fun c hc => by
        rcases List.mem_cons.1 hc with rfl | hc
        · exact v.src
        · exact v.clones c hc
      still := fun q => by
        refine ⟨fun c hc n => ?_, (v.still q).2⟩
        rcases List.mem_cons.1 hc with rfl | hc
        · refine ⟨fun e => ?_, fun e => ?_⟩
          · exact (hq q n (v.src n (.inl e))).1 e
          · exact (hq q n (v.src n (.inr (.inl e)))).2 e
        · exact (v.still q).1 c hc n }

theorem reachable_inv {r : Rules} (h2 : r.twoPhase = true) (h1 : r.once = true) {s : State} (h : Reachable r s) :
    Inv r s := by
  induction h with
  | init => exact inv_init r
  | step _ hs ih => exact inv_step h2 h1 ih hs

/-! ## The theorems -/

variable {r : Rules} {s : State}

/-- Until the client has written `GO` nothing has been spawned, in the source or any clone,
whatever snapshots were taken. So a client told "not started" may resend. -/
theorem nothing_without_go (h2 : r.twoPhase = true) (h1 : r.once = true) (h : Reachable r s)
    (hc : (∃ n, s.client = .waiting n) ∨ s.client = .notStarted) :
    s.srcStarts = 0 ∧ s.cloneStarts = 0 := by
  have v := reachable_inv h2 h1 h
  have hg : s.goOn = none := by
    rcases hc with ⟨n, hc⟩ | hc
    · exact v.before.1 n hc
    · exact v.before.2 hc
  exact ⟨by rw [v.once, spawned, hg], v.unsent hg⟩

/-- The VM the client names spawns the command at most once, snapshots or not. -/
theorem source_once (h2 : r.twoPhase = true) (h1 : r.once = true) (h : Reachable r s) : s.srcStarts ≤ 1 := by
  rw [(reachable_inv h2 h1 h).once]
  exact spawned_le s

/-- With no snapshot taken while the source holds an unacted `GO`, the command is spawned at most
once in the source and all clones together. -/
theorem at_most_once (h2 : r.twoPhase = true) (h1 : r.once = true) (hq : r.quiet = true) (h : Reachable r s) :
    s.srcStarts + s.cloneStarts ≤ 1 := by
  have := source_once h2 h1 h
  have := ((reachable_inv h2 h1 h).still hq).2
  omega

/-- A result means the source spawned the command. -/
theorem done_ran (h2 : r.twoPhase = true) (h1 : r.once = true) (h : Reachable r s) (hd : s.client = .done) :
    s.srcStarts = 1 :=
  (reachable_inv h2 h1 h).finished hd

/-- A connection that a snapshot cut is marked. -/
theorem reachable_marked {r : Rules} (hm : r.marks = true) {s : State} (h : Reachable r s) :
    s.dead = true → s.marked = true := by
  induction h with
  | init => simp
  | step _ hs ih =>
    rename_i s t e _
    cases e <;> simp only [step] at hs <;> (repeat' split at hs) <;>
      simp_all [Option.map_eq_some_iff, Option.bind_eq_some_iff]
    all_goals grind

/-- A client with no verdict can always end its attempt. -/
theorem never_stuck (hm : r.marks = true) (h : Reachable r s)
    (hc : (∃ n, s.client = .waiting n) ∨ ∃ n, s.client = .sent n) :
    (step r s .lose).isSome = true := by
  have := reachable_marked hm h
  rcases hc with ⟨n, hc⟩ | ⟨n, hc⟩ <;> simp [step, hc]
  cases hd : s.dead <;> cases ho : r.once <;> simp_all

end Exec
