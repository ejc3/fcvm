import MoveVerify.Proofs

/-!
# Each rule is needed

For every rule of `Rules`, a run of the model without it that ends badly. So `Proofs.good` is not
true for want of a step that could do harm. Most of the rules came from faults that reviewers
found in earlier designs.
-/

namespace Move

def Broken (r : Rules) : Prop := ∃ s, Reachable r s ∧ ¬ Good s

theorem Reachable.then {r : Rules} {s t : State} (h : Reachable r s) (st : Step r s t) :
    Reachable r t := .tail h st

def first : Copy := { epoch := 1, phase := .running }
/-- The first copy: saved, said to move, dead, and its snapshot published. -/
def gone : Copy := { epoch := 1, phase := .stopped, image := some {}, word := .moves, snap := some {} }
/-- An attempt restored from that. -/
def attempt : Copy := { epoch := 2 }
def ran : Copy := { epoch := 2, phase := .running }

/-- The VM was saved, and two hosts have restored it up to where it would run. -/
def two : State := ((init.put 0 gone).put 1 attempt).put 2 attempt

/-- States that differ only in how their copies were written down. -/
theorem put_put (s : State) (n : Nat) (c d : Copy) : (s.put n c).put n d = s.put n d := by
  simp only [State.put, State.mk.injEq, and_true, true_and]
  funext x; split <;> rfl

/-- A running copy is saved to move, as it should be. -/
theorem Reachable.moves {r : Rules} {s : State} {n : Nat} {c : Copy} (h : Reachable r s)
    (at_ : s.copies n = some c) (run : c.phase = .running) (quiet : c.word ≠ .over) :
    Reachable r (s.put n { c with
      phase := .stopped, image := some c.mem, word := .moves, snap := some c.mem }) := by
  have s1 := h.then (.pauses at_ run)
  have s2 := s1.then (.intends (n := n) (ite_eq_left rfl) (by simp) (fun _ => quiet))
  have s3 := s2.then (.dies (n := n) (ite_eq_left rfl) (by simp))
  have s4 := s3.then (.publishes (n := n) (m := c.mem) (ite_eq_left rfl) rfl rfl (fun _ => rfl))
  simp only [put_put] at s4
  exact s4

theorem reach_gone (r : Rules) : Reachable r (init.put 0 gone) :=
  Reachable.moves (c := first) .refl rfl rfl (by decide)

theorem reach_two (r : Rules) : Reachable r two :=
  ((reach_gone r).tail (.restore (n := 1) (k := 0) (c := gone) rfl rfl (fun _ => rfl))).tail
    (.restore (n := 2) (k := 0) (c := gone) rfl rfl (fun _ => rfl))

theorem not_good_two_run {s : State} {n m : Nat} {c d : Copy} (hn : s.copies n = some c)
    (hm : s.copies m = some d) (rn : c.phase = .running) (rm : d.phase = .running) (ne : n ≠ m) :
    ¬ Good s := fun g => ne ((g.one n c hn rn).trans (g.one m d hm rm).symm)

/-- Two machines that have lost sight of each other, each with a document of its own (a standby
that takes over without all its active did is the same), give the VM to one host each. -/
theorem breaks_shared : Broken { shared := false } := by
  have s1 := (reach_two { shared := false }).then (.reads (i := 1))
  have s2 := s1.then (.reads (i := 2))
  have s3 := s2.then (.grants (n := 1) (c := attempt) (i := 1) rfl
    (.tail _ (.head _)) (fun _ => rfl) rfl)
  have s4 := s3.then (.grants (n := 2) (c := attempt) (i := 2) rfl
    (.head _) (fun _ => rfl) rfl)
  have s5 := s4.then (.starts (n := 1) (c := attempt) rfl rfl (fun _ => .tail _ (.head _)))
  have s6 := s5.then (.starts (n := 2) (c := attempt) rfl rfl (fun _ => .head _))
  exact ⟨_, s6, not_good_two_run (n := 1) (m := 2) (c := ran) (d := ran) rfl rfl rfl rfl
    (by decide)⟩

/-- A proxy that was stopped after it had read the document writes it when it goes on. -/
theorem breaks_compares : Broken { compares := false } := by
  have s1 := (reach_two { compares := false }).then (.reads (i := 0))
  have s2 := s1.then (.grants (n := 1) (c := attempt) (i := 0) rfl (.head _) nofun rfl)
  have s3 := s2.then (.grants (n := 2) (c := attempt) (i := 0) rfl (.head _) nofun rfl)
  have s4 := s3.then (.starts (n := 1) (c := attempt) rfl rfl (fun _ => .tail _ (.head _)))
  have s5 := s4.then (.starts (n := 2) (c := attempt) rfl rfl (fun _ => .head _))
  exact ⟨_, s5, not_good_two_run (n := 1) (m := 2) (c := ran) (d := ran) rfl rfl rfl rfl
    (by decide)⟩

