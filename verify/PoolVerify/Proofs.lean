import PoolVerify.Spec

/-!
# The code's rules, for every number of slots, every `keep` and every order of events

`reachable_inv` holds `Inv` in every reachable state. The theorems after it are what the
properties in `README.md` say.
-/

namespace Pool
open State

/-! ## One slot changes -/

theorem get_set {l : List Slot} {i : Nat} {x : Slot} (h : l[i]? = some x) (y : Slot) (j : Nat) :
    (l.set i y)[j]? = if i = j then some y else l[j]? := by
  have hi : i < l.length := (List.getElem?_eq_some_iff.mp h).1
  simp [List.getElem?_set, hi]

theorem count_set (p : Slot → Bool) {l : List Slot} {i : Nat} {x : Slot} (h : l[i]? = some x)
    (y : Slot) :
    (l.set i y).countP p + (if p x then 1 else 0) = l.countP p + (if p y then 1 else 0) := by
  obtain ⟨hi, hx⟩ := List.getElem?_eq_some_iff.mp h
  rw [List.countP_set hi, hx]
  have : p x = true → 0 < l.countP p := fun hp =>
    List.countP_pos_iff.mpr ⟨x, hx ▸ List.getElem_mem hi, hp⟩
  by_cases hp : p x = true
  · have := this hp
    simp only [hp, ite_true]; omega
  · simp [hp]

theorem wants_iff (s : State) : s.wantsBuild = true ↔ s.supply < s.keep := by
  simp [wantsBuild]

/-! ## The ready queue and the leases agree with the slots -/

structure Core (slots : List Slot) (queue : List Nat) (next : Nat) : Prop where
  nodup : queue.Nodup
  queued : ∀ i, i ∈ queue ↔ ∃ x, slots[i]? = some x ∧ x.st = .ready
  issued : ∀ (i : Nat) x l, slots[i]? = some x → x.st = .leased l → l < next
  unique : ∀ (i j : Nat) x y l, slots[i]? = some x → slots[j]? = some y →
    x.st = .leased l → y.st = .leased l → i = j
  clean : ∀ (i : Nat) x, slots[i]? = some x → x.st = .ready → x.dirty = false

variable {slots : List Slot} {queue : List Nat} {next i : Nat} {x y : Slot}

/-- The slot is neither ready nor lent afterwards, and leaves the queue if it was in it. -/
theorem Core.drop (c : Core slots queue next) (h : slots[i]? = some x) (hr : y.st ≠ .ready)
    (hl : ∀ l, y.st ≠ .leased l) : Core (slots.set i y) (queue.erase i) next := by
  refine ⟨c.nodup.erase i, fun j => ?_, fun j z l hz hzl => ?_, fun j k a b l ha hb hal hbl => ?_,
    fun j z hz hzr => ?_⟩
  · rw [c.nodup.mem_erase_iff, c.queued, get_set h]
    by_cases e : i = j
    · subst e; simp [hr]
    · simp [e, Ne.symm e]
  · rw [get_set h] at hz; split at hz
    · injection hz with hz; subst hz; exact absurd hzl (hl l)
    · exact c.issued j z l hz hzl
  · rw [get_set h] at ha hb
    split at ha
    · injection ha with ha; subst ha; exact absurd hal (hl l)
    · split at hb
      · injection hb with hb; subst hb; exact absurd hbl (hl l)
      · exact c.unique j k a b l ha hb hal hbl
  · rw [get_set h] at hz; split at hz
    · injection hz with hz; subst hz; exact absurd hzr hr
    · exact c.clean j z hz hzr

/-- A slot that was not ready changes to a state that is neither ready nor lent. -/
theorem Core.keep (c : Core slots queue next) (h : slots[i]? = some x) (hx : x.st ≠ .ready)
    (hr : y.st ≠ .ready) (hl : ∀ l, y.st ≠ .leased l) : Core (slots.set i y) queue next := by
  have : i ∉ queue := by
    rw [c.queued]; rintro ⟨z, hz, hzr⟩; rw [h] at hz; injection hz with hz; subst hz; exact hx hzr
  simpa [List.erase_of_not_mem this] using c.drop (y := y) h hr hl

theorem Core.push (c : Core slots queue next) (h : slots[i]? = some x) (hx : x.st ≠ .ready)
    (hr : y.st = .ready) (hd : y.dirty = false) : Core (slots.set i y) (queue ++ [i]) next := by
  have hi : i ∉ queue := by
    rw [c.queued]; rintro ⟨z, hz, hzr⟩; rw [h] at hz; injection hz with hz; subst hz; exact hx hzr
  refine ⟨?_, fun j => ?_, fun j z l hz hzl => ?_, fun j k a b l ha hb hal hbl => ?_,
    fun j z hz hzr => ?_⟩
  · rw [List.nodup_append]
    refine ⟨c.nodup, by simp, ?_⟩
    intro a ha b hb e
    simp at hb; subst hb; subst e; exact hi ha
  · rw [List.mem_append, List.mem_singleton, get_set h, c.queued]
    by_cases e : i = j
    · subst e; simp [hr]
    · simp [e, Ne.symm e]
  · rw [get_set h] at hz; split at hz
    · injection hz with hz; subst hz; rw [hr] at hzl; cases hzl
    · exact c.issued j z l hz hzl
  · rw [get_set h] at ha hb
    split at ha
    · injection ha with ha; subst ha; rw [hr] at hal; cases hal
    · split at hb
      · injection hb with hb; subst hb; rw [hr] at hbl; cases hbl
      · exact c.unique j k a b l ha hb hal hbl
  · rw [get_set h] at hz; split at hz
    · injection hz with hz; subst hz; exact hd
    · exact c.clean j z hz hzr

