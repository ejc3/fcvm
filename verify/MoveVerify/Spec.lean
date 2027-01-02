/-!
# A VM that moves between hosts, with any number of proxies

Each VM has an address of its own, and a document that says who may run it, which proxies read and
change only by compare-and-swap (`Doc`). The connection is between the guest and its peer. A proxy
only passes packets on and keeps nothing, so it is not in the state: a packet it loses, holds back
for an hour or passes twice is one of the network's, and its restart is no step at all.

* Any process may stop, for a while or for ever, before any of its steps. A message may be lost,
  come twice, or come late, requests and answers as well as packets.
* Each restore is an attempt with a number of its own (the nonce its host makes), for one VMM
  process, and never a second one.
* Two copies of one snapshot may write different bytes.

What is assumed, and what is left out, is in `README.md`.
-/

namespace Move

abbrev Byte := Nat

/-! ## The connection -/

/-- One end: what its program wrote, how much of that the other end has acknowledged, and what it
has taken in, in order. -/
structure End where
  out : List Byte := []
  una : Nat := 0
  got : List Byte := []
  deriving DecidableEq, Repr

structure Seg where
  seq : Nat
  data : List Byte
  ack : Nat
  deriving DecidableEq, Repr

namespace End

def CanSend (e : End) (p : Seg) : Prop :=
  e.una ≤ p.seq ∧ p.data <+: e.out.drop p.seq ∧ p.ack = e.got.length

def take (e : End) (p : Seg) : End :=
  { e with
    got := if p.seq ≤ e.got.length then e.got ++ p.data.drop (e.got.length - p.seq) else e.got
    una := max e.una p.ack }

def write (e : End) (bytes : List Byte) : End := { e with out := e.out ++ bytes }

end End

/-! ## The document -/

structure Doc where
  /-- Which VM this is: an address may be given to another once its first VM is forgotten. -/
  id : Nat := 0
  epoch : Nat := 1
  holder : Nat := 0
  ended : Bool := false
  deriving DecidableEq, Repr

namespace Doc

/-- `attempt`, restored from a snapshot of VM `id` made at `epoch - 1`, asks to be the VM. -/
def claim (d : Doc) (id epoch attempt : Nat) : Option Doc :=
  if d.ended ∨ d.id ≠ id then none
  else if d.epoch + 1 = epoch then some { d with epoch, holder := attempt }
  else if d.epoch = epoch ∧ d.holder = attempt then some d
  else none

/-- `attempt`'s host says that its VM has ended. -/
def finish (d : Doc) (id epoch attempt : Nat) : Option Doc :=
  if d.id = id ∧ d.epoch = epoch ∧ d.holder = attempt then some { d with ended := true } else none

end Doc

/-! ## The copies of the VM, and everybody's steps -/

/-- The rules a counterexample drops one at a time (`Breaks.lean`). All true is the design. -/
structure Rules where
  /-- All proxies use one document. Without it each has its own, as two machines do that replicate
  to each other and have lost sight of one another. -/
  shared : Bool := true
  /-- A change is made only to the document that was read (`If-Match`). -/
  compares : Bool := true
  /-- A guest runs only once its claim is answered. -/
  claimsFirst : Bool := true
  /-- A snapshot can be restored only once its VM can never run again: dead first, published
  second. -/
  killsFirst : Bool := true
  /-- An image is of a VM that has not run since: who lets it run on throws the image away. -/
  dropsImage : Bool := true
  /-- An epoch is one attempt's, not everybody's who asks for it. -/
  checksHolder : Bool := true
  /-- A claim asks for the epoch after its snapshot's, each time it is made, and never for the one
  after the document's. -/
  asksOwn : Bool := true
  /-- The holder's claim is granted again when it asks again. -/
  repeats : Bool := true
  /-- Only the holder ends the session. -/
  endsOwn : Bool := true
  /-- A refusal is the document's, not a proxy's memory of it. -/
  refusesFresh : Bool := true
  /-- The host of a VM that is marked as moving does not mark it as over. -/
  keepsMoved : Bool := true
  /-- A VM that is marked as over does not move any more. -/
  heedsOver : Bool := true
  /-- An attempt is one VMM process: a host that tries again makes a new number. -/
  once : Bool := true