/-- Guests that run while their claims are on their way. -/
theorem breaks_claimsFirst : Broken { claimsFirst := false } := by
  have s1 := (reach_two { claimsFirst := false }).then
    (.starts (n := 1) (c := attempt) rfl rfl nofun)
  have s2 := s1.then (.starts (n := 2) (c := attempt) rfl rfl nofun)
  exact ⟨_, s2, not_good_two_run (n := 1) (m := 2) (c := ran) (d := ran) rfl rfl rfl rfl
    (by decide)⟩

/-- A snapshot published before its VM is dead, by a `create` that fails in between. The paused VM
runs on, beside its copy. -/
theorem breaks_killsFirst : Broken { killsFirst := false } := by
  let r : Rules := { killsFirst := false }
  let paused : Copy := { epoch := 1, phase := .paused, image := some {} }
  have s1 := (Steps.refl (r := r)).tail (.pauses (s := init) (n := 0) (c := first) rfl rfl)
  have s2 := s1.tail (.intends (n := 0) (c := paused) rfl (by decide) (fun _ => by decide))
  have s3 := s2.tail (.publishes (n := 0) (c := { paused with word := .moves }) rfl rfl rfl nofun)
  let out : Copy := { paused with word := .moves, snap := some {} }
  have s4 := s3.tail (.restore (n := 1) (k := 0) (c := out) rfl rfl (fun _ => rfl))
  have s5 := s4.tail (.reads (i := 0))
  have s6 := s5.tail (.grants (n := 1) (c := attempt) (i := 0) rfl (.head _) (fun _ => rfl) rfl)
  have s7 := s6.tail (.starts (n := 1) (c := attempt) rfl rfl (fun _ => .head _))
  have s8 := s7.tail (.resumes (n := 0) (c := out) rfl rfl)
  exact ⟨_, s8, not_good_two_run (n := 0) (m := 1)
    (c := { out with phase := .running, image := none }) (d := ran) rfl rfl rfl rfl (by decide)⟩

def seven : Seg := ⟨0, [7], 0⟩

/-- Somebody lets a saved VM run on. What it then says its snapshot does not know, and the VM is
killed and that snapshot published all the same. -/
theorem breaks_dropsImage : Broken { dropsImage := false } := by
  let r : Rules := { dropsImage := false }
  let saved : Copy := { epoch := 1, phase := .running, image := some {} }
  let spoke : Copy := { saved with mem := { out := [7] } }
  let dead : Copy := { spoke with phase := .stopped, word := .moves }
  have s1 := (Steps.refl (r := r)).tail (.pauses (s := init) (n := 0) (c := first) rfl rfl)
  have s2 := s1.tail (.resumes (n := 0) (c := { saved with phase := .paused }) rfl rfl)
  have s3 := s2.tail (.guestWrites (n := 0) (c := saved) (bytes := [7]) rfl rfl)
  have s4 := s3.tail (.guestSends (n := 0) (c := spoke) (p := seven) rfl rfl
    ⟨Nat.le_refl _, List.prefix_rfl, rfl⟩)
  have s5 := s4.tail (.peerTakes (p := seven) (.head _))
  have s6 := s5.tail (.intends (n := 0) (c := spoke) rfl (by decide) (fun _ => by decide))
  have s7 := s6.tail (.dies (n := 0) (c := { spoke with word := .moves }) rfl (by decide))
  have s8 := s7.tail (.publishes (n := 0) (c := dead) rfl rfl rfl (fun _ => rfl))
  have s9 := s8.tail (.restore (n := 1) (k := 0) (c := { dead with snap := some {} }) rfl rfl
    (fun _ => rfl))
  have s10 := s9.tail (.reads (i := 0))
  have s11 := s10.tail (.grants (n := 1) (c := attempt) (i := 0) rfl (.head _) (fun _ => rfl) rfl)
  have s12 := s11.tail (.starts (n := 1) (c := attempt) rfl rfl (fun _ => .head _))
  refine ⟨_, s12, fun g => ?_⟩
  have := (g.fits 1 ran rfl rfl).up.length_le
  exact absurd this (by decide)