theorem Core.lend {rest : List Nat} (c : Core slots (i :: rest) next) (h : slots[i]? = some x)
    (hy : y.st = .leased next) : Core (slots.set i y) rest (next + 1) := by
  have hn := List.nodup_cons.mp c.nodup
  refine ⟨hn.2, fun j => ?_, fun j z l hz hzl => ?_, fun j k a b l ha hb hal hbl => ?_,
    fun j z hz hzr => ?_⟩
  · rw [get_set h]
    by_cases e : i = j
    · subst e; simp [hy, hn.1]
    · have := c.queued j
      simp [Ne.symm e] at this
      simp [e, this]
  · rw [get_set h] at hz; split at hz
    · injection hz with hz; subst hz; rw [hy] at hzl; injection hzl; omega
    · have := c.issued j z l hz hzl; omega
  · rw [get_set h] at ha hb
    split at ha <;> split at hb
    · omega
    · injection ha with ha; subst ha; rw [hy] at hal; injection hal with hal
      have := c.issued k b l hb hbl; omega
    · injection hb with hb; subst hb; rw [hy] at hbl; injection hbl with hbl
      have := c.issued j a l ha hal; omega
    · exact c.unique j k a b l ha hb hal hbl
  · rw [get_set h] at hz; split at hz
    · injection hz with hz; subst hz; rw [hy] at hzr; cases hzr
    · exact c.clean j z hz hzr

/-! ## The invariant -/

/-- Some slot's task is idle and waits for `lent`, or is about to try, or will be. -/
def Parked (l : List Slot) : Prop := ∃ (i : Nat) (x : Slot), l[i]? = some x ∧ x.st = .idle ∧ x.parked = true
def Coming (l : List Slot) : Prop :=
  ∃ (i : Nat) (x : Slot), l[i]? = some x ∧ ((x.st = .idle ∧ x.parked = false) ∨ x.st = .destroying)

structure Inv (s : State) : Prop where
  core : Core s.slots s.queue s.nextLease
  /-- At most twice what is kept free is free or about to be. -/
  bound : s.supply ≤ 2 * s.keep
  /-- No more claims wait than there are namespaces not lent. -/
  cover : s.waiting + s.leased ≤ s.slots.length
  /-- A ready namespace and a waiting claim leave a wake of `freed` to be acted on. -/
  told : 0 < s.waiting → s.queue ≠ [] → s.woken = true
  /-- A parked slot with a build wanted leaves a wake of `lent`, or a slot that will try. -/
  armed : Parked s.slots → s.supply < s.keep → s.permit = true ∨ Coming s.slots

theorem inv_init (n keep : Nat) : Inv (init n keep) := by
  have hr : ∀ (j : Nat) x, (List.replicate n ({} : Slot))[j]? = some x → x = {} := by
    intro j x h
    exact (List.mem_replicate.mp (List.mem_of_getElem? h)).2
  refine ⟨⟨List.nodup_nil, fun j => ?_, fun j x l h hl => ?_, fun j k x y l h _ hl _ => ?_,
    fun j x h hx => ?_⟩, ?_, ?_, ?_, ?_⟩
  · refine ⟨by simp [init], ?_⟩
    rintro ⟨x, h, hx⟩; rw [hr j x h] at hx; cases hx
  · rw [hr j x h] at hl; cases hl
  · rw [hr j x h] at hl; cases hl
  · rw [hr j x h] at hx; cases hx
  · simp [init, supply, List.countP_replicate, isSupply]
  · simp [init, leased, List.countP_replicate, isLeased]
  · simp [init]
  · rintro ⟨j, x, h, _, hp⟩; rw [hr j x h] at hp; cases hp

/-- `armed` after a step that leaves a slot which will try. -/
theorem coming_set {l : List Slot} (h : l[i]? = some x)
    (hy : (y.st = .idle ∧ y.parked = false) ∨ y.st = .destroying) : Coming (l.set i y) :=
  ⟨i, y, by simp [get_set h], hy⟩

/-- A slot that was neither parked nor coming changes to one that is not parked: what was parked
or coming still is. -/
theorem parked_set {l : List Slot} (h : l[i]? = some x) (hy : y.st ≠ .idle ∨ y.parked = false) :
    Parked (l.set i y) → Parked l := by
  rintro ⟨j, z, hz, hzi, hzp⟩
  rw [get_set h] at hz; split at hz
  · injection hz with hz; subst hz
    cases hy with
    | inl hy => exact absurd hzi hy
    | inr hy => rw [hy] at hzp; cases hzp
  · exact ⟨j, z, hz, hzi, hzp⟩

theorem coming_keep {l : List Slot} (h : l[i]? = some x) (h1 : x.st ≠ .idle)
    (h2 : x.st ≠ .destroying) : Coming l → Coming (l.set i y) := by
  rintro ⟨j, z, hz, hc⟩
  refine ⟨j, z, ?_, hc⟩
  rw [get_set h]
  split
  · rename_i e; subst e; rw [h] at hz; injection hz with hz; subst hz
    cases hc with
    | inl hc => exact absurd hc.1 h1
    | inr hc => exact absurd hc h2
  · exact hz

/-! ## Each step keeps it -/

/-- A claim that is served: the slot it got, and the state afterwards. -/
theorem lend_shape {s t : State} (h : lend s = some t) :
    ∃ i rest x, s.queue = i :: rest ∧ s.slots[i]? = some x ∧ x.st = .ready ∧
      t = { s with slots := s.slots.set i { x with st := .leased s.nextLease, dirty := true },
                   queue := rest, nextLease := s.nextLease + 1, permit := true } := by
  unfold lend State.claim at h
  split at h
  · rename_i i rest hq
    split at h
    · rename_i x hx
      split at h
      · rename_i hr
        simp [State.put] at h
        exact ⟨i, rest, x, hq, hx, hr, h.symm⟩
      · simp at h
    · simp at h
  · simp at h

/-- A claim is served whenever a namespace is ready. -/
theorem lend_of_ready {s : State} (v : Inv s) (h : s.queue ≠ []) : ∃ t, lend s = some t := by
  cases hq : s.queue with
  | nil => exact absurd hq h
  | cons i rest =>
    obtain ⟨x, hx, hr⟩ := (v.core.queued i).mp (by simp [hq])
    simp [lend, State.claim, hq, hx, hr]

