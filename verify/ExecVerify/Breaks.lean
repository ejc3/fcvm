import ExecVerify.Spec

/-!
# What fails, each run checked by the kernel
-/

namespace Exec

def counts (r : Rules) (es : List Event) : Option (Client × Nat × Nat) :=
  (run r {} es).map fun s => (s.client, s.srcStarts, s.cloneStarts)

/-! ## The code as written, and a snapshot with `GO` delivered -/

def delivered : List Event := [.deliver, .source (.read 0), .ack, .deliverGo]

/-- The agent has read `GO` and not yet spawned: the snapshot holds the agent about to spawn,
and the clone spawns too. -/
theorem snapshot_runs_twice :
    counts asWritten (delivered ++ [.source (.readGo 0), .snapshot, .source (.spawn 0),
      .clone 0 (.spawn 0)]) = some (.sent 0, 1, 1) := by
  decide

/-- `GO` is in the socket, unread: the source and the clone each read it before they handle the
transport reset. -/
theorem queued_go_runs_twice :
    counts asWritten (delivered ++ [.snapshot, .source (.readGo 0), .source (.spawn 0),
      .clone 0 (.readGo 0), .clone 0 (.spawn 0)]) = some (.sent 0, 1, 1) := by
  decide

theorem quiet_refuses_that_snapshot : counts { quiet := true } (delivered ++ [.snapshot]) = none := by
  decide

/-! ## Without the `ACK2`/`GO` round trip -/

/-- The request authorizes the run, and the client resends what it has no answer to. -/
theorem onePhase_runs_twice :
    counts { twoPhase := false }
      [.deliver, .source (.read 0), .source (.spawn 0), .lose,
       .deliver, .source (.read 1), .source (.spawn 1)] = some (.waiting 1, 2, 0) := by
  decide

/-- And not resending does not restore the report: a lost request and a lost reply leave the
client the same, having run nothing and once. -/
theorem onePhase_cannot_tell :
    counts { twoPhase := false } [.lose, .giveUp] = some (.unknown, 0, 0) ∧
    counts { twoPhase := false }
      [.deliver, .source (.read 0), .source (.spawn 0), .lose, .giveUp] = some (.unknown, 1, 0) := by
  decide

end Exec