/-- Another host was faster, and a host that is told so asks for the epoch after that one. -/
theorem breaks_asksOwn : Broken { asksOwn := false } := by
  have s1 := (reach_two { asksOwn := false }).then (.reads (i := 0))
  have s2 := s1.then (.grants (n := 1) (c := attempt) (i := 0) rfl (.head _) (fun _ => rfl) rfl)
  have s3 := s2.then (.starts (n := 1) (c := attempt) rfl rfl (fun _ => .head _))
  have s4 := s3.then (.reads (i := 0))
  have s5 := s4.then (.grants (n := 2) (c := attempt) (i := 0) rfl (.head _) (fun _ => rfl) rfl)
  have s6 := s5.then (.starts (n := 2) (c := attempt) rfl rfl (fun _ => .head _))
  exact ⟨_, s6, not_good_two_run (n := 1) (m := 2) (c := ran) (d := ran) rfl rfl rfl rfl
    (by decide)⟩

/-- A claim told apart by its epoch alone. -/
theorem breaks_checksHolder : Broken { checksHolder := false } := by
  have s1 := (reach_two { checksHolder := false }).then (.reads (i := 0))
  have s2 := s1.then (.grants (n := 1) (c := attempt) (i := 0) rfl (.head _) (fun _ => rfl) rfl)
  have s3 := s2.then (.reads (i := 0))
  have s4 := s3.then (.grants (n := 2) (c := attempt) (i := 0) rfl (.head _) (fun _ => rfl) rfl)
  have s5 := s4.then (.starts (n := 1) (c := attempt) rfl rfl (fun _ => .tail _ (.head _)))
  have s6 := s5.then (.starts (n := 2) (c := attempt) rfl rfl (fun _ => .head _))
  exact ⟨_, s6, not_good_two_run (n := 1) (m := 2) (c := ran) (d := ran) rfl rfl rfl rfl
    (by decide)⟩

/-- The answer to a claim is lost, and the host that has the VM is refused when it asks again. -/
theorem breaks_repeats : Broken { repeats := false } := by
  have s1 := (reach_two { repeats := false }).then (.reads (i := 0))
  have s2 := s1.then (.grants (n := 1) (c := attempt) (i := 0) rfl (.head _) (fun _ => rfl) rfl)
  have s3 := (s2.then (.loses (n := 1))).then (.reads (i := 0))
  have s4 := s3.then (.refuses (n := 1) (c := attempt) (i := 0) rfl (.head _) (fun _ => rfl) rfl)
  refine ⟨_, s4, fun g => ?_⟩
  exact nomatch g.refusal 1 (.head _) attempt rfl

/-- A host whose restore came too late says goodbye, and the VM that runs elsewhere is cut off.
`hear_host` in the first version of `src/proxy/server.rs` did this. -/
theorem breaks_endsOwn : Broken { endsOwn := false } := by
  have s1 := (reach_two { endsOwn := false }).then (.reads (i := 0))
  have s2 := s1.then (.grants (n := 1) (c := attempt) (i := 0) rfl (.head _) (fun _ => rfl) rfl)
  have s3 := s2.then (.starts (n := 1) (c := attempt) rfl rfl (fun _ => .head _))
  let gaveUp : Copy := { attempt with phase := .stopped }
  have s4 := (s3.then (.dies (n := 2) (c := attempt) rfl (by decide))).then
    (.says (n := 2) (c := gaveUp) rfl rfl (fun _ => by decide))
  have s5 := (s4.then (.reads (i := 0))).then (.ends (n := 2) (c := { gaveUp with word := .over })
    (i := 0) rfl rfl (.head _) (fun _ => rfl) rfl)
  exact ⟨_, s5, fun g => nomatch g.open_ ran rfl (.inl (by decide))⟩

/-- A proxy refuses from what it remembers, and the host gives up a VM it could have had. -/
theorem breaks_refusesFresh : Broken { refusesFresh := false } := by
  have s1 := (reach_two { refusesFresh := false }).then (.reads (i := 0))
  have s2 := s1.then (.grants (n := 1) (c := attempt) (i := 0) rfl (.head _) (fun _ => rfl) rfl)
  have s3 := s2.then (.starts (n := 1) (c := attempt) rfl rfl (fun _ => .head _))
  have s4 := s3.moves (n := 1) (c := ran) rfl rfl (by decide)
  have s5 := s4.then (.restore (n := 3) (k := 1) (c := { ran with
    phase := .stopped, image := some {}, word := .moves, snap := some {} }) rfl rfl
    (fun _ => rfl))
  have s6 := s5.then (.refuses (n := 3) (c := { epoch := 3 }) (i := 0) (d := {}) rfl (.head _)
    nofun rfl)
  exact ⟨_, s6, fun g => nomatch g.refusal 3 (.head _) { epoch := 3 } rfl⟩