theorem inv_lend {s t : State} (v : Inv s) (h : lend s = some t) (w : Nat)
    (hw : w + s.leased + 1 ≤ s.slots.length) (b : Bool) (ht : 0 < w → t.queue ≠ [] → b = true) :
    Inv { t with waiting := w, woken := b } := by
  obtain ⟨i, rest, x, hq, hx, hr, rfl⟩ := lend_shape h
  have hs := count_set isSupply hx { x with st := .leased s.nextLease, dirty := true }
  have hl := count_set isLeased hx { x with st := .leased s.nextLease, dirty := true }
  simp [isSupply, isLeased, hr] at hs hl
  have hb := v.bound
  refine ⟨Core.lend (hq ▸ v.core) hx rfl, ?_, ?_, ht, fun _ _ => Or.inl rfl⟩
  · simp only [supply] at hb ⊢; omega
  · simp only [leased] at hw ⊢; simp; omega

/-- A slot that was building or being reset becomes ready. -/
theorem inv_queued {s : State} (v : Inv s) (h : s.slots[i]? = some x)
    (hx : x.st = .building ∨ x.st = .resetting) :
    Inv (wakeClaim (s.queued i { x with dirty := false })) := by
  have hs := count_set isSupply h { x with st := .ready, dirty := false }
  have hl := count_set isLeased h { x with st := .ready, dirty := false }
  have hxr : x.st ≠ .ready := by cases hx <;> simp [*]
  have hxs : isSupply x = true := by cases hx <;> simp [isSupply, *]
  have hxl : isLeased x = false := by cases hx <;> simp [isLeased, *]
  have hys : isSupply { x with st := .ready, dirty := false } = true := rfl
  have hyl : isLeased { x with st := .ready, dirty := false } = false := rfl
  simp only [hxs, hxl, hys, hyl, Bool.false_eq_true, ite_true, ite_false] at hs hl
  refine ⟨v.core.push h hxr rfl rfl, ?_, ?_, ?_, ?_⟩
  · have := v.bound; simp only [supply, wakeClaim, queued, put] at this ⊢; omega
  · have := v.cover
    simp only [leased, wakeClaim, queued, put, List.length_set] at this ⊢; omega
  · intro hw _; simp [wakeClaim, queued, put] at hw ⊢; exact Or.inr (decide_eq_true hw)
  · intro hp hk
    have hk' : s.supply < s.keep := by
      simp only [supply, wakeClaim, queued, put] at hk ⊢; omega
    have := v.armed (parked_set h (Or.inl (by simp)) hp) hk'
    exact this.imp id (coming_keep h (by cases hx <;> simp [*]) (by cases hx <;> simp [*]))

/-- A lease ends and the slot is to be reset. -/
theorem inv_returned {s : State} (v : Inv s) {l : Nat} (h : s.slots[i]? = some x)
    (hx : x.st = .leased l) (hb : (s.put i { x with st := .resetting }).supply ≤ 2 * s.keep) :
    Inv (s.put i { x with st := .resetting }) := by
  have hs := count_set isSupply h { x with st := .resetting }
  have hl := count_set isLeased h { x with st := .resetting }
  simp [isSupply, isLeased, hx] at hs hl
  refine ⟨v.core.keep h (by simp [hx]) (by simp) (by simp), hb, ?_, v.told, ?_⟩
  · have := v.cover
    simp only [leased, put, List.length_set] at this ⊢; omega
  · intro hp hk
    have hk' : s.supply < s.keep := by simp only [supply, put] at hk ⊢; omega
    have := v.armed (parked_set h (Or.inl (by simp)) hp) hk'
    exact this.imp id (coming_keep h (by simp [hx]) (by simp [hx]))

/-- A namespace is given up, from any state that has one. -/
theorem inv_destroying {s : State} (v : Inv s) (h : s.slots[i]? = some x)
    (hs : (s.slots.set i { x with st := .destroying }).countP isSupply ≤ 2 * s.keep)
    (hc : s.waiting + (s.slots.set i { x with st := .destroying }).countP isLeased
      ≤ s.slots.length) :
    Inv { s.put i { x with st := .destroying } with queue := s.queue.erase i } := by
  refine ⟨v.core.drop h (by simp) (by simp), hs, ?_, ?_, fun _ _ => Or.inr ?_⟩
  · simpa [leased, put] using hc
  · intro hw hq
    exact v.told hw (fun e => hq (by simp [e]))
  · exact coming_set h (Or.inr rfl)

theorem inv_condemn {s t : State} (v : Inv s) (h : s.condemn i = some t) : Inv t := by
  unfold State.condemn at h
  split at h
  · rename_i x hx
    split at h
    · cases h
    · injection h with h; subst h
      have hs := count_set isSupply hx { x with st := .destroying }
      have hl := count_set isLeased hx { x with st := .destroying }
      simp [isSupply, isLeased] at hs hl
      have := v.bound; have := v.cover
      apply inv_destroying v hx <;> simp only [supply, leased] at * <;> omega
  · cases h

