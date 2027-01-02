# `fcvm exec`'s handshake (`verify/ExecVerify`)

A Lean 4 model of one exec request: the client (`connect_and_start_exec`, `src/commands/exec.rs`),
the guest (`read_request_and_handshake`, `fc-agent/src/exec.rs`), lost connections, resends and
snapshots that copy the guest into any number of clones. Lean core only. The proofs are by
induction over every event order, not a finite search, so they hold for any number of attempts and
clones.

## The guarantee

- Nothing is spawned anywhere, the source or a clone, unless the client wrote `GO`. It writes `GO`
  only after `ACK2`, once, and never resends after it. So a failure reported before `GO` means the
  command did not run and can be run again.
- After `GO` a failure means the command may have run.
- The VM the client named spawns it at most once.
- Not given: at most once across the source and its clones. A snapshot taken after `GO` reached
  the guest and before the command was spawned gives each of them the agent about to spawn it.
- A command already running when a snapshot is taken runs on in the clones too. A direct container
  exec is left running when its connection resets; for the others the agent kills the process
  group, after however long the clone takes to see the reset.

## What is proved

| Theorem | Says |
|---|---|
| `nothing_without_go` | until the client writes `GO`, no spawn in the source or any clone |
| `source_once` | the source spawns at most once |
| `at_most_once` | with no snapshot while the source holds an unacted `GO` (`quiet`), at most one spawn in all |
| `done_ran` | a result means that the source tried to start the command (status 127 is a result) |
| `cut_is_marked` | when every snapshot changes `vsock_epoch`, a client whose connection one has cut can see it |
| `snapshot_runs_twice`, `queued_go_runs_twice` | without `quiet`, which is the code, two spawns |
| `resend_runs_twice` | a client that sends its request again after `GO`: the source runs it twice |
| `unmarked_cuts`, `unmarked_waits_forever` | a snapshot that does not change the epoch: a client that has sent `GO` waits until a later one does |
| `runs_after_the_report` | `GO` can arrive, and run, after the client has reported that the command may have run |
| `onePhase_runs_twice`, `onePhase_cannot_tell` | if the request itself authorizes the run: resending runs it twice, and not resending leaves a lost request and a lost reply the same to the client |
| `Epoch.read_late_hides_the_snapshot`, `Epoch.read_first_sees_every_death` | with the request sent along with `CONNECT`, the epoch must be read before the write |

The code can break the epoch's rule. `record_vsock_reset_for_snapshot` only logs a state file that it cannot write, on a
full disk for one, and resumes the VM. An exec that waits for output then waits until a later snapshot, its caller's
limit or the VM's end. The reader's side is closed: a state file that is there and cannot be read ends the exec before its
request goes out, and no later write of the state takes the epoch back.

`GO` queued in the socket (`queued_go_runs_twice`) rests on the guest kernel: the transport reset
is handled by a work item after the guest resumes, and until it is, a read returns what was queued.
`GO` already read (`snapshot_runs_twice`) rests on nothing of the kind. Neither has been made to
happen on a VM.

## Fewer round trips

`ACK2` and `GO` cannot go while the client both resends on a lost connection and reports what did
not run (`onePhase_*`). A guest that remembered request numbers could answer a resend, but only if
the resend reaches the same memory, which a guest restored from an earlier snapshot is not, and a
clone cannot tell that it is one until the host has told it.

The `CONNECT` answer is not needed by the guarantee. The pinned Firecracker and Cloud Hypervisor
leave bytes written after the `CONNECT` line in the host socket until the guest has answered (Cloud
Hypervisor does not poll it before then; Firecracker does not while the peer's credit is zero, as it
is until then), then deliver them. Sending the request with `CONNECT` therefore needs no VMM change.
Requests of 44 bytes and 600 kB sent that way to one running VM on the pinned Firecracker were
answered with `ACK2` like the ones sent after `OK`. It removes one round trip; what that is worth in
time was not measured on a quiet box.

It would need, in `src/commands/exec.rs`:

1. `connect_and_start_exec` reads the epoch before the write, and reads it again after `ACK2`: if
   it moved, drop the attempt and resend, which is safe before `GO`.
2. `connect_to_exec_server_with_retry` writes `CONNECT 4998\n` and the request together.
3. It reads the `OK` line a byte at a time, as `read_ack_line` does. Today one `read` of up to 32
   bytes takes the answer, and would take `ACK2` with it.

## Not modelled, and assumed

- **Left out:** the `CONNECT` exchange, output and input after `GO`, detached and terminal sessions, `resume`'s own exec,
  more than one request, and time.
- **A clone is made when the snapshot is.** One restored later, or from a snapshot of a clone, has the same memory.
- **A connection that no snapshot cut ends** when the guest's side does.
- **A `GO` written to a connection that the guest has dropped is answered with a reset.** So a snapshot between the
  `CONNECT` answer and the epoch's reading, which today's order cannot see, ends in an error and not in a wait.
- **crun exits with 255 and a log only when nothing of the command ran.** The direct container exec then starts the
  command again with podman, as part of the one `spawn`.
- **An epoch that changes with no reset** is not in the model. It happens when a create is killed after it has resumed the VM
  and before it has told its guard so. An exec that began in between reports that its command may have run, which is true,
  though its connection still works.
- **Cloud Hypervisor's snapshot** was not read for whether it resets the transport. A guest in the model may handle a
  reset or not.