/-- The host of a VM that has moved says goodbye as if the VM had ended. -/
theorem breaks_keepsMoved : Broken { keepsMoved := false } := by
  let over : Copy := { gone with word := .over }
  have s1 := (reach_two { keepsMoved := false }).then (.says (n := 0) (c := gone) rfl rfl nofun)
  have s2 := (s1.then (.reads (i := 0))).then (.ends (n := 0) (c := over) (i := 0) rfl
    rfl (.head _) (fun _ => rfl) rfl)
  exact ⟨_, s2, fun g => nomatch g.open_ over rfl (.inr nofun)⟩

/-- The VM dies just after it was saved, its host marks it as over, and `create --move` goes on all
the same. The goodbye comes and ends what was published. -/
theorem breaks_heedsOver : Broken { heedsOver := false } := by
  let r : Rules := { heedsOver := false }
  let dead : Copy := { epoch := 1, phase := .stopped, image := some {} }
  have s1 := (Steps.refl (r := r)).tail (.pauses (s := init) (n := 0) (c := first) rfl rfl)
  have s2 := s1.tail (.dies (n := 0) (c := { dead with phase := .paused }) rfl (by decide))
  have s3 := s2.tail (.says (n := 0) (c := dead) rfl rfl (fun _ => by decide))
  have s4 := (s3.tail (.reads (i := 0))).tail (.ends (n := 0) (c := { dead with word := .over })
    (i := 0) rfl rfl (.head _) (fun _ => rfl) rfl)
  have s5 := s4.tail (.intends (n := 0) (c := { dead with word := .over }) rfl (by decide) nofun)
  have s6 := s5.tail (.publishes (n := 0) (c := { dead with word := .moves }) rfl rfl rfl
    (fun _ => rfl))
  exact ⟨_, s6, fun g => nomatch g.open_ gone rfl (.inr nofun)⟩

/-- A host dies, and the one that recovers it restores the snapshot again with the nonce it finds.
The claim is granted again, and the VM is back before what its peer has heard. -/
theorem breaks_once : Broken { once := false } := by
  have s1 := (reach_two { once := false }).then (.reads (i := 0))
  have s2 := s1.then (.grants (n := 1) (c := attempt) (i := 0) rfl (.head _) (fun _ => rfl) rfl)
  have s3 := s2.then (.starts (n := 1) (c := attempt) rfl rfl (fun _ => .head _))
  have s4 := s3.then (.guestWrites (n := 1) (c := ran) (bytes := [7]) rfl rfl)
  have s5 := s4.then (.guestSends (n := 1) (c := { ran with mem := { out := [7] } }) (p := seven)
    rfl rfl ⟨Nat.le_refl _, List.prefix_rfl, rfl⟩)
  have s6 := s5.then (.peerTakes (p := seven) (.head _))
  have s7 := s6.then (.dies (n := 1) (c := { ran with mem := { out := [7] } }) rfl (by decide))
  have s8 := s7.then (.restore (n := 1) (k := 0) (c := gone) rfl rfl nofun)
  have s9 := (s8.then (.reads (i := 0))).then
    (.grants (n := 1) (c := attempt) (i := 0) rfl (.head _) (fun _ => rfl) rfl)
  have s10 := s9.then (.starts (n := 1) (c := attempt) rfl rfl (fun _ => .head _))
  refine ⟨_, s10, fun g => ?_⟩
  have := (g.fits 1 ran rfl rfl).up.length_le
  exact absurd this (by decide)

/-- Not a fault the rules close, but what they cost: a host asks for the VM and dies, the claim
arrives, and the VM is that host's though it never ran there. It is lost (`lost_for_good`). -/
theorem a_claim_can_be_wasted : ∃ s, Reachable asDesigned s ∧
    (∀ n c, s.copies n = some c → n ≠ 0 → c.mem = {} ∧ c.phase ≠ .running) ∧
    ∀ t, Steps asDesigned s t → ∀ n c, t.copies n = some c → c.phase ≠ .running := by
  have s1 := (reach_two asDesigned).then (.dies (n := 1) (c := attempt) rfl (by decide))
  have s2 := (s1.then (.reads (i := 0))).then (.grants (n := 1)
    (c := { attempt with phase := .stopped }) (i := 0) rfl (.head _) (fun _ => rfl) rfl)
  refine ⟨_, s2, fun n c h ne => ?_, fun t h => lost_for_good s2 h
    ⟨{ attempt with phase := .stopped }, rfl, rfl, rfl, rfl⟩⟩
  by_cases e : n = 1
  · subst e; cases h; exact ⟨rfl, nofun⟩
  · by_cases f : n = 2
    · subst f; cases h; exact ⟨rfl, nofun⟩
    · simp [State.put, State.store, two, init, e, f, ne] at h

end Move