theorem inv_step {s t : State} {e : Event} (v : Inv s) (h : step asWritten s e = some t) :
    Inv t := by
  cases e with
  | tryBuild i =>
    simp only [step] at h
    split at h
    · rename_i x hx
      split at h
      · rename_i hc
        obtain ⟨hi, hp⟩ := hc
        have hsr : x.st ≠ .ready := by simp [hi]
        generalize (if x.parked then false else s.permit) = p at h
        unfold State.startBuild at h
        simp only [hx] at h
        split at h
        · -- it builds
          rename_i t' ht
          split at ht
          · rename_i hw
            injection ht with ht; subst ht
            injection h with h; subst h
            have hk : s.supply < s.keep := (wants_iff _).mp hw.2
            have hs := count_set isSupply hx { x with st := .building, parked := false }
            have hl := count_set isLeased hx { x with st := .building, parked := false }
            simp [isSupply, isLeased, hi] at hs hl
            refine ⟨v.core.keep hx hsr (by simp) (by simp), ?_, ?_, v.told, ?_⟩
            · simp only [supply, put] at hk ⊢; omega
            · have := v.cover
              simp only [leased, put, List.length_set] at this ⊢; omega
            · intro _ hk2
              exact Or.inl (by
                simp only [asWritten, Bool.true_and, Bool.or_eq_true]
                exact Or.inr ((wants_iff _).mpr hk2))
          · cases ht
        · -- it parks
          rename_i ht
          split at ht
          · cases ht
          · rename_i hw
            injection h with h; subst h
            have hk : ¬ s.supply < s.keep := by
              intro hk; exact hw ⟨hi, (wants_iff _).mpr hk⟩
            have hs := count_set isSupply hx { x with parked := true }
            have hl := count_set isLeased hx { x with parked := true }
            have hys : isSupply { x with parked := true } = isSupply x := rfl
            have hyl : isLeased { x with parked := true } = isLeased x := rfl
            rw [hys] at hs
            rw [hyl] at hl
            refine ⟨v.core.keep hx hsr (by simp [hi]) (by simp [hi]), ?_, ?_, v.told, ?_⟩
            · have := v.bound; simp only [supply, put] at this ⊢; omega
            · have := v.cover
              simp only [leased, put, List.length_set] at this ⊢; omega
            · intro _ hk2
              simp only [supply, put] at hk2 hk; omega
      · cases h
    · cases h
  | buildOk i =>
    simp only [step, State.built] at h
    split at h
    · rename_i x hx
      split at h
      · rename_i hb
        simp at h; subst h
        exact inv_queued v hx (Or.inl hb)
      · cases h
    · cases h
  | resetOk i =>
    simp only [step, State.resetDone] at h
    split at h
    · rename_i x hx
      split at h
      · rename_i hb
        simp at h; subst h
        exact inv_queued v hx (Or.inr hb)
      · cases h
    · cases h
  | claimArrive =>
    simp only [step] at h
    split at h
    · rename_i hc
      have h' := h
      obtain ⟨i, rest, x, hq, hx, hr, he⟩ := lend_shape h'
      have hw : t.waiting = 0 := by rw [he]; exact hc.1
      have : s.leased < s.slots.length := by
        have hl := count_set isLeased hx { x with st := .leased s.nextLease, dirty := true }
        have := List.countP_le_length (p := isLeased)
          (l := s.slots.set i { x with st := .leased s.nextLease, dirty := true })
        simp [isLeased, hr] at hl this
        simp only [leased]; omega
      have := inv_lend v h 0 (by omega) t.woken (by omega)
      rw [show ({ t with waiting := 0, woken := t.woken } : State) = t by rw [← hw]] at this
      exact this
    · rename_i hc
      split at h
      · rename_i hroom
        injection h with h; subst h
        refine ⟨v.core, v.bound, ?_, ?_, v.armed⟩
        · have hr : s.waiting < s.slots.countP isReady + s.slots.countP isResetting := by
            simpa [room] using hroom
          have : ∀ l : List Slot,
              l.countP isReady + l.countP isResetting + l.countP isLeased ≤ l.length := by
            intro l
            induction l with
            | nil => simp
            | cons a l ih =>
              have one : (if isReady a then 1 else 0) + (if isResetting a then 1 else 0)
                  + (if isLeased a then 1 else 0) ≤ 1 := by
                obtain ⟨st, d, p⟩ := a
                cases st <;> simp [isReady, isResetting, isLeased]
              simp only [List.countP_cons, List.length_cons]
              omega
          have := this s.slots
          simp only [leased]; omega
        · intro _ hq
          by_cases hw : s.waiting = 0
          · exact absurd ⟨hw, hq⟩ hc
          · exact v.told (by omega) hq
      · injection h with h; subst h; exact v
  | wake =>
    simp only [step] at h
    split at h
    · cases h
    · split at h
      · rename_i hw
        injection h with h; subst h
        exact ⟨v.core, v.bound, v.cover, by simp [hw], v.armed⟩
      · rename_i hw
        split at h
        · rename_i t' ht
          injection h with h; subst h
          have := v.cover
          refine inv_lend v ht (s.waiting - 1) (by omega) _ ?_
          intro h1 h2
          simp [h1, h2]
        · rename_i ht
          injection h with h; subst h
          refine ⟨v.core, v.bound, v.cover, ?_, v.armed⟩
          intro _ hq
          obtain ⟨t', ht'⟩ := lend_of_ready v hq
          rw [ht] at ht'; cases ht'
  | giveUp =>
    simp only [step] at h
    split at h
    · cases h
    · injection h with h; subst h
      have := v.cover
      refine ⟨v.core, v.bound, ?_, ?_, v.armed⟩
      · show s.waiting - 1 + s.leased ≤ s.slots.length
        omega
      · intro h1 h2
        have h1' : 0 < s.waiting - 1 := h1
        have h2' : s.queue ≠ [] := h2
        simp [h1', h2']
  | release i l =>
    simp only [step, State.released] at h
    split at h
    · rename_i t' ht
      split at ht
      · rename_i x hx
        split at ht
        · rename_i hxl
          injection ht with ht; subst ht
          have hs := count_set isSupply hx { x with st := .resetting }
          have hl := count_set isLeased hx { x with st := .resetting }
          simp [isSupply, isLeased, hxl] at hs hl
          split at h
          · -- one too many
            unfold State.condemn at h
            have hg : (s.put i { x with st := .resetting }).slots[i]? =
                some { x with st := .resetting } := by simp [put, get_set hx]
            simp only [hg] at h
            simp only [reduceCtorEq, or_self, ite_false] at h
            injection h with h; subst h
            have h1 := count_set isSupply hx { x with st := .destroying }
            have h2 := count_set isLeased hx { x with st := .destroying }
            simp [isSupply, isLeased, hxl] at h1 h2
            have := v.bound; have := v.cover
            have key := inv_destroying (i := i) v hx
              (by simp only [supply] at *; omega) (by simp only [leased] at *; omega)
            simpa [put, List.set_set] using key
          · rename_i hmany
            simp [asWritten] at h hmany
            subst h
            exact inv_returned v hx hxl (by simpa [tooMany, put] using hmany)
        · cases ht
      · cases ht
    · cases h
  | fail i =>
    simp only [step] at h
    split at h
    · split at h
      · cases h
      · exact inv_condemn v h
    · cases h
  | rekey =>
    simp only [step] at h
    injection h with h; subst h
    have hmap : ∀ (j : Nat) z, (s.slots.map condemnSlot)[j]? = some z →
        ∃ x, s.slots[j]? = some x ∧ z = condemnSlot x := by
      intro j z hz
      rw [List.getElem?_map, Option.map_eq_some_iff] at hz
      obtain ⟨x, hx, e⟩ := hz
      exact ⟨x, hx, e.symm⟩
    have hcs : ∀ x : Slot, (condemnSlot x).st ≠ .ready ∧
        ∀ l, (condemnSlot x).st = .leased l → condemnSlot x = x := by
      intro x
      unfold condemnSlot
      split <;> simp [*]
    refine ⟨⟨List.nodup_nil, fun j => ?_, fun j z l hz hzl => ?_,
      fun j k a b l ha hb hal hbl => ?_, fun j z hz hzr => ?_⟩, ?_, ?_, ?_, ?_⟩
    · refine ⟨by simp [condemnReady], ?_⟩
      rintro ⟨z, hz, hzr⟩
      obtain ⟨x, _, rfl⟩ := hmap j z hz
      exact absurd hzr (hcs x).1
    · obtain ⟨x, hx, rfl⟩ := hmap j z hz
      rw [(hcs x).2 l hzl] at hzl
      exact v.core.issued j x l hx hzl
    · obtain ⟨x, hx, rfl⟩ := hmap j a ha
      obtain ⟨y, hy, rfl⟩ := hmap k b hb
      rw [(hcs x).2 l hal] at hal
      rw [(hcs y).2 l hbl] at hbl
      exact v.core.unique j k x y l hx hy hal hbl
    · obtain ⟨x, _, rfl⟩ := hmap j z hz
      exact absurd hzr (hcs x).1
    · have : (s.slots.map condemnSlot).countP isSupply ≤ s.slots.countP isSupply := by
        rw [List.countP_map]
        refine List.countP_mono_left fun x _ => ?_
        simp only [Function.comp, condemnSlot]
        split <;> simp [isSupply]
      have := v.bound
      simp only [supply, condemnReady] at *; omega
    · have : (s.slots.map condemnSlot).countP isLeased = s.slots.countP isLeased := by
        rw [List.countP_map]
        congr 1
        funext x
        simp only [Function.comp, condemnSlot]
        split <;> simp [isLeased, *]
      have := v.cover
      simp only [leased, condemnReady, List.length_map] at *; omega
    · intro _ hq; exact absurd rfl hq
    · intro hp hk
      by_cases hr : ∃ (j : Nat) (x : Slot), s.slots[j]? = some x ∧ x.st = .ready
      · obtain ⟨j, x, hx, hxr⟩ := hr
        refine Or.inr ⟨j, condemnSlot x, ?_, Or.inr (by simp [condemnSlot, hxr])⟩
        simp [condemnReady, hx]
      · have same : s.slots.map condemnSlot = s.slots := by
          refine (List.map_congr_left fun x hx => ?_).trans (List.map_id _)
          obtain ⟨j, hj⟩ := List.mem_iff_getElem?.mp hx
          simp only [condemnSlot, id]
          split
          · rename_i hxr; exact absurd ⟨j, x, hj, hxr⟩ hr
          · rfl
        simp only [condemnReady, same, supply] at hp hk ⊢
        exact v.armed hp hk
  | destroyed i =>
    simp only [step, State.destroyed] at h
    split at h
    · rename_i x hx
      split at h
      · rename_i hd
        injection h with h; subst h
        have hs := count_set isSupply hx { x with st := .idle, parked := false }
        have hl := count_set isLeased hx { x with st := .idle, parked := false }
        simp [isSupply, isLeased, hd] at hs hl
        refine ⟨v.core.keep hx (by simp [hd]) (by simp) (by simp), ?_, ?_, v.told,
          fun _ _ => Or.inr (coming_set hx (Or.inl ⟨rfl, rfl⟩))⟩
        · have := v.bound; simp only [supply, put] at this ⊢; omega
        · have := v.cover
          simp only [leased, put, List.length_set] at this ⊢; omega
      · cases h
    · cases h