def asDesigned : Rules := {}

/-- `loaded` up to where the guest would run; `paused` by a `snapshot create`, after which anybody
may let it run on; `stopped` for good. -/
inductive Phase | loaded | running | paused | stopped
  deriving DecidableEq, Repr

/-- One mark beside each VM, which is set once and never changed. `snapshot create --move` and the
VM's own host both try to set it, in one step that fails if the other was first: the VM is moving,
or it is over. -/
inductive Word | open | moves | over
  deriving DecidableEq, Repr

structure Copy where
  /-- The epoch this attempt asks for, or has. -/
  epoch : Nat
  mem : End := {}
  phase : Phase := .loaded
  /-- What `snapshot create` wrote while the VM was paused, and nobody can restore yet. -/
  image : Option End := none
  word : Word := .open
  /-- The snapshot that anybody may restore. -/
  snap : Option End := none
  deriving DecidableEq, Repr

structure State where
  /-- By proxy. With `shared` only number 0 is used. -/
  docs : Nat → Doc := fun _ => {}
  peer : End := {}
  /-- By attempt. -/
  copies : Nat → Option Copy
  /-- Every document a proxy has read and may still act on. -/
  reads : List (Nat × Doc) := []
  /-- Attempts with a grant on its way. -/
  answers : List Nat := []
  refused : List Nat := []
  /-- Every packet a guest sent, and every packet its peer sent. -/
  up : List Seg := []
  down : List Seg := []

def init : State :=
  { copies := fun n => if n = 0 then some { epoch := 1, phase := .running } else none }

def State.put (s : State) (n : Nat) (c : Copy) : State :=
  { s with copies := fun x => if x = n then some c else s.copies x }

def Rules.doc (r : Rules) (proxy : Nat) : Nat := if r.shared then 0 else proxy

def State.store (s : State) (i : Nat) (d : Doc) : State :=
  { s with docs := fun x => if x = i then d else s.docs x }

/-- What a proxy that read `d` makes of a claim. -/
def claims (r : Rules) (d : Doc) (epoch attempt : Nat) : Option Doc :=
  if !r.checksHolder && !d.ended && d.epoch == epoch then some d
  else if !r.repeats && d.epoch == epoch then none
  else d.claim 0 (if r.asksOwn then epoch else d.epoch + 1) attempt

def finishes (r : Rules) (d : Doc) (epoch attempt : Nat) : Option Doc :=
  if r.endsOwn then d.finish 0 epoch attempt else some { d with ended := true }

