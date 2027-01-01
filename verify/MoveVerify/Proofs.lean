import MoveVerify.Spec

namespace Move

theorem prefix_drop {a b : List Byte} (h : a <+: b) (n : Nat) : a.drop n <+: b.drop n := by
  obtain ⟨t, rfl⟩ := h
  rw [List.drop_append]
  exact List.prefix_append _ _

theorem prefix_take {got out data : List Byte} {seq : Nat} (hg : got <+: out)
    (hd : data <+: out.drop seq) (hs : seq ≤ got.length) :
    got ++ data.drop (got.length - seq) <+: out := by
  obtain ⟨rest, rfl⟩ := hg
  have h := prefix_drop hd (got.length - seq)
  rw [List.drop_drop, Nat.add_sub_cancel' hs, List.drop_left] at h
  exact (List.prefix_append_right_inj got).2 h

theorem End.got_le_take (e : End) (p : Seg) : e.got.length ≤ (e.take p).got.length := by
  unfold End.take
  dsimp only
  split
  · simp
  · exact Nat.le_refl _

theorem Agree.symm {g p : End} (h : Agree g p) : Agree p g :=
  ⟨h.down, h.up, h.peerHolds, h.guestHolds⟩

theorem Agree.take {g p : End} {seg : Seg} (h : Agree g p) (hd : seg.data <+: g.out.drop seg.seq)
    (ha : seg.ack ≤ g.got.length) : Agree g (p.take seg) where
  up := by
    unfold End.take
    dsimp only
    split
    · exact prefix_take h.up hd ‹_›
    · exact h.up
  down := h.down
  guestHolds := Nat.le_trans h.guestHolds (p.got_le_take seg)
  peerHolds := Nat.max_le.2 ⟨h.peerHolds, ha⟩

theorem Agree.write {g p : End} (h : Agree g p) (bytes : List Byte) : Agree (g.write bytes) p :=
  ⟨h.up.trans (List.prefix_append _ _), h.down, h.guestHolds, h.peerHolds⟩

/-- A segment an end could send once, it could still have sent after it has written and taken
more. -/
def Sent (e : End) (p : Seg) : Prop := p.data <+: e.out.drop p.seq ∧ p.ack ≤ e.got.length

theorem Sent.write {e : End} {p : Seg} (h : Sent e p) (bytes : List Byte) :
    Sent (e.write bytes) p :=
  ⟨h.1.trans (prefix_drop (List.prefix_append e.out bytes) p.seq), h.2⟩

theorem Sent.take {e : End} {p : Seg} (h : Sent e p) (q : Seg) : Sent (e.take q) p :=
  ⟨h.1, Nat.le_trans h.2 (e.got_le_take q)⟩

/-- An attempt whose time is past: another has the VM now, and this one never runs again. -/
def Past (d : Doc) (c : Copy) : Prop := c.epoch < d.epoch ∧ c.phase = .stopped

structure Inv (s : State) : Prop where
  /-- The holder, whether it runs, is about to, or has stopped, has the one line of the VM's
  memory: it fits the peer, and could have sent all that was ever sent. -/
  holder : ∃ h, s.copies (s.docs 0).holder = some h ∧ h.epoch = (s.docs 0).epoch ∧
    Agree h.mem s.peer ∧ (∀ p ∈ s.up, Sent h.mem p) ∧
    ((s.docs 0).ended = true → h.word = .over)
  first : (s.docs 0).id = 0
  said : ∀ n c, s.copies n = some c → c.word = .over → c.phase = .stopped
  down : ∀ p ∈ s.down, Sent s.peer p
  runs : ∀ n c, s.copies n = some c → c.phase = .running → n = (s.docs 0).holder
  saved : ∀ n c m, s.copies n = some c → c.snap = some m →
    c.phase = .stopped ∧ c.word = .moves ∧ m = c.mem ∧
      (n = (s.docs 0).holder ∨ Past (s.docs 0) c)
  /-- Only a VM that had run was paused, and its image is what it still is. -/
  had : ∀ n c, s.copies n = some c → c.phase = .paused ∨ c.word = .moves ∨ c.image ≠ none →
    n = (s.docs 0).holder ∨ Past (s.docs 0) c
  image : ∀ n c m, s.copies n = some c → c.image = some m → m = c.mem ∧ (c.phase = .paused ∨ c.phase = .stopped)
  told : ∀ n ∈ s.answers, ∃ c, s.copies n = some c ∧ (n = (s.docs 0).holder ∨ Past (s.docs 0) c)
  bound : ∀ n c, s.copies n = some c → c.epoch ≤ (s.docs 0).epoch + 1
  /-- An attempt at the next epoch has the memory the holder saved. -/
  next : ∀ n c, s.copies n = some c → c.epoch = (s.docs 0).epoch + 1 →
    ∃ h, s.copies (s.docs 0).holder = some h ∧ h.snap = some c.mem
  refused : ∀ n ∈ s.refused, (s.docs 0).ended = true ∨
    ∃ c, s.copies n = some c ∧ c.epoch ≤ (s.docs 0).epoch ∧ n ≠ (s.docs 0).holder

theorem put_eq (s : State) (n x : Nat) (c : Copy) :
    (s.put n c).copies x = if x = n then some c else s.copies x := rfl

/-- A step that changes one copy. -/
theorem Inv.change {s : State} (i : Inv s) {n : Nat} {c c' : Copy} (h : s.copies n = some c)
    (epoch : c'.epoch = c.epoch)
    (still : c.phase = .stopped → c'.phase = .stopped)
    (said : c'.word = .over → c'.phase = .stopped)
    (over : c.word = .over → c'.word = .over)
    (kept : ∀ m, c.snap = some m → c'.snap = some m)
    (runs : c'.phase = .running → n = (s.docs 0).holder)
    (saved : ∀ m, c'.snap = some m → c'.phase = .stopped ∧ c'.word = .moves ∧ m = c'.mem)
    (own : n = (s.docs 0).holder ∨ Past (s.docs 0) c' ∨
      c'.phase = .stopped ∧ c'.word ≠ .moves ∧ c'.image = none ∧ c'.snap = none)
    (image : ∀ m, c'.image = some m → m = c'.mem ∧ (c'.phase = .paused ∨ c'.phase = .stopped))
    (line : n = (s.docs 0).holder → (Agree c.mem s.peer → Agree c'.mem s.peer) ∧
      ∀ p, Sent c.mem p → Sent c'.mem p)
    (keeps : n ≠ (s.docs 0).holder → c'.mem = c.mem) : Inv (s.put n c') := by
  obtain ⟨hd, h1, h2, h3, h4, h5⟩ := i.holder
  refine ⟨?_, i.first, ?_, i.down, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_⟩
  · by_cases e : n = (s.docs 0).holder
    · subst e
      rw [h] at h1; cases h1
      exact ⟨c', by simp [State.put], by simpa [State.put, epoch] using h2, (line rfl).1 h3,
        fun p hp => (line rfl).2 p (h4 p hp), fun he => over (h5 he)⟩
    · exact ⟨hd, by simp [State.put, Ne.symm e, h1], h2, h3, h4, h5⟩
  · intro x d hx hw
    rw [put_eq] at hx
    split at hx
    · cases hx; exact said hw
    · exact i.said x d hx hw
  · intro x d hx hr
    rw [put_eq] at hx
    split at hx
    · cases hx; subst_vars; exact runs hr
    · exact i.runs x d hx hr
  · intro x d m hx hm
    rw [put_eq] at hx
    split at hx
    · cases hx; subst_vars
      obtain ⟨a, b, e⟩ := saved m hm
      refine ⟨a, b, e, ?_⟩
      rcases own with o | o | o
      · exact .inl o
      · exact .inr o
      · rw [o.2.2.2] at hm; cases hm
    · exact i.saved x d m hx hm
  · intro x d hx hm
    rw [put_eq] at hx
    split at hx
    · cases hx; subst_vars
      rcases own with o | o | o
      · exact .inl o
      · exact .inr o
      · simp [o.1, o.2.1, o.2.2.1] at hm
    · exact i.had x d hx hm
  · intro x d m hx hm
    rw [put_eq] at hx
    split at hx
    · cases hx; exact image m hm
    · exact i.image x d m hx hm
  · intro x hx
    obtain ⟨d, hd, hp⟩ := i.told x hx
    by_cases e : x = n
    · subst e
      rw [h] at hd; cases hd
      refine ⟨c', by simp [State.put], ?_⟩
      rcases hp with hp | hp
      · exact .inl hp
      · exact .inr ⟨by rw [epoch]; exact hp.1, still hp.2⟩
    · exact ⟨d, by simp [State.put, e, hd], hp⟩
  · intro x d hx
    rw [put_eq] at hx
    split at hx
    · cases hx; rw [epoch]; exact i.bound n c h
    · exact i.bound x d hx
  · intro x d hx he
    rw [put_eq] at hx
    have key : ∀ h0 m, s.copies (s.docs 0).holder = some h0 → h0.snap = some m →
        ∃ h1, (s.put n c').copies (s.docs 0).holder = some h1 ∧ h1.snap = some m := by
      intro h0 m hh hm
      by_cases e : (s.docs 0).holder = n
      · rw [e, h] at hh; cases hh
        exact ⟨c', by simp [State.put, e], kept m hm⟩
      · exact ⟨h0, by simp [State.put, e, hh], hm⟩
    split at hx
    · cases hx
      have he' : c.epoch = (s.docs 0).epoch + 1 := by rw [← epoch]; exact he
      obtain ⟨h0, hh, hm⟩ := i.next n c h he'
      have ne : n ≠ (s.docs 0).holder := by
        rintro e; rw [e] at h; rw [h] at h1; cases h1; omega
      rw [keeps ne]; exact key h0 _ hh hm
    · obtain ⟨h0, hh, hm⟩ := i.next x d hx he
      exact key h0 _ hh hm
  · intro x hx
    rcases i.refused x hx with he | ⟨d, hd, hle, hne⟩
    · exact .inl he
    · right
      by_cases e : x = n
      · subst e
        rw [h] at hd; cases hd
        exact ⟨c', by simp [State.put], by rw [epoch]; exact hle, hne⟩
      · exact ⟨d, by simp [State.put, e, hd], hle, hne⟩

/-- A copy that is not dead has not been saved. -/
theorem Inv.unsaved {s : State} (i : Inv s) {n : Nat} {c : Copy} (h : s.copies n = some c)
    (live : c.phase ≠ .stopped) : c.snap = none :=
  Option.eq_none_iff_forall_not_mem.2 fun m hm => live (i.saved n c m h hm).1

/-- One that was paused is the holder while it is not dead. -/
theorem Inv.owns {s : State} (i : Inv s) {n : Nat} {c : Copy} (h : s.copies n = some c)
    (paused : c.phase = .paused) : n = (s.docs 0).holder :=
  (i.had _ _ h (.inl paused)).resolve_right fun p => by
    have := p.2; rw [paused] at this; cases this

/-- Only the memory of a copy that runs changes. -/
theorem Inv.grow {s : State} (i : Inv s) {n : Nat} {c : Copy} {m : End}
    (h : s.copies n = some c) (run : c.phase = .running)
    (line : (Agree c.mem s.peer → Agree m s.peer) ∧ ∀ p, Sent c.mem p → Sent m p) :
    Inv (s.put n { c with mem := m }) := by
  have e := i.runs _ _ h run
  have u := i.unsaved h (by simp [run])
  exact i.change h rfl id (i.said n c h) id (fun _ => id) (fun _ => e) (by simp [u]) (.inl e)
    (fun m hm => by have := (i.image _ _ m h hm).2; simp [run] at this) (fun _ => line) (fun ne => absurd e ne)

theorem claims_eq (d : Doc) (e n : Nat) : claims asDesigned d e n = d.claim 0 e n := by
  simp [claims, asDesigned]

theorem inv_init : Inv init := by
  refine ⟨⟨{ epoch := 1, phase := .running }, rfl, rfl, ?_, ?_, ?_⟩, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_⟩
  · exact ⟨List.prefix_rfl, List.prefix_rfl, Nat.le_refl _, Nat.le_refl _⟩
  all_goals simp [init]
  all_goals (intros; subst_vars; simp_all)

theorem inv_step {s t : State} (i : Inv s) (h : Step asDesigned s t) : Inv t := by
  cases h with
  | guestWrites h run => exact i.grow h run ⟨(·.write _), fun _ hp => hp.write _⟩
  | @peerWrites bytes =>
    obtain ⟨hd, h1, h2, h3, h4, h5⟩ := i.holder
    exact { i with
      holder := ⟨hd, h1, h2, (h3.symm.write bytes).symm, h4, h5⟩
      down := fun p hp => (i.down p hp).write bytes }
  | @guestSends n c p h run can =>
    obtain ⟨hd, h1, h2, h3, h4, h5⟩ := i.holder
    have e := i.runs _ _ h run
    subst e
    rw [h] at h1; cases h1
    refine { i with holder := ⟨c, h, h2, h3, fun q hq => ?_, h5⟩ }
    rcases List.mem_cons.1 hq with rfl | hq
    · exact ⟨can.2.1, Nat.le_of_eq can.2.2⟩
    · exact h4 q hq
  | @peerSends p can =>
    refine { i with down := fun q hq => ?_ }
    rcases List.mem_cons.1 hq with rfl | hq
    · exact ⟨can.2.1, Nat.le_of_eq can.2.2⟩
    · exact i.down q hq
  | @peerTakes p sent =>
    obtain ⟨hd, h1, h2, h3, h4, h5⟩ := i.holder
    exact { i with
      holder := ⟨hd, h1, h2, h3.take (h4 p sent).1 (h4 p sent).2, h4, h5⟩
      down := fun q hq => (i.down q hq).take p }
  | @guestTakes n c p h run sent =>
    exact i.grow h run ⟨fun a => (a.symm.take (i.down p sent).1 (i.down p sent).2).symm,
      fun _ hp => hp.take p⟩
  | pauses h run =>
    have e := i.runs _ _ h run
    have u := i.unsaved h (by simp [run])
    exact i.change h rfl (by simp [run]) (fun w => by
        have := i.said _ _ h w; rw [run] at this; cases this) id (fun _ => id) (fun _ => e) (by simp [u])
      (.inl e) (by simp) (fun _ => ⟨id, fun _ => id⟩) (fun _ => rfl)
  | resumes h paused =>
    have e := i.owns h paused
    have u := i.unsaved h (by simp [paused])
    exact i.change h rfl (by simp [paused]) (fun w => by
        have := i.said _ _ h w; rw [paused] at this; cases this) id (fun _ => id) (fun _ => e) (by simp [u])
      (.inl e) (by simp [asDesigned]) (fun _ => ⟨id, fun _ => id⟩) (fun _ => rfl)
  | @intends n c h imaged free =>
    refine i.change h rfl id nofun (fun w => absurd w (free rfl)) (fun _ => id) (i.runs n c h)
      (fun m hm => ?_) ((i.had _ _ h (.inr (.inr imaged))).imp_right .inl)
      (fun m => i.image n c m h) (fun _ => ⟨id, fun _ => id⟩) (fun _ => rfl)
    have := i.saved _ _ m h hm; exact ⟨this.1, rfl, this.2.2.1⟩
  | @dies n c h live =>
    have u := i.unsaved h live
    refine i.change h rfl (fun _ => rfl) (fun _ => rfl) id (fun _ => id) nofun (by simp [u]) ?_
      (fun m hm => ⟨(i.image _ _ m h hm).1, .inr rfl⟩) (fun _ => ⟨id, fun _ => id⟩) (fun _ => rfl)
    by_cases k : c.word = .moves ∨ c.image ≠ none
    · exact (i.had _ _ h (.inr k)).imp_right fun p => .inl ⟨p.1, rfl⟩
    · exact .inr (.inr ⟨rfl, fun x => k (.inl x), by
        simpa using fun x => k (.inr x), u⟩)
  | @publishes n c m h image moves dead =>
    have st := dead rfl
    have hm := (i.image _ _ m h image).1
    refine i.change h rfl id (fun _ => st) id (fun m' hm' => ?_)
      (fun hr => by rw [st] at hr; cases hr) (fun m' hm' => ?_)
      ((i.had _ _ h (.inr (.inl moves))).imp_right .inl) (fun m => i.image n c m h)
      (fun _ => ⟨id, fun _ => id⟩) (fun _ => rfl)
    · rw [(i.saved _ _ m' h hm').2.2.1, hm]
    · cases hm'; exact ⟨st, moves, hm⟩
  | @restore n k c m h saved new =>
    obtain ⟨hd, h1, h2, h3, h4, h5⟩ := i.holder
    obtain ⟨-, -, rfl, hk⟩ := i.saved _ _ _ h saved
    have new := new rfl
    have old : ∀ x d, s.copies x = some d → x ≠ n := by rintro x d hx rfl; simp [new] at hx
    have keep : ∀ x d, s.copies x = some d →
        (s.put n { epoch := c.epoch + 1, mem := c.mem }).copies x = some d := by
      intro x d hx; simp [State.put, old x d hx, hx]
    have hep : c.epoch ≤ (s.docs 0).epoch := by
      rcases hk with rfl | hk
      · rw [h] at h1; cases h1; omega
      · exact Nat.le_of_lt hk.1
    refine ⟨⟨hd, keep _ _ h1, h2, h3, h4, h5⟩, i.first, ?_, i.down, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_⟩
    · intro x d hx hw
      rw [put_eq] at hx
      split at hx
      · cases hx; cases hw
      · exact i.said x d hx hw
    · intro x d hx hr
      rw [put_eq] at hx
      split at hx
      · cases hx; cases hr
      · exact i.runs x d hx hr
    · intro x d m hx hm
      rw [put_eq] at hx
      split at hx
      · cases hx; cases hm
      · exact i.saved x d m hx hm
    · intro x d hx hm
      rw [put_eq] at hx
      split at hx
      · cases hx; simp at hm
      · exact i.had x d hx hm
    · intro x d m hx hm
      rw [put_eq] at hx
      split at hx
      · cases hx; cases hm
      · exact i.image x d m hx hm
    · intro x hx
      obtain ⟨d, hd, hp⟩ := i.told x hx
      exact ⟨d, keep _ _ hd, hp⟩
    · intro x d hx
      rw [put_eq] at hx
      split at hx
      · cases hx; simpa [State.put] using hep
      · exact i.bound x d hx
    · intro x d hx he
      rw [put_eq] at hx
      split at hx
      · cases hx
        have he' : c.epoch = (s.docs 0).epoch := by simpa [State.put] using he
        rcases hk with rfl | hk
        · exact ⟨c, keep _ _ h, saved⟩
        · exact absurd hk.1 (by omega)
      · obtain ⟨h0, hh, hm⟩ := i.next x d hx he
        exact ⟨h0, keep _ _ hh, hm⟩
    · intro x hx
      rcases i.refused x hx with he | ⟨d, hd, hle, hne⟩
      · exact .inl he
      · exact .inr ⟨d, keep _ _ hd, hle, hne⟩
  | reads => exact { i with }
  | @grants n c p d d' h read same ok =>
    have same := same rfl
    simp only [Rules.doc, asDesigned, ite_true] at same
    subst same
    rw [claims_eq, Doc.claim] at ok
    split at ok
    · cases ok
    rename_i live
    have live : (s.docs 0).ended = false := by simpa [i.first] using live
    obtain ⟨hd, h1, h2, h3, h4, h5⟩ := i.holder
    split at ok
    · -- the next epoch: the holder has saved, and is past now
      rename_i he
      cases ok
      obtain ⟨h0, hh, hm⟩ := i.next n c h he.symm
      rw [h1] at hh; cases hh
      obtain ⟨hst, -, hmem, -⟩ := i.saved _ _ _ h1 hm
      have idle : c.phase ≠ .running := by
        intro hr
        have := i.runs n c h hr
        subst this
        rw [h] at h1; cases h1; omega
      have past : ∀ x e, s.copies x = some e → x = (s.docs 0).holder ∨ Past (s.docs 0) e →
          Past { (s.docs 0) with epoch := c.epoch, holder := n } e := by
        rintro x e hx (rfl | hp)
        · rw [h1] at hx; cases hx; exact ⟨by simp only; omega, hst⟩
        · exact ⟨by have := hp.1; simp only; omega, hp.2⟩
      refine ⟨⟨c, ?_⟩, ?_, i.said, i.down, ?_, ?_, ?_, i.image, ?_, ?_, ?_, ?_⟩ <;>
        simp only [State.store, Rules.doc, asDesigned, ite_true]
      · rw [hmem]
        exact ⟨h, trivial, h3, h4, fun hx => by rw [live] at hx; cases hx⟩
      · exact i.first
      · intro x e hx hr
        have := i.runs x e hx hr
        subst this
        rw [h1] at hx; cases hx
        rw [hst] at hr; cases hr
      · intro x e m hx hm
        have := i.saved x e m hx hm
        exact ⟨this.1, this.2.1, this.2.2.1, .inr (past x e hx this.2.2.2)⟩
      · intro x e hx hm
        exact .inr (past x e hx (i.had x e hx hm))
      · intro x hx
        rcases List.mem_cons.1 hx with rfl | hx
        · exact ⟨c, h, .inl rfl⟩
        · obtain ⟨e, he', hp⟩ := i.told x hx
          exact ⟨e, he', .inr (past x e he' hp)⟩
      · intro x e hx; have := i.bound x e hx; omega
      · intro x e hx hxe; have := i.bound x e hx; omega
      · intro x hx
        rcases i.refused x hx with hx | ⟨e, hxe, hle, -⟩
        · rw [live] at hx; cases hx
        · refine .inr ⟨e, hxe, by omega, ?_⟩
          rintro rfl
          rw [h] at hxe; cases hxe; omega
    · split at ok
      · -- asked again
        rename_i hh
        cases ok
        have same : ∀ x, (if x = 0 then s.docs 0 else s.docs x) = s.docs x := by
          intro x; split <;> simp_all
        simp only [State.store, Rules.doc, asDesigned, ite_true, same]
        refine { i with told := fun x hx => ?_ }
        rcases List.mem_cons.1 hx with rfl | hx
        · exact ⟨c, h, .inl hh.2.symm⟩
        · exact i.told x hx
      · cases ok
  | @refuses n c p d h read same no =>
    have same := same rfl
    simp only [Rules.doc, asDesigned, ite_true] at same
    subst same
    rw [claims_eq, Doc.claim] at no
    refine { i with refused := fun x hx => ?_ }
    change _ ∨ ∃ c, s.copies x = some c ∧ c.epoch ≤ (s.docs 0).epoch ∧ x ≠ (s.docs 0).holder
    rcases List.mem_cons.1 hx with rfl | hx
    · by_cases live : (s.docs 0).ended = true
      · exact .inl live
      · have b := i.bound _ _ h
        obtain ⟨hd, h1, h2, -⟩ := i.holder
        refine .inr ⟨c, h, ?_, ?_⟩
        · false_or_by_contra
          rw [ite_eq_right (by simp [live, i.first]), ite_eq_left (by omega)] at no
          cases no
        · intro e
          rw [← e, h] at h1; cases h1
          rw [ite_eq_right (by simp [live, i.first]), ite_eq_right (by omega),
            ite_eq_left ⟨h2.symm, e.symm⟩] at no
          cases no
    · exact i.refused x hx
  | loses => exact { i with told := fun x hx => i.told x (List.mem_of_mem_erase hx) }
  | @starts n c h ready told =>
    obtain ⟨d, hd, hp⟩ := i.told n (told rfl)
    rw [h] at hd; cases hd
    have e : n = (s.docs 0).holder := by
      rcases hp with hp | hp
      · exact hp
      · have := hp.2; rw [ready] at this; cases this
    have u := i.unsaved h (by simp [ready])
    exact i.change h rfl (by simp [ready]) (fun w => by
        have := i.said _ _ h w; rw [ready] at this; cases this) id (fun _ => id) (fun _ => e) (by simp [u])
      (.inl e) (fun m hm => by have := (i.image _ _ m h hm).2; simp [ready] at this)
      (fun _ => ⟨id, fun _ => id⟩) (fun _ => rfl)
  | @says n c h gone stays =>
    have stays := stays rfl
    have u : c.snap = none := Option.eq_none_iff_forall_not_mem.2 fun m hm =>
      stays (i.saved n c m h hm).2.1
    refine i.change h rfl id (fun _ => gone) (fun _ => rfl) (fun _ => id)
      (fun hr => by rw [gone] at hr; cases hr) (by simp [u]) ?_ (fun m => i.image n c m h)
      (fun _ => ⟨id, fun _ => id⟩) (fun _ => rfl)
    by_cases k : c.image = none
    · exact .inr (.inr ⟨gone, nofun, k, u⟩)
    · exact (i.had _ _ h (.inr (.inr k))).imp_right .inl
  | @ends n c p d d' h said read same ok =>
    have same := same rfl
    simp only [Rules.doc, asDesigned, ite_true] at same
    subst same
    simp only [finishes, asDesigned, ite_true, Doc.finish] at ok
    split at ok
    · rename_i hh
      cases ok
      obtain ⟨hd, h1, h2, h3, h4, h5⟩ := i.holder
      have same : c = hd := by rw [← hh.2.2, h1] at h; exact (Option.some.inj h).symm
      exact ⟨⟨hd, h1, h2, h3, h4, fun _ => same ▸ said⟩, i.first, i.said, i.down, i.runs, i.saved,
        i.had, i.image, i.told, i.bound, i.next, fun _ _ => .inl rfl⟩
    · cases ok

theorem reachable_inv {s : State} (h : Reachable asDesigned s) : Inv s := by
  unfold Reachable at h
  generalize hi : init = a at h
  induction h with
  | refl => subst hi; exact inv_init
  | tail _ st ih => exact inv_step ih st

/-- In every state that can be reached all is well. -/
theorem good {s : State} (r : Reachable asDesigned s) : Good s := by
  have i := reachable_inv r
  obtain ⟨hd, h1, h2, h3, h4, h5⟩ := i.holder
  refine ⟨fun n c h run => ?_, i.runs, fun c h live => ?_, fun n hn c h => ?_⟩
  · have := i.runs n c h run
    subst this
    rw [h] at h1; cases h1; exact h3
  · rw [h] at h1; cases h1
    cases he : (s.docs 0).ended
    · rfl
    · have mv := h5 he
      have st := i.said _ _ h mv
      rcases live with live | live
      · exact absurd st live
      · obtain ⟨m, hm⟩ := Option.ne_none_iff_exists'.1 live
        have := (i.saved _ _ m h hm).2.1; simp_all
  · rcases i.refused n hn with he | ⟨d, hd, hle, hne⟩
    · simp [Doc.claim, he]
    · rw [h] at hd; cases hd
      rw [Doc.claim]
      split
      · rfl
      · rw [ite_eq_right (by omega), ite_eq_right (by simp [Ne.symm hne])]

theorem trans {r : Rules} {a b c : State} (h : Steps r a b) (k : Steps r b c) : Steps r a c := by
  induction k with
  | refl => exact h
  | tail _ st ih => exact .tail ih st

theorem End.got_grows (e : End) (p : Seg) : e.got <+: (e.take p).got := by
  unfold End.take
  dsimp only
  split
  · exact List.prefix_append _ _
  · exact List.prefix_rfl

/-- What the VM and its peer have written and taken in, whoever has the VM. -/
def Line (s : State) (guest : End) : Prop := ∃ c, s.copies (s.docs 0).holder = some c ∧ c.mem = guest

theorem grows {t u : State} (i : Inv t) {c : Copy} (hc : t.copies (t.docs 0).holder = some c)
    (step : Step asDesigned t u) : ∃ g, Line u g ∧ c.mem.out <+: g.out ∧ c.mem.got <+: g.got ∧
      t.peer.out <+: u.peer.out ∧ t.peer.got <+: u.peer.got := by
  -- a step that changes copy `n` and nothing else
  have one : ∀ (n : Nat) (d d' : Copy), t.copies n = some d → d.mem.out <+: d'.mem.out →
      d.mem.got <+: d'.mem.got → ∃ g, Line (t.put n d') g ∧ c.mem.out <+: g.out ∧
        c.mem.got <+: g.got ∧ t.peer.out <+: t.peer.out ∧ t.peer.got <+: t.peer.got := by
    intro n d d' hd ho hg
    by_cases e : (t.docs 0).holder = n
    · subst e; rw [hc] at hd; cases hd
      exact ⟨d'.mem, ⟨d', ite_eq_left rfl, rfl⟩, ho, hg, List.prefix_rfl, List.prefix_rfl⟩
    · exact ⟨c.mem, ⟨c, by simp [State.put, e, hc], rfl⟩, List.prefix_rfl, List.prefix_rfl,
        List.prefix_rfl, List.prefix_rfl⟩
  have same : ∃ g, Line t g ∧ c.mem.out <+: g.out ∧ c.mem.got <+: g.got ∧
      t.peer.out <+: t.peer.out ∧ t.peer.got <+: t.peer.got :=
    ⟨_, ⟨c, hc, rfl⟩, List.prefix_rfl, List.prefix_rfl, List.prefix_rfl, List.prefix_rfl⟩
  cases step with
  | guestWrites h _ => exact one _ _ _ h (List.prefix_append _ _) List.prefix_rfl
  | peerWrites => exact ⟨_, ⟨c, hc, rfl⟩, List.prefix_rfl, List.prefix_rfl,
      List.prefix_append _ _, List.prefix_rfl⟩
  | guestSends | peerSends | reads | refuses | loses => exact same
  | @peerTakes p _ => exact ⟨_, ⟨c, hc, rfl⟩, List.prefix_rfl, List.prefix_rfl,
      List.prefix_rfl, t.peer.got_grows p⟩
  | @guestTakes _ d p h _ _ => exact one _ _ _ h List.prefix_rfl (d.mem.got_grows p)
  | pauses h _ | resumes h _ | intends h _ _ | dies h _ | publishes h _ _ _ | starts h _ _
  | says h _ _ =>
    exact one _ _ _ h List.prefix_rfl List.prefix_rfl
  | @restore n k d m h saved new =>
    have ne : (t.docs 0).holder ≠ n := by rintro rfl; rw [new rfl] at hc; cases hc
    exact ⟨_, ⟨c, by simp [State.put, ne, hc], rfl⟩, List.prefix_rfl, List.prefix_rfl,
      List.prefix_rfl, List.prefix_rfl⟩
  | @grants n d p x x' h read same ok =>
    have same := same rfl
    simp only [Rules.doc, asDesigned, ite_true] at same
    subst same
    rw [claims_eq, Doc.claim] at ok
    split at ok
    · cases ok
    split at ok
    · rename_i he
      cases ok
      obtain ⟨h0, hh, hm⟩ := i.next n d h he.symm
      rw [hc] at hh; cases hh
      have := (i.saved _ _ _ hc hm).2.2.1
      exact ⟨d.mem, ⟨d, h, rfl⟩, by rw [this]; exact List.prefix_rfl,
        by rw [this]; exact List.prefix_rfl, List.prefix_rfl, List.prefix_rfl⟩
    · split at ok
      · cases ok
        exact ⟨_, ⟨c, hc, rfl⟩, List.prefix_rfl, List.prefix_rfl, List.prefix_rfl, List.prefix_rfl⟩
      · cases ok
  | @ends n d p x x' h said read same ok =>
    have same := same rfl
    simp only [Rules.doc, asDesigned, ite_true] at same
    subst same
    simp only [finishes, asDesigned, ite_true, Doc.finish] at ok
    split at ok
    · cases ok
      exact ⟨_, ⟨c, hc, rfl⟩, List.prefix_rfl, List.prefix_rfl, List.prefix_rfl, List.prefix_rfl⟩
    · cases ok

/-- Nothing that either end wrote or took in is ever undone, by a move or by anything else. -/
theorem keeps {s t : State} (r : Reachable asDesigned s) (h : Steps asDesigned s t) {g : End}
    (line : Line s g) : ∃ g', Line t g' ∧ g.out <+: g'.out ∧ g.got <+: g'.got ∧
      s.peer.out <+: t.peer.out ∧ s.peer.got <+: t.peer.got := by
  induction h with
  | refl => exact ⟨g, line, List.prefix_rfl, List.prefix_rfl, List.prefix_rfl, List.prefix_rfl⟩
  | @tail t u before step ih =>
    obtain ⟨g', ⟨c, hc, rfl⟩, a1, a2, a3, a4⟩ := ih
    have i := reachable_inv (trans r before)
    suffices ∃ g'', Line u g'' ∧ c.mem.out <+: g''.out ∧ c.mem.got <+: g''.got ∧
        t.peer.out <+: u.peer.out ∧ t.peer.got <+: u.peer.got by
      obtain ⟨g'', l, b1, b2, b3, b4⟩ := this
      exact ⟨g'', l, a1.trans b1, a2.trans b2, a3.trans b3, a4.trans b4⟩
    exact grows i hc step

/-- A snapshot that no one has claimed can be moved: whatever was lost, given up or refused
before, a new attempt gets to run, and fits the peer. -/
theorem move_works {s : State} (r : Reachable asDesigned s) {c : Copy} {m : End}
    (h : s.copies (s.docs 0).holder = some c) (saved : c.snap = some m) {n : Nat}
    (new : s.copies n = none) :
    ∃ t d, Steps asDesigned s t ∧ t.copies n = some d ∧ d.phase = .running ∧ d.mem = m ∧
      t.peer = s.peer ∧ Agree m t.peer := by
  have live := (good r).open_ c h (.inr (by simp [saved]))
  obtain ⟨hd, h1, h2, h3, -⟩ := (reachable_inv r).holder
  rw [h] at h1; cases h1
  obtain ⟨-, -, rfl, -⟩ := (reachable_inv r).saved _ _ _ h saved
  have s1 := Steps.tail (r := asDesigned) .refl (.restore h saved (fun _ => new))
  have s2 := s1.tail (.reads (i := 0))
  have s3 := s2.tail (.grants (n := n) (c := { epoch := c.epoch + 1, mem := c.mem }) (i := 0)
    (by simp [State.put]) (List.mem_cons_self ..) (fun _ => rfl)
    (by rw [claims_eq]; simp only [State.put, Rules.doc, asDesigned, ite_true, Doc.claim, live, h2,
          (reachable_inv r).first]
        rfl))
  have s4 := s3.tail (.starts (n := n) (c := { epoch := c.epoch + 1, mem := c.mem })
    (by simp [State.put, State.store]) rfl (fun _ => List.mem_cons_self ..))
  exact ⟨_, _, s4, ite_eq_left rfl, rfl, rfl, rfl, h3⟩

/-- An attempt that has the VM and was not told is told when it asks again, and runs. -/
theorem answer_again {s : State} {c : Copy} (h : s.copies (s.docs 0).holder = some c)
    (r : Reachable asDesigned s) (ready : c.phase = .loaded) :
    ∃ t, Steps asDesigned s t ∧
      t.copies (s.docs 0).holder = some { c with phase := .running } := by
  have live := (good r).open_ c h (.inl (by simp [ready]))
  obtain ⟨hd, h1, h2, -⟩ := (reachable_inv r).holder
  rw [h] at h1; cases h1
  have s1 := Steps.tail (r := asDesigned) (s := s) .refl (.reads (i := 0))
  have s2 := s1.tail (.grants (n := (s.docs 0).holder) (c := c) (i := 0) h (List.mem_cons_self ..)
    (fun _ => rfl) (d' := s.docs 0)
    (by rw [claims_eq]; simp [Rules.doc, asDesigned, Doc.claim, live, h2, (reachable_inv r).first]))
  have s3 := s2.tail (.starts (n := (s.docs 0).holder) (c := c) h ready
    (fun _ => List.mem_cons_self ..))
  exact ⟨_, s3, by simp [State.put]⟩

/-- While the VM runs there are steps, with no byte written anew, after which each end has all the
other wrote and holds nothing back: what was lost is sent again. -/
theorem settles {s : State} (r : Reachable asDesigned s) {n : Nat} {c : Copy}
    (h : s.copies n = some c) (run : c.phase = .running) :
    ∃ t d, Steps asDesigned s t ∧ t.copies n = some d ∧
      d.mem.out = c.mem.out ∧ t.peer.out = s.peer.out ∧
      t.peer.got = c.mem.out ∧ d.mem.got = s.peer.out ∧
      d.mem.una = c.mem.out.length ∧ t.peer.una = s.peer.out.length := by
  have a := (good r).fits n c h run
  have full : ∀ {got out : List Byte}, got <+: out →
      got ++ (out.drop got.length).drop (got.length - got.length) = out := by
    rintro got _ ⟨rest, rfl⟩; simp
  have hup := a.up.length_le
  have hdown := a.down.length_le
  have hg := a.guestHolds
  have hp := a.peerHolds
  -- the guest sends all the peer lacks, the peer all the guest lacks, and the guest answers
  let p : Seg := ⟨s.peer.got.length, c.mem.out.drop s.peer.got.length, c.mem.got.length⟩
  let q : Seg := ⟨c.mem.got.length, s.peer.out.drop c.mem.got.length, (s.peer.take p).got.length⟩
  let d : Copy := { c with mem := c.mem.take q }
  let l : Seg := ⟨c.mem.out.length, [], d.mem.got.length⟩
  have gotp : (s.peer.take p).got = c.mem.out := by
    simp only [End.take, p, Nat.le_refl, ite_true]; exact full a.up
  have gotd : d.mem.got = s.peer.out := by
    simp only [End.take, d, q, Nat.le_refl, ite_true]; exact full a.down
  have unad : d.mem.una = c.mem.out.length := by
    have : (s.peer.take p).got.length = c.mem.out.length := by rw [gotp]
    show max c.mem.una (s.peer.take p).got.length = _
    omega
  have s1 := Steps.refl.tail (r := asDesigned)
    (.guestSends (p := p) h run ⟨hg, List.prefix_rfl, rfl⟩)
  have s2 := s1.tail (.peerTakes (.head _))
  have s3 := s2.tail (.peerSends (p := q) ⟨Nat.max_le.2 ⟨hp, Nat.le_refl _⟩, List.prefix_rfl, rfl⟩)
  have s4 := s3.tail (.guestTakes h run (.head _))
  have s5 := s4.tail (.guestSends (n := n) (c := d) (p := l) (ite_eq_left rfl) run
    ⟨Nat.le_of_eq unad, List.nil_prefix, rfl⟩)
  have s6 := s5.tail (.peerTakes (.head _))
  refine ⟨_, d, s6, ite_eq_left rfl, rfl, rfl, ?_, gotd, unad, ?_⟩
  · simp only [End.take, l, List.drop_nil, List.append_nil, ite_self]; exact gotp
  · have : d.mem.got.length = s.peer.out.length := by rw [gotd]
    show max (max s.peer.una c.mem.got.length) d.mem.got.length = _
    omega

/-- A VM whose holder is dead and left no image is lost: whatever happens, no copy runs again. -/
theorem lost_for_good {s t : State} (r : Reachable asDesigned s) (h : Steps asDesigned s t)
    (lost : ∃ c, s.copies (s.docs 0).holder = some c ∧ c.phase = .stopped ∧ c.image = none ∧
      c.snap = none) : ∀ n c, t.copies n = some c → c.phase ≠ .running := by
  have stays : ∃ c, t.copies (t.docs 0).holder = some c ∧ c.phase = .stopped ∧ c.image = none ∧
      c.snap = none := by
    induction h with
    | refl => exact lost
    | @tail a b before step ih =>
      obtain ⟨c, hc, p1, p2, p3⟩ := ih
      have i := reachable_inv (trans r before)
      have other : ∀ (n : Nat) (d d' : Copy), a.copies n = some d →
          (d = c → d'.phase = .stopped ∧ d'.image = none ∧ d'.snap = none) →
          ∃ c, (a.put n d').copies (a.docs 0).holder = some c ∧ c.phase = .stopped ∧
            c.image = none ∧ c.snap = none := by
        intro n d d' hd same
        by_cases e : (a.docs 0).holder = n
        · subst e; rw [hc] at hd; cases hd
          exact ⟨d', ite_eq_left rfl, same rfl⟩
        · exact ⟨c, by simp [State.put, e, hc], p1, p2, p3⟩
      cases step with
      | peerWrites | guestSends | peerSends | peerTakes | reads | refuses | loses =>
        exact ⟨c, hc, p1, p2, p3⟩
      | guestWrites h q | guestTakes h q _ | pauses h q | resumes h q | starts h q _ =>
        exact other _ _ _ h (by rintro rfl; rw [p1] at q; cases q)
      | intends h q _ => exact other _ _ _ h (by rintro rfl; exact absurd p2 q)
      | dies h q => exact other _ _ _ h (by rintro rfl; exact absurd p1 q)
      | publishes h q _ _ => exact other _ _ _ h (by rintro rfl; rw [p2] at q; cases q)
      | says h _ _ => exact other _ _ _ h (by rintro rfl; exact ⟨p1, p2, p3⟩)
      | @restore n k d m h saved new =>
        have ne : (a.docs 0).holder ≠ n := by rintro rfl; rw [new rfl] at hc; cases hc
        exact ⟨c, by simp [State.put, ne, hc], p1, p2, p3⟩
      | @grants n d p x x' h read same ok =>
        have same := same rfl
        simp only [Rules.doc, asDesigned, ite_true] at same
        subst same
        rw [claims_eq, Doc.claim] at ok
        split at ok
        · cases ok
        split at ok
        · rename_i he
          obtain ⟨h0, hh, hm⟩ := i.next n d h he.symm
          rw [hc] at hh; cases hh; rw [p3] at hm; cases hm
        · split at ok
          · cases ok; exact ⟨c, hc, p1, p2, p3⟩
          · cases ok
      | @ends n d p x x' h said read same ok =>
        have same := same rfl
        simp only [Rules.doc, asDesigned, ite_true] at same
        subst same
        simp only [finishes, asDesigned, ite_true, Doc.finish] at ok
        split at ok
        · cases ok; exact ⟨c, hc, p1, p2, p3⟩
        · cases ok
  intro n c hn run
  obtain ⟨d, hd, st, -⟩ := stays
  have e := (reachable_inv (trans r h)).runs n c hn run
  rw [← e, hn] at hd; cases hd
  rw [run] at st; cases st

end Move