theorem reachable_inv {n keep : Nat} {s : State} (h : Reachable asWritten n keep s) : Inv s := by
  induction h with
  | init => exact inv_init n keep
  | step _ _ hs ih => exact inv_step ih hs

/-! ## One namespace, one lease, never a dirty one -/

/-- No step changes how many namespaces there are or how many are kept free. -/
def Same (s t : State) : Prop := t.slots.length = s.slots.length ∧ t.keep = s.keep

theorem Same.trans {a b c : State} (h : Same a b) (k : Same b c) : Same a c :=
  ⟨k.1.trans h.1, k.2.trans h.2⟩

theorem same_put (s : State) (i : Nat) (x : Slot) : Same s (s.put i x) := by simp [Same, put]

theorem same_queued (s : State) (i : Nat) (x : Slot) : Same s (s.queued i x) := by
  simp [Same, queued, put]

theorem same_startBuild {s t : State} {i : Nat} (h : s.startBuild i = some t) : Same s t := by
  unfold State.startBuild at h
  repeat' split at h
  all_goals cases h
  exact same_put ..

theorem same_built {s t : State} {i : Nat} (h : s.built i = some t) : Same s t := by
  unfold State.built at h
  repeat' split at h
  all_goals cases h
  exact same_queued ..

theorem same_resetDone {s t : State} {i : Nat} (h : s.resetDone i = some t) : Same s t := by
  unfold State.resetDone at h
  repeat' split at h
  all_goals cases h
  exact same_queued ..

theorem same_released {s t : State} {i l : Nat} (h : s.released i l = some t) : Same s t := by
  unfold State.released at h
  repeat' split at h
  all_goals cases h
  exact same_put ..

theorem same_condemn {s t : State} {i : Nat} (h : s.condemn i = some t) : Same s t := by
  unfold State.condemn at h
  repeat' split at h
  all_goals cases h
  simp [Same, put]

theorem same_destroyed {s t : State} {i : Nat} (h : s.destroyed i = some t) : Same s t := by
  unfold State.destroyed at h
  repeat' split at h
  all_goals cases h
  exact same_put ..

theorem same_lend {s t : State} (h : lend s = some t) : Same s t := by
  obtain ⟨_, _, _, _, _, _, rfl⟩ := lend_shape h
  simp [Same]

