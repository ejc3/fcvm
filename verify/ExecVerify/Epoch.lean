/-!
# Sending the request along with `CONNECT`: when to read `vsock_epoch`

A client that has sent `GO` learns that a snapshot killed its connection only from `vsock_epoch`
moving past the value it read (`SnapshotOrphanGuard`). `connect_and_start_exec` reads it after
`CONNECT` is answered and before it sends the request, so no `ACK2` can come from before the
reading. With the request sent together with `CONNECT`, `ACK2` can: the reading has to move
before the write.
-/

namespace Exec.Epoch

structure State where
  /-- the VM's `vsock_epoch`: a snapshot raises it and kills an established connection -/
  epoch : Nat := 0
  seen : Option Nat := none
  established : Bool := false
  dead : Bool := false

inductive Event where
  | read
  | establish
  | snapshot

/-- `beforeWrite`: the client reads the epoch before it writes `CONNECT`, so before the connection
can be established. Off: it reads once `CONNECT` is answered, whenever that is. -/
def step (beforeWrite : Bool) (s : State) : Event → State
  | .read => if s.seen = none ∧ (beforeWrite → s.established = false) then
      { s with seen := some s.epoch } else s
  | .establish =>
      if s.established = false ∧ (beforeWrite → s.seen ≠ none) then { s with established := true }
      else s
  | .snapshot => { s with epoch := s.epoch + 1, dead := s.dead || s.established }

def run (b : Bool) (es : List Event) : State := es.foldl (step b) {}

/-- A client that reads late and finds the epoch already moved waits for ever on a dead
connection. -/
theorem read_late_hides_the_snapshot :
    let s := run false [.establish, .snapshot, .read]
    s.dead = true ∧ s.seen = some s.epoch := by
  decide

structure Inv (s : State) : Prop where
  le : ∀ b, s.seen = some b → b ≤ s.epoch
  unread : s.seen = none → s.established = false ∧ s.dead = false
  moved : s.dead = true → ∀ b, s.seen = some b → b < s.epoch

theorem inv_step {s : State} (v : Inv s) (e : Event) : Inv (step true s e) := by
  cases e with
  | read =>
    simp only [step]
    split
    · rename_i h
      have h0 := (v.unread h.1).2
      exact ⟨fun b hb => by simp at hb; simp [hb], by simp, fun hd => by simp [h0] at hd⟩
    · exact v
  | establish =>
    simp only [step]
    split
    · rename_i h
      exact ⟨v.le, fun hn => absurd hn (h.2 trivial), v.moved⟩
    · exact v
  | snapshot =>
    refine ⟨fun b hb => Nat.le_succ_of_le (v.le b hb), fun hn => ?_,
      fun _ b hb => Nat.lt_succ_of_le (v.le b hb)⟩
    have := v.unread hn
    simp [step, this.1, this.2]

/-- Read before the write, a dead connection always shows as a moved epoch. A snapshot that only
happened before the connection shows too: before `GO` the client can resend for it. -/
theorem read_first_sees_every_death (es : List Event) (hd : (run true es).dead = true) (b : Nat)
    (hb : (run true es).seen = some b) : b < (run true es).epoch := by
  have : ∀ (es : List Event) (s : State), Inv s → Inv (es.foldl (step true) s) := by
    intro es
    induction es with
    | nil => exact fun _ v => v
    | cons e es ih => exact fun s v => ih _ (inv_step v e)
  exact (this es {} ⟨by simp, by simp, by simp⟩).moved hd b hb

end Exec.Epoch
