import ExecVerify.Spec

/-!
# What fails, each run checked by the kernel
-/

namespace Exec

def counts (r : Rules) (es : List Event) : Option (Client × Nat × Nat) :=
  (run r {} es).map fun s => (s.client, s.srcStarts, s.cloneStarts)

/-! ## The code as written, and a snapshot with `GO` delivered -/

def delivered : List Event := [.deliver 0, .source (.read 0), .ack, .deliverGo]

/-- The agent has read `GO` and not yet spawned: the snapshot holds the agent about to spawn,
and the clone spawns too. -/
theorem snapshot_runs_twice :
    counts asWritten (delivered ++ [.source (.readGo 0), .snapshot, .source (.spawn 0),
      .clone 0 (.spawn 0)]) = some (.sent 0, 1, 1) := by
  decide

/-- Giving up does not take `GO` back: it can arrive, and run, after the client has reported. -/
theorem runs_after_the_report :
    counts asWritten [.deliver 0, .source (.read 0), .ack, .lose, .deliverGo, .source (.readGo 0),
      .source (.spawn 0)] = some (.unknown, 1, 0) := by
  decide

/-- `GO` is in the socket, unread: the source and the clone each read it before they handle the
transport reset. -/
theorem queued_go_runs_twice :
    counts asWritten (delivered ++ [.snapshot, .source (.readGo 0), .source (.spawn 0),
      .clone 0 (.readGo 0), .clone 0 (.spawn 0)]) = some (.sent 0, 1, 1) := by
  decide

theorem quiet_refuses_that_snapshot : counts { quiet := true } (delivered ++ [.snapshot]) = none := by
  decide

/-! ## Sending the request again after `GO` -/

theorem resend_runs_twice :
    counts { once := false } (delivered ++ [.source (.readGo 0), .source (.spawn 0), .lose,
      .deliver 1, .source (.read 1), .ack, .deliverGo, .source (.readGo 1), .source (.spawn 1)]) =
      some (.sent 1, 2, 0) := by
  decide

/-! ## A snapshot that leaves no mark -/

/-- The client has sent `GO`, and a snapshot that it cannot see has cut its connection. -/
def Cut (s : State) : Prop := (∃ n, s.client = .sent n) ∧ s.dead = true ∧ s.marked = false

theorem unmarked_cuts : ((run { marks := false } {} (delivered ++ [.snapshot])).map fun s =>
    (s.client, s.dead, s.marked)) = some (.sent 0, true, false) := by
  decide

/-- It then waits whatever else happens, for as long as no later snapshot leaves a mark. -/
theorem unmarked_waits_forever {s t : State} {e : Event} (c : Cut s)
    (h : step { marks := false } s e = some t) : Cut t ∧ t.client = s.client := by
  obtain ⟨⟨n, hn⟩, hd, hm⟩ := c
  cases e <;> simp [step, hn, hd, hm, Option.map_eq_some_iff, Option.bind_eq_some_iff] at h
  case source => rcases h with ⟨g, h | h⟩ <;> (obtain ⟨_, rfl⟩ := h; simp [Cut, hn])
  case clone => obtain ⟨_, _, g, h | h⟩ := h <;> (obtain ⟨_, rfl⟩ := h; simp [Cut, hn])
  case deliver => obtain ⟨_, rfl⟩ := h; simp [Cut, hn]
  case deliverGo =>
    split at h <;> simp at h
    obtain ⟨_, rfl⟩ := h; simp [Cut, hn]
  case snapshot => subst h; simp [Cut, hn]

/-! ## Without the `ACK2`/`GO` round trip -/

/-- The request authorizes the run, and the client resends what it has no answer to. -/
theorem onePhase_runs_twice :
    counts { twoPhase := false }
      [.deliver 0, .source (.read 0), .source (.spawn 0), .lose,
       .deliver 1, .source (.read 1), .source (.spawn 1)] = some (.waiting 1, 2, 0) := by
  decide

/-- And not resending does not restore the report: a lost request and a lost reply leave the
client the same, having run nothing and once. -/
theorem onePhase_cannot_tell :
    counts { twoPhase := false } [.giveUp] = some (.unknown, 0, 0) ∧
    counts { twoPhase := false }
      [.deliver 0, .source (.read 0), .source (.spawn 0), .giveUp] = some (.unknown, 1, 0) := by
  decide

end Exec
