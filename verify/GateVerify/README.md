# GateVerify: the snapshot and restore network boundary, in Lean

A Lean 4 model of the boundary fc-agent keeps around a memory snapshot: the gate's rules, the
receive barrier, the manifest of socket cookies, the restore's retirement of the snapshot's
sockets, and publication. It has one rule book for each state of the code (`Today.lean`, every
rule citing file and line at a named commit) and one for the repaired system (`Design.lean`). It
is the second model in this directory and follows the first (`../README.md`): plain data, one
function a step, properties as decidable tests, an exhaustive search against the code as it is,
proofs for the design.

It was written because this boundary drew a new defect in almost every review round of #2113
and #2124, to find the ones no review had drawn yet.

- [`BREAKS.md`](BREAKS.md): every break the search found, by rule book, with its run, what it is
  in the real system, where it can happen, and a severity.
- [`REPAIRS.md`](REPAIRS.md): what each break needs changed, where, and the wording proposed.

Its author ran nothing in a VM. The rules are read from the source at the commits named and
from Linux v6.18.60, and three of them have since been observed in VMs by the author of #2154
(what systemd kills when fc-agent dies, how soon the restart follows, and that the restarted
agent powers the VM off, #2158); the documents say "observed" for those and "by source" for
the rest. Two independent reviews of its first version (207b5bc59) found it wrong about
what a restarted fc-agent does and blind to an fc-agent that dies in a source, and a review of
the corrections found one more recorded run that could not happen and no Cloud Hypervisor
configuration in the search. This version has all three reviews' corrections, and `BREAKS.md`
says which recorded breaks changed.

## Build

```sh
make verify              # all of CI's Lean job, for every model in verify/: lake build, the sweeps, the gate tests, the drift check, this search against search.expected
make verify-gate-search  # lake exe gate-breaks: the exhaustive search, every rule book
make verify-gate-drift   # lake exe gate-seq check: the model's order against the Rust source
```

`make verify-gate-search GATE_ARGS=traces` prints each shortest run, step by step, as a Lean
term, and as the same run under the design. A run's name or a rule book's name in `GATE_ARGS`
limits the search to it; `limit=N` caps a search at N states.

Measured on a shared arm64 dev box (96 cores, load average 5 to 27, one run each), toolchain
already installed. Peak memory is the largest single process:

| Command | Wall time | Peak memory |
|---|---|---|
| `lake build` from cold, the wake-up model and this one (before the resume model was added) | 1 min 32 s | 1.5 GB |
| `lake build GateVerify gate-breaks gate-seq` from cold, this model alone | 58 s | 1.5 GB |
| `lake exe gate-breaks` (20 runs, 8 rule books, 2,318,222 states in all) | 7.2 s with 7 books; 8.7 s with 8 on a box shared with another job | 96 MB; 118 MB |
| `lake exe gate-breaks design all-routed all-proxy` (2,493,312 states) | 15 s | 0.5 GB |
| `lake exe gate-breaks limit=10000000 all-routed all-proxy` for today's five rule books | 7 min 40 s | 2.5 GB |
| `lake exe gate-breaks limit=10000000 owed all-routed all-proxy` (7,051,483 states, both complete) | 42 s on a box shared with another job | 1.2 GB |

CI runs the whole `lake build` and the third command (as `summary`, compared with `search.expected`) in the one job,
under its 15 minute cap (`../../.github/workflows/verify.yml`).

## The rule books

A rule book is one fixed commit, named for what the boundary does there. None is named for a
branch, because `main` moves from one to the next as the fixes land.

| Rule book | Commit | What it is | `main` |
|---|---|---|---|
| `ctstate` | 4adc1dee6 | the gate's TCP rule is `--ctstate NEW`; the manifest leaves out by address; no list | until #2113 landed |
| `flags` | a1e5fc687 | #2113: the TCP rule reads the packet's flags | from #2113 (a0ef91072) until #2124 landed |
| `cookieA` | a80e1ad34 | #2124 at its first commit: SYN cookies refused, the restore's own list | never |
| `cookieB` | 27add63dd | #2124 at its head: the mirror rule, a second dump, the write-back after the gate | from #2124 (57aa83bb6) until #2151 and #2154 landed |
| `cookieB-one-dump` | none | `cookieB` without its second dump (`Today.cookieBOneLook`): what the second dump is for | never |
| `cookieB-restart-kept` | none | `cookieB` with #2158 fixed and nothing else: a restarted fc-agent gets a container running again | never |
| `owed` | da5f2bb22 and #2256 | #2151, #2154 and #2256's guard on `cookieB`: `snapshot create` refuses an unpublished clone, the host asks for the reopen until the gate opens or reports the source, the resume puts `rcu_expedited` back, the watchdog leaves a boundary in progress alone, a restarted agent serves the resume before its boot plan and holds its container's start | since #2154 landed (9b32c630c) |
| `design` | none | `cookieB` with the repairs of `REPAIRS.md`; `owed` has five of them | not yet |

The drift check in CI names the rule book of the tree it runs in (below, "The model against the
code").

## The files

| File | What it holds |
|---|---|
| `Spec.lean` | `State` (one guest: its sockets, tracked connections, rules, settings, files under /run, processes), the kernel's handling of a segment and of a datagram, the guest's own processes, `snapshot create` and the restore one step at a time with each step able to fail or its process to be killed, `step`, `replay`, `Reachable`. `Rules` is a rule book's type; `Cfg` is what exists around the guest and which moves a search allows |
| `Today.lean` | `Today.ctstate`, `Today.flags`, `Today.cookieA`, `Today.cookieB`, `Today.owed`: five commits, each field cited. Two variants that are no state of the code: `Today.cookieBOneLook`, `cookieB` without its second dump, and `Today.cookieBKept`, `cookieB` with #2158 fixed and nothing else |
| `Design.lean` | `Design.rules`: `cookieB` with eight repairs, five of which `main` has with #2256 (`owed`) |
| `search.expected` | What `lake exe gate-breaks summary` prints: every default configuration and rule book, its state count, the properties it breaks and at how many steps. CI compares the search with it |
| `Properties.lean` | The properties, as tests on a state |
| `Configs.lean` | The configurations the search runs, by name |
| `Breaks.lean` | Each recorded run, replayed and checked by the kernel (`by decide`), and what the design does with the same run. Generated from `lake exe gate-breaks traces` |
| `Lemmas.lean` | The invariants `Scal` (settings, rules and phases) and `Flags` (the records steps leave), and that every step of the design keeps them |
| `Socks.lean` | The invariant `Sk` over the sockets, the dump and the lists of cookies; `Evo`, what a step of the environment can do to the socket list |
| `Gens.lean` | The invariant `Gn` over the generations (which sockets the manifest and the list can name, and that a connection inside the guest keeps both ends); `Evo2` |
| `Ends.lean` | `measure`, the number every step of the system makes smaller, and the P6 theorems built on it |
| `Limits.lean` | Connections inside the guest: the reset that takes the other end, the manifest's second look, and one end left alone by the kernel, which the model does not make |
| `Proofs.lean` | The `design_*` theorems |
| `Axioms.lean` | Fails the build if anything a module of the library declares rests on more than `propext`, `Quot.sound`, `Classical.choice`; pins the axioms of the cited theorems |
| `../check-imports.sh` | Fails if a file of any model is not imported by its `Axioms.lean`, if the sweep is not that file's last command, or if an executable's module declares a theorem or an axiom. Outside lake, because lake does not elaborate `Axioms.lean` again when a file it does not import is added |
| `../GateSearch.lean` | `lake exe gate-breaks`: breadth-first search, shortest runs |
| `../GateSeq.lean` | `lake exe gate-seq`: the rule books' restore order against the order fc-agent's tests pin |

## The requirements, in words

From `.claude/CLAUDE.md` ("SUSPENDING A VM DOES NOT DISTURB IT", "On restore, the gate's egress
half opens as soon as the stale sockets are gone") and the issues.

1. **Source undisturbed.** `snapshot create` reads its source. While it runs, no established
   connection of the source is reset. When it is over, with or without an error, the source has
   no half of the gate, no manifest, no setting changed, and its container thawed. One
   exception, and only in the design: a source whose gate could not be reopened after a bounded
   number of tries is left running as the boundary left it, and the host says so (the create
   fails naming the VM, and the VM's state is failed and still gated). It is not ended to make
   the sentence above true of it: ending a source is the largest disturbance there is.
2. **Fixed generation.** A restore destroys the snapshot's sockets, by their kernel cookie and
   never by their four-tuple, and what a packet from outside made behind the closed gate. It
   never destroys a socket a process of the clone opened, nor a loopback connection inside the
   guest that has both its ends. (Destroying one end of a connection inside the guest resets
   the other: `SOCK_DESTROY` sends a reset and the gate lets it through on `lo`. So in a guest
   that still has the address the reset goes to, "one end destroyed and the other left" is not
   a state the kernel leaves, and the requirement is about whole connections. A routed clone
   has given up the snapshot's IPv6 address by then, and there it is: `Limits.lean`, "A routed
   clone".)
3. **Nothing stale or smuggled at publication.** When a clone's ingress opens, the clone holds
   no TCP socket of a connection that leaves the guest, directly or through the egress proxy,
   that was in the image or was made behind the closed gate, by any route: a manifest that
   missed it, a SYN cookie's ACK, a peer address a NAT rule rewrote, the other address family.
   And from the retirement to publication no packet from outside makes one.
4. **Egress before retirement, and the hook between.** Egress opens before the first socket is
   retired. The hook runs with egress open and ingress closed. While a clone's egress half is
   closed, nothing of the workload runs into it: the container does not run and nothing has
   been retired.
5. **No lasting change to the clone.** Whatever the restore changes (`tcp_syncookies`, a rule)
   is as it was at boot once the clone is published, on every way out, and no snapshot captures
   a changed value.
6. **Never left closed.** No single failure leaves a gate closed with nobody told: while a gate
   is closed, something of the system can still act, to open it, to end a clone that did not
   publish, or to report a source that could not be reopened, and it does so within a bounded
   number of steps.

And for UDP, which the gate handles with one conntrack rule (#2112): no datagram on a flow a
client began reaches a clone before it has published (U1).

## The properties

Each is a `Bool` test for "broken here" in `Properties.lean`; the property is that no reachable
state passes the test.

| | Test | What it reads |
|---|---|---|
| P1 | `sourceDisturbed` | the record `rst` (the gate reset an established connection of a guest being snapshotted); or no boundary in progress, the host has not reported the guest as failed and still gated, and it has a half of the gate, the manifest, `rcu_expedited`, or a living container left frozen |
| P2 | `generationBroken` | the record `bad`: a retirement destroyed, by cookie or by the reset a destroyed socket sends its other end, a socket a process of the clone opened or one a packet made with the gate open; or it destroyed an end of a loopback connection that had both ends; or an end of any connection inside the guest that had both ends and that the manifest does not name |
| P3 | `staleAtPublication` | a guest that was restored, ingress open in some family, and a socket of a connection that leaves the guest (`inb`, `outb`, and the proxy's two) that is `stale` (in the image) or `smuggled` (made by a packet from outside behind a clone's closed ingress half) |
| P3 | `smuggledLate` | the record `late`: such a socket was made after the clone's retirement |
| P4 | `retiredBehindEgress` | the record `eg`: a retirement ran with the egress half in |
| P4 | `hookMisplaced` | the record `hk`: the hook ran with egress closed or ingress open |
| P4 | `workloadBehindEgress` | a restore in progress, egress closed in some family, and the container running or sockets already retired |
| P5 | `lastingChange` | a published clone no snapshot holds, with `tcp_syncookies` not as at boot, or the UDP rule |
| P5 | `capturedChange` | the record `cap`: the VMM paused the guest with `tcp_syncookies` or `rcu_expedited` changed |
| P6 | `stuck` | a half of the gate in, or the guest paused, the host has not reported the guest as failed, and no step that moves a boundary on is enabled (`moves`: the snapshot's next step once begun, the guard's, the restore's, the agent's restart, its container's start, a failed clone's power-off, the host's timeout). The user's next `snapshot create` is not such a step |
| U1 | `clientDatagram` | the record `udpIn` |

`replyDatagram` is not a property. It records a datagram on a flow the guest began reaching an
unpublished clone, which the UDP rule passes by design.

P1 and P5 read a guest whose boundary is over. A reopen or a write-back that is tried again and
never lands would never be read by them. In the design each is tried `retryMax` times; then a
source is reported failed and a clone's restore fails (`REPAIRS.md`, 3 and 7). Each failed try
is a step of the model and `design_bounded` bounds the steps: so "the boundary is over" is
reached, and P1 and P5 are about every run and not only the ones that end by themselves.

## Results

| | `ctstate` 4adc1dee6 | `flags` a1e5fc687 (#2113) | `cookieA` a80e1ad34 | `cookieB` 27add63dd (#2124) | `owed` da5f2bb22 (`main`) | Design |
|---|---|---|---|---|---|---|
| P1 `sourceDisturbed` | broken | broken | broken | broken | searched: holds | **proved**, with one exemption: a source reported failed |
| P2 `generationBroken` | broken | broken | broken | broken | broken (the egress proxy, repair 5) | **proved** for the connections `step` makes (`Limits.lean`) |
| P3 `staleAtPublication` | broken | broken | broken | broken (by an early snapshot, in every run found) | searched: holds | **proved** |
| P3 `smuggledLate` | broken | broken | broken | searched: holds, one configuration capped | searched: holds | **proved** |
| P4 `retiredBehindEgress` | searched: holds | searched: holds | searched: holds | searched: holds | searched: holds | **proved** |
| P4 `hookMisplaced` | searched: holds | searched: holds | searched: holds | searched: holds | searched: holds | **proved** |
| P4 `workloadBehindEgress` | broken | broken | broken | broken | searched: holds | **proved** |
| P5 `lastingChange` | searched: holds | searched: holds | broken | broken | broken (the write-back, repair 7) | **proved** |
| P5 `capturedChange` | broken | broken | broken | broken | broken (after the write-back fails) | **proved** |
| P6 `stuck` | broken | broken | broken | broken | searched: holds (#2256's guard) | **proved**, and that every boundary ends (`Ends.lean`) |
| U1 `clientDatagram` | assumed: the host's gate | the same | the same | the same | the same | assumed; the guest's part **proved** (`design_udpRuleHolds`) |

"broken" is a run in `Breaks.lean` (`BREAKS.md` has which). "searched: holds" is the 20 default
configurations searched to the end, which CI does on every run and compares with
`search.expected`, and the two `all-` configurations as far as `BREAKS.md`, "Everything at
once", says. 17 of the 20 have the boot plan over MMDS (Firecracker) and 3 over vsock (Cloud
Hypervisor). For the code today the vsock ones add no break: a restarted agent powers the VM
off (#2158). They add `containerMidBoundary` and `agentDiesVsock` for `cookieB-restart-kept`.
`owed`, `main` with #2151, #2154 and #2256, breaks only what the three repairs it lacks are
for: P2 through the egress proxy (5) and P5 through the write-back (7); nothing through a
killed agent or one-shot, a failed reopen, a dying host, an early snapshot or the
watchdog (`BREAKS.md`, "Fixes landed, and what is left"). Most of what
breaks `ctstate` and #2113 beyond the known issues breaks the head of #2124 too, because it is in
code #2124 does not touch: the one-shots, the watchdog, what a dead fc-agent leaves.

## What is proved, what is searched, what is assumed

**The universe.** "Every configuration" and "every reachable state" mean the states `Spec.lean`
can build. Unbounded: the number of socket cookies handed out, of restores, of snapshots one
after another, of packets, kills and failures. Bounded by the model's shape, in the proofs as
in the search:

- fourteen kinds of socket, of which thirteen occur (the IPv6 client never reaches the
  `/loopback` port, whose rules are IPv4), at most one socket of a kind at a time: two clients
  (one IPv4, one IPv6), two ports (one plain, one `/loopback`), one request or established
  socket a client and port, one outbound connection a process for two processes (direct or
  through the proxy, IPv4 only), one loopback connection inside the guest and one from the
  guest's own address (an IPv4 client end and an IPv6 server end each);
- no address changes: a routed clone's move to its own IPv6 address is not in it;
- three tracked TCP tuples and two UDP flows;
- one `snapshot create` of a guest at a time, and one guest followed (at a pause the run stays
  with the source or moves to one clone).

The search bounds two more things (`Cfg.maxId`, an exclusive bound on cookies, so 1 to 4
sockets ever in a run and 2 in the `all-` runs; `Cfg.maxGens`, one or two restores). The proofs
do not.

**Proved** (Lean's kernel, no `sorry`, axioms `propext`, `Quot.sound` and, for the two socket
invariants, `Classical.choice`), for every value of `Cfg` and every state reachable from
`init C` under `Design.rules`, by runs of any length:

- `design_sourceUndisturbed` (P1), `design_fixedGeneration` and `design_retiresOnly` (P2),
  `design_noStaleAtPublication` and `design_noSmuggledLate` (P3),
  `design_egressBeforeRetirement`, `design_hookPlaced`, `design_workloadEgress` (P4),
  `design_noLastingChange`, `design_noCapturedChange` (P5), `design_neverStuck`,
  `design_bounded`, `design_ends`, `design_restore_ends`, `design_settles` (P6), and
  `design_udpRuleHolds` (the guest's part of U1). `design_sourceUndisturbed` exempts exactly a
  source the host has reported as failed and still gated.
- The proofs are four inductive invariants over the same `step` the search runs: `Scal`
  (`reachable_scal`: for each place a snapshot or a restore can be, what the gate,
  `tcp_syncookies`, `rcu_expedited`, the freeze, the manifest and the agent are there), `Flags`
  (`reachable_flags`: no step has left a record of a break), `Sk` (`reachable_sk`: after the
  IPv4 dump every IPv4 socket that must go has been seen; after the IPv6 dump every socket that
  must go has its cookie in the manifest or the list; after the retirement none is left; and no
  packet makes another in between) and `Gn` (`reachable_gn`: a socket the manifest names is the
  image's and is no end of a loopback connection that has both ends; a socket still on the
  restore's list after its second look was made by a packet behind the closed gate or was in
  the image, and has no mirror image; a connection inside the guest that a process of the clone
  opened has both its ends).
- Every run in `Breaks.lean` and in `Limits.lean`: replayed step by step and the test
  evaluated, by `decide`.
- Each of repairs 2 to 8 is carried by a proof, and so are three of the four rules the
  design inherits from #2113 and #2124: with the field put back the proofs do not build
  (`REPAIRS.md`, the last table). The fourth, the manifest leaving a socket out by its mirror
  image and not by its address (`manAddr`), is redundant in the design: its restore's own list
  retires whatever the manifest leaves out, so no proof and no search tells the two rules
  apart. It matters where there is no list, on `ctstate` and #2113 (`loopbackClient`).
  Repair 9 (`restartKeeps`, #2158) is carried by no property: none of P1 to P6 is about a VM
  staying up. With it put back the invariants and the `design_*` properties still prove, and
  the two theorems that say a guest is kept (`sourceRecovers`, `kill_restart_repeats`) do not.

**P2 is proved for the connections `step` can make.** `design_fixedGeneration` says no
retirement destroys, by cookie or by a reset, what the test above names. `design_retiresOnly`
says it without the record: at the retirement every socket named was in the image or was made
by a packet behind the closed gate, one with a mirror image is named by the manifest and is no
loopback end, and no socket a process of the clone opened is reset. With `Sk` the retirement
destroys exactly the generation it should. `Limits.lean` has the three cases around it:

- a connection with one end on the guest's own address is named by one end and goes whole,
  because the reset takes the other (`mixedPairGoes`). A model without the reset shows the clone
  publishing with one end alone; the first version of this model did, and the proofs review
  found that run. In a guest that keeps its addresses it is an artefact of leaving the reset
  out. In a routed clone, which has moved off the snapshot's IPv6 address before the
  retirement, the reset has nowhere to go and the other end does stay: a stated limit, by
  source, not in the model (`Limits.lean`, "A routed clone");
- the manifest's second look is what keeps a loopback connection made between the source's two
  dumps (`manifestOneLook`), and `Gn.gML` is its obligation in the proof;
- one end left alone by the kernel with nothing destroyed (the other end closed and its
  TIME-WAIT expired; a SYN unanswered at a full accept queue) is not a step of the model. Such
  an end, made in a clone before its restore's list, is destroyed by the retirement
  (`loneEndRetired`). An accepted cost of the mirror rule; P2 is not proved for it.

**U1 is assumed, not proved.** A clone's UDP rule goes in at the restore's third step. Before
that nothing in the guest stops a client's datagram, in any rule book, the design included
(`clientDatagram` and `design_too_clientDatagram` in `Breaks.lean`). What stops it is outside
the guest: the host's filter on the clone's TAP for published UDP ports until the restore is
acknowledged (src/network/udp_gate.rs, used by src/network/pasta.rs and bridged.rs), and for a
routed clone that the network reaches it only at the address it takes after the UDP rule
(`move_to_clone_address`, fc-agent/src/restore.rs). The model takes that as `Cfg.udpReach =
false` and holds neither. With that switch the step that records a client's datagram is
disabled, so "no client datagram under `udpReach = false`" is true of every rule book and says
nothing of any of them; the first version listed it as a theorem of the design, and it is
withdrawn. What is proved is `design_udpRuleHolds`: a client's datagram reaches an unpublished
clone of the design only before the rule is in, or in a clone whose restore has failed and
that is on its way to the power-off.

**Searched exhaustively, not proved**: that the rule books of today have no break other than
those listed. The search program is compiled Lean and is not itself verified; the proofs
review rebuilt it and reproduced the first version's counts exactly.

### P6: every boundary ends

`design_neverStuck` is progress: while a gate is closed and the host has not reported the guest
failed, a step that moves the boundary on is enabled. It is not freedom from livelock.
`Ends.lean` adds that, for the system's own steps.

`measure` reads a number off a state, at most 23 in a reachable one: the steps a `snapshot
create` has left (at most 20, its reopen's tries among them), the steps a restore has left (at
most 20: its 16 steps, its write-back's tries, a failure's power-off), 2 for a dead agent in a
guest that is served a boot plan (its restart, and its container's start), and 1 while the host
waits for a clone's acknowledgement.

- `own_decreases`: every step of the system makes the measure smaller, in every reachable
  state. The system's steps are the steps of a `snapshot create` that has begun, the guard's,
  the restore's, a failed try of either, systemd's restart of the agent, the restarted agent's
  start of the container, a failed clone's power-off, and the host's timeout.
- `step_account`, `calm_keeps`: a step of the environment that begins nothing leaves the
  measure where it was or lower (packets, datagrams, processes connecting and closing, the
  watchdog, a dying host, a killed one-shot, a killed agent in a guest that is served no boot
  plan). Three moves raise it: the user's next `snapshot create` (by 20), a clone restored from
  the image (to at most 22), and fc-agent killed in a guest that is served a boot plan (by 2).
- `design_bounded`: so in any run from a reachable state, the steps of the system number at
  most the measure at its start, plus 2 for each such kill, 20 for each `snapshot create` begun
  and 22 for each clone restored. With none of the three, at most 23 (`design_ends`).
- `design_restore_ends`: one restore of a clone is over within 22 steps of the system,
  whatever is killed in it, with no hypothesis about kills: a guest restored from a memory
  image is served no boot plan (`clone_never_restarts`, `noPlan_kills`), so a kill in it adds
  nothing to the bound. It still supposes that no `snapshot create` begins and no further
  clone is restored in that run.
- `design_settles`: a reachable state in which no step moves a boundary on, the host's timeout
  not counted, is settled (powered off; or running with no snapshot and no restore under way,
  and either no half of the gate installed or the host having reported the guest as failed and
  still gated), or it is a clone that has not published and whose fc-agent is dead, for which
  the host's timeout is enabled. So the timeout is the way out for that clone and for nothing
  else, and a gated guest at rest is one the host has named.
- `kill_restart_repeats`: the kills the bound counts cannot be left out of it. In a guest that
  is served a boot plan and that no boundary holds, fc-agent can be killed and come back any
  number of times, two steps of the system each time. Those are recoveries; none of them runs
  a restore.

What these do not say: that a step which stays enabled is taken. That the guest's scheduler
runs the agent, that systemd restarts it, and that the host's `snapshot create` runs on, is
assumed. The bound counts steps of the model, not time: one step of the restore can wait on
the kernel (the receive barrier, a `SOCK_DESTROY` acknowledgement) for as long as the code's
own budgets allow, one try of a reopen is an exec that waits about 54 s for an agent, and the
host's timeout is 15 minutes.

### Assumed

Each abstraction, and whether it can hide a break:

| Assumption | Conservative? |
|---|---|
| A dump of one family is one instant; the list is two instants (IPv4, then IPv6) and a second look is a third | **Not conservative.** The kernel walks the hash table a bucket at a time (net/ipv4/tcp_diag.c:479-520), so a dump can also miss one of two sockets of the same family. The connections inside the guest in the model have their ends in different families, which gives the same split |
| Connection tracking is modelled for the inbound TCP tuples and two UDP flows only | **Not conservative** for the tracker's table as a whole: a tracker the gate attaches also tracks loopback and outbound flows, and on `ctstate` a segment of a source's outbound connection can be reset the same way an inbound one is. No property reads those entries |
| A tracked entry is `new`, `est`, `closed` (a FIN seen) or `reset` (the guest's side reset it). One-sided closes (FIN_WAIT, CLOSE_WAIT, LAST_ACK) are folded into `closed`, and a `new` entry is both a SYN sent and a connection picked up in the middle | **Not conservative** for `ctstate`: the one-sided states also let a SYN through as not NEW (`sIG`, nf_conntrack_proto_tcp.c:138), and a FIN on a `new` entry made by a SYN is invalid, not NEW. It hides runs of the #2106 kind on `ctstate` only |
| An entry never expires | Conservative for the design; for `ctstate` it makes `reusedTuple` possible at any distance, where the kernel gives it 10 s (6.18.60) |
| A SYN cookie a client holds stays valid | Conservative: the real one expires (2 minutes of guest run time), which removes runs |
| The accept queue has room | Conservative for the sockets a client can make: a full one refuses the socket. **Not conservative** for P2: see the next row |
| A connection inside the guest gets both its sockets in one step and loses both in one step | **Not conservative** for P2. One end can be alone in the kernel, and the proof of P2 uses that none is (`Limits.lean`, `loneEndRetired`) |
| TIME-WAIT sockets are not modelled; a close removes the socket | The faithfulness review: this neither hides nor invents a break. The cookie is copied to the TIME-WAIT socket, `tcp_abort` removes it silently, and the gate rejects the SYN that would reuse its tuple |
| The egress proxy's two sockets are destroyed independently | Not checked. A reset from one reaches the other through the nat mapping; both are retired together in every recorded run |
| A client of a `/loopback` port does not choose its source port to make its socket a mirror image (its own, or another such client's) | **Not conservative** for P3: #2152. Such a client's connection is kept by the mirror rule at 27add63dd and in the design. The model's kinds cannot express a chosen port (`Limits.lean`) |
| A packet with a loopback source cannot arrive on eth0 | Kernel: the source check refuses a local source address without `accept_local` (net/ipv4/fib_frontend.c:382-389), also with `route_localnet` on |
| A connect to the guest's own address that is not loopback is refused by the closed egress half | Read from the chain (`gate_chain_rules`: OUTPUT returns for a loopback destination only), as the PR says of itself. Not run. If it were let through, it would be another connection inside the guest made behind the gate, which the model has two kinds of |
| The gate's removal is one transaction for both families; its installation is one step a family | As the code: `remove_halves` is one nf_tables batch, `close` is `install_family` twice |
| A step of the agent is atomic | A kill lands between steps. Inside one step the code makes several writes only in `close` (chains, then two hooks) |
| The restore's steps that touch no network state are left out (clock, NFS remount, exec and proxy waits, GPUs) | They run between the retirement and the thaw and change nothing the properties read |
| The host's `snapshot run` ends a clone that does not acknowledge (`timeout`) | src/commands/snapshot.rs, 15 minutes. `design_settles` says exactly which states rest on it |
| systemd kills every process of the unit, the container, conmon and any one-shot, when fc-agent dies, and restarts the agent about a second later | Observed in VMs by #2154's author (#2158: the journal). The model keeps the dead container's sockets, which only adds sockets |
| A restarted fc-agent that is served a boot plan cannot start its container and powers the VM off (`restartKeeps := false` in today's rule books) | Observed in VMs (#2158), with no snapshot involved, 4 of 4 runs that reached the container start. The design supposes it fixed |
| A guest restored from a memory image is served no boot plan; one that booted without the snapshot cache is, over MMDS only with the egress half open and over vsock always | Read from src/commands/common.rs, snapshot.rs, podman/vm_config.rs, fc-agent/src/agent.rs and bootplan.rs. Not run. Firecracker's answer for the missing key and whether the fork persists its MMDS store were not checked |
| Timing is order only: the unit's `RestartSec=1`, the second or so from the boot plan to the container's start, the exec's 54 s of connect retries, the two adjacent host calls of prepare and pause | **Not conservative as a guide to likelihood.** The model allows every order of restart, exec and pause. Which order a real guest takes is decided by those times, and `BREAKS.md` states them for `agentDies` and `containerMidBoundary` |
| One `sp` counter a guest: a reopen cannot overtake a prepare that has not taken the boundary lock | **Not conservative.** The open finding on #1941 is that it can; the model cannot express it |

## The things least sure to be faithful

1. **What a dead and restarted fc-agent leaves.** The first version had it run the restore
   again; the faithfulness review showed it cannot. This version has the agent never come back
   in a restored guest, and come back in one that booted without the snapshot cache unless MMDS
   is behind the closed egress half, with its exec server first; today its start of the
   container then fails and it powers the VM off. The kill of the whole unit, the restart a
   second later and the power-off are observed in VMs (#2158). The rest is read: that a
   restored guest's new agent loops on its boot plan for good, and that MMDS behind the closed
   egress half stops a new agent the same way. What the new process does before its plan loop
   (resolv.conf, the boot command line's IPv6 address) and what a returning agent's boot path
   does to a guest a boundary still holds are not in the model.
2. **Connection tracking.** Four states an entry, hooks attached per family "while a rule uses the
   tracker and a little longer", entries for the modelled inbound tuples only, no timeouts. The
   runs that reproduce #2106 depend on exactly these rules. The kernel functions are cited and
   were read at v6.18.60; none was driven by a harness as the first model's were. The faithfulness
   review compared the cited functions in 7.3.3 (every kernel profile now pins 7.3.8 but the
   mountinfo pair, which pins 6.16.1) and found them the same in substance, with one timeout
   different (`BREAKS.md`, `reusedTuple`).
3. **A clone of an image taken inside a restore** (`State.again`): the old restore goes on and
   the watcher then begins the new epoch's. Whether the old restore's completion acknowledges
   the host was not read. Today's rule books with `earlySnap` only.

## What is modelled

One guest at a time. A snapshot is taken of it, and at the pause the run either stays with the
source or moves to a clone restored from the image, which has the same sockets, tracked
connections, rules, settings and files under /run, and the agent as the image has it. A
published clone is a source for the next generation.

- **Sockets**: a kernel cookie as identity (unique, never reused, kept by the socket a request
  socket becomes), a kind (which fixes its tuple, the family that dumps it, whether its peer
  address is loopback, whether its connection leaves the guest, and its mirror image if it has
  one), a state (request socket or established), and how it came to be (`Gen`).
- **Connection tracking**: an entry a client tuple, tracked per family only while a rule of
  that family uses the tracker (`tracked`), outliving the rule.
- **SYN cookies**: `tcp_syncookies`, and which clients hold a cookie.
- **The gate**: its two halves in each family, and the clone's UDP rule.
- **The receive barrier**, as the two writes of `rcu_expedited` around it.
- **The manifest**, the restore's own list (two dumps and a second look).
- **The retirement**: destruction by cookie, and the reset an established socket sends its
  other end inside the guest.
- **Processes**: the container (frozen across the boundary, killed with the agent, started
  again by a restarted one), a process outside it, the long-running agent and whether a boot
  plan is served to it, the one-shots (exec'd through the agent), the host's `snapshot create`
  and what it has recorded of the guest, the payload-freeze watchdog.
- **Failure and kill** as transitions: any step of the agent or of a one-shot fails
  (`agentFail`, `snapFail`); the agent is killed between any two steps, in a source or in a
  clone (`kill`), or a one-shot alone (`snapKill`); systemd restarts the agent (`restart`) and
  the restarted agent starts the container (`boot`); the host dies (`hostDie`). In the design a reopen and a write-back are tried again, each
  failed try a step.

### The kernel's rules and their source (Linux v6.18.60)

| Rule in `Spec.lean` | Source |
|---|---|
| Hook order: tracking, nat PREROUTING and OUTPUT, filter, nat INPUT, confirm | include/uapi/linux/netfilter_ipv4.h:34-44; net/netfilter/nf_nat_proto.c:787-815 |
| `ctIn`: a new tuple is NEW; a segment that is not a SYN is picked up, still NEW | net/netfilter/nf_conntrack_proto_tcp.c:876-925 (`tcp_new`), 1638 (`tcp_loose = 1`); nf_conntrack_core.c:1868-1885 |
| `ctIn`: a SYN on an entry that has seen a reply is ignored and the entry stands | nf_conntrack_proto_tcp.c:138 (`sIG`), 1069-1125 |
| `ctIn`: a FIN with no entry is invalid: no entry, not NEW | nf_conntrack_proto_tcp.c:169 (the `fin` row from `sNO`) |
| `answered`: the guest's reset deletes an entry that had seen no reply, and leaves one closed with a FIN as it was | nf_conntrack_proto_tcp.c:1344-1352; nf_conntrack_core.c:2047-2049 (`IPS_SEEN_REPLY` is set after the handler returns) |
| `ctIn`: a SYN on an entry closed with a FIN seen deletes it and starts a new one; on one the guest's side reset, it is ignored and is not NEW | nf_conntrack_proto_tcp.c:1036-1069 (recycled only with `IP_CT_TCP_FLAG_CLOSE_INIT` or a last reset from the SYN's own direction), 1211-1261 |
| `--ctstate NEW`, `--ctdir ORIGINAL` | net/netfilter/xt_conntrack.c:167-197 |
| `tracked`: a family's hooks attached while a rule of that family uses the tracker | xt_conntrack.c:266-280; net/netfilter/nf_conntrack_proto.c:441-470 (`users4`, `users6`), 585-627 |
| `rejected`: REJECT with tcp-reset answers and drops | net/ipv4/netfilter/ipt_REJECT.c:58-66; nf_reject_ipv4.c:271-340 |
| `pkt`: a request socket and an ACK make the established socket, with the request's cookie | net/ipv4/tcp_minisocks.c:689-941; inet_connection_sock.c:1263-1264 |
| `pkt`: a SYN makes a request socket, or a cookie when the queue is full and `tcp_syncookies` is not 0 | net/ipv4/tcp_input.c:7434-7467 |
| `pkt`: a cookie's ACK makes a socket when `tcp_syncookies` is not 0, in both families | net/ipv4/syncookies.c:405-423; tcp_ipv4.c:1876-1883; net/ipv6/syncookies.c |
| `pkt`: a listener answers any other ACK with a reset | net/ipv4/tcp_input.c:6965-6967; tcp_ipv4.c:1944-1975 |
| `Sock.id`: cookies are a counter | net/core/sock_diag.c:27-40 |
| Dumps show request sockets | net/ipv4/tcp_diag.c:320-327, 479-520 |
| `retire`: destroy by tuple and cookie; a request socket is dropped without a reset; an established socket sends one, which reaches the other end inside the guest over `lo` (`resetBy`) | net/ipv4/tcp_diag.c:570-600, 641-656; tcp.c:5058-5110; `gate_chain_rules` for `lo` |
| `conn`: REDIRECT of a local packet is to 127.0.0.1, before filter OUTPUT | net/netfilter/nf_nat_redirect.c:56-60 |

### fc-agent's and the host's steps and their source

Cited in `Today.lean`, per commit. In short: `UDP_GATE_INPUT` in fc-agent/src/nftables.rs;
`gate_chain_rules`, `prepare_with`, `restore_boundary_with`, `publish_with`,
`resume_source_network`, `sockets_leaving_the_guest`, `manifest_sockets`, `unlisted_sockets`,
`refuse_syn_cookies` and `restore_syn_cookies` in fc-agent/src/snapshot_network.rs;
`handle_clone_restore` in restore.rs; `apply_restore_epoch` and `watch_restore_epoch` in mmds.rs;
the one-shots in main.rs; payload_freeze.rs; `loopback_client_snat_args` in network.rs;
`setup_iptables_redirect_v4` and `setup_ip6tables_redirect` in proxy.rs (since replaced by
`redirect_rules`, which the model has not followed); `agent::run` in agent.rs and `fetch_plan` in
bootplan.rs (what a restarted agent does); `create_snapshot_core` and the restore's MMDS document
in src/commands/common.rs; the unit file in src/setup/rootfs.rs.

## The model against the code

`lake exe gate-seq check ../fc-agent/src/snapshot_network.rs <rule book>` reads every sequence
of events that fc-agent's own model tests pin (`ModelGate`, `ModelBarrier`, `ModelDiag`,
`ModelHook`: the `vec![...]` literals of event names) and compares them with each rule book's
restore order. It prints the rule books the source pins and fails unless the one named is among
them. CI names `owed`, the rule book of this tree, so a tree that goes to an order the model
does not have fails, and so does one that goes back to an earlier order once the name has been
moved on. `owed` pins the same sequences as `cookieB`: what tells the two apart is fields of
the rule book, which the check does not read, so a tree that went back from #2154 to
57aa83bb6 would still pass it. A pull request that changes that file starts the job.

| Source at | Rule books it pins |
|---|---|
| 4adc1dee6, a1e5fc687 | `ctstate`, `flags` |
| a80e1ad34 | `cookieA` |
| 27add63dd, and `main` at 57aa83bb6 | `cookieB`, `owed`, `design` |
| `main` at da5f2bb22 | `cookieB`, `owed`, `design` |
| 27add63dd with the second `cookie-dump` deleted from the one test that pins two | `cookieA`: naming `cookieB` exits 1 |
| 4adc1dee6 with `gate-udp-ingress` and `rx-barrier` swapped in one test | none: exit 1 |

A change to the boundary's order moves the name in `verify.yml` and in the Makefile's
`GATE_BOOK` with it, or the job fails.

What the check cannot see:

- anything but the tests' `vec![...]` literals. It reads no production code, so tests that pin
  an order the code no longer has are outside it;
- the steps the Rust models log no event for: the manifest's load and removal, the thaw, the
  write of `tcp_syncookies` back, the barrier as two writes. `cookieA` and `cookieB` differ in
  the place of the write-back and are told apart only by the second dump. The order of those
  steps is in `Today.lean` by citation only;
- the rule books' fields that are not an order (`cookieB` and `owed` differ only there);
- the gate's rules, the manifest's and the list's rules, which are fields of a rule book and
  not an order;
- every file but snapshot_network.rs: `handle_clone_restore` in restore.rs, the host's
  `snapshot create`, the agent's start, the unit file.

## The invariants behind P2

`Sk` (`Socks.lean`) has the cookies below `next`, one kind a cookie, and where the sockets that
must go are. `Gn` (`Gens.lean`) adds, for a clone whose restore has completed `n` steps of the
design's 16:

- every cookie in the manifest and in the list is below `next`;
- a socket whose cookie the manifest names is `stale`, and is no end of a loopback connection
  that has both ends (what the manifest's second look gives); while ingress is closed no socket
  is `fresh`; while egress is closed the only `own` sockets are ends of connections inside the
  guest, and each such end has its mirror image, also `own`; no two sockets of one kind differ
  in how they came to be;
- after the IPv6 dump every listed cookie is a seen socket's; after the second look, a socket
  whose cookie is in the list is not `own`, not `fresh`, and has no mirror image among the
  sockets.

`Evo2` says of a step of the environment: a new socket is of a kind no socket has and is
nobody's mirror image unless both ends are new, a socket which goes takes its mirror image with
it, and a process connects out only with egress open (in the design the proxy's redirect is
closed with the egress half). The second is the abstraction `Limits.lean` is about.

## What is not modelled

- **More than one snapshot of a guest at a time, and the snapshot generation locks** on the
  host. A reopen that overtakes a prepare which has not taken the boundary lock (#1941's open
  finding) cannot be expressed.
- **Routes, neighbours, addresses.** No step of any rule book here takes a link down or writes
  one of those tables (`prepare_with` and `restore_boundary_with` have no such call), so they are
  not in the state. A routed clone's move to its own address is left out with them, which is
  why the reset of a retired socket always arrives in the model and does not always in a
  routed clone (`Limits.lean`), and so is the address a restarted fc-agent adds from the boot
  command line.
- **ICMP and protocols other than TCP and UDP**, which the gate does not handle.
- **A workload's own network namespace or NAT rules.**
- **The relay behind the egress proxy** (vsock), which the restore resets by other means.
- **Time**: the payload freeze's deadline is a switch (`Cfg.slow`), a tracked entry never
  expires, a SYN cookie never expires, a step that is tried again is tried three times.
- **The tracker's table as state the restore leaves behind** (#2112): the model's UDP rule
  attaches the tracker and leaves entries. fc-agent's UDP gate no longer does (it keeps its own
  set of peers in nf_tables), and the model has not been re-run against it. A routed restore
  attaches IPv6 tracking for good through the retired-address chain, which the design does not
  change.
- **What a returning fc-agent's boot path does** to the rules of a guest a boundary holds (the
  nat rules appended a second time, the containment rule).
- **The steps of `handle_clone_restore` that touch no network state**: the clock, journald,
  the NFS remount, the waits for the exec server and the egress proxy, the retired addresses'
  reconcile, chronyd. `Today.cookieB` says where each sits in `main`'s order.

## Conventions

As the first model's. Namespace `Gate`. A break found by the search is pasted into `Breaks.lean`
by name (`../gen-breaks.py` writes the file from the trace output) and stays a kernel-checked
fact; the search's run names are the configuration names in `Configs.lean`.