inductive Step (r : Rules) : State → State → Prop
  | guestWrites {s n c bytes} (h : s.copies n = some c) (run : c.phase = .running) :
      Step r s (s.put n { c with mem := c.mem.write bytes })
  | peerWrites {s bytes} : Step r s { s with peer := s.peer.write bytes }
  | guestSends {s n c p} (h : s.copies n = some c) (run : c.phase = .running)
      (can : c.mem.CanSend p) : Step r s { s with up := p :: s.up }
  | peerSends {s p} (can : s.peer.CanSend p) : Step r s { s with down := p :: s.down }
  | peerTakes {s p} (sent : p ∈ s.up) : Step r s { s with peer := s.peer.take p }
  | guestTakes {s n c p} (h : s.copies n = some c) (run : c.phase = .running)
      (sent : p ∈ s.down) : Step r s (s.put n { c with mem := c.mem.take p })
  /-- `snapshot create` pauses the VM and writes its image. -/
  | pauses {s n c} (h : s.copies n = some c) (run : c.phase = .running) :
      Step r s (s.put n { c with phase := .paused, image := some c.mem })
  /-- It failed, or was for a copy, or somebody else lets the VM run on. -/
  | resumes {s n c} (h : s.copies n = some c) (paused : c.phase = .paused) :
      Step r s (s.put n { c with
        phase := .running, image := if r.dropsImage then none else c.image })
  /-- `--move` marks the VM, before or after it has killed it. -/
  | intends {s n c} (h : s.copies n = some c) (imaged : c.image ≠ none)
      (free : r.heedsOver → c.word ≠ .over) : Step r s (s.put n { c with word := .moves })
  /-- The VMM is gone: killed by `--move`, or at any time by anything. -/
  | dies {s n c} (h : s.copies n = some c) (live : c.phase ≠ .stopped) :
      Step r s (s.put n { c with phase := .stopped })
  | publishes {s n c m} (h : s.copies n = some c) (image : c.image = some m)
      (moves : c.word = .moves) (dead : r.killsFirst → c.phase = .stopped) :
      Step r s (s.put n { c with snap := some m })
  /-- `snapshot run --proxy`, on any host, up to where the guest would run. -/
  | restore {s n k c m} (h : s.copies k = some c) (saved : c.snap = some m)
      (new : r.once → s.copies n = none) : Step r s (s.put n { epoch := c.epoch + 1, mem := m })
  | reads {s i} : Step r s { s with reads := (i, s.docs (r.doc i)) :: s.reads }
  /-- A request, of an attempt that has given up since as well, meets a proxy. -/
  | grants {s n c i d d'} (h : s.copies n = some c) (read : (i, d) ∈ s.reads)
      (same : r.compares → s.docs (r.doc i) = d) (ok : claims r d c.epoch n = some d') :
      Step r s { s.store (r.doc i) d' with answers := n :: s.answers }
  | refuses {s n c i d} (h : s.copies n = some c) (read : (i, d) ∈ s.reads)
      (same : r.refusesFresh → s.docs (r.doc i) = d) (no : claims r d c.epoch n = none) :
      Step r s { s with refused := n :: s.refused }
  /-- The document was changed and nobody is told. -/
  | loses {s n} : Step r s { s with answers := s.answers.erase n }
  | starts {s n c} (h : s.copies n = some c) (ready : c.phase = .loaded)
      (told : r.claimsFirst → n ∈ s.answers) : Step r s (s.put n { c with phase := .running })
  /-- The host of a VMM that is gone marks the VM, and then tells a proxy, now or much later. -/
  | says {s n c} (h : s.copies n = some c) (gone : c.phase = .stopped)
      (stays : r.keepsMoved → c.word ≠ .moves) : Step r s (s.put n { c with word := .over })
  | ends {s n c i d d'} (h : s.copies n = some c) (said : c.word = .over) (read : (i, d) ∈ s.reads)
      (same : r.compares → s.docs (r.doc i) = d) (ok : finishes r d c.epoch n = some d') :
      Step r s (s.store (r.doc i) d')

inductive Steps (r : Rules) : State → State → Prop
  | refl {s} : Steps r s s
  | tail {s t u} : Steps r s t → Step r t u → Steps r s u

def Reachable (r : Rules) (s : State) : Prop := Steps r init s

/-! ## What is proved -/

/-- The two ends tell one story: no byte is lost, doubled, changed or out of order, and every
byte still missing is held by the end that has to send it again. -/
structure Agree (guest peer : End) : Prop where
  up : peer.got <+: guest.out
  down : guest.got <+: peer.out
  guestHolds : guest.una ≤ peer.got.length
  peerHolds : peer.una ≤ guest.got.length

/-- What must hold in every state. Each rule of `Rules` is needed for one of them. -/
structure Good (s : State) : Prop where
  /-- A guest that runs fits its peer. -/
  fits : ∀ n c, s.copies n = some c → c.phase = .running → Agree c.mem s.peer
  /-- Only the document's holder runs, so there is one guest. -/
  one : ∀ n c, s.copies n = some c → c.phase = .running → n = (s.docs 0).holder
  /-- The session of a guest that runs, or waits saved for its next host, has not ended. -/
  open_ : ∀ c, s.copies (s.docs 0).holder = some c → c.phase ≠ .stopped ∨ c.snap ≠ none →
    (s.docs 0).ended = false
  /-- Who was refused once would be refused for ever: no host gives up what it could have had. -/
  refusal : ∀ n ∈ s.refused, ∀ c, s.copies n = some c → (s.docs 0).claim 0 c.epoch n = none

end Move
