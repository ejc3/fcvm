/-!
# One `fcvm exec` request, the guest's copies of it, and the client

The client is `connect_and_start_exec` in `src/commands/exec.rs`; the guest is
`read_request_and_handshake` in `fc-agent/src/exec.rs`. A guest is what it holds of each
connection the client has made (attempt 0, 1, ...). The source is the VM the client names; a
snapshot copies it into a clone. The host talks only to the source.

Not in the state: `CONNECT`/`OK` (the model lets the request reach the guest at any time after the
client makes the attempt, so a request sent along with `CONNECT` is covered), the request's bytes,
and time. `Epoch.lean` has what `CONNECT` matters to, the client's reading of `vsock_epoch`.
-/

namespace Exec

/-- What a guest holds of one connection. -/
inductive Conn where
  /-- nothing has reached it -/
  | none
  /-- the request is in the socket, unread -/
  | reqQ
  /-- the request is read and `ACK2` written; the agent is reading for `GO` -/
  | acked
  /-- `GO` is in the socket, unread -/
  | goQ
  /-- `GO` is read; the command has not been spawned (podman takes about 90 ms here) -/
  | go
  /-- the agent has tried to start the command. Status 127 is an answer like any other -/
  | started
  /-- the connection was reset or closed before the guest read `GO`, or the agent refused or died
  after it -/
  | closed
  deriving DecidableEq, Repr

/-- The client. -/
inductive Client where
  /-- attempt `n` is made and `ACK2` has not arrived: `GO` was never sent -/
  | waiting (n : Nat)
  /-- `GO` is sent on attempt `n`; nothing is ever resent after this -/
  | sent (n : Nat)
  /-- reported: the command did not run, and resending is safe -/
  | notStarted
  /-- reported: the command may have run -/
  | unknown
  /-- the command's result arrived -/
  | done
  deriving DecidableEq, Repr

abbrev Guest := Nat → Conn

def Guest.set (g : Guest) (n : Nat) (c : Conn) : Guest := fun m => if m = n then c else g m

structure State where
  src : Guest := fun _ => .none
  clones : List Guest := []
  client : Client := .waiting 0
  /-- the attempt `GO` was written on, if it ever was -/
  goOn : Option Nat := .none
  /-- commands spawned by the source, and by all clones together -/
  srcStarts : Nat := 0
  cloneStarts : Nat := 0
  /-- a snapshot reset the transport under the client's current connection: no answer that the guest
  writes later arrives on it, and it does not end either. What had reached the host before can be
  read after: that leads to the same states as reading it first, so `ack` and `finish` come first
  here -/
  dead : Bool := false
  /-- the client can see that (`vsock_epoch` has changed) -/
  marked : Bool := false

structure Rules where
  /-- The guest may spawn only after a `GO` that the client sends after `ACK2`. Off: the request
  is itself the authorization (no `ACK2`/`GO` round trip). -/
  twoPhase : Bool := true
  /-- A snapshot is taken only while the source holds no `GO` it has not acted on (with `once`, only
  the attempt in `goOn` can have one). The code has
  nothing that does this. -/
  quiet : Bool := false
  /-- A client that has sent `GO` never sends its request again. -/
  once : Bool := true
  /-- A snapshot changes `vsock_epoch` before the source goes on. In the code a write that fails
  is only logged. -/
  marks : Bool := true

def asWritten : Rules := {}

/-- A step one guest takes by itself. A reset need not stop an agent that has already read `GO`,
and until the guest has handled the reset, queued bytes can still be read. -/
inductive Own where
  | read (n : Nat)
  | readGo (n : Nat)
  | spawn (n : Nat)
  | reset (n : Nat)
  deriving DecidableEq, Repr

/-- The new guest, and whether a command was spawned. -/
def own (r : Rules) (g : Guest) : Own → Option (Guest × Bool)
  | .read n => if g n = .reqQ then some (g.set n (if r.twoPhase then .acked else .go), false) else none
  | .readGo n => if g n = .goQ then some (g.set n .go, false) else none
  | .spawn n => if g n = .go then some (g.set n .started, true) else none
  | .reset n => if g n = .started then none else some (g.set n .closed, false)

inductive Event where
  | source (e : Own)
  | clone (i : Nat) (e : Own)
  /-- the request of attempt `n` reaches the source, whatever the client has gone on to since -/
  | deliver (n : Nat)
  /-- `ACK2` reaches the client, which writes `GO` -/
  | ack
  /-- `GO` reaches the source, whatever the client has gone on to since -/
  | deliverGo
  /-- the result reaches the client -/
  | finish
  /-- the client loses the attempt and reconnects, or, having sent `GO`, reports. Before `GO` it
  waits for 3 s at most. After `GO` only the connection's end or a changed `vsock_epoch` ends the wait. -/
  | lose
  /-- the client runs out of attempts -/
  | giveUp
  | snapshot

def step (r : Rules) (s : State) : Event → Option State
  | .source e => (own r s.src e).map fun (g, ran) =>
      { s with src := g, srcStarts := s.srcStarts + ran.toNat }
  | .clone i e => s.clones[i]?.bind fun c => (own r c e).map fun (g, ran) =>
      { s with clones := s.clones.set i g, cloneStarts := s.cloneStarts + ran.toNat }
  | .deliver n => if s.src n = .none then some { s with src := s.src.set n .reqQ } else none
  | .ack => match s.client with
      | .waiting n => if s.src n = .acked ∧ s.dead = false then some { s with client := .sent n, goOn := some n } else none
      | _ => none
  | .deliverGo => match s.goOn with
      | some n => if s.src n = .acked then some { s with src := s.src.set n .goQ } else none
      | _ => none
  | .finish => match s.client with
      -- without two phases the client is still waiting when the result comes
      | .sent n | .waiting n => if s.src n = .started ∧ s.dead = false then some { s with client := .done } else none
      | _ => none
  | .lose => match s.client with
      | .waiting n => some { s with client := .waiting (n + 1), dead := false, marked := false }
      | .sent n =>
          if s.dead = true ∧ s.marked = false then none
          else if r.once then some { s with client := .unknown }
          else some { s with client := .waiting (n + 1), dead := false, marked := false }
      | _ => none
  | .giveUp => match s.client with
      -- without two phases a client that never heard back cannot say it did not run
      | .waiting _ => some { s with client := if r.twoPhase then .notStarted else .unknown }
      | _ => none
  | .snapshot =>
      if r.quiet = true → ∀ n ∈ s.goOn, s.src n ≠ .goQ ∧ s.src n ≠ .go then
        some { s with clones := s.src :: s.clones, dead := true, marked := r.marks }
      else none

def run (r : Rules) (s : State) : List Event → Option State
  | [] => some s
  | e :: es => (step r s e).bind fun t => run r t es

inductive Reachable (r : Rules) : State → Prop where
  | init : Reachable r {}
  | step {s t : State} {e : Event} : Reachable r s → step r s e = some t → Reachable r t

end Exec