theorem step_sizes {r : Rules} {s t : State} {e : Event} (h : step r s e = some t) : Same s t := by
  cases e with
  | tryBuild i =>
    simp only [step] at h
    split at h
    · rename_i x _
      split at h
      · generalize (if x.parked then false else s.permit) = p at h
        split at h
        · rename_i t' ht
          have z := same_startBuild ht
          cases h
          exact ⟨z.1, z.2⟩
        · cases h; simp [Same, put]
      · cases h
    · cases h
  | buildOk i =>
    simp only [step, Option.map_eq_some_iff] at h
    obtain ⟨u, hu, rfl⟩ := h
    exact (same_built hu).trans ⟨rfl, rfl⟩
  | resetOk i =>
    simp only [step, Option.map_eq_some_iff] at h
    obtain ⟨u, hu, rfl⟩ := h
    exact (same_resetDone hu).trans ⟨rfl, rfl⟩
  | claimArrive =>
    simp only [step] at h
    split at h
    · exact same_lend h
    · split at h <;> cases h <;> exact ⟨rfl, rfl⟩
  | wake =>
    simp only [step] at h
    split at h
    · cases h
    · split at h
      · cases h; exact ⟨rfl, rfl⟩
      · split at h
        · rename_i t' ht
          have z := same_lend ht
          cases h
          exact ⟨z.1, z.2⟩
        · cases h; exact ⟨rfl, rfl⟩
  | giveUp =>
    simp only [step] at h
    split at h <;> cases h
    exact ⟨rfl, rfl⟩
  | release i l =>
    simp only [step] at h
    split at h
    · rename_i u hu
      split at h
      · exact (same_released hu).trans (same_condemn h)
      · split at h
        · cases h; exact same_released hu
        · rw [Option.map_eq_some_iff] at h
          obtain ⟨x, _, rfl⟩ := h
          exact (same_released hu).trans (same_queued u i x)
    · cases h
  | fail i =>
    simp only [step] at h
    repeat' split at h
    all_goals first | cases h; done | exact same_condemn h
  | rekey =>
    simp only [step] at h
    cases h
    simp [Same, condemnReady]
  | destroyed i => exact same_destroyed h

theorem reachable_sizes {r : Rules} {n keep : Nat} {s : State} (h : Reachable r n keep s) :
    s.slots.length = n ∧ s.keep = keep := by
  induction h with
  | init => simp [init]
  | step _ _ hs ih =>
    have := step_sizes hs
    exact ⟨this.1.trans ih.1, this.2.trans ih.2⟩

variable {n keep : Nat} {s t : State}

/-- A lease is on one namespace, and a number not yet given out is on none. -/
theorem one_lease (h : Reachable asWritten n keep s) {i j : Nat} {x y : Slot} {l : Nat}
    (hi : s.slots[i]? = some x) (hj : s.slots[j]? = some y)
    (hx : x.st = .leased l) (hy : y.st = .leased l) : i = j ∧ l < s.nextLease :=
  have v := reachable_inv h
  ⟨v.core.unique i j x y l hi hj hx hy, v.core.issued i x l hi hx⟩

/-- The ready queue holds the ready namespaces, each once. -/
theorem queue_agrees (h : Reachable asWritten n keep s) :
    s.queue.Nodup ∧ ∀ i, i ∈ s.queue ↔ ∃ x, s.slots[i]? = some x ∧ x.st = .ready :=
  ⟨(reachable_inv h).core.nodup, (reachable_inv h).core.queued⟩

/-- A claim that is served gets a namespace that no tenant has had since it was last built, or
reset and verified. -/
theorem lent_is_clean (h : Reachable asWritten n keep s) (hl : lend s = some t) :
    ∃ (i : Nat) (x y : Slot), s.slots[i]? = some x ∧ x.st = .ready ∧ x.dirty = false ∧
      t.slots[i]? = some y ∧ y.st = .leased s.nextLease := by
  obtain ⟨i, rest, x, _, hx, hr, rfl⟩ := lend_shape hl
  exact ⟨i, x, { x with st := .leased s.nextLease, dirty := true }, hx, hr,
    (reachable_inv h).core.clean i x hx hr, by simp [get_set hx], rfl⟩

/-- At most `n` namespaces exist, and at most twice `keep` are free or about to be. -/
theorem at_most (h : Reachable asWritten n keep s) :
    s.slots.countP (fun x => x.st != .idle) ≤ n ∧ s.supply ≤ 2 * keep := by
  have z := reachable_sizes h
  refine ⟨z.1 ▸ List.countP_le_length, z.2 ▸ (reachable_inv h).bound⟩

/-! ## No waiting claim is stranded -/

def weight (x : Slot) : Nat :=
  match x.st with
  | .idle => if x.parked then 4 else 5
  | .building | .resetting => 2
  | .destroying => 6
  | .ready | .leased _ => 0

/-- What the pool still has to do. -/
def work (s : State) : Nat :=
  (s.slots.map weight).sum + s.permit.toNat + s.woken.toNat + 3 * s.waiting

theorem weight_set {l : List Slot} {i : Nat} {x : Slot} (h : l[i]? = some x) (y : Slot) :
    ((l.set i y).map weight).sum + weight x = (l.map weight).sum + weight y := by
  induction l generalizing i with
  | nil => simp at h
  | cons a l ih =>
    cases i with
    | zero => simp at h; subst h; simp; omega
    | succ i =>
      have := ih (i := i) (by simpa using h)
      simp only [List.set_cons_succ, List.map_cons, List.sum_cons]; omega

