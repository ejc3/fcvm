/-!
# Where a router sends a VM's packets

A router picks one of the proxies that announce an address. A proxy knows which tunnels it has, and
not whether their hosts still have the VMs: one whose host has frozen, or has been cut off, looks
alive until it has not answered for a while. So a proxy announces an address at the epoch of the
tunnel it has for it, the newer the better, and an address it has no tunnel for last of all: then
packets for a VM that is away end in silence, not in an error. A host sends through one of its
tunnels, and tells that proxy how many times it has changed: of the tunnels of one epoch the one
with the highest count is the best. So a connection's two directions take one way, past firewalls
that have to see both, and a proxy the host has turned away from is not picked for what it still
believes.

What is assumed of BGP: once announcements stop changing, every router has picked one of those
announced with the best preference. How long that takes, and how long a dead tunnel is believed in,
is for the tests.
-/

namespace Route

/-- A tunnel for the address: the epoch it was admitted at, the attempt whose host it is, and what
the host last said on it: 0, or its count of changes when it began to send there. -/
structure Tunnel where
  epoch : Nat
  attempt : Nat
  turn : Nat

/-- Turns from here on count alike. -/
def turns : Nat := 4096

/-- What a proxy announces for an address: larger is better. Epochs start at 1. -/
def offer : Option Tunnel → Nat
  | none => 0
  | some t => turns * t.epoch + min t.turn (turns - 1)

/-- A router's settled choice among the proxies that are up. -/
def Picks (up : List Nat) (offer : Nat → Nat) (p : Nat) : Prop :=
  p ∈ up ∧ ∀ q ∈ up, offer q ≤ offer p

/-- The tunnels there are when `holder` has the VM at `epoch`. A proxy admits the document's epoch
only to its holder, and the document has had no later one. -/
def Admitted (has : Nat → Option Tunnel) (epoch holder : Nat) : Prop :=
  ∀ p t, has p = some t → t.epoch ≤ epoch ∧ (t.epoch = epoch → t.attempt = holder)

/-- If any proxy that is up has a tunnel from the VM's host, so has the one picked, whatever old
tunnels are still believed in. -/
theorem reached {has : Nat → Option Tunnel} {epoch holder p : Nat} {up : List Nat}
    (admitted : Admitted has epoch holder) (first : 0 < epoch)
    (picked : Picks up (fun q => offer (has q)) p)
    (some_ : ∃ q ∈ up, ∃ t, has q = some t ∧ t.epoch = epoch) :
    ∃ t, has p = some t ∧ t.attempt = holder := by
  obtain ⟨q, hq, t, ht, he⟩ := some_
  have best := picked.2 q hq
  simp only [ht, offer] at best
  cases hp : has p with
  | none => simp only [hp, turns] at best; omega
  | some u =>
    have a := admitted p u hp
    refine ⟨u, rfl, a.2 ?_⟩
    simp only [hp] at best
    simp only [turns] at best
    omega

/-- What comes back takes the way that the VM's host sends by, which is the last it turned to. -/
theorem symmetric {has : Nat → Option Tunnel} {epoch holder p q : Nat} {up : List Nat}
    (admitted : Admitted has epoch holder) (first : 0 < epoch)
    (picked : Picks up (fun q => offer (has q)) p) (hq : q ∈ up) {t : Tunnel} (ht : has q = some t) (he : t.epoch = epoch)
    (counts : t.turn < turns) (last : ∀ x u, has x = some u → u.epoch = epoch → x ≠ q →
      u.turn < t.turn) : p = q := by
  have best := picked.2 q hq
  false_or_by_contra
  rename_i ne
  cases hp : has p with
  | none => simp only [ht, hp, offer, turns] at best counts; omega
  | some u =>
    have a := (admitted p u hp).1
    have l := last p u hp
    simp only [ht, hp, offer, turns] at best counts
    by_cases e : u.epoch = epoch
    · have := l e ne; omega
    · omega

/-- One that announces alike what it has a tunnel for and what it has not. -/
theorem breaks_alike : ∃ (has : Nat → Option Tunnel) (p : Nat), Admitted has 1 0 ∧
    (∃ q ∈ [0, 1], ∃ t, has q = some t ∧ t.epoch = 1) ∧ Picks [0, 1] (fun _ => 1) p ∧
    has p = none :=
  ⟨fun p => if p = 0 then some ⟨1, 0, 1⟩ else none, 1,
    fun p t h => by dsimp only at h; split at h <;> simp_all; subst h; simp,
    ⟨0, by decide, _, rfl, rfl⟩, by simp [Picks], rfl⟩

/-- One that announces that it has a tunnel, and not how new: the VM has left attempt 0 for
attempt 1, and the router stays with the proxy that still believes in the old tunnel. -/
theorem breaks_stale : ∃ (has : Nat → Option Tunnel) (p : Nat), Admitted has 2 1 ∧
    (∃ q ∈ [0, 1], ∃ t, has q = some t ∧ t.epoch = 2) ∧
    Picks [0, 1] (fun q => if (has q).isSome then 1 else 0) p ∧
    ∀ t, has p = some t → t.attempt ≠ 1 :=
  ⟨fun p => if p = 0 then some ⟨1, 0, 1⟩ else some ⟨2, 1, 1⟩, 0,
    fun p t h => by dsimp only at h; split at h <;> simp_all <;> subst h <;> simp,
    ⟨1, by decide, _, rfl, rfl⟩, by simp [Picks], fun t h => by simp at h; subst h; simp⟩

/-- One that announces that the host sends through it, and not since when: the host has turned from
proxy 0, which has not noticed, to proxy 1, and the router stays. -/
theorem breaks_switched : ∃ (has : Nat → Option Tunnel) (p : Nat), Admitted has 1 0 ∧
    (∀ q t, has q = some t → q ≠ 1 → t.turn < 2) ∧ (∃ t, has 1 = some t ∧ t.turn = 2) ∧
    Picks [0, 1] (fun q => match has q with
      | none => 0
      | some t => 2 * t.epoch + if t.turn = 0 then 0 else 1) p ∧ p ≠ 1 :=
  ⟨fun p => if p = 0 then some ⟨1, 0, 1⟩ else if p = 1 then some ⟨1, 0, 2⟩ else none, 0,
    fun p t h => by dsimp only at h; split at h <;> (try split at h) <;> simp_all <;> subst h <;> simp,
    fun q t h ne => by dsimp only at h; split at h <;> simp_all; subst h; simp,
    ⟨_, rfl, rfl⟩, by simp [Picks], by decide⟩

/-- One address for two VMs, each of which another proxy has the tunnel of: whatever the proxies
announce for it, one of the VMs gets none of its packets. -/
theorem breaks_shared : ∃ has : Nat → Nat → Bool, (∀ v, v < 2 → ∃ q ∈ [0, 1], has q v = true) ∧
    ∀ offer p, Picks [0, 1] offer p → ∃ v, v < 2 ∧ has p v = false := by
  refine ⟨fun p v => p == v, by decide, fun offer p h => ?_⟩
  have := h.1
  simp only [List.mem_cons, List.not_mem_nil, or_false] at this
  rcases this with rfl | rfl
  · exact ⟨1, by decide, rfl⟩
  · exact ⟨0, by decide, rfl⟩

end Route