/-- Every step of the pool's own work leaves less of it. -/
theorem work_lt {e : Event} (he : e.own = true) (h : step asWritten s e = some t) :
    work t < work s := by
  have bit : ∀ b : Bool, b.toNat ≤ 1 := fun b => by cases b <;> simp
  cases e with
  | tryBuild i =>
    simp only [step] at h
    split at h
    · rename_i x hx
      split at h
      · rename_i hc
        obtain ⟨hi, hp⟩ := hc
        have key : ∀ (p : Bool), (x.parked = true → p = false) →
            (x.parked = false → p = s.permit) → p.toNat + (if x.parked then 1 else 0) ≤ s.permit.toNat := by
          intro p h1 h2
          cases hx' : x.parked
          · simp [h2 hx']
          · simp [h1 hx', hp hx']
        have hk := key (if x.parked then false else s.permit) (by simp +contextual)
          (by simp +contextual)
        have hw : weight x = if x.parked then 4 else 5 := by simp [weight, hi]
        generalize (if x.parked then false else s.permit) = p at h hk
        unfold State.startBuild at h
        simp only [hx] at h
        split at h
        · rename_i t' ht
          split at ht
          · injection ht with ht; subst ht
            injection h with h; subst h
            have := weight_set hx { x with st := .building, parked := false }
            have hb : weight { x with st := .building, parked := false } = 2 := rfl
            rw [hb, hw] at this
            have := bit (p || (asWritten.rearm && (State.put { s with permit := p } i
              { x with st := .building, parked := false }).wantsBuild))
            simp only [work, put] at this ⊢
            cases hpk : x.parked <;> simp [hpk] at * <;> omega
          · cases ht
        · injection h with h; subst h
          have := weight_set hx { x with parked := true }
          have hb : weight { x with parked := true } = 4 := by simp [weight, hi]
          rw [hb, hw] at this
          simp only [work, put]
          cases hpk : x.parked <;> simp [hpk] at * <;> omega
      · cases h
    · cases h
  | buildOk i =>
    simp only [step, State.built] at h
    split at h
    · rename_i x hx
      split at h
      · rename_i hb
        simp at h; subst h
        have := weight_set hx { x with st := .ready, dirty := false }
        have h2 : weight x = 2 := by simp [weight, hb]
        have h0 : weight { x with st := .ready, dirty := false } = 0 := rfl
        simp only [work, wakeClaim, queued, put]
        cases hw : s.woken <;> by_cases h0 : 0 < s.waiting <;> simp [hw, h0] at * <;> omega
      · cases h
    · cases h
  | resetOk i =>
    simp only [step, State.resetDone] at h
    split at h
    · rename_i x hx
      split at h
      · rename_i hb
        simp at h; subst h
        have := weight_set hx { x with st := .ready, dirty := false }
        have h2 : weight x = 2 := by simp [weight, hb]
        have h0 : weight { x with st := .ready, dirty := false } = 0 := rfl
        simp only [work, wakeClaim, queued, put]
        cases hw : s.woken <;> by_cases h0 : 0 < s.waiting <;> simp [hw, h0] at * <;> omega
      · cases h
    · cases h
  | destroyed i =>
    simp only [step, State.destroyed] at h
    split at h
    · rename_i x hx
      split at h
      · rename_i hd
        injection h with h; subst h
        have := weight_set hx { x with st := .idle, parked := false }
        have h6 : weight x = 6 := by simp [weight, hd]
        have h5 : weight { x with st := .idle, parked := false } = 5 := rfl
        simp only [work, put]; omega
      · cases h
    · cases h
  | wake =>
    simp only [step] at h
    split at h
    · cases h
    · rename_i hw
      have hw : s.woken = true := by simpa using hw
      split at h
      · injection h with h; subst h; simp [work, hw]
      · split at h
        · rename_i t' ht
          injection h with h; subst h
          obtain ⟨i, rest, x, _, hx, hr, rfl⟩ := lend_shape ht
          have := weight_set hx { x with st := .leased s.nextLease, dirty := true }
          have h0 : weight x = 0 := by simp [weight, hr]
          have h1 : weight { x with st := .leased s.nextLease, dirty := true } = 0 := rfl
          have := bit (decide (0 < s.waiting - 1) && !rest.isEmpty)
          have := bit s.permit
          simp only [work, hw, Bool.toNat_true] at *; omega
        · injection h with h; subst h; simp [work, hw]
  | claimArrive => cases he
  | giveUp => cases he
  | release => cases he
  | fail => cases he
  | rekey => cases he

/-- So the pool's own work ends: no run of it is longer than `work`. -/
theorem own_run_bounded {es : List Event} (he : ∀ e ∈ es, e.own = true)
    (h : run asWritten s es = some t) : es.length + work t ≤ work s := by
  induction es generalizing s with
  | nil => simp [run] at h; subst h; simp
  | cons e es ih =>
    simp only [run, Option.bind_eq_some_iff] at h
    obtain ⟨u, hu, ht⟩ := h
    have := work_lt (he e (by simp)) hu
    have := ih (fun e h => he e (by simp [h])) ht
    simp; omega

/-- The pool's own work takes a claim off the waiting count only by serving it. -/
theorem own_serves {e : Event} (he : e.own = true) (h : step asWritten s e = some t) :
    t.waiting = s.waiting ∨ (t.waiting + 1 = s.waiting ∧ lend s ≠ none) := by
  cases e with
  | wake =>
    simp only [step] at h
    split at h
    · cases h
    · split at h
      · injection h with h; subst h; exact Or.inl rfl
      · split at h
        · rename_i hw _ t' ht
          injection h with h; subst h
          exact Or.inr ⟨by show s.waiting - 1 + 1 = s.waiting; omega, by simp [ht]⟩
        · injection h with h; subst h; exact Or.inl rfl
  | claimArrive => cases he
  | giveUp => cases he
  | release => cases he
  | fail => cases he
  | rekey => cases he
  | tryBuild i =>
    refine Or.inl ?_
    have start : ∀ {a b : State}, a.startBuild i = some b → b.waiting = a.waiting := by
      intro a b hb
      unfold State.startBuild at hb
      (repeat' split at hb) <;> cases hb
      rfl
    simp only [step] at h
    split at h
    · rename_i x _
      split at h
      · generalize (if x.parked then false else s.permit) = p at h
        split at h
        · rename_i t' ht
          have z := start ht
          cases h
          exact z
        · cases h; rfl
      · cases h
    · cases h
  | buildOk i =>
    refine Or.inl ?_
    simp only [step, State.built, Option.map_eq_some_iff] at h
    obtain ⟨u, hu, rfl⟩ := h
    (repeat' split at hu) <;> (try cases hu) <;> rfl
  | resetOk i =>
    refine Or.inl ?_
    simp only [step, State.resetDone, Option.map_eq_some_iff] at h
    obtain ⟨u, hu, rfl⟩ := h
    (repeat' split at hu) <;> (try cases hu) <;> rfl
  | destroyed i =>
    refine Or.inl ?_
    simp only [step, State.destroyed] at h
    (repeat' split at h) <;> (try cases h) <;> rfl

/-- Nothing of the pool's own is left to do. -/
def Settled (s : State) : Prop := ∀ e : Event, e.own = true → step asWritten s e = none

/-- What a settled pool looks like: nothing half done, no claim waiting on a pool that keeps
any, and between `keep` and `2 * keep` free, fewer only when every namespace not lent is free. -/
theorem settled (h : Reachable asWritten n keep s) (q : Settled s) :
    (∀ x ∈ s.slots, x.st = .ready ∨ (∃ l, x.st = .leased l) ∨ x.st = .idle) ∧
    (0 < keep → s.waiting = 0) ∧
    min keep (n - s.leased) ≤ s.slots.countP isReady ∧ s.slots.countP isReady ≤ 2 * keep := by
  have v := reachable_inv h
  obtain ⟨hn, hk⟩ := reachable_sizes h
  have shape : ∀ x ∈ s.slots,
      x.st = .ready ∨ (∃ l, x.st = .leased l) ∨ (x.st = .idle ∧ x.parked = true) := by
    intro x hx
    obtain ⟨i, hi⟩ := List.mem_iff_getElem?.mp hx
    match hs : x.st with
    | .ready => exact Or.inl rfl
    | .leased l => exact Or.inr (Or.inl ⟨l, rfl⟩)
    | .building =>
      have := q (.buildOk i) rfl
      simp [step, State.built, hi, hs] at this
    | .resetting =>
      have := q (.resetOk i) rfl
      simp [step, State.resetDone, hi, hs] at this
    | .destroying =>
      have := q (.destroyed i) rfl
      simp [step, State.destroyed, hi, hs] at this
    | .idle =>
      cases hp : x.parked
      · have := q (.tryBuild i) rfl
        simp only [step, hi] at this
        rw [ite_eq_left ⟨hs, by simp [hp]⟩] at this
        split at this <;> cases this
      · exact Or.inr (Or.inr ⟨rfl, rfl⟩)
  have free : s.supply = s.slots.countP isReady := by
    refine List.countP_congr fun x hx => ?_
    rcases shape x hx with h | ⟨l, h⟩ | ⟨h, _⟩ <;> simp [isSupply, isReady, h]
  have enough : Parked s.slots → keep ≤ s.supply := by
    intro hp
    refine Nat.le_of_not_lt fun hlt => ?_
    rcases v.armed hp (hk ▸ hlt) with hpm | ⟨i, x, hi, hc⟩
    · obtain ⟨i, x, hi, hs, hpk⟩ := hp
      have := q (.tryBuild i) rfl
      simp only [step, hi] at this
      rw [ite_eq_left ⟨hs, fun _ => hpm⟩] at this
      split at this <;> cases this
    · rcases shape x (List.mem_of_getElem? hi) with h | ⟨l, h⟩ | ⟨h, hp'⟩
      · rcases hc with ⟨h', _⟩ | h' <;> rw [h] at h' <;> cases h'
      · rcases hc with ⟨h', _⟩ | h' <;> rw [h] at h' <;> cases h'
      · rcases hc with ⟨_, h'⟩ | h'
        · rw [hp'] at h'; cases h'
        · rw [h] at h'; cases h'
  have quiet : s.woken = false := by
    have := q .wake rfl
    simp only [step] at this
    split at this
    · assumption
    · (repeat' split at this) <;> cases this
  have bound : s.slots.countP isReady ≤ 2 * keep := by rw [← free, ← hk]; exact v.bound
  have low : min keep (n - s.leased) ≤ s.slots.countP isReady := by
    by_cases hp : Parked s.slots
    · have := enough hp; omega
    · have all : s.slots.countP isReady + s.leased = n := by
        have : ∀ l : List Slot, (∀ x ∈ l, x.st = .ready ∨ ∃ a, x.st = .leased a) →
            l.countP isReady + l.countP isLeased = l.length := by
          intro l
          induction l with
          | nil => simp
          | cons a l ih =>
            intro ha
            have := ih fun x hx => ha x (by simp [hx])
            have one : (if isReady a then 1 else 0) + (if isLeased a then 1 else 0) = 1 := by
              rcases ha a (by simp) with h | ⟨b, h⟩ <;> simp [isReady, isLeased, h]
            simp only [List.countP_cons, List.length_cons]; omega
        refine (this s.slots fun x hx => ?_).trans hn
        rcases shape x hx with h | h | ⟨h, hpk⟩
        · exact Or.inl h
        · exact Or.inr h
        · obtain ⟨i, hi⟩ := List.mem_iff_getElem?.mp hx
          exact absurd ⟨i, x, hi, h, hpk⟩ hp
      omega
  refine ⟨fun x hx => ?_, fun hkeep => ?_, low, bound⟩
  · rcases shape x hx with h | h | ⟨h, _⟩
    · exact Or.inl h
    · exact Or.inr (Or.inl h)
    · exact Or.inr (Or.inr h)
  · refine Nat.eq_zero_of_not_pos fun hw => ?_
    have empty : s.queue = [] := by
      cases hq : s.queue with
      | nil => rfl
      | cons a rest =>
        have := v.told hw (by simp [hq])
        rw [this] at quiet; cases quiet
    have none_ready : ∀ x ∈ s.slots, x.st ≠ .ready := by
      intro x hx hr
      obtain ⟨i, hi⟩ := List.mem_iff_getElem?.mp hx
      have := (v.core.queued i).mpr ⟨x, hi, hr⟩
      rw [empty] at this; cases this
    have zero : s.slots.countP isReady = 0 :=
      List.countP_eq_zero.mpr fun x hx => by simpa [isReady] using none_ready x hx
    have := v.cover
    omega

/-- While a claim waits, the pool has a step of its own to take. With `own_run_bounded` and
`settled`, every run of those steps that cannot be extended has served every waiting claim. -/
theorem progress (h : Reachable asWritten n keep s) (hkeep : 0 < keep) (hw : 0 < s.waiting) :
    ¬ Settled s := fun q => by
  have := (settled h q).2.1 hkeep
  omega

end Pool
