# fcvm Development Log

For AWS fleet operations on fcvm-arm use `~/bin/fcvm-fleet-ops`. The [fleet operator runbook](../docs/fleet/ARCHITECTURE.md#operating-the-fleet-from-fcvm-arm) covers project Terraform changes, GPU quota history and the production budget drill.

## ALWAYS FIX FAILING TESTS. PERIOD.

**If ANY test fails, FIX THE ROOT CAUSE.** No exceptions. No workarounds. No weakening assertions.

- Never add flags like `--no-cache` to avoid failures
- Never weaken assertions to accept broken behavior
- Never skip, ignore, or comment out failing tests
- Always fix the actual bug in the code

This is non-negotiable. A test failure means the CODE is broken - fix the code, not the test.

## ZERO RACE CONDITIONS. ZERO.

**Never write code that can race.** Not "unlikely to race." Not "only races under load." ZERO.

- If two processes can touch the same file, use `flock()` or atomic rename
- If two threads can touch the same state, use a mutex or atomic
- If setup runs at shutdown, it WILL race with the shutdown sequence — handle it
- If a container build runs in parallel tests, it WILL collide — serialize or lock it
- "Works most of the time" means "broken" — races are bugs, period

The stale `db.sql` disaster happened because setup "usually" cleaned up before shutdown recreated the file. "Usually" is not "always." One race condition broke every VM boot across all CI runners.

**Before committing, ask:** "Can any other process/thread/test touch this state at the same time?" If yes, add synchronization or make it atomic. No exceptions.

## WRITE PLAINLY, ENGINEER TO ENGINEER

Commit messages, PR descriptions, code comments, docs: all of it is one engineer telling
another what changed and why. Say that and stop.

- State the change, the reason, and the evidence. Nothing else belongs there.
- No selling. Cut "worth having", "the real win", "makes it trustworthy", "elegant",
  "powerful", "seamless", "comprehensive", "robust".
- No throat-clearing. First sentence names the change. Skip the scene-setting paragraph.
- No rhetorical scaffolding: "Two things follow from that", "Four properties make this
  work", "Here's the thing". Make the point instead of announcing it.
- No staccato triples ("No traceback. No crash. No exception."). One normal sentence.
- No em dashes. Comma, parenthesis, or a new sentence.
- Don't narrate the journey. "I first tried X, then found Y" belongs nowhere. Describe the
  end state.
- Don't restate the diff in prose. If the code already says it, delete the sentence.
- A claim needs a number or a command. "Faster" is not a claim; `2.4s -> 0.3s` is.
- Read it back as if a colleague sent it to you. If it reads like marketing or an essay,
  rewrite it.

## SESSION VALUES STAY OUT OF THE REPOSITORY

A value copied from a working session (a shell, an environment variable, a launch command or
a transcript) is not useful to the repository and goes stale: profile names, account names,
one-off paths, model names, local ports. Don't put one in a file, a comment, a commit
message, or a pull request title, description or review comment. Use a variable or a made-up
placeholder (`example-profile`, `example-name`). Where something specific has to be named,
use its publicly documented identifier. Check the diff, the commit messages and the PR text
before every push.

## SUSPENDING A VM DOES NOT DISTURB IT

**`snapshot create` is a read of the source VM, not a reconfiguration of it.** A
caller asked for a copy. They must not get their running VM altered to produce
one, and nothing on the snapshot path may leave state the resume has to repair.

What the boundary needs is narrow, and both halves are non-destructive:

| need | mechanism | reversible? |
|------|-----------|-------------|
| no NEW socket may appear while the cookie dump runs | directional NEW-flow REJECT gate (iptables/ip6tables): a TCP SYN without ACK is reset, read off the packet | yes: its chains and hooks added, then removed |
| packets already in receive processing must drain | one expedited RCU grace period, `membarrier(MEMBARRIER_CMD_GLOBAL)` in fc-agent's own thread | yes: the kernel's `rcu_expedited` switch is on for the grace period, then put back |
| restore must destroy exactly the snapshot-time sockets | dump kernel socket **cookies** into a manifest | read-only |
| a restored clone's own page faults must not queue behind its workload's | the container's cgroup frozen (`cgroup.freeze`) from the prepare until the source resumes or the clone is about to publish (`fc-agent/src/payload_freeze.rs`) | yes: a thaw undoes it, and the guest agent's watchdog thread thaws it itself once it has found the freeze on 60 looks a second apart (time the guest ran, which a clock does not measure across a pause or a restore), so a resume that never arrives, a killed prepare or a killed fcvm cannot leave it frozen; the record `/run/fcvm-payload-frozen` names the frozen cgroups, written before they are frozen, under one lock |

The dump has to happen at snapshot time and cannot move to restore: by the time
a clone runs, the restored workload and an early published-port client can both
have created sockets, so a restore-time dump cannot describe a fixed generation,
and a four-tuple is not a socket identity (95ce328a).

### Never take the link down. Never purge kernel tables.

`ip link set eth0 down` was once part of this sequence. It prevented sockets the
gate already rejects, and paid for it by purging the device's **routes and
neighbours**. Everything purged then had to be remembered and reinstated by
hand, and that list was wrong twice:

- **2026-08-10 (`ee3f5c30`)** the route table. *"A restored clone came up
  reachable at L2 and routed nowhere."* Fixed by capturing and reinstating routes.
- **2026-08-15** the neighbour table, which the same link-down purged and nobody
  reinstated. After a snapshot the guest re-ARPed for the bridge address every
  health check and published connection arrives from. Both the bridge (which
  owns it) and pasta (which answers for the subnet it routes) reply, so the
  guest kept whichever landed first. When pasta won:

```
SYN      br0-mac   > guest-mac           10.0.2.1 > 10.0.2.100  [S]
SYN-ACK  guest-mac > 9a:55:9a:55:9a:55   10.0.2.100 > 10.0.2.1  [S.]   <- pasta
RST      9a:55:9a:55:9a:55 > guest-mac   10.0.2.1 > 10.0.2.100  [R]
```

  The guest answered the wrong MAC and pasta correctly reset a connection it had
  never opened. A published port that accepts and then returns zero bytes, about
  1 snapshot in 10, with **no drop counted at any layer** - because nothing was
  dropped. Latency was bimodal (421 requests under 0.1s, **zero** between 0.1s
  and 4.5s, 8 at the 5s deadline), which is what ruled out contention.

Two bugs, one shape: *the link-down purged X and nobody put X back.* The fix was
to delete the purge, not to grow the repair list. Nothing in the boundary now
touches the link, so there are no routes and no neighbours to reinstate.

**Rules:**

1. **Nothing on the snapshot path may down a link, flush a table, or otherwise
   destroy kernel state in the guest being snapshotted.** If a step needs
   quiescence, use a reversible gate.
2. **A repair list is a smell.** Needing to remember what a step destroyed means
   the step is wrong. The next table nobody thought of is the next outage.
3. **The bridge MAC is pinned** (`NAMESPACE_MAC`, `src/network/pasta.rs`) so a
   clone inheriting the source's neighbour table holds entries that are correct
   in its own namespace. fc-agent hardcodes the same constant; the pair is
   asserted by `namespace_neighbour_matches_host_constants`.
4. **A restored clone resolves none of its gateways.** fc-agent pins 10.0.2.1
   and, in routed mode, the IPv6 gateway `fd00::1` to that MAC (permanent)
   right after flushing the inherited neighbours and before the IPv6 swap. A
   resolution of `fd00::1` in flight across the swap was sourced from the
   address the swap deletes, its answer was not delivered, and every reply
   waited a second for the retransmit (#1160, about 6 restores in 1000 with a
   client dialling during the restore).
   `test_routed_clone_answers_without_resolving_its_ipv6_gateway` holds that
   interleaving; `the_routed_gateway_is_pinned_before_the_ipv6_swap` pins the
   order.

**Enforcement:** `snapshot_leaves_the_source_network_untouched`
(`tests/test_snapshot_clone.rs`) diffs the guest's routes, neighbours and
addresses across one snapshot and fails on any difference. The `ModelBarrier`
and `ModelDiag` invariants in `fc-agent/src/snapshot_network.rs` fail if any
boundary step takes the link down, on the source or the clone path.

### The gate reads the packet. It does not ask connection tracking.

The gate's TCP rule was `-m conntrack --ctstate NEW` until 2026-11-24 (#2106).
In a guest with no nat rule (a routed VM without a published port or the egress
proxy), that rule was the only thing that attached the tracker, and the tracker
tracks only while a rule needs it: 5 connections made with no such rule left the
table empty, 5 made with one left 5 entries, 5 more after it was deleted left
none. Three faults came from it:

- **The snapshot reset the source's connections.** With the tracker attached at
  the close, the next segment of a connection that was already open was the
  first the tracker saw of it, which is NEW. An HTTP connection sending a
  request every 25 ms through `snapshot create` was reset at its 21st.
- **The gate left state behind.** A connection open when the gate's chains are
  removed keeps its entry with nobody tracking its FIN: ESTABLISHED, for the
  5 days an established flow may idle, counted in guest run time, and every
  later snapshot of that guest carries it. The table holds 8192.
- **A stale tuple passed the closed gate.** A SYN on a tuple tracked as
  ESTABLISHED is not NEW, so the listener accepted it and a restored clone
  answered a client before publication. A fleet potato player answered a probe
  that way and refused the wake message sent 0.1 ms later: one wake in 13,444
  and one in 22,352, a round lost each time.

The rule is now `-p tcp -m tcp --tcp-flags SYN,ACK SYN -j REJECT --reject-with
tcp-reset` in both chains and both families (`TCP_NEW_FLOW_REJECT`).

**Rules:**

1. **Nothing the snapshot side installs may use connection tracking.** Attaching
   the tracker changes what the guest's kernel does with every packet and leaves
   entries behind.
2. **What begins a flow is read off the packet where the protocol has such a
   packet.** The tracker's memory outlives the connections it describes. For
   TCP that packet is a SYN without ACK, with one exception the rule passes:
   the ACK that completes a handshake the listener answered with a SYN cookie
   (#2123). The restore covers it, below.
3. **UDP has no packet that begins a flow, so the restored clone's UDP gate keeps
   its own record instead of asking the tracker** (#2112). It is an nf_tables
   table of its own (`fcvm_snapshot_udp`, both families, `crate::nftables`
   `UDP_GATE_*`), added over nfnetlink on the restore side only and deleted with
   the ingress half. A rule on the output hook adds `(peer address, peer port,
   local port)` of each datagram the guest sends, other than on `lo`, to a set
   (120 s, 8192 entries), and the input hook drops a UDP datagram whose peer is
   not in it. Replies pass, and loopback passes. Any send admits its peer, a
   restored server's own send to a client it had before the snapshot included. The rule it replaced,
   `-m conntrack --ctdir ORIGINAL`, attached the tracker for the whole restore
   and left entries. The doc of `IptablesGate::install_udp_gate` says what the
   gate promises and what it does not: a reply to a datagram the guest sent
   before the snapshot is dropped, and a refused datagram is dropped without an
   ICMP unreachable (the guest kernel has no nf_tables reject expression).

**Enforcement:** `a_syn_is_refused_whatever_the_tracker_holds_for_its_tuple`,
`a_segment_of_an_open_connection_passes_untracked` run a packet model
over the chains `gate_chain_rules` builds.
`no_rule_the_snapshot_side_or_the_restore_installs_uses_connection_tracking`
covers the chains `close()` installs and the restore's UDP gate, and
`the_udp_gate_refuses_a_peer_the_guest_has_not_sent_to_and_passes_replies` runs
the UDP gate's rules over a peer set.
`a_stale_tracked_tuple_does_not_pass_a_restored_clones_closed_gate` and
`a_snapshot_leaves_the_sources_tracked_connections_as_it_found_them`
(`tests/test_snapshot_gate_tcp.rs`) hold both in a routed VM.

### A SYN cookie's socket is the restore's to retire, not the gate's to refuse

A listener whose SYN queue is full answers a SYN with a cookie and keeps
nothing, so the client's bare ACK is the whole handshake to it, and the flag
rule passes a bare ACK (#2123). The old `--ctstate NEW` rule reset that ACK
unless the tracker held the tuple, by the fault that made it reset every other
segment the tracker had not seen. Measured in a guest whose listener answers
with cookies, the ACK held back until the clone is restored and its gate still
closed: reset under the old rule, and under the flag rule an established socket
in the published clone that no manifest names.

On the source such a socket is the source's own, like any connection it
accepts, and the snapshot does not touch `tcp_syncookies`: a snapshot does not
reconfigure its source. On the clone the restore closes it in two steps
(`restore_boundary_with`):

1. **Its first step writes 0 to `net.ipv4.tcp_syncookies`**
   (`FirewallGate::refuse_syn_cookies`), and a cookie's ACK is answered with a
   reset from then on, as the gate answers a SYN. Publication writes back the
   value read at the restore's start once the ingress half is gone, so a
   publication that fails leaves the clone unpublished and still taking no
   cookie. If the write fails three times the clone stays published without
   SYN cookies, with a warning that names the value.
2. **It lists the guest's TCP sockets itself**, with both halves of the gate
   closed and receive processing drained, and retires what the manifest does
   not name with what it does (`unlisted_sockets`).

**A loopback peer does not say "inside the guest".** A client of a port
published with `/loopback` is rewritten to 127.0.0.1 on the way in, and the
manifest, which went by the address, left every such connection of the source
established in every clone. A connection inside the guest has two sockets in
the list, each the other's mirror image (`sockets_leaving_the_guest`), a
dual-stack server's IPv4 client included. The manifest leaves a socket out when
its peer is loopback and its mirror image is in the list (`manifest_sockets`);
the restore keeps a socket the manifest does not name when its mirror image is
in the list. A connection inside the guest over an address that is not loopback
is in the manifest, as it always was: a routed clone moves to its own IPv6
address, and the connection would be left with no route between its ends. No
dump is one instant, so a socket that may stay and has no mirror image is
looked for in one more dump before it is given up.

Not every socket in the restore's list predates the restore. With the egress
proxy, nat OUTPUT redirects an outbound connect to the proxy's loopback port
before the gate's OUTPUT rule sees it, so a process that runs during the
restore can connect behind the closed egress half. Its two sockets are not
mirror images. One made before the list is retired with the rest and the
process connects again; one made after it is in neither list and stays.

The gate's chains, the socket list and the setting are each per network
namespace, and each acts on the agent's own. That is where every listener of
the workload is: the container runs with `--network=host`. A namespace a
privileged workload makes for itself is outside all three, as it was outside
the gate before (its traffic is forwarded, and the gate hooks INPUT and
OUTPUT). What keeps the 0 out of a snapshot of a clone is two intervals, not
one. From the restore's dispatch to its publication the guest refuses a
snapshot's prepare (`restore-under-way`, below). The boundary lock is taken
later: the restore does its early work first (the exec re-register request, the
neighbour pin, the `restore.pre_boundary` failpoint) and holds the lock from
`restore_snapshot_network` to publication, so the lock does not cover the
pre-boundary work and the mark does. A restore that fails keeps the 0, drops
the lock and leaves the mark, so the prepare stays refused until the agent's
power-off lands. The guest cannot refuse a prepare that returned before the
dispatch. `fcvm` sends none: a restore is dispatched only into a VM that was
just loaded from an image, and `snapshot create` refuses such a VM, under the
per-VM snapshot lock, until its restore is acknowledged (#2151). A one-shot run
by hand in that VM before the dispatch is not covered.

A socket the clone opens after that list is in neither list and is never
retired, whatever tuple it reuses. `ModelDiag` fails if a socket made after the
list is retired, or if the list is taken while cookies are still accepted;
`ModelHook` if the hook runs while they are.
`a_syn_cookie_handshake_does_not_reach_a_restored_clone` and
`a_loopback_ports_client_connection_does_not_outlive_a_restore`
(`tests/test_snapshot_gate_tcp.rs`) hold these in a routed VM.

### A closed gate is somebody's: a source's boundary is owed until its host's resume opens it

**A source's gate is closed only while a snapshot create is in flight on the host. Every
exit from that opens it, or leaves the source running, gated and reported failed.** The
prepare closes the gate and freezes the container;
the resume one-shot undoes both. Three things used to break that, each a way to leave a
source refusing new TCP for good or a clone open before its restore (#2142, #2140, #2138,
and the model's F2):

- a resume whose gate removal failed removed the manifest and thawed the container
  anyway, and nothing tried again;
- an fc-agent that died between the prepare and the resume took the exec server with it,
  so no resume could run, and on Firecracker its successor waited for ever for a boot
  plan that comes through the closed egress half;
- the one-shots and the freeze watchdog acted on a restoring clone as on a source.

**A `/loopback` port's client is outside the guest whatever the list holds**
(#2152). The rewrite gives it a source port of a reserved range
(`network::LOOPBACK_CLIENT_PORTS`, 61000 to 65535, above the guest's ephemeral
ports), and the agent records which guest ports are published with `/loopback`
(`/run/fcvm/loopback-client-ports`). The socket at 127.0.0.1 and one of those
ports whose peer is 127.0.0.1 at a port of the range never stays. With the
client's own port kept, a client from source port P to guest port P was its own
mirror image. Both halves are needed: by the peer's port alone, a connection
inside the guest to a service that listens in 61000 to 65535 would be reset at
every restore.

**The guest never opens an owed gate by itself.** A clone whose restore has not been
dispatched is, byte for byte, its source after the resume, so a rule in the guest that
opens a source's gate also opens that clone's. Only the host knows which a guest is, and
it says "a source, and its snapshot is over" by running `--resume-snapshot-network`. The
guest's part is that the request can always be served and that a served request either
opens the gate or leaves the boundary owed.

Two files under `/run/fcvm` say whose a closed gate is, and a third which prepare may not
close one (`BoundaryMarks`, `fc-agent/src/snapshot_network.rs`); they are in guest memory, so
in the image:

| mark | written | removed | while it is there |
|---|---|---|---|
| `snapshot-boundary-owed` | by the prepare, under the boundary lock, before the freeze and the gate | by the resume that opened the gate; by a restore when it is dispatched | a resume that fails leaves it, the manifest and the freeze; an fc-agent that starts and finds it opens exec at once, for the resume one-shot alone (`exec::serve_only_the_boundary_resume`) |
| `restore-under-way` | when a restore's epoch is dispatched, before anything else of the restore | at publication, before the acknowledgement | both one-shots refuse with exit 3, before they wait for the boundary lock, and change nothing; the freeze watchdog does not count its looks |
| `snapshot-boundary-cancelled` | under the boundary lock, by a resume with a token that finds no `owed` mark | never; the next such resume writes its own token over it | a prepare with that token refuses under the lock, before its mark and its freeze, and changes nothing (#1941) |

- **The host asks until the gate is open** (`reopen_source_network`,
  `src/commands/common.rs`): for 150 s in all, 2 s between tries, every try cut off at
  what is left (the exec's connect is tried for about 54 s, and the one-shot's run is
  limited too). The create holds the per-VM snapshot lock and the global permit for that
  long. An agent that died is back about a second later (`RestartSec=1`), so the first
  ask usually lands; the bound also covers systemd's 90 s stop timeout. A guest that
  refuses with exit 3 is not asked again.
- **A source still gated then is left running and reported failed.** The host does not
  end it: the connections it has go on working behind the gate, and a source whose agent
  died is kept the same way (#2158, below). The create fails with
  `source VM <id> is LEFT WITH ITS NETWORK GATE CLOSED`. The VM's state records
  `network_gate_closed` before the first ask, so a create interrupted while it asks, in
  its first try as in any later one, leaves the record, and the try that opens the gate
  clears it. A reopen that needs one try leaves the state as it found it. The next
  `snapshot create` of that VM asks once more, as its first step, and is refused while
  the gate stays closed (`refuse_a_source_left_gated`).
- **An agent that starts in the middle of a boundary serves exec first and starts no
  container.** It opens exec before its boot plan, for the resume alone, and holds the
  container's start (`hold_the_container_start_through_a_boundary`) while a restore is
  under way, or while the `owed` mark is there and the gate is installed. The mark alone
  does not hold: it can outlive its gate. On Cloud Hypervisor the plan comes over vsock,
  outside the gate, and the restarted agent used to go on to its container start while
  the prepare believed the guest frozen.
- **An agent that dies is restarted and takes its container over** (#2158). The unit has
  `KillMode=process`, so the agent's death ends the agent alone: the container, its conmon
  and podman's client run on, and so do the agent's one-shots and chronyd. The agent runs in
  the unit's `agent/` cgroup (`DelegateSubgroup=agent`) and starts podman in `container/`
  beside it (`container::CONTAINER_CGROUP`, where the freeze looks): podman with
  `--cgroups=split` moves every process of the cgroup it starts in under `runtime/` and
  enables controllers there, and systemd cannot start a process in such a cgroup
  (219/CGROUP). A container user's podman (rootless, cgroupfs, no `cgroupsPath`) runs in
  `container/` too, and crun makes the container a cgroup beside it, the unit's child named
  by the container's id, as the root of podman's user namespace: a subordinate uid owns it.
  podman's exec sessions run in that namespace and can enter it; the restore hook's crun
  runs as the user outside it, so the agent hands that cgroup to the user before the hook
  (`hand_the_container_cgroup_to_its_user`; the unit's cgroup, the common ancestor, is the
  user's from `create_vm_user`). Without it every restore of a user's container failed
  closed, which is why the first landing was reverted (#2313). Once podman reports the container running, the agent writes
  `/run/fcvm/container-launch.json` (`container::LaunchRecord`: the plan, what the boot
  mounted, how the container was launched). An agent that finds it takes the container over
  (`agent::take_over`) and repeats nothing of the boot: no boot plan (a restored clone is
  served none), no resolvers or IPv6 address from the boot command line (a restored
  clone's are its restore's, #2139), no mounts, no start. It starts again what was the dead
  agent's own: exec, the output connection, the egress proxy and the localhost forwarders.
  It attaches to the container's output with `podman attach` and takes the exit code from
  `podman wait`; what the container wrote while no agent was attached is lost
  (`--log-driver=none`). One that starts in a boundary serves the resume alone until the
  boundary is over, as the hold below holds a booting agent's start. Such an agent did not
  run the boot, so it lacks what the boot left in the agent's memory for a restore (the
  boot's THP mode, the host identity address, the gate template): it writes
  `/run/fcvm/agent-took-over` before exec opens, a snapshot's prepare refuses that guest
  before it changes anything, and the agent runs no restore watcher. A container whose
  FUSE volumes or TTY were the dead agent's is not taken over and the VM powers off, as it
  does for an agent that died inside a clone's restore (the restore cannot be taken up
  again) and for a death before the record is written: the next agent repeats the boot and
  its start fails.
- **A create whose source's agent died in the boundary fails and discards its image.**
  The agent that starts with the boundary owed writes that into the `owed` mark
  (`note_the_agent_restarted_in_a_boundary`), the resume reports it on its stderr, and
  the host fails the create on the report once the gate is open
  (`resume_paused_source`). An agent that died between the prepare's reply and the pause
  is in the image, dead or starting, and the image can be a cached startup snapshot. The host cannot tell that
  death from one after the pause, so both fail.
- **The hold gives up after 300 looks, one a second, that find the gate closed and
  nobody at work on the boundary, and the agent then goes on to its container start
  behind the closed gate.** A look that finds someone holding the boundary lock is not
  counted and starts the count again, so a count begun under one create cannot run out
  inside a later one's boundary; at most 900 looks go uncounted, as for the watchdog, so
  a one-shot hung under the lock cannot hold the start for good. 300 looks is twice the
  host's 150 s, so no create is in flight any more: it has
  failed and recorded the source gated, or its host is gone, and nothing believes the
  guest frozen. A create that comes later freezes the container like any running one.
  The freeze watchdog thaws a frozen container in the same state for the same reason.
- **The watchdog's deadline is for a boundary nobody is working on.** A look while the
  boundary lock is held or a restore is under way is not counted
  (`snapshot_network::boundary_in_progress`), so a restore or a prepare that takes over a
  minute keeps its container frozen. While a source's boundary is owed and its gate is
  still installed (`snapshot_network::source_gate_is_owed`; asked before the freeze lock
  is taken, each listing given two seconds for the xtables lock and killed after five),
  150 more looks are not counted (`payload_freeze::SOURCE_REOPEN_LOOKS`, the host's whole
  bound on asking for the resume): nobody holds the lock between two of the host's tries, and those looks
  used to count, so the thaw could land with the create still in flight. Looks, not the
  mark's age: the guest takes none while its VM is paused. A source whose host died, or
  whose gate cannot be opened, is still thawed, 60 counted looks after those. At most 900 looks at one freeze go
  uncounted (15 minutes, the host's bound on a restore's acknowledgement), so a one-shot
  hung under the lock cannot keep a container frozen for good. A lock that cannot be
  opened is not "held".
- **A resume acts only on the boundary it was sent for** (#2159). A resume the host gave
  up on can still be delivered later: its exec runs on a blocking thread that goes on
  connecting after the try is cut off, and a delivered one-shot can wait in the guest for
  the boundary lock. Landing between a later create's prepare and its pause, it would open
  the gate and the pause would save an image with the gate open and no manifest. So every
  create's boundary has a token: `run_snapshot_network_command` writes it on the VM's
  state (`boundary_token`) and sends it to the prepare, which puts it into the `owed`
  mark; every resume reads it from the state at each try (`resume_args`) and sends it;
  the guest runs a resume only when its token is the mark's
  (`BoundaryMarks::resume_is_for_the_owed_boundary`), and refuses any other with exit 5.
  Exit 3 is the restore's refusal alone. On 5 the host asks no more, keeps the record and
  the token, and reports the source as possibly left gated (`ReopenFailure::Stale`): the
  refusal says nothing of the gate, which can be this source's own and closed (a prepare
  that failed before it wrote its mark, over the mark of a create whose host died). The
  state keeps the token while the gate is recorded closed, for the later create's one
  ask, and loses it when the gate is reported open. A state that is there and cannot be
  read is a failed try, and one that cannot be written fails the create before its
  prepare is sent (`PrepareNotSent`), with no reopen asked of a guest that was sent
  nothing: neither is "no token". The token orders resumes. It is not a secret:
  the one-shot runs as root in the guest, and whatever can run it can read the mark.
  Both failures begin with the command to run by hand (`with_the_resume_by_hand`): the
  resume with the state's token, or, when the guest refused that as stale, the resume
  with the mark's token, which the refusal itself reports on its stderr
  (`owed-boundary-token=`). An operator cannot read the mark with `cat` from a guest whose
  restarted agent serves the resume alone. The mark is written whole or not at all:
  staged under a name of the writer's own, renamed over, the staged file removed when
  either fails. The restarted agent's note is a read and a write of the mark, so it takes
  the boundary lock (`note_agent_restart_under_the_lock`) and looks at the mark again
  under it; with the default kill mode no one-shot of the dead agent is alive to hold
  that lock, and with the unit's `KillMode=process` (#2158) one can be, for which the note waits up
  to ten seconds. A resume that opens the gate
  and cannot remove the manifest or the mark after three tries exits 4, which the host
  reads as an open gate (`reopen_try_of`), and still does what follows an open gate (the
  output reconnect). The resume's second look for a restore, right before it touches the
  gate, narrows the window in which the two meet and does not close it; no path of fcvm
  sends a resume to a VM whose restore it has yet to dispatch. A clone inherits its
  source's mark, token included, until its restore is dispatched and clears it; no path
  sends a clone its source's token, and a create of the clone carries its own.
- **`rcu_expedited` is put back after a kill** (#2141). The barrier records the switch's
  value in `/run/fcvm/rcu-expedited-before` before it turns it on; the next barrier, the
  next resume and the next start of the agent put it back from the record. The resume
  does it before it tries the gate and whatever comes of that, so a reopen that never
  lands does not leave the switch on for the next snapshot to capture. The undo writes
  the recorded 0 even if someone set the switch to 1 on purpose meanwhile, and a guest
  whose host died keeps the 1 until its agent restarts or its next snapshot.
- **A `snapshot create` that dies is undone by its guard** (#1936,
  `src/commands/snapshot_guard.rs`). A create whose source keeps running spawns
  `fcvm snapshot source-guard` before its first change. The guard inherits its end of a
  socket pair, a pidfd of the create, and the create's per-VM snapshot lock (the same open
  file description, so the flock stays held from the create's death to the end of the
  undo). The create tells it the prepare is next and the pause is next, and after its own
  reopen tells it to stand down and waits for it to drop the lock. A guard that never said it
  was ready fails the create, and a create that cannot tell it of the pause reopens the guest
  and does not pause. When the create stops otherwise (SIGKILL included) the guard bumps the
  vsock epoch and resumes the VMM if the pause was asked for, then runs the create's own
  reopen (`reopen_source_network`, with the state's token and its 150 s bound), so a source
  it cannot open is left running and recorded gated, as a live create leaves it.
- **A resume can overtake its own create's prepare.** The guest serves each exec on a task of
  its own, so the reopen after a prepare the host took for failed, or a guard's reopen, can
  take the boundary lock while that create's prepare still waits for it. The resume finds no
  `owed` mark and records its token in `snapshot-boundary-cancelled`; the prepare then finds
  its token there and refuses. Without it the late prepare closed the gate after the
  create's last reopen and nothing opened it again.
  `a_prepare_its_creates_resume_overtook_changes_nothing` pins the guest's half;
  `test_lifecycle_interleave_killed_snapshot_create_resumes_its_source` and its Cloud
  Hypervisor twin SIGKILL a create held paused at `snapshot.post_save_pre_resume`.
- **A `--disk-only` create is guarded across its freeze.** It spawns the guard before
  `fsfreeze --freeze` and tells it `FREEZE`; a create that stops before its own unfreeze
  has the guest's filesystems thawed by the guard over exec
  (`thaw_guest_filesystems_command`), and nothing else is undone: a disk-only create
  pauses no VMM and closes no gate.
  `test_lifecycle_interleave_killed_disk_only_create_thaws_its_source` SIGKILLs one held
  frozen at `snapshot.disk_only.frozen`.
  The freeze exec can still be running in the guest when the guard's thaw lands, which
  would leave the guest frozen: both scripts share a per-create lock file in guest tmpfs
  (`/run/fcvm/freeze-lock.<token>`, the token passed as `--create-token`). The freeze writes
  an `f` into it before it locks it and freezes nothing if it cannot, and the thaw's cancel
  mark is a `c` appended to it, so a thaw after the freeze opened it needs no new inode or
  block in `/run`
  (`a_thaw_that_can_make_no_file_still_cancels_a_freeze_that_opened_its_lock`,
  `a_lock_file_that_takes_no_byte_fails_the_thaw_and_the_freeze_freezes_nothing`, #2351). The
  thaw writes the mark first, then unfreezes; the freeze script looks for the `c` before
  freezing and after its last freeze, and unfreezes itself if it is there
  (`a_thaw_that_runs_during_the_freeze_leaves_the_guest_thawed`, #2323). A freeze killed
  inside `FIFREEZE` can still land after the thaw (its `fsfreeze` child outlives the exec's
  kill until the ioctl returns), so the freeze holds that lock on a descriptor its children
  inherit, and the thaw waits up to 60 s for it after writing its mark and before it
  unfreezes (`a_freeze_killed_inside_fifreeze_is_thawed_by_the_thaw_that_ran_meanwhile`,
  #2330). A thaw that could not write its mark exits 3; one whose wait ran out exits 4, and
  `thaw_guest_filesystems` runs it again while the caller's bound (the guard's 180 s guest
  bound) leaves room for a whole try, so an ioctl that returns after one wait is undone by
  the next (`a_freeze_that_lands_after_one_thaws_wait_is_thawed_by_the_next_try`, #2351).
  The guard reports a thaw that still failed.
  Neither script runs `mkdir -p`: on a frozen rootfs a mkdir of `/run` blocks even though it
  exists (`the_thaw_makes_no_directory_on_the_frozen_rootfs`, #2346).
- **A `--gpu-warm` create is guarded across its park, detach and attach.** One guard is
  spawned before `fc-agent --gpu-park` and lent to `create_snapshot_core`, which reports its
  own reopen as `REOPENED` and leaves the stand-down (`DONE`) to the warm path, after its
  recovery; two guards on the one per-VM lock would have nothing to order them. The create
  tells the guard the park (`GPU_PARKED`), each detach before the call
  (`GPU_DETACHING | i`, sent first because the VMM carries a request out whether or not its
  client is alive; a detach that fails is reported attached), each attach and the unpark.
  A create that stops without `DONE` has the guard resume and reopen as above, then attach
  each device still marked detached (indexes into the VM state's `gpus`,
  `DevicePassthrough::for_gpus`) and unpark only if every attach succeeded
  (`gpu::recover_gpus`, which `warm_gpu_snapshot` runs too). The create sends `GPU_PARKING`
  before the park exec. The exec's process group is SIGKILLed with the create
  (`kill_on_disconnect`), so the park runs no undo of its own and has written no record
  (`Parked` is written last); it therefore journals each step it is about to take to
  `/run/fcvm-gpu/parking.json` and holds `/run/fcvm-gpu/park.lock`. `--gpu-unpark` waits for
  that lock, then unparks from the record if there is one, else undoes the journal, else
  refuses as before. A journal names steps the park meant to take, so the undo first waits
  for a release hook the killed park started (found by its command line; one still running
  at the hook's timeout fails the unpark with nothing undone), then skips each
  step the guest shows was not taken (a process not locked or not checkpointed), stops a
  nvidia-persistenced the park may have signalled before the undo starts it again, and an
  undo that fails keeps the journal for the next unpark (#2330). Park and unpark carry the
  create's token (`--gpu-park <token>`, `--gpu-unpark <token>`): an unpark that finds
  nothing parked writes `/run/fcvm-gpu/park-cancel.<token>`, and a park that finds its
  token's mark refuses, so a park exec that lands after the guard's recovery parks nothing.
  A park that fails is followed by an unpark in `warm_gpu_snapshot`. A create killed with `--stop` is not guarded, by design: its source
  stays paused. The guard's order is tested over a
  fake VMM and guest (`a_killed_warm_create_has_its_gpus_attached_and_unparked_after_the_resume`);
  a SIGKILL of a real warm create needs a GPU host and has not been run.
- Not covered: a stray one-shot on a clone before its restore is dispatched, which only the
  host can refuse (#2138's host half).

`a_sources_gate_is_reopened_after_its_agent_dies_between_the_prepare_and_the_resume` and
`a_restoring_clone_refuses_a_prepare_and_stays_frozen_past_the_watchdogs_deadline`
(`tests/test_snapshot_gate_tcp.rs`) hold these in a VM. The first reads the host's logs
only (the one-shot's report, and the new agent's boot plan arriving through the egress
half): the guest is gone too soon after the restart to be asked anything.

### On restore, the gate's egress half opens before the stale sockets are retired

The restored clone inherits the gate closed in both directions. Every daemon
whose connection the cleanup retires reconnects at once, and a connection the
gate answers with a TCP reset is a definitive refusal to its client, not a
retry: ServiceRouter marks the host down, the configerator clients fall back to
system configs. With the restore hook inside that window (4 to 35 s, where the
window had been about 0.1 s) a www clone served 500s for as long as it lived
(2026-10-14, `Sitevar FBLOGGER_CONFIG could not be loaded from Configerator` on
every request, with a no-op hook as well as the real one). So the OUTPUT half
of the gate is removed before the first socket is retired. Three steps come
between the receive barrier and that: a routed clone's move to its own IPv6
address, the load of the manifest, and the restore's own list of the guest's
sockets. A socket opened after that list is in neither list, so the
cookie-bound retirement never touches it; one opened before it with no mirror
image in the list is retired as unlisted. Then the restore remounts NFS and
waits for the exec server and the egress proxy, the hook runs last, and the
INPUT half is removed after it: publication. `ModelDiag` fails if a socket is
retired with egress closed, `ModelHook` if the hook runs with egress closed or
after ingress opened;
`the_restore_hook_runs_after_the_nfs_remount_and_the_proxy_waits` pins the
source order of `handle_clone_restore`.

The guest's clock step belongs on the same side of that line. The restore sets the guest's wall
clock to the host's time, a jump of the snapshot's age, and every daemon whose lease or ticket ran
out in the jump reconnects at once. Stepped before egress opened, those connects met the gate's
reset: a www clone of a 9.5-hour-old snapshot was not healthy 10m38s in, when the restore script stopped waiting (falcon_proxy timed out on its
SMC tiers, configerator fell back), and the same snapshot restored with its clock held back was
healthy in 2m05s and 2m15s (2026-10-25). So the clock steps after the boundary opens egress and
before publication; `the_clock_steps_after_the_egress_gate_opens_and_before_publication` pins it.
chronyd can step the clock too (fc-agent configures `makestep 1 -1`), so the gate's OUTPUT chain
also rejects the guest's NTP requests (UDP to port 123, and no other UDP), from the snapshot until
egress opens; `the_egress_gate_rejects_ntp_and_no_other_udp` pins it. The rejected send fails with EPERM,
so a source VM's chronyd logs at most one failed poll per snapshot, and both the source
(`chrony_burst`) and a restored clone (`chronyd::Commands::measure`) ask chronyd for a burst once
egress is open again.

A clone keeps the chronyd in its snapshot. A new daemon cost every clone 3.3 MiB of memory
written. chronyd does not notice a step under 10 s, and one that was still correcting a lag went
on with it after the restore's step (+2.19 s, +146 ms), so fc-agent sends it `reset sources`
before the step and again after it (`agent::ChronydLifecycle`), and takes its frequency back to
the drift file's. A daemon that does not answer, or that fc-agent did not start, is killed and
replaced. `test_clone_keeps_chronyd_and_none_of_its_correction` snapshots a daemon with 2 s left to
correct and measures the clone's clock.

The host's identity moves before egress opens too. A clone restored on another host would otherwise keep
the preparing host's identity address on `lo` (and `eth0` outside routed mode) and its resolvers, so its
first connections after egress opens would name the wrong host. The restore document carries the
restoring host's identity address (`snapshot run --host-ipv6`, `FCVM_HOST_IPV6`; a podman cache hit
forwards its own `--env HOST_IPV6`) and the resolvers a boot on that host would get; fc-agent adds the new
address before deleting the old one and rewrites resolv.conf only when it differs, and a refused change
fails the restore. `HOST_IPV6` is not in the pre-start snapshot key, so one snapshot serves every host,
and the container a pre-start clone launches is given the restored address
(`a_restored_host_identity_replaces_host_ipv6_in_the_container_env`). A startup snapshot's container
already runs with the address in its environment, which a restore cannot change, so its name carries it
(`two_host_identities_share_the_pre_start_snapshot_and_not_the_startup_one`).
`the_host_identity_is_replaced_before_egress_opens_and_before_the_hook` pins the order.

A restored clone's published UDP ports are closed by the host. The guest adds its UDP gate only
once it runs, while pasta `-u` and the bridged UDP DNAT rules are live before the resume, and a
client sending from before the resume had 13 and 18 datagrams delivered before the restore hook
ran. From before the clone's TAP can carry a frame until the guest acknowledges its restore
(which it does after publication), a clsact egress filter on the TAP drops datagrams to every
published UDP guest port (`src/network/udp_gate.rs`);
`test_restored_clone_udp_port_is_closed_until_the_restore_ack` pins it.

### Opening the gate costs no grace period, and the barrier an expedited one

Each half of the gate opens with one nf_tables commit covering both families,
sent by fc-agent over nfnetlink (`fc-agent/src/nftables.rs`), not with an
`iptables-restore` per family. Releasing a NETLINK_NETFILTER socket after a
commit that deleted rules waits one RCU grace period (`nft_rcv_nl_event`
flushes the pending destruction, which starts with `synchronize_rcu()`) while
holding the namespace's commit mutex; so does releasing any AF_PACKET socket
(`packet_release()` calls `synchronize_net()`). Measured in restored clones,
that wait was 26, 46 and 79 ms at 2, 4 and 8 vCPUs, and it was the whole
110-260 ms the gate used to cost (#1151).

So fc-agent never releases those sockets: it keeps one nfnetlink socket and one
send-only AF_PACKET socket for its whole life. Releasing them on another thread
is not a fix: a process forked before the release holds a reference until its
exec closes the CLOEXEC descriptor, so that process makes the final release and
waits the grace period inside its own exec (the `iptables -S` after the ARP
probe went from 2-3 ms to 27-75 ms). The same transfer is why the receive
barrier is not a release either: a fork that takes over the release makes the
barrier return without waiting. It calls `membarrier(MEMBARRIER_CMD_GLOBAL)`,
which is `synchronize_rcu()` in the caller, with `/sys/kernel/rcu_expedited` on
for its length, because a normal grace period behind the arm64 guest's 100 Hz
tick was the largest step of a restore: `tcp_barrier_ms` median 30 to 41, 37 to
46 and 57 to 66 ms at 2, 4 and 8 vCPUs on m8g.metal-24xl, and 0.1 to 0.2 ms
expedited.
A restored clone also verifies its gate over that socket, not with iptables. At
boot fc-agent learns what iptables-nft writes for the gate (`GateTemplate`): in a
network namespace of its own it runs the same iptables-restore input `close()`
uses and reads the rules back. With the template, verification (`tcp_verify_ms`)
went from 5.6 to 7.6 ms to 0.3 to 0.8 ms at 2, 4 and 8 vCPUs on m8g.metal-24xl;
without one it uses iptables as before (`tcp_gate_netlink` in the ACK says
which). The UDP gate (above) is added over the same socket with no template and
no process: one commit for both families, in `udp_ipv4_ms` (the iptables UDP
rule it replaced took 0.2 to 0.5 ms with the template and 1.8 to 4.0 ms without).
`the_gate_socket_is_kept_and_never_released`,
`frames_are_sent_through_the_socket_that_is_never_released`,
`a_verified_restore_gates_udp_without_starting_a_process`,
`opening_each_half_is_one_transaction_for_both_families`,
`the_receive_barrier_waits_an_expedited_grace_period` and
`the_receive_barrier_waits_in_its_own_thread_not_on_a_release` pin it.

### The source's clock is stepped forward before its gate reopens

On the arm64 `nested` (NV2) profile the Firecracker fork freezes the guest's
counters while a VM is paused, so a resumed source was behind the host by the
pause (1.56 s after a 1.6 s pause) until chronyd slewed or stepped it back. Every
reopen after a pause now passes the host's clock (`resume_paused_source`,
`src/commands/common.rs`). The guest (`resume_source_network`) takes chronyd offline
while the gate still rejects its polls, opens the gate, steps the clock, and brings
chronyd back online, so chronyd never measures the lag and a workload timer the step
expires reconnects through an open gate. The step is
forward only (`bootplan::advance_system_clock`): the host's instant is a lower bound
on the present, and the `default` profile keeps the clock running through a pause.
`test_source_clock_matches_the_host_after_snapshot_create` measures it;
`every_reopen_after_a_pause_sets_the_sources_clock` pins the host side.

### A clone is snapshotted only after its restore is acknowledged

A restored clone resumes behind the gate, with its container frozen and the source's
sockets in it, and its guest opens ingress only after it has retired those sockets and run
the restore hook. The snapshot one-shots do not know whose gate they are handling. Run in a
clone that has not got there, `--resume-snapshot-network` (or the reopen after a failed
prepare) removes both halves of the gate and the manifest and thaws the container, and the
prepare freezes a container a restore hook is running in. On main at 1df89a80e a `snapshot
create` of a clone held before the boundary exited 0 in 0.2 s; after it a client outside got
HTTP 200 from a clone `snapshot run` had not reported, with the source's connection still
established in it, and the clone's restore then failed on the missing manifest (#2138).

So `fcvm snapshot create` refuses a VM whose state says it was restored (`process_type:
clone`) and not acknowledged (`restore_acknowledged` absent), before anything reaches its
guest or its VMM (`ensure_restore_acknowledged`, `src/commands/common.rs`). `snapshot run`
writes `restore_acknowledged` under the state lock when it has the guest's acknowledgement
and BEFORE it prints the restored record, so the rule for a caller is: the record is
printed, a create is taken. It is never written for a restore that failed (the state then
says `failed`) or for `podman prepare`'s disposable VM. The check keys on the
acknowledgement and not on `lifecycle_ready`, which is written later, after the output
handshake and the port check: keyed on that, a create issued when the record appeared was
refused. `lifecycle_ready` still admits a state from before the field existed.

Acknowledged is not yet published. The owner still has its output handshake and its port
check to do, and a snapshot pauses the guest: a pause longer than the port check's 5 s
fails the check, and the owner then tears down the VM being saved. So the owner takes the
per-VM snapshot lock before it records the acknowledgement and holds it until it has
published `lifecycle_ready` or recorded the failure, and a create asked for at the record
is taken and WAITS on that lock, then reads the state again. A clone whose state says
`failed` is refused, acknowledged or not. The lock is an open file of the owner, so every
exit gives it back. Lock order: snapshot generation locks, then the per-VM snapshot lock,
then the state lock inside each state write; the owner holds no generation lock while it
holds the per-VM one. The owner's output handshake has no bound of its own, so the create
gives up after `RESTORE_PUBLICATION_LIMIT` (60 s; the stretch measured 7 ms) with an error
that names what it waited for.

The refusal itself needs no lock against the restore. `StateManager` never writes
`restore_acknowledged` back to false for the same process (a save of a stale copy and an
update both keep it), and every restore has a VM id of its own, so a state that reads
acknowledged stays so; the create reads it under the per-VM snapshot lock after it has tied
the state to the process it snapshots. `--stop` refuses before it arms the guard that
stops the VM, so a refused clone is left running. A caller that learns a clone is up from
the clone's own ports (the potato ring, a Minecraft fork) is a few milliseconds ahead of
the record and passes `--await-restore SECONDS`, which waits on the state file's change
and ends early when the restore fails. The owner's own snapshots (a startup snapshot,
`podman prepare`) run in its task after it has given the lock back and are not checked.

This covers `snapshot create`. `fcvm exec` can run the guest's one-shots directly, and the
guest's own refusal of them during a restore is #2154.

`a_snapshot_of_a_clone_is_refused_until_its_restore_is_acknowledged`
(`tests/test_snapshot_clone.rs`) holds a clone at `restore.pre_gate_verify`, in its restore
hook and after a failed restore, and requires the refusal and an unchanged guest each time;
it also holds a clone's owner between its restored record and its port check and requires a
create issued at the record to wait for the publication. The state in which main
opened the gate is one step before that hold, with the boundary lock free, and fc-agent has
no failpoint there; the test file says what holding it takes.
`a_snapshot_is_refused_until_the_restore_is_acknowledged`,
`snapshot_create_refuses_an_unacknowledged_restore_before_it_reaches_the_vm`,
`the_acknowledgement_is_recorded_before_the_restored_record_is_printed`,
`the_owner_holds_the_snapshot_lock_from_the_acknowledgement_to_publication`,
`a_create_waits_for_the_owners_publication_and_no_longer_than_its_limit` and
`an_acknowledged_restore_is_never_taken_back_by_a_later_write` pin the decision, where it
sits and what it rests on.

## A FLEET MODE IS UP ONLY WHEN A VIEWER GETS ITS PIXELS

A fleet mode (wall, phones, Windows, Minecraft, potato) counts as working only when the
viewer-path smoke passes for it from an IPv4-only viewer and an IPv6 viewer
(`fleet/coord/stage-smoke.py`, `.github/workflows/fleet-viewer-smoke.yml`; the rule and what
each check requires are in docs/fleet/ARCHITECTURE.md, "When a mode counts as working"). Tiles
the coordinator reports `running`, a host-side health check or a socket that opens are not
evidence. Never report a mode "up", "deployed" or "working" on anything less.

- Every port a viewer connects to is declared once, in `fleet/published-ports.json`. The agent
  allocates from it and refuses a place outside it; the smoke refuses a published URL outside
  it; ejc3/aws derives the GPU hosts' security group range from it. A new mode or a new place
  count changes that file first. A GPU host publishes every place's IPv4 path on 443
  (`gpu_host_ipv4.sni_port`): the agent's IPv4 front routes by TLS server name to the place's
  own port (`src/fleet/agent/sni.rs`). A new mode's places report their IPv4 path in
  `SlotReport` like every other, and the front routes them with no change of its own.
- 2026-11-13: Windows and Minecraft reported every sandbox and server up on staging while
  every tile was black. The security group dropped their IPv4 ports, Windows over IPv6 never
  answered the TLS handshake, and Minecraft published no IPv4 path. The deploy smoke checked
  only the wall's renderers, over IPv4, on ports it hardcoded.

## A START LISTS NO DIRECTORY THAT GROWS WITH THE VMS ALIVE

Six times a start listed a directory that holds an entry for every VM alive, under a lock
every other start's create in that directory needs: the state directory under the name
lock, the reclaim owner records, `vm-disks` for a mount view nothing used, the parent
cgroup of the per-VM scopes (#2178), `/run/netns`, which `ip link show` lists in a bridged
clone's start (#2194), and the routed IPv6 address leases (#2202). The first four each
bound the start rate; the last two were found by the test below before anything hit them.

**Rules:**

1. **A start reads what it needs by name.** It never lists a directory that gains an entry
   per VM, on any filesystem: the store, cgroupfs, the runtime directory, `/proc`.
2. **Work that has to visit every VM is a sweep**, and every sweep goes through
   `src/sweep.rs`: once an interval behind a stamp, by the one start that has the turn,
   never once a start. A table whose entries are made in two steps is held shared by
   starts and exclusively by the sweep (`sweep::table`). A new sweep is a `Sweep` constant
   there, listed in `sweep::ALL`, with a caller that runs the matrix
   (`sweep::testing::caller_matrix!`): do not write another stamp or another lock by hand.
3. **A new instance is not waived.** One in a directory the test's own starts own (its data
   directory, its scopes' parent cgroup) goes into `allowances` in the test below with its
   issue number, and the test fails that entry as soon as its directory stops growing, so
   the entry leaves with the fix. One in a host-wide directory (`/run/netns`, `/proc`)
   cannot be allowed, because other tests' VMs change its entries: it is fixed first
   (#2194 was, found by this test).

**Enforcement:** `tests/test_start_dir_reads.rs` names no directory. It starts a clone under
`strace -f -y` beside one clone and beside six, sums the entries each `getdents64` returned
per directory, and fails a directory from which the second start read at least one entry
more for each clone added. `a_start_lists_no_directory_that_grows_with_the_vms_alive_rootless`,
`_bridged`, `_routed`, `_unprivileged` and `_fallback` (a user's start with no runtime base, so
its states are in `<data>/run` on the store) are the starts, all traced by root in `make test-root`: an
unprivileged strace takes the setuid bit from `newuidmap`, so a rootless start traced by its
own user writes the single-id map, and the test fails a traced start whose id map differs
from an untraced one's. The test holds off the sweeps it knows by name
(`FCVM_SWEEP_EVERY_MS`) and sets `*=0`, so a sweep added later runs in every start there
and fails it until it is named. The `detector` tests in the same file prove that the tracer
reports a known listing and that the comparison fails on one. The tests need `strace` and
fail without it. It does not see a directory that gains less than one entry per VM (a hash
bucket), processes the start did not create (`netpool serve`, `snapshot serve`), or per-VM
work that is not a listing.

## MAXIMUM REUSE / CACHEABILITY

**The whole goal of fcvm is to cache and reuse as much as humanly possible.** Kernels,
rootfs images, initrds, container exports, and snapshots are content-addressed precisely
so nothing is built or booted twice when it doesn't have to be.

- **No snapshot-cache opt-outs unless absolutely required.** An invocation may skip the
  cache only when a cached artifact would BEHAVE differently for it and the difference
  cannot be reconciled at restore time. Every entry in `snapshot_cache_opt_out`
  (`src/commands/podman/mod.rs`) carries that justification next to it; an entry without
  one is a bug.
- **Flags that change WHERE something binds are honored at restore time, not by
  bypassing the cache.** Example: `--vsock-dir` makes a cache hit place the clone's
  listener in the caller's directory (through the load's vsock override, or the restore
  mount redirect on Firecracker before 1.16.0); it does not force a cold boot.
- **A value a restored VM can be given is set at restore time, not keyed.** Example:
  the snapshot key holds what a restore cannot change about the balloon, which is the
  device's existence (`--balloon`) and its free page reporting switch
  (`--free-page-reporting`), and not the target. A cache hit sets its own target on the
  loaded, paused VM before the guest resumes, so runs at different targets share the
  pre-start snapshot. The startup snapshot holds a workload that initialised under one
  target, which a restore cannot replay, so its name carries the target.
- **The proxy settings are a restore-time value, and a snapshot records none.** Every
  restore gives the guest its own run's `http_proxy`, `https_proxy` and `no_proxy`, or
  none (`RestoreIdentity::proxy`), so runs with and without a proxy share the pre-start
  snapshot and a clone never holds another caller's proxy URL. A startup snapshot holds
  a container already running with one, so its name carries a digest of the run's proxy
  variables, never the URLs (`startup_snapshot_key`, #1727).
- **Never add per-caller data to the content key when restore can reconcile it.**
  Fragmenting the key silently kills sharing between behaviorally identical artifacts.
- Before adding an opt-out or a key ingredient, ask: can the restore path absorb this
  difference? If yes, that is the fix.
- **A key names content, not a path, where the snapshot keeps its own copy.** A read-only
  `--disk-dir` is keyed on its tree's hash, taken in place so a hit copies nothing; a cold
  boot builds the image from a private copy with that hash (`src/storage/disk_dir.rs`).

## VERIFY PLAN AND RUN NEW TESTS LOCALLY

**Before committing, ALWAYS:**

1. **Re-read the plan** — check every numbered step and verification item against what was implemented
2. **Run new tests locally** — don't just compile them, actually execute them and verify output
3. **Check for dead code** — search for old function/field names that should have been removed

Writing tests without running them is pointless. Compilation does not equal correctness. A test that passes `--no-run` might fail at runtime due to logic bugs, missing `-T` flags, wrong paths, etc.

**Anti-pattern:** "All 85 unit tests pass" + never ran the integration tests that actually exercise the new code paths.

## A DEFECT CLAIM IS CLOSED BY A RED TEST, NOT BY A FIX

**Whenever anyone — a reviewer, a bot, a teammate, you — says "this is broken", the thing that
closes it is a test that FAILS WITHOUT THE FIX.** Not the fix. Not "verified manually". Not a
green suite after the change, which proves only that the suite never covered it.

Applies to every source of a defect claim, not just review comments: a CI failure, a bug
report, a hunch you had in the shower, a comment you wrote yourself.

**The procedure, in order:**
1. Write the test. Run it against the **unfixed** tree. **Watch it fail.**
2. Apply the fix. Watch it pass.
3. Revert the fix once more and confirm it goes red again — if you skipped step 1, this is
   your last chance to learn the test was vacuous.
4. Only then resolve the thread / close the issue, citing the test by name.

A test written after the fix, never observed failing, is indistinguishable from a test that
cannot fail. This repo has repeatedly found checks that could never fire — a contention
detector matching a truncated `comm`, a leak check whose pattern never matched, a `"VM exited"`
branch logged 0 times across 137 runs, a `grep '^ *FAIL'` blind to nextest's `TRY 1 FAIL`.
Every one of them was green for its whole life.

Enforcement: `scripts/check-review-threads.sh <pr>` fails while any review thread is
unresolved, and while any finding carries no disposition, whether it arrived inline, in a
PR-level review body from anyone but the PR author, or in a top-level PR comment. One
vocabulary for all of them:

A head that no reviewer has anything to say about is still reviewed: the gate counts a
listed review bot's (`VERDICT_BOTS`) no-findings result as coverage of the head when the
bot names the head. Codex names the commit it reviewed in two shapes, and both count:
the "Didn't find any major issues" comment, and the review-summary comment it edits in
place, whose table row must say Completed, name the head, and carry a datetime after the
head arrived. That comment is created before any review has finished, so neither of its
own timestamps dates a result, and a table holding any row that is not a finished review
covers nothing. Every one of those datings is a comparison of parsed instants, not of
strings: the row datetimes carry fractional seconds and the check-suite timestamps do
not, and as text a fraction sorts before the "Z" it replaces. A timestamp the gate
cannot parse dates nothing, so it covers nothing and answers nothing. CodeRabbit's "Full
review finished." reply names nothing and never covers on its own; what names the head
is the walkthrough comment CodeRabbit edits in place, whose recent-review block says
which commit range it reviewed. The comment must say no actionable comments were
generated (alone in its status block when it has one, otherwise in the recent-review block),
the recent-review block must not count findings posted, both blocks are read outside the
walkthrough, risk and pre-merge regions, it
must carry no CodeRabbit notice (failed, skipped, paused, rate
limited, in progress), the range must end at the head, and the edit must postdate the
head's arrival at GitHub. Both of those signals live in a comment its bot edits in
place, so the gate re-reads the PR comments after all its paging and blocks when one of
them changed while it was reading: the head standing still does not mean a clean
walkthrough is still clean. Both bots' no-findings replies need no disposition. Greptile
is not a verdict bot, and neither its score nor its prose names a clean result; what does is
the "Greptile Review" check run the greptile-apps app writes on the commit it reviewed. The
latest such run on the head must have finished with success and a summary saying 0 comments
added (success alone is not clean: a review that placed a finding still concludes success),
after the head arrived, and it must read the same on the gate's second read of the head's
check suites. "Latest" is by start time, so a run whose start time will not parse leaves the
runs unordered and nothing covers. A check-suite or run list that does not account for every
entry blocks, and once a Greptile suite is present both lists must carry a numeric count to
account with.
Greptile's summary comment then needs no disposition when its footer names the head and it
carries no comments-outside-diff block. A PR with no review result of any kind is an
unreviewed head, not a clear one.

| `RED-VERIFIED: <test>` | a defect claim, closed by a test watched failing without the fix |
| `NOT-A-DEFECT: <reason>` | naming, docs, style |
| `DISAGREE: <reason>` | a defect claim you are rejecting, with reasoning |

Three rules the gate enforces, each of them a hole it once had:

- **A disposition must OPEN a reply of its own.** Matched anywhere in the text, "Please add
  `RED-VERIFIED: <test>` before resolving" counted the reviewer DEMANDING evidence as the
  person supplying it.
- **An answer must be NEWER than the claim it answers.** Counting dispositions in aggregate
  meant one reply closed every finding posted after it, forever.
- **Review bodies answer to the same vocabulary as inline findings.** A bare acknowledgement
  used to clear a PR-level defect claim that, posted inline, would have demanded a real
  disposition — the same finding adjudicated or waved through depending on where the
  reviewer happened to click.
- **All three containers count.** A finding can arrive as an inline thread, a review body,
  or a plain top-level PR comment (`gh pr comment`). The last of those was invisible to the
  gate for a while, which meant a claim posted exactly the way the docs suggested could sit
  on a PR reporting CLEAR.
- **But not everything is a claim.** An APPROVED review is GitHub saying the reviewer is
  not asking for changes. A listed notification bot's comment is not a finding, nor is a
  documented trigger command (`@codex review`, `@coderabbitai review`, `@greptileai`). Nor is a REVIEW BODY
  FROM THE PR AUTHOR: a review is the channel this gate names for answering, so counting the
  author's own review as a claim made every acknowledgement create the obligation it was
  posted to discharge, and the count grew by one each round (#874 was carrying 4 such bodies,
  #872 five). The author's TOP-LEVEL COMMENT is still a claim, because that is where a
  self-reported defect lands. None of this re-admits `REVIEW-ACK:` as a disposition; it
  answers nothing, it has simply stopped being a question. Treating every non-empty body as a
  finding blocked PRs that had none at all, `@codex review` included, which is the command
  the docs tell you to post.
- **A reviewer saying it did not run is not a claim either.** Out of quota, Codex's bot
  posts "You have reached your Codex usage limits for code reviews" as a top-level comment;
  CodeRabbit answers a trigger it cannot serve with "Review rate limited." under an "Action
  not completed" fold, and until a review has run its summary comment holds only a "Review
  limit reached" or "Review skipped" notice. Both bots are listed reviewers, so none of that
  was a notification bot's comment, and the gate counted each one as a finding: on
  2026-09-02 #898 carried three Codex quota notices reported UNANSWERED, aws #46 one more,
  and the author posted a `NOT-A-DEFECT:` review to answer text that claimed nothing. A
  listed bot's comment whose whole body is one of those notices, matched line for line, now
  needs no disposition and covers no head. The same words with anything added, or from any
  other account, stay claimable, and a summary comment that has grown a walkthrough is a
  walkthrough. Greptile is not a verdict bot, and its own notices get the same treatment: a
  top-level comment under `<!-- greptile-status -->` saying the file limit or an error stopped
  the review, and, out of open-source review credits, a review whose whole body says reviews
  are paused. That pause notice is a non-empty review body on the head, and a non-empty review
  body covers its commit, so once answered it marked the head reviewed by a reviewer that had
  said it would not review. Its text covers nothing now, whoever posts it.
  `.greptile/config.json` keeps Greptile's findings in comments and threads the gate reads
  (not the PR description), posts its result as a check run, leaves auto-approval off, and
  reviews when a PR opens and on `@greptileai`, not on every push, because each review
  spends a free open-source credit. `greptile_config_keeps_its_results_where_the_gate_reads_them`
  pins it.
- **CodeRabbit's finished-clean comment and its "Review finished." reply need no answer either.**
  The summary comment, once its review found nothing, is exempt when it has the review stack
  link, the line "No actionable comments were generated in the recent review." (alone in its
  status block when the comment has one, otherwise in the recent-review block), a Minimal
  Merge Risk and nothing outside its blocks; the walkthrough, risk text and
  pre-merge checks are the bot's own prose and are the only unread regions
  (`is_cr_clean_walkthrough`). Text added anywhere else makes it claimable, and it covers a head
  only through the range rule above. The "Action performed" reply, in either layout, covers
  nothing. Pinned by the `cr-clean-walkthrough.md`, `cr-clean-walkthrough-status.md` and
  `cr-review-finished-reply.md` fixtures in `tests/fixtures/review-gate`, which both harnesses
  read. #1351, #1386, #1392 and #1713 were blocked on them.
- **The head commit must have been reviewed.** Answering every finding proves nothing if
  nobody reviewed the code you are merging. This gate shipped with five open findings that
  way: the branch was pushed, the prior round was answered, the gate went CLEAR, and it
  merged 36 seconds later while the reviewer was still working. Nothing was bypassed — the
  gate simply had no notion of review *coverage*.

A rule was also **withdrawn**: requiring the disposition to be the last word in a thread.
It could not distinguish a new defect claim from "Thanks, confirmed", so it blocked
adjudicated threads. It traded a rare fail-open for a routine fail-closed, and a gate that
cries wolf on ordinary conversation gets switched off — after which it catches nothing.

Earlier versions also guessed which findings were defects from a `panic|crash|leak|...` regex.
That failed BOTH ways: "this drops the final game from the schedule" matched nothing and closed
on an assertion, while a *wrong* defect claim could never be closed at all. Do not guess; answer.

The gate has its own tests, each written against the unfixed script and observed failing first.
There are two harnesses and only one of them runs in CI, so run both before pushing a gate
change:

```bash
bash scripts/test-check-review-threads.sh                 # shell fixtures, not run by CI
make test-unit FILTER="-E 'binary(test_log_scan)'"        # tests/test_log_scan.rs, run by CI
```

`make test-unit FILTER=log_scan` runs 0 tests and exits 4: FILTER is passed to nextest as-is
and no test NAME contains that substring, so the plain form selects nothing while looking like
a pass. `scripts/probe-review-gate-pagination.sh` covers the live oversized-thread path that
fixtures cannot reach. CI state cannot tell you whether a finding was answered.

### "LOAD RELATED" IS NOT A DIAGNOSIS. NEITHER IS "FLAKY", "TIMING", OR "CONTENTION"

**These words describe the absence of an explanation, not an explanation.** They
are what an investigation says when it has stopped. Every one of them has a
measurement attached, and the measurement is cheap, so take it before saying the
word:

| the claim | what must be shown |
|---|---|
| "it was load" | `/proc/loadavg` AND per-process CPU **at the moment of failure** - captured by the failing run, not inferred afterwards |
| "it was slow" | the operation completing at all, with its duration; "it appeared moments later" is worthless if the diagnostic itself provoked the appearance |
| "contention" | a latency distribution that DEGRADES CONTINUOUSLY. Contention produces a spread; a broken path produces two clusters |
| "flaky" | a failure rate, and a mechanism for the failures |

Load produces a spectrum. A broken path produces a step function. That single
test settles most of these arguments for free, and it is one `awk` away from
data you already have.

Observed 2026-08-15, three times in one investigation, all three wrong:

- Claimed the published-port flake was contention. The distribution refuted it:
  **421 requests under 0.1s, ZERO between 0.1s and 4.5s, 8 at the 5s deadline.**
  Perfectly bimodal. The real cause was a purged neighbour entry, a binary state.
- Claimed a box was "quiet" because I had stopped my own work. I had not stopped
  the other tenants (three `claude` sessions and two `codex` processes were
  running), and had never measured. Separately quoted `loadavg 6.43` as evidence
  of CPU load when the visible processes summed to well under one core of a
  64-core box: loadavg counts uninterruptible I/O, so it was mostly btrfs.
- Claimed a restored clone was "merely slow to announce", from a forensics dump
  taken AFTER the failure - a dump whose own probing can create the very entry
  it then reports. The actual error said `neighbour: ""` and `probe: (silence)`
  for a full 5 seconds. Nothing was slow. Something was broken, and a timeout
  increase built on that theory would have hidden it.

**A timeout increase is the most dangerous form of this.** It converts a defect
into latency and ships. Raise a timeout only when you can show the operation
COMPLETING at a measured duration, and say the duration in the commit message.
"It needs more time" without a number is a guess wearing a fix's clothes.

### A FUZZ CATCH IS A LEAD, NOT A REGRESSION TEST

**When the chaos fuzz (or any stochastic harness) finds a defect, the fix is not
done until a DETERMINISTIC test fails on it.** The fuzz found the bug by landing
inside a timing window. It will pass ten, twenty, fifty times before it lands
there again, so leaving it as the guard means the next regression ships and is
discovered by a flake weeks later.

The fuzz's job is DISCOVERY. Something else has to hold the line.

Convert every catch into a test that fails **every run**:

| the catch | what pins it |
|---|---|
| an ordering window (A must happen before B) | a source-level ordering assertion, or an event-log model like `ModelBarrier`/`ModelDiag` in `fc-agent/src/snapshot_network.rs` |
| a state invariant (X must survive Y) | compare X directly across Y, as `snapshot_leaves_the_source_network_untouched` does |
| a race that needs a precise interleaving | a named failpoint case in `test_lifecycle_interleave.rs` (crate `failpoint/`) |
| a constant that two files must agree on | read the other file and assert, as `namespace_neighbour_matches_host_constants` does |

Observed 2026-08-15, twice in one change:

- CI's fuzz failed with `guest 10.0.2.100 never appeared at L2`, while the
  forensics dumped moments later showed that guest `REACHABLE`. The guest was
  not missing, it was LATE: removing the snapshot boundary's link cycle also
  removed the thing that made a restored clone announce itself, so the host's
  namespace had not learned its MAC before verification gave up. The fuzz hit
  that window; `the_clone_announces_itself_before_the_boundary_publishes` now
  fails on the ordering itself, every time.
- The same run's seed had passed **20 consecutive local hunts** on a different
  seed. A stochastic pass count is not evidence about a code path; it is
  evidence about the schedule that seed happens to generate.

**Corollary: do not certify a fix with the fuzz configuration you were already
hunting with.** Run the configuration CI runs (`SEEDS=1 OPS=10` is the default),
and run it enough times to say something. A green hunt on the seed you have been
staring at proves the least interesting thing available.

### A GATE MUST FAIL CLOSED — check your dependencies before you trust your verdict

A check that cannot run must **block**, never pass. Passing is a claim, and a tool that could
not evaluate anything has no basis for making it.

This bit immediately, in the gate written to enforce the rule above. `jq` is not in the CI
container. Every `jq` call failed to stderr, the counts came back empty, and the script printed
`verdict: CLEAR ... exit 0` — waving every PR through *precisely because it could not evaluate
them*. Strictly worse than having no gate, because it looks like one:

```
review threads:  total,  unresolved
verdict: CLEAR — every thread resolved, ...
check-review-threads.sh: line 49: jq: command not found
```

Any script that renders a verdict must begin by proving it can:
```bash
for tool in jq gh; do
  command -v "$tool" >/dev/null 2>&1 || { echo "BLOCKED: '$tool' missing" >&2; exit 2; }
done
```
And its tests must run **where CI runs it**, not only on a dev box that happens to have the
tooling. A green unit test on your laptop says nothing about the container.

### HOW TO GET CI LOGS — there is always a way; never report "no logs available"

"The logs aren't available yet" is almost always a tooling mistake, not a fact. Two independent
routes, in order of preference:

**1. Per-job API — works even while the RUN is still in progress.**
```bash
JOB=$(gh api repos/{o}/{r}/commits/<sha>/check-runs \
       --jq '.check_runs[] | select(.conclusion=="failure") | .id' | head -1)
gh api --allow-escape-sequences repos/{o}/{r}/actions/jobs/$JOB/logs > job.log
sed -i 's/\x1b\[[0-9;]*m//g' job.log
```
`--allow-escape-sequences` is **mandatory**: job logs contain ANSI, and without it `gh api`
writes nothing to stdout and puts the reason **only on stderr** — so `> job.log` yields an
empty file from a command that looks like it succeeded. That empty file is what makes people
announce there are no logs.

Note `gh run view --log` refuses while the RUN is in progress even for jobs that finished long
ago. Do not wait for the run; use the per-job API above.

**2. SSH to the self-hosted runner — it has the checkout AND the environment.**
```bash
gh api repos/{o}/{r}/actions/runners --jq '.runners[] | "\(.name)\t\(.status)\t\(.busy)"'
# names are runner-i-<instance-id>; get IPs read-only:
aws ec2 describe-instances --instance-ids i-... \
  --query 'Reservations[].Instances[].{id:InstanceId,pub:PublicIpAddress,arch:Architecture}' --output text
ssh -i ~/.ssh/runner_key ubuntu@<public-ip>
# the CI tree, exactly as the job saw it (merge commit of PR head into base):
cd /opt/actions-runner/_work/fcvm/fcvm/fcvm && sudo git log --oneline -1
```
This is how a `cargo fmt --check` failure was diagnosed in one command after the API route had
been (wrongly) given up on. `_diag/Worker_*.log` is runner METADATA — step output is not there;
either use route 1 or re-run the failing command in that checkout.

**Check `busy` first and leave a busy runner alone** — it is executing someone's job, and a
build you start competes for its cargo cache and disk.

### "It is too big / slow / expensive to test" is almost always false

That excuse is how the worst bugs stay uncovered, because expensive-to-reach paths are exactly
where nobody looks. Find the cheap equivalent:

- **Large files → sparse files.** The FUSE `remap_file_range` u32 truncation
  (`kernel/patches/0001-fuse-add-remap_file_range-support.patch`) only bites above 4 GiB,
  because `fuse_write_out.size` is a `u32` and the client saturates it — the destination inode
  records ~4 GiB and later guest reads come back short. Sounds like it needs a 4 GiB fixture.
  It does not: a sparse file costs no real blocks and on btrfs the reflink is O(1).
  `truncate -s 5G` + FICLONE reproduces it for free.
- **Slow timeouts → inject the signal.** Use the failpoint harness (`make fuzz`, `FAILPOINT`
  specs) instead of waiting out a real timeout.
- **Rare races → make the interleaving deterministic.** A seeded schedule beats hoping.
- **Huge memory → test the arithmetic.** Feed the boundary value (`u32::MAX`, `pid_max`, a
  9-digit `pid_start_time`) to the function directly rather than provisioning the machine that
  would produce it naturally.
- **Multi-hour soak → assert the invariant, not the duration.** If a leak takes 6 hours to be
  visible, count the resource instead of watching the clock.

If after genuinely trying you cannot make it cheap, say so **in the test file**, with what it
would take — never only in a commit message, where the next reader will not find it.

## WHAT CI CAPTURES WHEN SOMETHING FAILS

The rule behind all of it: **a failure must carry the evidence needed to attribute it.**
Every unattributable failure this repo has chased ended the same way, with the state gone by
the time anyone looked, and the argument settled by whoever sounded most confident.

Host side, captured today:

| What | Where | Why it is there |
|---|---|---|
| `sar -q` / `sar -u`, whole day | `host-load.log` artifact | sysstat already runs on every runner and nothing read it. 10-minute samples, so it answers "was the box busy", not "at this millisecond" |
| `pidstat -u -h 30` during the suite | `pidstat.log` artifact | `sar` is system-wide and the post-step snapshot is taken after the suite ends, so neither can say WHICH process consumed the host at the moment of a timeout |
| `/proc/loadavg` inline in the readiness error | the error text itself | so "the box was busy" is checkable in the message, without fetching anything |
| filtered `dmesg` | `dmesg-filtered.log` artifact | host OOM, KVM, page-fault signatures |
| D-state watchdog | live step log | prints nothing when healthy; an ephemeral runner dies with its artifacts, so the live log is the only channel that survives |

Guest side, pushed by fc-agent (`fc-agent/src/vitals.rs`):

| What | When | Why that field |
|---|---|---|
| `MemAvailable`, `Committed_AS` | every 10s, and in full at failure sites | a 1024 MiB guest can fail a fork or an mmap with nothing in dmesg |
| `pty/nr` vs `pty/max` | same | conmon allocates a PTY per `-t` exec; this is the authoritative free count |
| `statvfs` of `/run` | same | rootless podman's runroot is `/run/user/<uid>/containers`; ENOSPC there means conmon could not create its socket or exit file and therefore wrote NOTHING, which is issue #841's exact signature |
| `oom_kill` from `/proc/vmstat` | same | monotonic, cannot wrap, unlike the 128 KiB printk ring |
| cgroup `pids.current` / `pids.max` | same | the pids controller rejects forks with no message the caller sees |
| which threads are runnable or blocked, the vsock-named workers' state and stack, virtio interrupt totals, per-CPU ticks | once a second while runnable plus blocked threads reach three per CPU (six at least), every 10s after 30s of that | the exec stalls of #938 read 12 to 18 runnable for 20 s and the 10s line could not name them; exec cannot reach a guest in that state |

**Where the pile-up lines go, and why not all to the console.** A console byte is an exit to the
VMM: 4 us in an L1 guest, 33 us in L2, about 2.2 ms in L3 (2048 bytes to `ttyS0`: 0.009 s,
0.068 s; L3 from a trace). A 420 byte line every second is free in L1 and a second of CPU 0 per
line in L3, where every device interrupt also lands. The sampler printed that line once a second
for the 30 s it reported on, so in L3 it held CPU 0 in the UART and sustained the pile-up it
was reporting: 14.8 KB in 34 s, with fc-agent's boot plan retry error (a kilobyte every 500 ms)
beside it, and L3's kernel calling CPU 0 stuck for 21 to 57 s (#2250). L3's FUSE mount
timeout is not this: it happens at the same rate with the burst gone. So (`vitals::PileupOut`):

- the first line of a pile-up goes to the serial console, as does the on-failure `VITALS` block:
  a host whose vsock is down still gets them;
- the lines after it go to the host on the output connection, where fcvm logs them at DEBUG under
  `guest-vitals` (outside `fcvm`, like the console's own targets);
- when that connection is not up (before the boot plan, a TTY VM), they go to the console no
  sooner than a second and ten times what the last line took to leave the tty, with a count of
  the lines not printed.

The boot plan retry prints its error in full once, then a count line every 10 s
(`bootplan::RetryLog`). The 10 s line still goes to the console. **A diagnostic that costs the
resource it measures sustains what it reports: price it at the deepest level it runs at.**

**It is PUSHED, never pulled, and that is not a style choice.** The obvious design is to run
`fcvm exec --pid P --vm -- sh -c '...'` from the host at the failure site. That cannot work for
the cases it exists for: serving an exec makes fc-agent FORK, so a guest out of pids or threads
fails the collection for the same reason it failed the operation. It also cannot reach a VM
whose fcvm already exited, an L2 guest, or a test nextest killed. Everything in `vitals.rs` is
`read`/`readdir`/`statvfs` from an already-running process, so it still answers when the guest
can no longer create one.

Routing is by prefix and it is load-bearing (`console_line_is_important` in `src/utils.rs`
classifies console lines for both backends, and checks this prefix before anything else, because
a pile-up line can name a thread called `fc-agent`): `[fcvm-vitals]` is DEBUG, so the 10s sampler lands in the per-VM file and NOT the job log, which
is what lets it run for every VM without flooding a runner. The pile-up lines that reach fcvm on the
output connection are DEBUG under `guest-vitals` for the same reason. `[fc-agent] VITALS` is INFO, so the
on-failure block also reaches the test's captured output. fc-agent's lines go under `fcvm::console`
(INFO, and WARN for its `ERROR`, `FATAL`, `WARNING` and `Error:` lines, which fcvm's default `warn`
filter then shows: a restore that failed closed in the guest used to leave only the host's
"connection closed without a frame" there, #1080), so RUST_LOG=fcvm=info keeps them; every other console line stays at DEBUG under
the console's own `firecracker` or `cloud-hypervisor` target, outside `fcvm`, so RUST_LOG=fcvm=debug
does not pull kernel messages and vitals samples into a job log (#1104). A guest kernel crash headline (panic,
Oops, BUG, a WARN, a stalled CPU, task or RCU, an OOM kill) is WARN under `fcvm::guest`, apart
from the console's own targets, so it survives fcvm's default
filter and RUST_LOG=fcvm=info: a guest that panics leaves
nothing else that says why (on x86 Firecracker logs only `Unexpected exit reason on vcpu run:
Shutdown`; on arm64 the guest resets through PSCI).

A restore's progress lines are not console lines. Every byte on the 8250 is an MMIO write the
VMM handles in userspace, and a restore printed about 2.7 KB. From the snapshot boundary until
10 s later, fc-agent's console writer (`fc-agent/src/console.rs`, "Restore log") holds
fc-agent's own lines that name no failure and sends them on the output vsock connection once
the host has acknowledged the restore. fcvm logs them under `fcvm::agent` at INFO, each with
`logged=`, the guest's clock when the line was logged, which is earlier than the log line's own
timestamp. One console line, `[fc-agent] restore: N progress lines queued for the host over vsock`,
is then the only fc-agent line a restore puts on the serial console, and the proof that the
restored console works (the dead-serial check counts it; `tests/test_serial_console.rs` reads
any `fcvm::console: [fc-agent]` line as that proof, because a restore that falls back puts its
progress lines there). fc-agent does this only for a host whose restore document carries
`agent-log` (`RestoreIdentity::write_into`): an fcvm older than the stream would print the
lines as the container's stderr. The console still gets everything held so far, each
line ending in `held_ms=`, as soon as fc-agent logs an `ERROR`, `FATAL`, `WARNING`, `Error:` or
`VITALS` line or anything that is not its own line (a panic, a child's output, a failpoint),
when the 10 s pass without an acknowledgement and an output connection made after the
restore's reconnect request, when that reconnect fails, and when the output connection is
shut down because the container exited. A guest that
stops running inside those 10 s without such a line leaves no fc-agent line of the restore;
the host has no acknowledgement for it. `[fcvm-vitals]` samples always go to the console.

Rules learned the hard way, each from a check that could not fire:

- **Never conclude "no OOM" from a job log.** A job log keeps no guest console line but a crash
  headline and fc-agent's own lines: the console's `firecracker` target, where kernel messages
  and vitals samples go, is outside `fcvm`, so a filter on fcvm's targets drops them. Lines below the guest's console level (4, between early boot
  and the poweroff) never reach the console, console output can be lost or run into another line,
  and host `dmesg` only reaches an artifact. Measured: `grep -c "DEBUG firecracker"` on a
  259,570-line job log returns 0. Render resource verdicts against `/tmp/fcvm-test-logs/*`, and
  fail closed when the artifact is missing.
- **Prefer `/proc/vmstat`'s `oom_kill` to dmesg.** It is monotonic and cannot wrap. The guest's
  printk ring is 128 KiB (`CONFIG_LOG_BUF_SHIFT=17`) and a chatty boot does wrap it, so a
  dmesg-only OOM check intermittently cannot fire.
- **Never `statvfs` a path you have not proved is local.** On a wedged FUSE mount it parks in
  uninterruptible sleep and no timeout can cancel it, turning a diagnostic into a second hang.
  Read `/proc/self/mountinfo` first and skip anything that is not tmpfs/ext4/btrfs/xfs.
- **Never read `/proc/<pid>/cmdline` in a wedge scan.** It faults the target's mm and hangs on
  exactly the processes you are trying to inspect.
- **A collector that cannot run must say so.** Silence from a diagnostic is indistinguishable
  from a clean result, which is the same bug as a gate printing CLEAN because `jq` was missing.

## HOW TO INVESTIGATE A TIMEOUT

A deadline miss says one thing only: the answer did not arrive in time. It does NOT say the
peer was slow, and it never says the box was busy. Work the list in order; each step is a
measurement, and any of them can end the investigation.

1. **Get the load, do not assume it.** Every runner runs sysstat, so the record already
   exists: `sar -q -f /var/log/sysstat/sa<DD> -s HH:MM:00 -e HH:MM:00` for load average and
   run queue, `sar -u` for idle/steal. CI captures both (`Capture host load record`) and the
   readiness error embeds `/proc/loadavg` inline. Run 31906708922 was **95.1% idle, run queue
   1, 0% steal** at the failing sample -- every "the box was busy" sentence written about it
   was false, and checkable in one command.
2. **Compare against the healthy distribution, not against the deadline.** Pull the same
   measurement from a passing run. Healthy readiness there was **84ms** against a 5s deadline.
   Two orders of magnitude is a different state, not a slow tail, and it rules out "just raise
   the timeout" without further argument. Log the duration on SUCCESS so this comparison is
   always available (`readiness_ms`).
3. **Prove the waiter actually ran.** Count its per-round log lines across the window. Zero
   rounds in 5s means the loop never iterated, so every field in its error message is a
   default, not an observation -- `neighbour: ""` meant "never queried", not "no entry".
   A check that reports on work it never did is the same fail-open bug as a gate that passes
   because `jq` was missing.
4. **Look for evidence that contradicts the error text.** The same forensics that said the
   guest never answered also held a TIME-WAIT socket to that guest and a REACHABLE neighbour
   entry: the guest had answered. When the error and the artifacts disagree, the error is
   wrong.
5. **Bound every attempt, not just the total.** One subprocess that never returns will eat an
   entire budget and produce a message blaming the peer. Wrap each attempt
   (`GUEST_PROBE_ATTEMPT_BUDGET`) and count abandonments in the error. Do not trust a
   subprocess to honour a budget you handed it -- the probe already ran `timeout(1) bash` and
   still hung the caller.
6. **Kill hypotheses with an experiment, cheaply.** "netns churn stalls nsenter" sounded
   right; 16 churners moved nsenter from 9ms to 18ms max, so it was wrong and cost 60s to
   find out. A two-arm measurement beats a paragraph of reasoning.

Raising a timeout is a valid fix only after step 2 shows the healthy distribution genuinely
crowds the deadline. Otherwise it hides the defect and buys a slower failure.

## STACKED PRs BY DEFAULT

**All work goes in stacked PRs.** Each new PR should be based on the previous one, not main.

```
main → PR#55 → PR#56 → PR#57  (correct)
main → PR#55, main → PR#56    (wrong - parallel branches)
```

Only branch directly from main when explicitly starting independent work.

**When base PR merges:** Your branch's merge-base with main shifts automatically. The delta shown in your PR will only be your commits (base PR's commits are now in main). Merge conflicts can arise if main got other commits touching the same files.

**CRITICAL: Verify base update before merging dependent PRs:**
```bash
# After PR #1 merges, WAIT and verify PR #2's base changed to main
gh pr view 2 --json baseRefName
# Must show: {"baseRefName":"main"}
# If it still shows the old branch name, DO NOT MERGE - wait or manually update
```

**Why this matters:** If you merge PR #2 while its base is still the old branch (not main), the commits go into the orphaned branch and never reach main. You'll lose your changes.

**PR description:** Always note `**Stacked on:** <base-branch> (PR #N)` so reviewers understand the dependency.

### A STACKED PR MUST ACTUALLY RUN CI — "no failures" is not "it ran"

**A `pull_request:` trigger's `branches:` filter matches the PR's BASE branch.** So
`branches: [main]` silently skips the whole workflow for every stacked PR — the exact PRs this
section tells you to open. GitHub then shows a check set containing whatever *other* workflows
did fire (here: `safety-check`), with zero failures. It looks green. Nothing ran.

Observed 2026-08-08: #752 (base `kernel-7.0.14`) was merged on a "no failures" reading. Its
head sha had **zero** runs of `lint`, `packaging`, `host`, `host-root`, `container` — the only
non-skipped check was `safety-check`. It carried three rustfmt violations that surfaced the
moment the change reached a PR whose base *was* main.

**Before treating any PR as green, prove the checks EXIST, then that they passed:**
```bash
SHA=$(gh api repos/{o}/{r}/pulls/<N> --jq .head.sha)
gh api --paginate repos/{o}/{r}/commits/$SHA/check-runs \
  --jq '.check_runs[] | select(.conclusion != "skipped") | "\(.name)\t\(.conclusion)"' | sort -u
# --paginate is not optional: the first page holds 30 runs, so on a busy commit a required
# job can be absent from the output while present on the PR — the check-EXISTS assertion
# below then fails for a job that is actually there, or worse, passes for one that is not.
# An expected job missing from this list is a FAILURE to verify, not a pass.
```
Any monitor, gate, or script that renders a verdict from `statusCheckRollup` must assert the
required jobs are **present**. Counting failures and finding none is the fail-open form of the
same bug as `jq: command not found` printing `verdict: CLEAR`, and as a `CodeRabbit  pass` that
means the reviewer never started.

Enforcement: `tests/test_ci_workflow_coverage.rs` fails if `ci.yml` reintroduces a
`branches:`/`branches-ignore:` filter on `pull_request`, or if a gating job leaves that file.

### CI runs on the top of a stack, not on every layer

A draft PR runs no tests, and neither does a PR that another open PR from this repository is
stacked on (`scripts/ci-pr-scope.sh`), when that other PR is not a draft and its head contains
this one's. A draft tests nothing, so a ready PR under a draft runs the matrix itself, and so
does one whose child's draft state cannot be read. Their run ends in a check named
**`Summary (deferred)`**, never `Summary`, so it can never be read as a pass. Push the stack as
drafts and mark every layer ready back to back. A layer whose run starts while the PR above it
is still a draft runs the matrix itself and nothing cancels that run, so flips spaced apart
from the bottom up can cost one run per layer on the self-hosted fleet; from the tip down they
cannot. The top PR's run tests every layer: its `changes` job classifies the whole stack's diff against
`main`, not only the top PR's files, so a docs-only top cannot skip the matrix for code changed
lower down.

Every pull request run states what it showed as a **`ci/pool`** commit status (the `Pool status`
job, `scripts/ci-pool/ci_pool.py mark`). A run that tested nothing puts `pending` on its head. A
run that passed puts `success`, naming the run, on its head and on each lower PR's head that is
an ancestor of the tested head. A run that failed puts `failure` on its own head only. A PR is
tested when its current head carries `ci/pool` success; `Summary (deferred)` alone means nothing
ran for it, and its `ci/pool` status then reads `pending`.

When the top is red, `python3 scripts/ci-pool/ci_pool.py bisect --of <PR>` reads the runs on every
layer's head and prints the next step (run the failed jobs again once, run the failing lanes on a
lower layer, or the first failing prefix); `--go` takes it. See `docs/ci-pool.md`.

A lower PR defers only to a child whose head already contains its new head. Push every
updated layer of a stack in one command (`git push origin layer-1 layer-2 layer-3`): a lower
layer pushed on its own starts its run before its child holds the new commit, and that run
tests in full.

To bisect a failure on the top, run one layer on its own:
`gh workflow run ci.yml --ref <layer-branch>` (a dispatch run tests the full matrix), or only the
lanes that failed: `-f lanes='Host-arm64 Container-arm64'`, by exact job name (a name that is not
a lane fails the run's `Skip Check` job). Also run it
when the top PR is closed and a lower PR becomes the top, since nothing re-triggers its CI.

Which self-hosted lanes a run takes, and which lanes a push to `main` may skip because an
earlier run proved them for the same tree, is decided by `scripts/ci-pool/ci_pool.py plan`
(`docs/ci-pool.md`, "What main runs after a landing"). A landing that changes the workflow, the
Makefile or a script proves none of `main`'s lanes, so they all run there.
Of two lanes whose failures come together only one runs (same page, "Lanes that fail together").
`Host-Root-x64-SnapshotDisabled` and `Container-x64` run only on a dispatch and after a kernel
build: name them in `lanes` when a change is about them.

Enforcement: `scripts/test-ci-stack-scope.py` (`make test-ci-scope`, run by the `actionlint`
job) drives both scripts against a fake `gh` and evaluates every job's `if:` for a deferred run.

## Fresh Bare-Metal Box Quickstart

Bring up a new ARM (or x86) KVM-capable box to building-and-benching in ~20 minutes.
The ordering below matters; each step's trap is noted inline.

```bash
# 1. KVM access (new login session required after; a live ssh master keeps old groups)
sudo usermod -aG kvm $USER

# 1b. Unprivileged user namespaces. Ubuntu 24.04 ships
#     kernel.apparmor_restrict_unprivileged_userns=1, which makes rootless
#     podman and skopeo fail: `unshare -U -r true` reports "write failed
#     /proc/self/uid_map: Operation not permitted" and the first image export
#     dies with "Error during unshare(...): Operation not permitted". Every
#     long-lived fcvm box gets this from terraform (dev-user-data.tf), so the
#     requirement was invisible to anyone following these steps by hand.
#
#     THIS IS FOR A DEDICATED fcvm OR CI BOX, and host isolation is the
#     precondition for the whole quickstart. The two settings are host-wide:
#     they let ANY local user create a user namespace and hold root inside it,
#     which is what AppArmor's restriction exists to withhold, and they widen
#     the kernel surface an unprivileged local account can reach (every
#     CAP_SYS_ADMIN-gated interface a namespace makes available, and the
#     userns-reachable bug classes behind them). On a box other people log in
#     to, that is a boundary you are removing for them too. fcvm cannot run
#     rootless without it, so the answer for a shared host is a separate box,
#     not a narrower sysctl.
#
#     net.ipv4.ping_group_range lets every group open unprivileged ping
#     sockets (IPv6 included), which the TUN forwarder sends a guest's echo
#     requests through. The kernel default, "1 0", allows no group: fcvm logs
#     "this host refuses unprivileged ping sockets" and
#     test_tun_stack_reaches_host_loopback_through_the_gateway fails with
#     `ping 10.0.2.2: "PING-FAILED"`. ci.yml sets the same range on every
#     runner (lines 1028, 1388 and 1659). It is host-wide too: any local user
#     can then send ICMP echo requests without a raw socket.
sudo tee /etc/sysctl.d/99-fcvm.conf >/dev/null <<'SYSCTL'
kernel.unprivileged_userns_clone=1
kernel.apparmor_restrict_unprivileged_userns=0
net.ipv4.ping_group_range=0 2147483647
SYSCTL
sudo sysctl -p /etc/sysctl.d/99-fcvm.conf

# 1c. AllowOther mounts. Without user_allow_other, fuse-pipe falls back to
#     SessionACL::Owner (fuse-pipe/src/client/mount.rs) and
#     `make test-unit` fails on fuse-pipe::test_allow_other
#     test_allow_other_with_fuse_conf, "Test requires user_allow_other in
#     /etc/fuse.conf". CI and both test Containerfiles set it, so only a
#     hand-built box is missing it.
#
#     This is also host-wide: it lets any local user mount a FUSE filesystem
#     other UIDs can read, which is the point here (pjdfstest switches uid
#     across a fuse-pipe mount) and is another reason step 1b's dedicated box
#     is the precondition.
#
#     The guard matches the directive and nothing else, because that is what
#     fuse-pipe accepts (`l.trim() == "user_allow_other"`, mount.rs). A prefix
#     match calls `user_allow_other # comment` configured while every mount
#     still takes SessionACL::Owner and the test above keeps failing.
grep -Eq '^[[:space:]]*user_allow_other[[:space:]]*$' /etc/fuse.conf || echo user_allow_other | sudo tee -a /etc/fuse.conf

# 2. Packages (Ubuntu 24.04). btrfs-progs is needed by the very next step;
#    bc/bison/flex/libelf-dev are the kernel fallback build's dependencies, as is
#    dwarves (pahole, which generates every kernel's BTF):
#    setup builds a kernel locally whenever a profile's release artifact is
#    absent, and a fresh box hits that path. libseccomp-dev is the firecracker
#    fork's: setup builds it from source and the link fails with
#    "cannot find -lseccomp" without the headers. debhelper, libdw-dev, rsync,
#    kmod, cpio and patch are `make install-host-kernel`'s (bindeb-pkg); that
#    target checks them, and 40 GiB free in its build directory, before it
#    compiles anything (scripts/check-host-kernel-build.sh), and builds on
#    /mnt/fcvm-btrfs when /tmp is on the root disk. iperf3 and nfs-kernel-server
#    are the nested tests': the network ones start an iperf3 server on the host,
#    the NFS ones export through the host's NFS server, and without them both
#    fail in under 2 s with "No such file or directory". strace is
#    tests/test_start_dir_reads.rs's: it reads a start's directory listings from
#    strace's log, and its tests fail without it.
#    Two unit-test needs come with Ubuntu and not with every distribution
#    (#2605): dpkg-deb, which src/setup/kernel.rs's stored-package tests run
#    (Fedora and EPEL package: dpkg), and gcc's AddressSanitizer and
#    UndefinedBehaviorSanitizer runtimes, which tests/test_kernel_patch_
#    invariants.rs links its C harnesses with (build-essential pulls them in
#    through libgcc-N-dev; Fedora, CentOS Stream and RHEL: libasan libubsan).
#    Each of those tests fails at once naming the package when it is missing.
sudo apt-get install -y build-essential git jq qemu-utils busybox-static \
    pkg-config libssl-dev clang make podman skopeo uidmap slirp4netns fuse3 passt \
    btrfs-progs bc bison flex dwarves libelf-dev libseccomp-dev \
    debhelper libdw-dev rsync kmod cpio patch iperf3 nfs-kernel-server strace

# 3. Fast local storage. Instance-store NVMe is WIPED by a cloud stop/start —
#    put /mnt/fcvm-btrfs on it (rebuildable cache), keep sources on the durable
#    root. NEVER hardcode device names: the EBS/root disk is also an nvme
#    device and its number is NOT stable across boxes (this box's root is
#    nvme2n1). The guard below refuses to run mkfs rather than printing a
#    warning and formatting anyway, because the failure mode is a destroyed
#    operating system disk.
ROOT_DISK=$(lsblk -no PKNAME "$(findmnt -no SOURCE /)")
mapfile -t STORE_DEVS < <(lsblk -dno NAME,MODEL | awk '/Instance Storage/ {print "/dev/"$1}')
printf 'root=/dev/%s  store=%s\n' "$ROOT_DISK" "${STORE_DEVS[*]:-<none>}"
[ "${#STORE_DEVS[@]}" -gt 0 ] || { echo "no instance-store devices; do NOT format anything"; return 2>/dev/null || exit 1; }
for dev in "${STORE_DEVS[@]}"; do
  [ "$dev" != "/dev/$ROOT_DISK" ] || { echo "REFUSING: $dev backs /"; return 2>/dev/null || exit 1; }
done
sudo mkfs.btrfs -f -d raid0 -m raid0 "${STORE_DEVS[@]}"
sudo mkdir -p /mnt/fcvm-btrfs && sudo mount "${STORE_DEVS[0]}" /mnt/fcvm-btrfs
sudo chown $USER:$USER /mnt/fcvm-btrfs

# 4. Rootless UFFD (snapshot restores). The device is 0600 root by default,
#    so every rootless clone restore fails with "Error accessing
#    /dev/userfaultfd: Permission denied" until this runs (CI does the same):
[ -e /dev/userfaultfd ] || sudo mknod /dev/userfaultfd c 10 126
sudo chmod 666 /dev/userfaultfd
sudo sysctl -w vm.unprivileged_userfaultfd=1

# 5. Rust. If ~/.cargo is a dangling symlink left from a wiped NVMe (make
#    check-disk moves it there), recreate the target first: mkdir -p /mnt/fcvm-btrfs/cargo
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y

# 6. Sources on the DURABLE disk. Cargo.toml pins the FUSE forks by commit; sibling
#    checkouts are for local dependency development and container mounts.
mkdir -p ~/src && cd ~/src
git clone https://github.com/ejc3/fcvm.git
git clone https://github.com/ejc3/fuse-backend-rs.git
git clone https://github.com/ejc3/fuser.git

# 7. Build + full setup (downloads released kernels, builds pasta + the
#    firecracker fork, creates the rootfs; ~10 min on 64 cores when the kernel
#    releases exist, plus a local kernel build when one does not). Setup also
#    builds the static libseccomp pinned in [libseccomp] for the Firecracker
#    build to link, into the assets directory; nothing is installed on the host.
cd ~/src/fcvm && make build && make setup-fcvm

# 8. VM states on tmpfs. `make setup-default`, and `make setup-fcvm` through it, ends
#    with `sudo fcvm setup --runtime-dir`, which makes /run/fcvm-<uid> and
#    /etc/tmpfiles.d/fcvm-<uid>.conf, the rule that makes it at every boot (remove that
#    file to undo). Without it a user's VM states are kept in the data directory on the
#    store, and the first start of each boot logs a WARN saying so. On one
#    c9gd.metal-48xl boot, two bursts of 2000 File restores at concurrency 512 started at
#    613 and 609 clones/s with the states on btrfs, against 1005 and 1011 clones/s on
#    tmpfs; agent-to-healthy p50 was 22.8 and 22.4 ms against 2.6 and 2.4 ms. It takes
#    effect for a data directory at its first start after the next boot, or at once on a
#    box that has started no VM yet. Setup run outside make does it with:
sudo ./target/release/fcvm setup --runtime-dir
```

Run everything as the unprivileged user; `make` shells out to sudo exactly where
root is needed. `sudo fcvm setup` also works — builds drop back to the invoking
user and store entries are handed back to them (see src/setup/mod.rs) — but the
rootless path is the default one CI exercises.

Sanity check the result before benching:

```bash
make test-root FILTER=sanity
```

## Sending Email

Use `aws ses send-email --region us-east-1` (recipient must be verified in SES sandbox).

## UNDERSTAND BRANCH CHAINS

**ALWAYS fetch before investigating branches:**
```bash
git fetch origin
```
Branches may already be merged on remote. Don't waste time on stale local state.

**Run before starting work, committing, or opening PRs:**

```bash
git log --oneline --graph --all --decorate | head -120
```

Shows which branch you're on and what it's based on.

**Don't confuse local vs remote:** After rebasing locally, `origin/<branch>` shows the old history until you force-push. They're the same branch at different points in time.

## fc-agent is a MUSL BINARY: check it against musl, not the host target

`cargo check -p fc-agent` builds for the host's glibc target and proves
nothing about the binary that actually ships in the guest, which `make build`
cross-compiles for `*-unknown-linux-musl`. The two libcs disagree on real
signatures: `ioctl`'s request argument is `i32` on musl and `c_ulong` on
glibc, so an ioctl call that compiles cleanly on the host fails the guest
build with a type error. A host-only check let exactly that reach CI, where
it broke every job that builds the guest agent.

Before believing fc-agent compiles:

```bash
cargo check -p fc-agent --target x86_64-unknown-linux-musl
cargo check -p fc-agent --target aarch64-unknown-linux-musl
```

Or just run `make build`, which does the real thing. When calling libc from
fc-agent, prefer `as _` over a named integer type on any argument whose width
or signedness the libc chooses.

## ALWAYS USE THE MAKEFILE

**Never run raw cargo/podman commands. Use make targets.**

```bash
# CORRECT
make test-root FILTER=sanity
make setup-fcvm
make build

# WRONG - bypasses setup, env vars, correct flags
cargo test ...
sudo cargo test ...
./target/release/fcvm setup
```

If the Makefile is missing a target or broken, **fix the Makefile** - don't work around it.

### Never share `CARGO_TARGET_DIR` across worktrees

The Makefile owns Cargo target routing. It sets `CARGO_TARGET_DIR=target`, and
`cargo-target-link` maps that path to a directory unique to the current worktree. The obsolete
shell-profile export of `/mnt/fcvm-btrfs/cargo-target` was removed; do not restore it or export
any other target directory shared by multiple worktrees. Two worktrees building the same
package can produce the same test-binary path, so a shared target lets Cargo consider a sibling
worktree's binary fresh and run code from the wrong checkout.

Observed 2026-08-08 while verifying two stacked PRs: `cargo test --test
test_ci_workflow_coverage` in worktree A printed a test that exists **only in worktree B** and
silently omitted the one under test:

```
Running .../cargo-target/debug/deps/test_ci_workflow_coverage-113926a94ccc9fad
test gh_existence_probes_do_not_discard_their_error ... ok    <- not on this branch
test result: ok. 4 passed                                     <- summary_fails never ran
```

Red/green verification is worthless under these conditions: "it went red" and "it went green"
may both be reports about code you are not editing. Use the appropriate Make target. Before
believing a result, confirm `readlink -f target` resolves to this worktree's unique target
directory and the `Running` line of the test binary points beneath it (`.../deps/<binary>` before
Cargo 1.100, `.../build/<package>/<hash>/out/<binary>` from 1.100 on).

In CI the path also carries the trust class of the run (`scripts/ci-trust-class.sh`):
`-ci-pr` for pull_request events and for anything not on main, `-ci-main` for pushes,
dispatches, schedules and workflow runs on main. A runner's checkout is the same for every job, so
without the class a pull_request job's build output was linked by the next main job (#2223).
Each class keeps its own warm directory. The ghcr layer cache is pushed only outside the `pr` class
(`CACHE_TO_FLAG`). Tests: `a_pull_request_job_and_a_main_job_never_share_a_target_directory`,
`the_local_fallback_target_is_not_reused_across_trust_classes`,
`a_pull_request_run_does_not_push_the_container_layer_cache`.

### Chromium bench harness is make-driven (bench/chromium)

Drive every bench phase through make — the dependency graph lives in the
Makefile, so half-set-up boxes fail at `make` time instead of mid-golden
(2026-08-13: two goldens died at runtime, first on a missing fcvm binary,
then on "Custom firecracker not found", because a hand-rolled runner called
`reqbench.sh` directly):

| Target | Deps | Knobs (command-line vars; make exports them) |
|--------|------|----------------------------------------------|
| `bench-chromium-request-build` | `build` | container image only |
| `bench-chromium-request-golden` | `bench-chromium-request-build` + `setup-default` | `TAG=`, `HUGEPAGES=1`, `NETMODE=`, `CPU=`, `MEM=`, `GUEST_ENV=` (own `TAG=`), `GUEST_THP=` (default `never`; empty for the guest kernel's mode) |
| `bench-chromium-request-verify` | none (sealed bundle) | `TAG=` |
| `bench-chromium-request-run` | none (sealed bundle) | `TAG=`, `BACKEND=`, `UFFD_MODE=`, `UFFD_PREFETCH=`, `REPS=`, `WARMUP=`, `ARMS=`, `RESOLVE_POLL_MS=`, `RESULTS=` |
| `bench-chromium-request-diag` | none (sealed bundle) | `TAG=`, `BACKEND=`, `UFFD_MODE=`, `DIAG_URLS=`, `DIAG_REPS=` (default 3), `DIAG_EXPECT_IPS=`, `DIAG_MAX_LOAD_MS=`, `RESULTS=`. The serve always runs with `--uffd-prefetch off`, and `UFFD_PREFETCH=` set to anything but `off` is refused |
| `bench-webkit-request-diag` | none (sealed bundle) | the diag knobs above except `DIAG_EXPECT_IPS=` (refused); the recipe sets `ENGINE=webkit`, default `TAG=cb-req-webkit` |
| `bench-chromium-request-all` | `build` + `setup-default` | the build, golden, verify and run knobs above, one seal. It runs no diag phase, and it defaults `SETTLE_WAIT_SECS=120`, so the run's quiet gate re-samples for up to 120 s before it refuses |
| `bench-chromium-hostcdp` | `bench-chromium-request-build` | host-container CDP baseline, no VM; `COMPARISON_LABEL=` (default `standalone`), `CPU_BUDGET=` (default `unlimited`), `CPUS=` (requires `CPU_BUDGET=vm-matched`), `BENCH_RESOLVE_ALL_TO=` |
| `bench-chromium-fault` | `build` + `setup-default` | `FAULT_OUT=` (required), `FAULT_ARGS=` |

- **verify/diag/run and bench-chromium-scale must never gain a `build` dependency.**
  reqbench.sh seals fcvm, fc-agent, the request harness's six sources and the
  scale harness's seven into a hash-bound runtime bundle; the run, and the scale
  run through `reqbench.sh scale`, refuse a golden recorded under a different
  bundle hash, and `analyze-chromium-scale`/`report-chromium-scale` run the
  run's own bundled analyzer and refuse a missing or changed bundle. A rebuild, an
  edit to a sealed file, or a new commit between golden and run invalidates
  the chain: the run also refuses a golden whose recorded source_revision is
  not the current git HEAD. Regolden instead of working around the seal.
  Sealed set: reqbench.{sh,py}, reqanalyze.py, cdpdrive.py, render.py,
  wddrive.py, reqscale.py, reqscale_analyze.py, faulttrace.bt, guardexec.py,
  guardsupervise.py, campaign_summary.py, records.py, fcvm, fc-agent. The Makefile and test files are not sealed:
  uncommitted edits to them do not affect a golden or a run in progress, but
  committing them before the run does.
- Hugepage goldens are part of the snapshot identity: distinct tag, e.g.
  `make bench-chromium-request-golden TAG=cb-req-golden-huge HUGEPAGES=1`
  (the golden grows the pool to 2048x2MB pages and fails closed if the
  kernel cannot deliver them).
- Quiet-box gates: `run` refuses when 1-min load exceeds 2.0 or stray
  fcvm/firecracker processes exist (hostcdp refuses at >= 1.0, faultbench above 1.0).
  Do not start builds — or ANY box-local work, including analysis scripts and
  background agents — while a measured run is in flight; the noop drift gate
  catches the contamination and voids the run (burned twice, 2026-08-13).
- BACKEND=file is refused against a hugepage TAG (fcvm restores those via an
  implicit UFFD server, so the record would be mislabeled). The pool is grown
  to 4 x (guest MiB / 2) pages: at golden time from `MEM=`, and at verify, run
  and diag time from the snapshot's recorded `memory_mib` (falling back to
  `MEM=` only when the snapshot's config.json has no `memory_mib`).
- The diag phase renders each URL `DIAG_REPS` times (default 3), each render
  on its own clone with cdpdrive's `--net-trace`. With `DIAG_EXPECT_IPS=` set,
  it refuses on any remote IP outside that list, on a trace in which no
  request names a remote address, and on any traced http(s) request that
  names no remote address and was not served from cache or a service worker.
  It also refuses on any name that did not resolve, any load event over
  `DIAG_MAX_LOAD_MS=`, any failed render (a record for another URL, not ok,
  written under a non-zero driver exit status, or without a load event
  timing), an unclean clone or serve teardown, or a sealed bundle that
  changed during the phase; `$RESULTS/diag/summary.json` holds the verdict and names the snapshot generation and config it
  diagnosed. WebKit renders carry no trace, so the webkit diag refuses
  `DIAG_EXPECT_IPS=`. `make bench-chromium-corpus` runs it after the golden's
  verify with the corpus URLs, `DIAG_EXPECT_IPS=10.0.2.2` (Chromium only) and
  `DIAG_MAX_LOAD_MS=15000` (overridable), and does not measure when it fails;
  `DIAG_ONLY=1` stops the campaign after golden, verify and diag.
- Structural pin: `MakefileBenchGraph` in bench/chromium/test_reqbench.py
  (`make test-chromium-request`) — it fails if the dependency graph or the
  no-rebuild property of the measured phases regresses.
- Raw records (per-request logs, `analysis.json`, server logs, traces) go to
  `ejc3/fcvm-bench-records`, listed in `results/records-<campaign>.json` by
  `bench/chromium/records.py`; commit only summaries, since
  `test_records_cap.py` fails any committed record over 512 KiB.

## NEVER ROUTE AROUND BUILD PROCESSES

**If a build fails, FIX THE BUILD. Never manually copy files.**

When a kernel, rootfs, or binary doesn't build correctly:
1. Fix the build script
2. Fix the source code
3. Fix the patches

**NEVER:**
- Manually copy files to work around naming issues
- Run build scripts directly instead of through fcvm
- Create symlinks to "fix" path mismatches

If `fcvm setup` produces wrong output, the bug is in fcvm or build.sh. Fix it there.

## Test Helper Functions (tests/common/mod.rs)

| Function | Purpose |
|----------|---------|
| `spawn_fcvm(&args)` | Spawn fcvm process, returns `(child, pid)` |
| `spawn_fcvm_with_logs(&args, name)` | Same + debug log file |
| `poll_health_by_pid(pid, timeout)` | Wait for VM healthy status |
| `poll_health_status_by_pid(pid, expected, timeout)` | Wait for specific health status |
| `poll_health(&child, timeout)` | Wait healthy (checks process exit) |
| `kill_process(pid)` | SIGTERM then SIGKILL if needed |
| `unique_names(prefix)` | Generate unique `(name, clone, snap, serve)` |
| `find_fcvm_binary()` | Locate `./target/release/fcvm` |
| `exec_in_vm(pid, &cmd)` | Run command in VM via exec |
| `exec_in_container(pid, &cmd)` | Run command in container via exec |

## Nested Test Architecture

Tests use `localhost/nested-test` container image built from `Containerfile.nested`.

**Key files:**
- `Containerfile.nested`: Container with fcvm, fc-agent, firecracker-nested, rsync
- `tests/common/mod.rs`: `ensure_nested_image()` auto-builds via podman
- `rootfs-config.toml`: VM rootfs packages (copied into container at `/etc/fcvm/`)

**Package installation locations:**
- Container packages: `Containerfile.nested` apt-get install
- VM rootfs packages: `rootfs-config.toml` [packages] section

Both need rsync for `--disk-dir` to work.

## NO HACKS

**Fix the root cause, not the symptom.** When something fails:
1. Understand WHY it's failing
2. Fix the actual problem
3. Don't hide errors, disable tests, or add workarounds

Examples of hacks to avoid:
- Gating tests behind feature flags to skip failures
- Adding sleeps or retries without understanding the race
- Clearing caches instead of updating tools
- Using `|| true` to ignore errors

## NEVER Parse JSON with Regex

**Always use `jq` to parse JSON.** Never use grep, sed, awk, or string matching on JSON.

```bash
# WRONG
grep '"health_status":"healthy"' output.json

# CORRECT
jq -r '.[] | select(.health_status == "healthy")' output.json
```

## Test Failure Investigation

**Never say "likely" - always find the actual root cause.**

When tests fail in CI or parallel runs:
1. Re-run in isolation to confirm the test itself is correct
2. Root-cause why it failed when run together
3. All tests must pass together
4. If it passes alone but fails in parallel, find and fix the race condition

## Debugging Test Hangs

**When a test hangs, look at what it's ACTUALLY DOING - don't blame "stale processes".**

```bash
# WRONG approach: blindly killing "old" processes
ps aux | grep fcvm   # "I see old processes, they must be blocking!"
sudo pkill -9 fcvm   # "Fixed it!" (No, you didn't debug anything)

# CORRECT approach: understand what the test is doing
ps aux | grep -E "fcvm|script|cat"
# See: script -q -c ./target/release/fcvm exec --pid 1083915 -t -- cat
# The test is running `cat` in TTY mode - it's waiting for input!
# The bug is in the test, not "stale processes"
```

**Common causes of hanging tests:**
- Command waiting for stdin (like `cat` without EOF signal)
- Missing Ctrl+D (0x04) in TTY mode tests
- Blocking reads without timeout
- Deadlocks in async code

**The process list tells you EXACTLY what's happening.** Read it.

## Overview
fcvm is a hypervisor-agnostic VM manager for running Podman containers in lightweight microVMs. It drives two backends behind a pluggable `Hypervisor` trait — Firecracker (default) and Cloud Hypervisor — selected via `--hypervisor firecracker|cloud-hypervisor`. This document tracks implementation findings and decisions.

## Nested Virtualization

fcvm supports running inside another fcvm VM using ARM64 FEAT_NV2.
Recursive nesting (Host → L1 → L2 → ...) is enabled via the `arm64.nv2` kernel boot parameter.

### Requirements

- **Hardware**: ARM64 with FEAT_NV2 (Graviton3+, c7g.metal)
- **Host kernel**: 7.3.8 with `kvm-arm.mode=nested`, built from `kernel/patches-arm64-host`.
  The host must not be older than the L1 guest kernel: a 6.19 or later L1 on a 6.18 host
  wedges L2 (#659)
- **Nested kernel**: Custom kernel with CONFIG_KVM=y (use `--kernel-profile nested`)

### Host Kernel

**Install host kernel**: `make install-host-kernel` (builds kernel, installs to /boot, updates GRUB).
Patches from `kernel/patches-arm64-host/` are applied automatically during the build: the
patches it shares with the 7.3.8 nested guest, linked from `kernel/patches-arm64/`, and the
host-only KVM exit patches.

**Current patches**:
- `nv2-targeted-shadow-s2-unmap.patch`: upstream e6084aecaeef and its series, so an
  MMU notifier invalidation unmaps only the shadow stage-2 mappings of the invalidated range
  (#1274): the v7.4-rc1 series ported onto 7.3.8, plus one record per shadow block
- `mmfr4-override.vm.patch`: ID register override for recursive nesting (guest only)

**VM Graceful Shutdown (PSCI)**:
- fc-agent uses `poweroff -f` to trigger PSCI SYSTEM_OFF (function ID 0x84000008)
- KVM forwards this to Firecracker via KVM_EXIT_SYSTEM_EVENT
- NOTE: `halt -f` does NOT trigger PSCI - it just enters a WFI loop without calling PSCI

### How It Works

1. The nested profile sets `firecracker_args = "--enable-nv2"` (`rootfs-config.toml`)
2. fcvm passes `--enable-nv2` to Firecracker, which enables the `HAS_EL2` vCPU feature
3. vCPU boots at EL2h in VHE mode (E2H=1) so guest kernel sees HYP mode available
4. EL2 registers are initialized: HCR_EL2, VMPIDR_EL2, VPIDR_EL2
5. Guest kernel initializes KVM: "VHE mode initialized successfully"
6. `arm64.nv2` boot param overrides MMFR4 to advertise NV2 support
7. L1 KVM reports `KVM_CAP_ARM_EL2=1`, enabling recursive L2+ VMs

### Running Nested VMs

```bash
# Build nested kernel (first time only, ~10-20 min)
fcvm setup --kernel-profile nested --build-kernels

# Run outer VM with nested kernel profile
sudo fcvm podman run \
    --name outer \
    --network bridged \
    --kernel-profile nested \
    --privileged \
    --map /mnt/fcvm-btrfs:/mnt/fcvm-btrfs \
    nginx:alpine

# Inside outer VM, run inner fcvm
fcvm podman run --name inner --network bridged alpine:latest
```

### Key Firecracker Changes

Firecracker fork with NV2 support (configured in kernel profile)

- `HAS_EL2` (bit 7): Enables virtual EL2 for guest in VHE mode
- Boot at EL2h: Guest kernel must see CurrentEL=EL2 on boot
- VHE mode (E2H=1): Required for NV2 support in guest (nVHE mode doesn't support NV2)
- VMPIDR_EL2/VPIDR_EL2: Proper processor IDs for nested guests

### Tests

```bash
make test-root FILTER="-E 'test(=test_kvm_available_in_vm) | test(=test_nested_run_fcvm_inside_vm) | \
  test(=test_nested_l2_with_large_files) | test(=test_nested_l2_nfs) | test(=test_vsock_integrity_nested) | \
  test(=test_nested_l2_user_space_reads_the_kernels_counter)'"
```

- `test_kvm_available_in_vm`: Verifies /dev/kvm works in guest
- `test_nested_run_fcvm_inside_vm`: Full nested virtualization test
- the other four are the nested tests CI keeps (`CI_ROOT_BASE` in the Makefile)

`FILTER=kvm` is a substring match on test names. On arm64 it selects `test_kvm_available_in_vm`
and four unit tests, and none of the nested VM tests above.

### Recursive Nesting: The ID Register Problem (Solved)

**Problem**: L1's KVM initially reported `KVM_CAP_ARM_EL2=0`, blocking L2+ VMs.

**Root cause**: ARM architecture provides no mechanism to virtualize ID registers for virtual EL2.

1. Host KVM stores correct emulated ID values in `kvm->arch.id_regs[]`
2. `HCR_EL2.TID3` controls trapping of ID register reads - but only for **EL1 reads**
3. When guest runs at virtual EL2 (with NV2), ID register reads are EL2-level accesses
4. EL2-level accesses don't trap via TID3 - they read hardware directly
5. Guest sees `MMFR4=0` (hardware), not `MMFR4=NV2_ONLY` (emulated)

**Solution**: Use kernel's ID register override mechanism with `arm64.nv2` boot parameter.

1. Added `arm64.nv2` alias for `id_aa64mmfr4.nv_frac=1` (NV2_ONLY)
2. Changed `FTR_LOWER_SAFE` to `FTR_HIGHER_SAFE` for MMFR4 to allow upward overrides
3. Kernel patch: `kernel/patches-arm64/mmfr4-override.vm.patch` (guest kernels only)

**The value is 1, and 2 is a different feature.** ID_AA64MMFR4_EL1.NV_frac is 0 NV_NV2,
1 NV2_ONLY, 2 NV2P1, 3 NV3 (`arch/arm64/tools/sysreg`, Linux 7.3.3). The alias set 2 until
2026-11-28, which told every nested guest it had FEAT_NV2p1 on CPUs that have not.
Measured on a c8gd.metal-24xl (#2249), reading CNTVCT_EL0 at EL0 against the kernel's
`cycle_last` in the vDSO data page:

| nested kernel | host | L1 | L2 | L3 |
|---|---|---|---|---|
| NV_frac = 2 (L1 logs `FEAT_NV2p1`) | +0.4 to +1.6 ms | +5 to +15 ms | -9 to -73 s | not read |
| NV_frac = 1 | +0.3 to +1.6 ms | +0.8 to +15 ms | +5 to +15 ms | +13 ms |

With 2, the counter L2's user space reads is behind the one its kernel keeps time with by
L1's counter at L2's creation. The vDSO's difference wraps through the 56-bit clocksource
mask and overflows, so every vDSO clock in L2 was up to 2^41 ns (2199 s) from the kernel's
and jumped by multiples of 2^33 ns (8.59 s) whenever NTP moved the multiplier: 38 jumps in
179 samples. Anything in L2 that waits for an absolute monotonic deadline taken from the
vDSO waits out that gap (a Python `time.sleep(0.5)` took the test's whole 1140 s), and
tokio's timers fire at once or not for half an hour: "Firecracker socket not ready after 5
seconds", and #2246's restore watcher retrying 520 times a second. It needs no counter
offset from the VMM: a Firecracker that never calls KVM_ARM_SET_COUNTER_OFFSET shows the
same gap. Which FEAT_NV2p1-conditional path in L1's KVM makes the two counters differ has
not been traced (candidates in 7.3.3: `timer_set_traps` writing CNTKCTL_EL1 instead of
CNTHCTL_EL2, the save of a guest hypervisor's CNTHCTL_EL2, the CPACR_EL1 trap).

**Why the kernel and the vDSO read different counters at all: the device tree.** That
gap needs two things, and the false FEAT_NV2p1 was the second. The first was in the
device tree Firecracker gave a guest with EL2: its timer node listed four interrupts
(PPIs 13, 14, 11, 10) and not the EL2 virtual timer's (PPI 12, INTID 28). A kernel at EL2
with VHE then prints `arch_timer: [Firmware Bug]: VHE-capable CPU without EL2 virtual
timer interrupt`, takes its tick from the EL2 physical timer (`cp15 timer running at ...
(hyp-phys)`) and keeps time on the physical counter, while its vDSO reads the virtual
one. nested.arm64's Firecracker lists PPI 12 for a guest started with `--enable-nv2`
since 790258178c97; the kernel then runs on the EL2 virtual timer (`hyp-virt`) and reads
the counter its vDSO reads. Measured on one boot of a c8gd.metal-24xl (host
7.3.3-fcvm-57abeebe8d9c) with the nested kernel that still set NV_frac to 2, in L2:

| nested Firecracker | mode | L2 kernel timer | CNTVCT_EL0 - `cycle_last` | vDSO - syscall |
|---|---|---|---|---|
| 8750b5219068, four interrupts | snapshot | hyp-phys | -71.389 s | +2127.630 s |
| 8750b5219068 | `FCVM_NO_SNAPSHOT=1` | hyp-phys | -64.314 s | +2134.699 s |
| 790258178c97, five | snapshot | hyp-virt | +0.009 s | +7 us |
| 790258178c97 | `FCVM_NO_SNAPSHOT=1` | hyp-virt | +0.018 s | +6 us |

Both fixes stay: a guest must not be told it has FEAT_NV2p1, and a guest with EL2 must be
told its EL2 virtual timer's interrupt. The fifth interrupt also shortens nested boots:
`test_nested_l3`, five runs each in rotated order on that boot with today's nested kernel
(NV_frac 1), took 276.7 s from L2's marker to L3's on 8750b5219068 (261.3 to 297.0) and
202.5 s on 790258178c97 (196.9 to 206.8); L1 to L2 77.3 s against 76.0 s.
`test_a_guest_with_el2_gets_the_hypervisor_virtual_timer_interrupt` reads the timer node
and the kernel's `arch_timer` interrupt in a guest of the nested profile. Only that
profile starts Firecracker with `--enable-nv2`, so only its pin moved.

An override may tell a guest about a feature the hypervisor below emulates, never about
one it does not.
`the_nv2_boot_parameter_claims_nv2_only` pins the value, and
`test_nested_l2_user_space_reads_the_kernels_counter` reads the counters and each level's
FEAT_NV2p1 detection.

**Why it's safe**: The host KVM *does* provide NV2 emulation - we're just fixing the guest's
view of this capability. We're not faking a feature, we're correcting a visibility issue.

**Verification**:
```
$ dmesg | grep mmfr4
CPU features: SYS_ID_AA64MMFR4_EL1[23:20]: forced to 1

$ check_kvm_caps
KVM_CAP_ARM_EL2 (cap 240) = 1
  -> Nested virtualization IS supported by KVM (VHE mode)
```

### Known NV2 Architectural Limitations

ARM's FEAT_NV2 has fundamental architectural issues acknowledged by Linux kernel maintainers.
These affect memory visibility, register access, and timer emulation under nested virtualization.

**Kernel source citations** (from `torvalds/linux` master branch):

From [`arch/arm64/kvm/nested.c`](https://github.com/torvalds/linux/blob/master/arch/arm64/kvm/nested.c):
> "In yet another example where FEAT_NV2 is fscking broken, accesses to MDSCR_EL1 are redirected to the VNCR despite having an effect at EL2."

> "One of the many architectural bugs in FEAT_NV2 is that the guest hypervisor can write to HCR_EL2 behind our back"

From [`arch/arm64/kvm/arch_timer.c`](https://github.com/torvalds/linux/blob/master/arch/arm64/kvm/arch_timer.c):
> "Paper over NV2 brokenness by publishing the interrupt status bit. This still results in a poor quality of emulation"

> "NV2 badly breaks the timer semantics by redirecting accesses to the EL1 timer state to memory"

**Impact on fcvm**: Under L2 (nested) VMs, vsock packet fragmentation can trigger memory visibility
issues due to double Stage 2 translation (L2 GPA → L1 S2 → L1 HPA → L0 S2 → physical). Large writes
that fragment into multiple vsock packets may see stale/zero data instead of actual content.

**Status on 6.18.60**: the two DSB patches below were dropped in #770. Host and guest kernels
built without them (and without the WFx and PSCI debug patches) passed 13 rounds of five
nested checks on a c8g.metal-48xl (65 of 65, 2026-11-08): `test_kvm_available_in_vm`,
`test_nested_run_fcvm_inside_vm`, `test_nested_l2_nfs`, `test_nested_l2_with_large_files` and
`test_vsock_integrity_nested`. FUSE max_write stays unbounded. If the corruption below comes back, `FCVM_FUSE_MAX_WRITE=32768`
limits writes to 32 KB.

### L2 Cache Coherency Fix (2026-01, on 6.18.3; patches dropped on 6.18.60)

**Problem**: L2 FUSE-over-FUSE corrupted with unbounded max_write (~1MB). After ~3-10MB
transferred, L1 reads all zeros where L2's data should be.

**Error pattern**:
```
STREAM CORRUPTION: zero-length message at count=67 after 10489619 bytes
peek_bytes=128 hex=00 00 00 00 00 00 00 ... (128 bytes of zeros)
```

**Data path**:
1. L2 app writes to FUSE → L2 fc-agent multiplexer → L2 vsock → virtio ring
2. L2 kicks virtio (trap to L1 KVM)
3. L1 Firecracker reads from virtio ring (mmap of guest memory)
4. L1 VolumeServer writes to L1 FUSE → Host FS

**Investigation**:
- Raw vsock works fine (2MB packets, 4480/4480 tests pass)
- Only FUSE-over-FUSE path triggers corruption (many small requests/responses)
- Corruption happens when L1 reads virtio ring and sees stale/zero data

**Root cause**: Under double Stage 2 translation, L2's writes to the virtio ring weren't
visible to L1's mmap reads due to missing cache synchronization at nested guest exit.

**Solution**: Add `dsb(sy)` in `kvm_nested_sync_hwstate()` - a full system data synchronization
barrier that ensures all L2 writes complete and are visible before returning to L1.

```c
// In arch/arm64/kvm/nested.c
dsb(sy);  // Full system barrier - ensures L2 writes visible to L1
```

**Why it works**: The DSB SY barrier forces cache coherency across the entire system, including
the mmap'd guest memory that Firecracker reads. ISH (inner-shareable) barriers weren't sufficient
because the double S2 translation creates a cross-domain cache coherency issue.

**Test results**: With the DSB SY patch, 100MB file copies through FUSE-over-FUSE complete
successfully with unbounded max_write (~1MB packets). Test: `make test-root FILTER=nested_l2_with_large`

**Dropped on 6.18.60 (#770)**: `test_nested_l2_with_large_files`, which now copies 32 MiB of random
data each way through FUSE-over-FUSE at unbounded max_write and compares the round trip (past the
~10 MB where the corruption appeared), `test_vsock_integrity_nested` and the other nested tests
pass on 6.18.60 host and guest kernels built without either barrier
(`nv2-vsock-cache-sync.patch` in `kvm_nested_sync_hwstate()`, `nv2-vsock-rx-barrier.patch` in
`virtio_transport_rx_work()`). Which change between 6.18.3 and 6.18.60 removed the need for them
was not identified.

### NV2 Snapshot Lifecycle: Timer Coherence + One Restore Path (#630, 2026-06)

The "nested tests are too slow/flaky" disables (Jan 2026) traced to TWO snapshot-lifecycle
bugs, both fixed. Neither was an inherent NV2 limitation:

**1. The guest's clock ran while it was paused (firecracker fork fix).** Nothing owned the
VM's counter offset, so the guest's counter kept running while the vCPUs were out of
`KVM_RUN`: a VM resumed in place after a snapshot had its clock ahead by the whole pause, and
every timer that came due in that time fired at once. A restore's register replay does not
move the clock forward: on a `CNTVCT`/`CNTPCT` write KVM stores `now - value` in the VM-wide
physical offset and keeps nothing in `CNTVOFF_EL2` storage (read at v6.18.3 and v7.3.3;
measured by `verify/probe` on v7.3.3 only), so the counters continue from the saved values,
except that a saved `CNTVOFF_EL2` of X on the last vCPU replayed leaves the physical counter X
behind. Why restore-hit boots measured slow before the fix and fast after is not explained by
this and is open. `kvm_timer_emulate` at about 14k a second can be the exit rate of a guest
hypervisor without FEAT_ECV (read: both EL1 timers are emulated again on every exit whether
or not one fires), so that count alone does not show timers firing; the trace's `should_fire`
field would. Fix: firecracker owns the VM-wide counter offset via `KVM_ARM_SET_COUNTER_OFFSET`.
It is set at boot (zero-based counters), set before the register replay on restore, and
advanced by the pause duration on resume, so the guest clock FREEZES while a VM is paused
(fcvm's pre-start snapshot pauses VMs for many seconds). The reading and the measurement are
in `verify/ResumeVerify/REPAIRS.md`, 7 (`make verify-counter-probe`).

**2. Event-loop starvation after pause→save→resume (fcvm design fix).** Resuming the VM that
just produced a snapshot intermittently left Firecracker's single device event-loop thread
spinning (94 CPU-seconds measured), starving every virtio queue: `NETDEV WATCHDOG: transmit
queue 0 timed out` in the guest, stalled FUSE-over-vsock, apparent 100x guest slowdowns that
self-heal minutes later. Restored VMs never storm (fresh process, fresh event loop):
create+resume stormed 3/3 under load; restore was clean 12/12. Fix: the snapshot-miss path
CONVERGES on the restore path — create the pre-start snapshot, tear the throwaway VM down,
and relaunch by restoring it. Snapshot hit and miss now run the exact same flow.

**Copy-on-write on the File backend (2026-09).** In CI's arm64 SnapshotEnabled lane
`test_nested_run_fcvm_inside_vm` took 470 to 708 s, against 22 s in the SnapshotDisabled lane
on the same heads. The only difference is that the SnapshotEnabled L1 is restored from its
pre-start snapshot, and that restore used Firecracker's File backend. File maps memory.bin
MAP_PRIVATE, so L1's first write to each page is a host copy-on-write. On arm64 the
MMU-notifier invalidate for that copy reaches `kvm_unmap_gfn_range`, which calls
`kvm_nested_s2_unmap` and unmaps every nested stage-2 MMU over its whole range, so each first
write by L1 discards all of L2's translations. NV2 restores therefore page in through an
implicit UFFD copy server (`direct_restore_memory` in `src/commands/snapshot.rs`), which fills
anonymous memory that later writes do not copy. The chain is from reading
arch/arm64/kvm/mmu.c and nested.c; it has not been traced on hardware.

**Copy-on-write after a Full snapshot of the source (#1264).** The same invalidation reaches a
cold-booted NV2 source through `snapshot create`. A Full snapshot that reads every guest page
maps each page the guest never wrote to the shared zero page (a 1 GiB L1: 0 such pages before
the dump, 144,696 after), so after the resume each first write to one is a copy-on-write that
unmaps every shadow stage-2: ~600k exits/s on one IPA, guest soft lockups of 74 s, and
`--resume-snapshot-network` unacknowledged for 40 s or more, in 12 of 337 pre-start snapshots
on a pbox. The NV2 fork's Full dump leaves those pages as holes without reading them (pagemap
and mincore say they have no page table entry), so the source keeps them unmapped and its
first write is an ordinary anonymous fault. It still reads every page of a restore through a
userfaultfd, of file-backed memory, and of a memory file it overwrites in place.
`test_snapshot_create_leaves_nv2_source_pages_unmapped` (tests/test_kvm.rs) counts the
zero-page pages across one snapshot.

**Targeted shadow stage-2 unmap (#1274).** `kernel/patches-arm64/nv2-targeted-shadow-s2-unmap.patch`
carries upstream e6084aecaeef and its series (v7.4-rc1) on the 7.3.8 host and nested
kernels: KVM records
each shadow mapping's canonical and nested IPA ranges, and an MMU-notifier invalidation unmaps
only the shadow mappings that overlap the invalidated canonical range. With the host compacting
memory every second, `test_nested_l2_with_large_files` passed in 32 s on the patched host
(206,243 invalidations, none through `kvm_nested_s2_unmap`); on the unpatched host its first try
failed after 849 s. The hand port's differences from upstream are in the patch description;
`nv2_invalidation_unmaps_only_the_shadow_mappings_of_the_invalidated_range`
(tests/test_kernel_patch_invariants.rs) runs each pinned kernel's patched functions in a C
harness, against excerpts in `tests/fixtures/nv2-s2-tracking-<series>/`. CI
runners get the patched host kernel only from a runner AMI built after the patch reaches main.

**Debugging these**: guest `dd if=/dev/zero of=/dev/null` per-CPU (healthy ≈ 19 GB/s on
Graviton3; storms read 0.07-0.3 GB/s), host `ftrace` on `kvm:kvm_timer_emulate`, per-thread
CPU of the firecracker process (`/proc/<fc>/task/*/stat` field 14+15), and the fork's
env-gated `FC_DEBUG_REG_DUMP` / `FC_DEBUG_REG_DIFF` register instrumentation.

**Historical note — "L2 single vCPU requirement"**: multi-vCPU L2 VMs hitting NETDEV
WATCHDOG (TX queue not serviced) was previously attributed to NV2 cross-vCPU interrupt
issues. That symptom matches bug 2 (host event loop starvation, which always reports the
watchdog on the queue's CPU). The `--cpu 1` default for L2 launches was removed in #659:
on 6.18.60 host and guest kernels, 40 runs of the L2 NFS, large-file and network tests at
2 vCPUs passed, and each L2's own `dmesg` held no NETDEV WATCHDOG or queue timeout. L2
egress with one stream went from a median 2.9 Gbit/s at 1 vCPU to 7.4 Gbit/s at 2.

## FUSE Performance Tracing

Enable per-operation tracing to diagnose FUSE latency issues (especially in nested VMs).

### Enabling Tracing

Set `FCVM_FUSE_TRACE_RATE=N` to trace every Nth FUSE operation:

```bash
# Trace every 100th request (recommended for benchmarks)
FCVM_FUSE_TRACE_RATE=100 fcvm podman run --name test nginx:alpine

# Trace every request (high overhead, use for debugging specific issues)
FCVM_FUSE_TRACE_RATE=1 fcvm podman run ...
```

The env var is automatically passed to the guest via kernel boot parameters (`fuse_trace_rate=N`).

### Trace Output Format

```
[TRACE     lookup] total=8940µs srv=159µs | fs=149 | to_srv=33 to_cli=1974
[TRACE      fsync] total=70000µs srv=3000µs | fs=2900 | to_srv=? to_cli=?
```

| Field | Meaning |
|-------|---------|
| `total` | End-to-end client round-trip time |
| `srv` | Server-side processing (reliable) |
| `fs` | Filesystem operation time (subset of srv) |
| `to_srv` | Network: client → server (may show `?` if clocks differ) |
| `to_cli` | Network: server → client (may show `?` if clocks differ) |

### L2 Performance Expectations

FUSE in an L2 VM passes through two FUSE layers. Measured L2/L1 ratios on FUSE are 3.8 to 6.3
([PERFORMANCE.md](../PERFORMANCE.md#l1-vs-l2-benchmark-results)). An L2 fsync waits for L1's
fsync, which waits for the host's.

### Related Configuration

```bash
# Reduce FUSE readers for nested VMs (saves memory)
FCVM_FUSE_READERS=8 fcvm podman run ...  # Default: 64 readers × 8MB stack = 512MB
```

## Quick Reference

### Shell Scripts to /tmp

**Write complex shell logic to /tmp instead of fighting escaping issues:**
```bash
# BAD - escaping nightmare
for dir in ...; do count=$(grep ... | wc -l); done

# GOOD - write to file, execute
cat > /tmp/script.sh << 'EOF'
for dir in */; do
  count=$(grep -c pattern "$dir"/*.rs)
  echo "$dir: $count"
done
EOF
chmod +x /tmp/script.sh && /tmp/script.sh
```

### Streaming Test Output

**Use `STREAM=1` to see test output in real-time:**
```bash
make test-root FILTER=sanity STREAM=1              # Host tests with streaming
make test-fast FILTER=sanity STREAM=1              # Unprivileged host tests with streaming
```

Without `STREAM=1`, nextest captures output and only shows it after tests complete (better for parallel runs).

**Log levels:** Tests run with `fcvm=debug` by default (FUSE spam suppressed). Override with:
```bash
RUST_LOG=debug make test-root  # Full debug (slow, 18x more output)
```

### Debug Logs

**All tests automatically capture debug-level logs to files.**

How it works:
- `spawn_fcvm()` and `spawn_fcvm_with_logs()` always create a log file
- fcvm runs with `RUST_LOG=debug` for full debug output
- Console shows INFO/WARN/ERROR only (DEBUG filtered out)
- Log file has everything including DEBUG/TRACE
- Path printed at end: `📋 Debug log: /tmp/fcvm-test-logs/{name}-{timestamp}.log`
- CI uploads `/tmp/fcvm-test-logs/` as artifacts (7 day retention)
- Tests add `--setup` flag automatically, so missing initrd auto-creates
- Firecracker's own log (`firecracker.log`) is written at `Info`, in the VM's runtime
  directory (tmpfs), where fcvm keeps its last 1 MiB; at `Debug` it is in the VM's disk
  directory on the store, whole (`firecracker::firecracker_log`). Teardown copies its last 16 MiB to `/tmp/fcvm-firecracker-<vm_id>.log` only when
  `FCVM_KEEP_FIRECRACKER_LOG` is set (the test helpers set it); otherwise every exit would add
  a file to one flat directory, 150,196 files (1.3 GB) on a start-rate host.
  `FCVM_FIRECRACKER_LOG_LEVEL=Debug` raises it, and then the vsock muxer logs one line per
  packet: 311 MiB for a 75 s FUSE workload in a small VM, and 9.99 GiB in the first 84 minutes
  of a 128 GiB guest whose volumes are FUSE over vsock.
  While the VMM runs, fcvm repeats each ERROR line Firecracker writes there as a WARN in its own log (the
  first 20 per process; the rest are counted when it stops). fcvm empties the file before each launch, because
  Firecracker writes it from its start without truncating it. A guest disk write the host refused (ENOSPC) is
  recorded nowhere else, and the guest sees it only as an I/O error that remounts its filesystem read-only.

### Common Commands
```bash
# Build
make build        # Build fcvm + fc-agent
make build-fc-mock  # Build fc-mock (Firecracker mock for container mode)
make test         # Run fuse-pipe tests
make setup-fcvm   # Download kernel and create rootfs

# Run a VM (requires setup first, or use --setup flag)
sudo fcvm podman run --name my-vm --network bridged nginx:alpine

# With custom command (docker-style trailing args)
sudo fcvm podman run --name my-vm --network bridged alpine:latest echo "hello"

# Or using --cmd flag
sudo fcvm podman run --name my-vm --network bridged --cmd "echo hello" alpine:latest

# Or run with auto-setup (first run takes 5-10 minutes)
sudo fcvm podman run --name my-vm --network bridged --setup nginx:alpine

# With extra root disk space (default: 10G free)
sudo fcvm podman run --name my-vm --rootfs-size 50G nginx:alpine

# Snapshot workflow
fcvm snapshot create --pid <vm_pid> --tag my-snapshot
fcvm snapshot serve my-snapshot      # Start UFFD server (prints serve PID)
fcvm snapshot run --pid <serve_pid> --name clone1
```

### Local Test Containers

**Build test logic into a container, run with fcvm.** No weird feature flags or binary copying.

```bash
# Build with localhost/ prefix
podman build -t localhost/mytest -f Containerfile.mytest .

# Run with fcvm (exports via skopeo automatically)
sudo fcvm podman run --name test --network bridged \
    --map /mnt/fcvm-btrfs/test-data:/data \
    localhost/mytest
```

See `Containerfile.libfuse-remap` and `Containerfile.pjdfstest` for examples.

### Manual E2E Testing with Claude Code

**CRITICAL: VM commands BLOCK the terminal.** You MUST use Claude's `run_in_background: true` feature.

**PREFER NON-ROOT TESTING**: Run tests without sudo when possible. Rootless networking mode (`--network rootless`, the default) doesn't require sudo. Only use `sudo` for:
- `--network bridged` tests
- Operations that explicitly need root (iptables, privileged containers)

The ubuntu user has KVM access (`kvm` group), so `fcvm podman run` works without sudo in rootless mode.

```bash
# PREFERRED - Rootless mode (no sudo needed, use run_in_background: true)
./target/release/fcvm podman run --name test alpine:latest 2>&1 | tee /tmp/vm.log
# Defaults to --network rootless
# Get the PID of the VM named "test" (jq fails unless exactly one VM has that name):
PID=$(./target/release/fcvm ls --json | jq -er '[.[] | select(.name == "test")] | if length == 1 then .[0].pid else error("VMs named test: \(length)") end')
./target/release/fcvm exec --pid "$PID" -- hostname

# ONLY WHEN NEEDED - Bridged mode (requires sudo)
sudo ./target/release/fcvm podman run --name test --network bridged nginx:alpine 2>&1 | tee /tmp/vm.log
# Then sleep and check logs:
sleep 30
grep healthy /tmp/vm.log
# Get the PID of the VM named "test" (jq fails unless exactly one VM has that name):
PID=$(sudo ./target/release/fcvm ls --json | jq -er '[.[] | select(.name == "test")] | if length == 1 then .[0].pid else error("VMs named test: \(length)") end')
sudo ./target/release/fcvm exec --pid "$PID" -- curl -s ifconfig.me
```

**Testing egress connectivity:**
```bash
# VM-level egress (runs in guest OS)
fcvm exec --pid <PID> -- curl -s --max-time 10 ifconfig.me

# Container-level egress (runs inside the container)
fcvm exec --pid <PID> -c -- wget -q -O - --timeout=10 http://ifconfig.me
```

### Debugging Network Issues with Quick VMs

When debugging network issues (connectivity, DNS, routing), spawn quick one-off VMs with inline commands:

```bash
# Test basic connectivity
./target/release/fcvm podman run --name net-test-$(date +%s) --privileged alpine:latest sh -c "
echo '=== Network config ==='
ip addr show eth0
ip route
cat /etc/resolv.conf
echo ''
echo '=== Test gateway ping ==='
ping -c 2 -W 3 10.0.2.2 || echo 'gateway ping failed'
echo ''
echo '=== Test DNS ==='
nslookup example.com || echo 'DNS failed'
echo ''
echo '=== Test external ==='
wget -q -O - --timeout=10 http://ifconfig.me || echo 'external failed'
" 2>&1 &
sleep 60  # Wait for VM to boot and run commands
```

**Debugging technique:**
1. Run background (`&`) so terminal stays available
2. Sleep to let VM boot (~30-60s)
3. Check stdout for results
4. Use `--privileged` for ping (requires raw sockets)
5. Test incrementally: gateway → DNS → external

**Inspecting namespace state for running VM:**
```bash
# Get the holder PID of the VM named $NAME (jq fails unless exactly one VM has that name)
HOLDER_PID=$(fcvm ls --json | jq -er --arg name "$NAME" '[.[] | select(.name == $name)] | if length == 1 then .[0].holder_pid else error("VMs named \($name): \(length)") end')
# Check namespace network config
sudo nsenter --net=/proc/$HOLDER_PID/ns/net ip addr
sudo nsenter --net=/proc/$HOLDER_PID/ns/net bridge link  # Show bridge ports
sudo nsenter --net=/proc/$HOLDER_PID/ns/net ip route
```

### Code Philosophy

**NO LEGACY/BACKWARD COMPATIBILITY.** This applies to everything: code, Makefile, documentation.

- When we change an API, we update all callers
- No deprecated functions, no compatibility shims, no `_old` suffixes
- No legacy Makefile targets or aliases
- No "keep this for backwards compatibility" comments
- Clean breaks only - delete the old thing entirely

Exception: For **forked libraries** (like fuse-backend-rs), we maintain compatibility with upstream to enable merging upstream changes.

### File Operations

**Always use `git mv` when renaming files.** This preserves git history.

```bash
# CORRECT - preserves history
git mv old_name.rs new_name.rs

# WRONG - loses history
mv old_name.rs new_name.rs
```

### Development Workflow (PR-Based)

**IMPORTANT: Use `/pr-workflow` skill for ALL PR operations.** This includes:
- Creating, checking, or merging PRs (`gh pr create`, `gh pr checks`, `gh pr merge`)
- Checking CI status
- Fixing lint/clippy/format errors
- Running `cargo fmt` or `cargo clippy`

**NEVER APPLY SKIP CONDITIONS FROM AUTO-FIX PRs.** When CI creates auto-fix PRs:
- If the fix adds `#[ignore]`, early returns, or weakened assertions → CLOSE IT
- Find and apply the ACTUAL FIX that makes tests pass
- Tests must PASS, not be SKIPPED

**Main branch is protected. All changes MUST go through pull requests.**

#### Creating a PR

**TEST LOCALLY BEFORE PUSHING.** CI is for validation, not discovery.

#### Quick Reference

| Action | Command |
|--------|---------|
| Create branch | `git checkout -b branch-name` |
| **Test locally first** | `make lint && make test-root FILTER=<relevant>` |
| Push & create PR | `git push -u origin branch-name && gh pr create --fill` |
| Check CI | `gh pr checks <pr-number>` |
| Merge PR | `gh pr merge <pr-number> --merge --delete-branch` |
| List my PRs | `gh pr list --author @me` |

**Stacking PRs:** create a branch chain (not parallel branches):
```bash
git checkout -b feature-a && git push -u origin feature-a
gh pr create --base main

git checkout -b feature-b && git push -u origin feature-b
gh pr create --base feature-a

gh pr list --json number,headRefName,baseRefName
```
Merge in order (#1 first, then #2). **Never use `--delete-branch` on the base PR**: it closes dependent PRs. Merge without delete, run `gh pr edit <dep> --base main`, then delete branch.
For the full merge procedure and safety checks, see `.claude/skills/pr-workflow/SKILL.md`.

**CRITICAL: Maintain Stack Coherence.** PR #2's branch must actually be based on PR #1's branch, not just have GitHub base set.
```bash
git log --oneline origin/main..feature-b
```

If PR #2's branch is based on main instead of feature-a, tests will fail because PR #2 won't have PR #1's changes. Fix with:
```bash
git checkout -B feature-b origin/feature-a
git cherry-pick <pr2-commit>
git push origin feature-b --force
```

**One PR per concern:** Unrelated changes get separate PRs.

### THREE BROAD REVIEW PASSES, NOT AN OPEN-ENDED REVIEW LOOP

Three broad passes are a ceiling, not a checklist. Every PR has the same minimum
bar: focused regression coverage for each accepted defect class, one run of the
relevant suite, self-review of the complete delta, required CI, and exact-head
review coverage.

Set any additional review from the downstream impact and demonstrated failure
mechanisms, not from where the code runs. Production runtime, security,
isolation, persistent data, migrations, recovery, public compatibility, and any
CI, release, or review gate that can fail open may need the architecture,
candidate, and closure passes below.

For benchmarks, non-gating test harnesses, internal developer tools, and
documentation whose failure cannot approve or ship production code, the minimum
bar is normally sufficient. Do not add broad review passes, soak tests, fuzzing,
platform matrices, or historical research unless the user asks for them or the
demonstrated failure mechanism needs them.

Write the PR's contract, downstream impact, and minimum evidence in the PR
description.
A race in benchmark output can invalidate the benchmark and must be fixed, but
it does not turn benchmark tooling into a production safety system. Once the
stated evidence is green, stop.

A review campaign has at most three broad passes:

1. **Architecture pass, before implementation.** Write the invariants, ownership
   boundaries, failure states, publication boundary, and test plan. For process or file
   lifecycle work, draw the complete create/use/cleanup sequence. Review this model before
   patching individual call sites.
2. **Candidate pass, on one frozen tree.** Finish focused tests, freeze one commit, and run
   all independent reviewers in parallel against that exact commit. Wait for every reviewer,
   then deduplicate their findings into one report and fix the batch together. Reviewers must
   return one complete report, not drip findings while the tree moves.
3. **Closure pass, on the integrated exact head.** Run the full relevant suite, freeze the
   resulting commit, and review that exact head in parallel. Wait for every reviewer and fix
   the consolidated batch. Every accepted defect claim needs the required test observed red
   without the fix. A process, architecture, or configuration contract can be pinned by a
   fixture or source-level assertion when no runtime test fits. Naming, documentation, and
   style findings that are not defect claims use `NOT-A-DEFECT` and verification of the
   corrected text. Never substitute prose evidence for a red test on an accepted defect.
   Review the repair deltas, then run the full relevant suite and CI on the repaired exact
   head and verify exact-head coverage. Targeted checks supplement that validation; they do
   not start another broad campaign.

Never send reviewers a moving worktree, add new broad reviewers halfway through a pass, or
run the full suite after each individual finding. Batch findings, make one repair, and run the
suite once per candidate.

**The second instance of one defect class is an architecture finding.** Stop fixing sites one
at a time. Extract a shared primitive or invariant, build a test matrix over every caller, and
then resume the current pass.

If the closure pass finds a new systemic defect class, stop and report that the architecture
model was incomplete. Re-plan the abstraction once instead of silently starting broad review
passes four, five, and six. This does not waive a concrete defect: fix it and prove it red,
using a fixture or source-level assertion for a non-runtime contract. Keep the follow-up
review targeted to that repair and the final exact head.

There is one closure repair batch. If another blocking finding appears after that batch,
reduce or split the PR to its last proven contract before adding more machinery. If the
contract cannot be preserved by reduction, report the blocker and ask the user whether to
continue. Do not silently begin another repair and review cycle.

When a user-controlled remote is authorized, push each signed, focused-green frozen
checkpoint before beginning the next pass. A remote checkpoint is recovery and visibility;
its old checks do not cover later local commits.

**Land the smallest correct PR, then continue on the next stacked PR.** The architecture
pass must partition the work into a sequence of independently useful, mergeable contracts.
Once one PR satisfies its stated contract, focused and full tests, CI, and exact-head review,
merge it; the maintainer does not need to be asked first. Do not hold a ready PR open to add
adjacent features, speculative hardening, or cleanup that can be expressed safely in a follow-up.

Every review finding must be classified before work starts:

- **Blocks this PR:** the diff causes it, makes it worse, violates the PR's stated contract,
  makes its tests/evidence invalid, or would make the merged state unsafe.
- **Stacked follow-up:** it is pre-existing or adjacent work that the PR does not rely on and
  can remain safely after this PR merges. File it or put it in the next stacked branch, with
  its dependency stated.

Review scope is the PR's contract and delta, not an invitation to redesign the whole system.
Never use “follow-up” to waive a known defect in changed code, but never keep a correct PR
hostage to unrelated improvements either. A review thread classified as a follow-up still
needs the gate's existing disposition vocabulary. Reply with `DISAGREE: this PR does not
cause or worsen the reported behavior; tracked in #N` and resolve it only when the diff and
tests substantiate that statement. If they do not, the finding blocks this PR.

### REMOVE GOLD PLATING BEFORE CLOSURE

Every changed file, abstraction, test, and evidence artifact must do at least one of these:

- implement the PR's stated contract;
- close an accepted blocking finding caused or worsened by the PR;
- provide evidence that is not already supplied by a cheaper test or summary.

Remove or split everything else. Prefer deleting optional behavior or reverting to the last
proven implementation over expanding a low-risk PR to defend it. Use one deterministic test
per defect class, not several tests of the same invariant. Do not generalize a one-caller fix
without a second required caller. Do not commit raw benchmark output when a small summary and
the command that produced it carry the required evidence.

### Claude Review Workflow

PRs trigger an automated Claude review via GitHub Actions. After pushing:

```bash
# Wait for review check to complete
gh pr checks <pr-number>
# Look for: review  pass  4m13s  ...

# Read review comments
gh pr view <pr-number> --json comments --jq '.comments[] | .body'
```

If review finds critical issues, it may auto-create a fix PR. Cherry-pick the fix:
```bash
git fetch origin
git cherry-pick <fix-commit>
git push
gh pr close <fix-pr-number>  # Close the auto-generated PR
```

**MANDATORY before merging any PR:** Read all review comments first — and note that
`--json comments` returns **only issue comments**. Inline review comments, which is where
CodeRabbit and Codex put their actual findings, live on a different endpoint and are invisible
to that query:
```bash
gh pr view <pr-number> --json comments --jq '.comments[] | .body'   # top-level only
gh api --paginate repos/{owner}/{repo}/pulls/<pr-number>/comments \
  --jq '.[] | "=== \(.user.login) \(.path):\(.line // .original_line)\n\(.body)\n"'
```
Two things that look like details and are not:

- **`--paginate` is mandatory.** Without it you get the first page only, so a PR that has
  accumulated findings over several review rounds silently reports a subset — and the audit
  that was supposed to catch hidden findings becomes one.
- **Print `.body` whole.** A `[0:200]` preview drops the scenario, the evidence, and the
  suggested fix — the parts you need in order to decide. A truncated finding is not a finding
  you have read.

On 2026-08-08 a PR carried **four unread inline findings, two of them Major**, while the check
rendered `CodeRabbit  pass`. One was a slice index that would panic inside the fault-handler
task and hang the guest. Reading only the top-level comments would have merged all four.

**A green `CodeRabbit` check does NOT mean CodeRabbit reviewed anything.** When it hits its
rate limit it posts *"Review limit reached ... we couldn't start this review"* and the check
still renders as `CodeRabbit  pass`. "The reviewer never ran" is indistinguishable from "the
reviewer approved" — the same class of bug as a contention detector that can never fire, or a
leak check whose pattern can never match. Prove the review happened before counting it:
```bash
gh pr view <pr-number> --json comments \
  --jq '.comments[] | select(.author.login=="coderabbitai") | .body' | head -5
# "Review limit reached" / "next review in NN minutes" => NOT reviewed. Re-run before merging.
```

**GitHub re-anchors still-open review comments onto the current head.** After you push a fix,
an *old* comment's `commit_id` and `line` both change to match the new HEAD — so a finding you
already fixed reappears looking brand new, at a shifted line number. Observed live: four
comments created at `09:01:36Z` against `23558456` re-anchored onto the fix commit, with
`prefetch.rs:179 → 196` and `server.rs:1975 → 1991`, while the comment count never changed.

**`isResolved` is the ONLY field that means resolved.** Age does not:
```bash
gh api graphql -f query='{repository(owner:"O",name:"R"){pullRequest(number:N){
  reviewThreads(first:100){nodes{isResolved comments(first:100){nodes{author{login} path line body}}}}}}}' \
  --jq '.data.repository.pullRequest.reviewThreads.nodes[] | select(.isResolved==false)'
```
An earlier version of this file said "`created_at` BEFORE your fix commit ⇒ already addressed",
and that rule is **unsound** — it was wrong here for months of nothing and then wrong in
practice within a day. When one commit fixes SOME of several findings, every older comment
still predates it, **including the ones nobody fixed**, so the rule silently reclassifies
unfixed blockers as handled. `original_commit_id` + `created_at` can tell you a comment is OLD
or RE-ANCHORED; neither can tell you its concern was addressed. Only a human reading the
thread, or `isResolved`, can.

Use age for one thing only: deciding whether a finding needs re-reading after a push, never
whether it needs fixing.

**A CLOSED PR reports CI results for a commit you are no longer on.** GitHub does not advance
a closed PR's head, and `pull_request` events do not fire for one — so `git push` updates
`refs/heads/<branch>` and creates **zero check-runs**, while `gh pr checks` keeps serving the
*previous* commit's results. Same shape as the above: "CI never ran" is indistinguishable from
"CI passed", and it survives a fetch, a re-push, and a `--force`. Anyone can close a PR out
from under you (a dedupe, a bot, a stale-branch sweep), so check PR state before trusting its
checks, and bind results to a SHA rather than to the PR:
```bash
gh pr view <pr> --json state,headRefOid --jq '"\(.state) head=\(.headRefOid)"'
git rev-parse HEAD   # must equal headRefOid; if it does not, the checks are for other code
gh api --paginate repos/OWNER/REPO/commits/$(git rev-parse HEAD)/check-runs \
  --jq '.check_runs[].id' | wc -l   # --slurp is rejected alongside --jq; count the stream
# 0 => nothing ran for this commit. `gh pr reopen <pr>` resyncs the head and triggers CI.
```
**Reopening is not guaranteed to start CI.** It fires a `reopened` event, which a workflow
receives only if its `pull_request` trigger omits `types` (or lists `reopened`) — but even
then `paths`/`paths-ignore` still applies, so a PR whose every changed file matches an
ignored pattern gets a `reopened` event and **still runs nothing**. Docs-only and
bench-only PRs land in exactly that hole. Check, and fall back to an explicit dispatch:
```bash
gh api --paginate repos/OWNER/REPO/commits/$(git rev-parse HEAD)/check-runs \
  --jq '.check_runs[].id' | wc -l   # --slurp is rejected alongside --jq; count the stream
# still 0 after reopen => the workflow filtered this PR out, not a sync problem
gh workflow run ci.yml --ref "$(git branch --show-current)"
```
Do not read "0 checks" as "CI passed"; it means nothing ran, which is the same
green-by-absence trap as a reviewer that never started.

### GitHub Actions Workflow Security (claude.yml)

Jobs run with secrets, so editing `.github/workflows/claude.yml` is security-critical. Rules
(Anthropic `claude-code-action/docs/security.md` + GitHub "pwn requests"); re-run local codex
until SAFE:
- `pull_request` from forks has no secrets; `issue_comment`/`pull_request_target`/`workflow_run` do.
- Never check out/build untrusted PR head in a secret job (postinstall/build.rs → exfil).
- Gate on PR-author `author_association`, not the commenter (commit email is spoofable).
- `workflow_run`: require `head_repository.full_name == github.repository`, not branch name.
- Never interpolate `${{ github.event.* }}` into `run:` (injection) — pass via `env:`.
- `issue_comment` fires for issues too; gate on `github.event.issue.pull_request`.
- Centralize into one `eligible` allowlist every job gates on.

### PR Descriptions: Show, Don't Tell

**CRITICAL: Review commits in THIS branch before writing PR description.**

For stacked PRs (branches of branches), only describe commits in YOUR branch:
```bash
# First: identify your base branch
gh pr view --json baseRefName   # Shows what branch this PR targets

# Then: review only YOUR commits (not the whole stack)
git log --oneline origin/<base-branch>..HEAD   # Commits in THIS branch only
git log --oneline origin/main..HEAD            # Only if PR targets main directly
```

**Anti-pattern:** On stacked PRs, reviewing `main..HEAD` includes parent commits and causes incorrect claims.

**Include test evidence.** Actual output, not "tested and works."

Simple PR:
```markdown
## Fix cargo fmt scope
Changed to only check workspace packages.

Tested: cargo fmt -p fcvm -p fuse-pipe --check  # passes
```

Complex PR (kernel patches, workarounds, architectural changes):
```markdown
One-line description of what this enables.

## The Problem
- What was broken
- Root cause analysis

## The Solution
What changed and why this approach over alternatives.

## Test Results
$ actual-command-run
actual output
```

### Commit Messages

**Include what changed, why, and test evidence.**

```
Remove obsolete require_non_root guard function

The function was a no-op kept for "API compatibility" - exactly what
our NO LEGACY policy prohibits. Removed function and all 12 call sites.

Tested: make test-root FILTER=sanity (both rootless and bridged pass)
```

### JSON Parsing

**NEVER parse JSON with string matching.** Always use proper deserialization.

```rust
// BAD - Fragile, breaks with formatting changes
if stdout.contains("\"health_status\":\"healthy\"") { ... }

// GOOD - Use serde
#[derive(Deserialize)]
struct VmState { health_status: String }

let vms: Vec<VmState> = serde_json::from_str(&stdout)?;
if vms.first().map(|v| v.health_status == "healthy").unwrap_or(false) { ... }
```

### Test Failure Philosophy

Test failures are bugs. Do not dismiss them as "resource contention", "timing issues", "flaky tests", or "works on my machine".

For failures under load/parallel: use logs and timestamps, find the race/concurrency bug, fix the code, and add regression coverage.

### POSIX Compliance Testing

**fuse-pipe must pass pjdfstest** - the POSIX filesystem test suite.

When a POSIX test fails:
1. **Understand the POSIX requirement** - What behavior does the spec require?
2. **Check kernel vs userspace** - FUSE operations go through the kernel, which handles inode lifecycle. Unit tests calling PassthroughFs directly bypass this.
3. **Use integration tests for complex behavior** - Hardlinks, permissions, and refcounting require the full FUSE stack (kernel manages inodes).
4. **Unit tests for simple operations** - Single file create/read/write can be tested directly.

**Key FUSE concepts:**
- Kernel maintains `nlookup` (lookup count) for inodes
- `release()` closes file handles, does NOT decrement nlookup
- `forget()` decrements nlookup; inode removed when count reaches zero
- Hardlinks work because kernel resolves paths to inodes before calling LINK

**If a unit test works locally but fails in CI:** Add diagnostics to understand the exact failure. Don't assume - investigate filesystem type, inode tracking, and timing.

### Race Condition Debugging Protocol

**Show, don't tell. We have extensive logs - it's NEVER a guess.**

1. **NEVER "fix" with timing changes** (timeouts, sleeps, reducing parallelism)

2. **ALWAYS find the smoking gun in logs** - compare failing vs passing timestamps

3. **Real example**: Firecracker crashed in parallel tests. Logs showed: failing test took 122s to export image (lock contention), then VM crashed 24ms after spawn. Passing test took 103s. **Root cause:** thundering herd after podman lock. **Fix:** content-addressable image cache.

4. **The mantra:** What do timestamps show? What's different between failing and passing? The logs ALWAYS have the answer.

5. **Real example (cross-VM cache race, #677):** De-serialized nested tests (max-threads>1)
   failed. The lazy conclusion was "nested KVM can't take concurrency (#660)." It was not —
   the smoking gun was in the per-VM logs (`/tmp/nested-l2-*.log`), and the technique that
   caught it is reusable:

   - **Read the per-VM debug logs, not the nextest summary.** Two concurrent chains showed,
     at the same second: chain A `resize2fs: Inode checksum does not match inode` and chain B
     `renaming storage image to final path: No such file or directory (os error 2)` — both on
     the SAME content-addressed path `image-cache/<digest>.storage-v2.img.tmp`. Same file, two
     writers = race, full stop.
   - **`e2fsck -fn` the *cached artifact* to prove the race POISONED the cache.** The
     already-cached `.storage-v2.img` failed checksum ("Filesystem still has errors"). A race
     that persists a corrupt content-addressed file silently breaks every *later* run too
     (including serialized ones) — so the symptom and the cause can be in different test runs.
   - **Know when a single host CAN'T reproduce it.** The per-digest `flock` works fine within
     one kernel, so host-only concurrent processes serialize and never collide. The race only
     appears across VM boundaries: nested tests `--map` the host `/mnt/fcvm-btrfs` into every
     L1, and `flock()` over a fuse-pipe mount that negotiates no `FUSE_FLOCK_LOCKS` is granted
     LOCALLY per guest kernel — it never reaches the shared host backing store. Faithful repro =
     clear the digest's cache entry (cold cache) + run two nested tests concurrently.
   - **Fix at the right altitude:** don't try to make `flock` work over FUSE — make the writes
     not need a lock. Unique-per-builder temp names (`uuid`, NOT pid — separate PID namespaces
     reuse numbers) + atomic rename to the content-addressed final (identical bytes → the
     rename race is idempotent). See `src/commands/podman/{image.rs,mod.rs}`.

   **Generalizable rule:** any file under a `--map`'d / FUSE-shared directory written by more
   than one VM must be made safe WITHOUT relying on `flock`/`fcntl` locks — those don't cross
   the fuse-pipe boundary. Use content-addressing + unique temp + atomic rename.

### NO TEST HEDGES

**Test assertions must be DEFINITIVE.** A test either PASSES or FAILS - no middle ground.

**NEVER write hedges like:**
- "NOTE: this may not work (known limitation)"
- "We log the result but don't fail the test for now"
- "skip this assertion for now"
- "this is expected to fail sometimes"

**If a feature should work:**
- Write an assertion that FAILS if it doesn't work
- Fix the bug so the assertion passes
- If you can't fix it, file an issue and mark the test `#[ignore]` with a link

**Example of UNACCEPTABLE test code:**
```rust
// BAD - This hides bugs!
if !localhost_works {
    println!("NOTE: localhost port forwarding not working (known limitation)");
}
// BAD - Test "passes" even when feature is broken
```

**Example of CORRECT test code:**
```rust
// GOOD - This catches bugs!
assert!(localhost_works, "Localhost port forwarding should work (requires route_localnet)");
// GOOD - Test fails if feature is broken
```

### Parallel Test Isolation

**Tests MUST work when run in parallel.** Resource conflicts are bugs, not excuses.

**Test feature flags:**
- `#[cfg(feature = "privileged-tests")]`: Tests requiring sudo (iptables, root podman storage)
- No feature flag: Unprivileged tests run by default
- Features are compile-time gates - tests won't exist unless the feature is enabled
- Use `FILTER=` to further filter by name pattern: `make test-root FILTER=exec`
- For multiple tests or regex: `make test-root FILTER="-E 'test(/pattern1|pattern2/)'" STREAM=1`
- FILTER is a nextest substring match on test function name, NOT file name. Use `-E` for expressions.

**Common parallel test pitfalls and fixes:**

1. **Unique resource names**: Use `common::unique_names()` helper to generate timestamp+counter-based names
   ```rust
   let (baseline, clone, snapshot, serve) = common::unique_names("mytest");
   // Returns: mytest-base-12345-0, mytest-clone-12345-0, etc.
   ```

2. **Port forwarding**: Both networking modes use unique IPs, so same port works
   ```rust
   // BRIDGED: DNAT scoped to veth IP (172.30.x.y) - same port works across VMs
   "--publish", "8080:80"  // Test curls veth's host_ip:8080

   // ROOTLESS: each VM gets unique loopback IP (127.x.y.z) - same port works
   "--publish", "8080:80"  // Test curls loopback_ip:8080
   ```
   - Tests must curl the VM's assigned IP (veth host_ip or loopback_ip), not localhost
   - Get the IP from VM state: `config.network.host_ip` (bridged) or `config.network.loopback_ip` (rootless)

3. **Disk cleanup**: VM data directories are cleaned up on exit
   - `podman.rs` and `snapshot.rs` both delete `data_dir` on VM exit
   - Prevents disk from filling up with leftover VM directories

4. **State file cleanup**: State files are deleted when VMs exit
   - Prevents stale state from affecting IP allocation

5. **Unique ports/directories**: Tests must not share ports or temp directories
   - Use `std::process::id() % 1000` offset for ports
   - Use test name suffix for directories (e.g., `/tmp/scripts-{test_name}/`)
   - Test owns lifetime of any services it starts (kill at end)

**If tests fail in parallel but pass alone:**
- It's a resource isolation bug - FIX IT
- Check for shared state (files, ports, IPs, network namespaces)
- Add unique naming or proper cleanup

### Build and Test Rules

Do not run `sudo cargo`. Use Makefile targets so cargo runs as your user and test binaries run via `CARGO_TARGET_*_RUNNER='sudo -E'`; otherwise `target/` becomes root-owned and breaks builds.

### PROCESS TEARDOWN IS PER-HOP. EVERY HOP.

**`PR_SET_PDEATHSIG` only kills a child whose OWN pdeathsig is set. One unprotected hop
orphans the entire subtree below it.** The chain that must hold, end to end:

```
cargo-nextest (uid 1000) → sudo (ruid 1000) → test binary (uid 0) → fcvm ─┬→ firecracker
                           ^ setpriv --pdeathsig  ^ set_test_pdeathsig     ├→ holder
                                                                           └→ pasta (rootless)
                                                                              ^ see per-hop list below
```

- `scripts/root-test-runner.sh` (`ROOT_TEST_RUNNER` in the Makefile) covers the **sudo hop**.
  Never reduce the privileged runner back to a bare `sudo -E env PATH=...`.
- `tests/common/mod.rs::set_test_pdeathsig{,_std}` covers **every long-lived fcvm spawn** in
  tests. `spawn_fcvm*` applies it; a hand-rolled `Command::new(&fcvm_path)…spawn()` must too.
- `src/utils.rs::install_namespace_pre_exec` covers **every VMM spawn** (Firecracker, Cloud
  Hypervisor, and the Layer-2 setup VM in `src/setup/rootfs.rs`). It must stay the LAST
  `pre_exec` — `setns(CLONE_NEWUSER)` zeroes `pdeath_signal`, so setting it earlier is lost.
- `src/network/netns_agent.rs::run` covers the **holder hop** (rootless mode). The holder is
  `fcvm __netns-agent`, started by `spawn_namespace_holder` with no `pre_exec` pdeathsig: it
  arms `PR_SET_PDEATHSIG` itself right after `unshare(CLONE_NEWUSER | CLONE_NEWNET)` (a
  credential change would clear one armed earlier), then checks its parent is still the
  fcvm that started it and exits if not, and only then says `unshared`, on which fcvm writes
  the UID/GID maps. It also exits when fcvm's end of its channel closes.
- `src/network/pasta.rs` (in `start_pasta`) covers the **pasta hop** (rootless mode). Must be
  the last `pre_exec`; includes a `getppid` re-check to close the fork/exec race window.
- `src/netpool/server.rs` is the **pool hop**: a pooled namespace's holder and pasta are
  children of `fcvm netpool serve`, through the same two spawns as above, forked from the
  pool's main thread (the signal follows the forking thread). A clone in a pooled namespace
  has no holder or pasta of its own; its VMM inherits the lease, and the pool lends the
  namespace again only when the lease's last holder has exited
  (`a_killed_pool_leaves_no_process_and_ends_every_lease`,
  `a_namespace_is_not_lent_while_a_process_of_its_last_lease_runs`, `tests/test_netpool.rs`).

Regression tests: `test_sigkill_reaps_rootless_vm_tree` asserts all three children (firecracker,
holder, pasta) die when fcvm is SIGKILL'd. `test_root_test_runner_reaps_vm_when_sudo_is_killed`
covers the sudo hop specifically.

**Why a privilege boundary is special:** the kernel refuses a signal from uid 1000 to a uid-0
process, and `killpg` still returns success when it managed to signal *any* member — so
nextest's slow-timeout kill fails **silently** against a `sudo`'d test binary. SIGKILL cannot
be caught, so `sudo` never forwards it either. On 2026-08-06 that left ~498 `firecracker`
processes alive on two ARM runners (load average 523, 103 tasks in D-state, 420 zombies) for
21 hours, and the AWS lease logic kept renewing the dead runners because GitHub still reported
them busy. Regression test: `test_root_test_runner_reaps_vm_when_sudo_is_killed`
(`tests/test_signal_cleanup.rs`). Defense in depth (NOT a substitute): `timeout-minutes` on
every self-hosted job plus the `scripts/ci-stray-vm-guard.sh` pre/post steps in `ci.yml`.

**Prefer kernel-enforced reaping over cleanup code.** A `Drop` impl, a signal handler, or an
`always()` cleanup step does not run when the process is SIGKILLed — which is exactly the case
that leaked. If teardown matters, it must survive SIGKILL.

**Host state the kernel does not reap is recorded before it is made.** A VM's runtime
directory, the mountpoint a restore makes over a gone source's directory, and image-cache
temporaries are recorded with an owner (`src/reclaim.rs`) whose flock the kernel releases on
SIGKILL, and every launch first reclaims what dead owners recorded. A new resource that
outlives fcvm unless teardown removes it gets a `reclaim::Resource` and a SIGKILL case in
`tests/test_reclaim.rs`.

### A VM'S MEMORY IS CHARGED TO ITS OWN CGROUP, SO ENTER IT FIRST

cgroup v2 charges a page to the cgroup that instantiated it, and moving a process later
does not move the charge. The old `snapshot run --no-swap` moved Firecracker into a scope
after the restore had returned, so guest memory stayed charged to the launching session,
and oomd killed a session scope holding 138 GB, VM included (#1028).

`src/main.rs` enters `fcvm.slice/fcvm-<pid>-<starttime>.scope` (`src/cgroup.rs`) before
`podman run`, `podman prepare`, `snapshot run` or `snapshot serve` runs. Rules:

1. **Nothing may be spawned, mapped or read before the entry** in those commands: what it
   allocates stays charged to the caller.
2. **A harness that places fcvm in a cgroup of its own sets `FCVM_CGROUP_PARENT=none`**,
   or a root fcvm moves out of it (`bench/chromium/guardexec.py`, `corpus_mem.py`,
   `bench.sh`). `--no-swap` is refused there, and for an unprivileged fcvm outside a
   cgroup delegated to its user.
3. **Scope identity is (pid, start time)**. A start holds the parent's `flock` shared
   while it makes and enters its scope, and the sweep, which a start runs at most once per
   5 s and parent (`src/sweep.rs`), removes only under that lock held exclusively. Never
   remove a scope by pid alone. The name is the scope's owner record
   and the sweep is its reclaim: a `reclaim::Resource` record is per data_dir and per
   user, and a cgroup is per kernel.
4. **A scope per process needs a kernel that frees a removed memory cgroup** (#2572).
   Every fcvm process charges pages that outlive it to its scope: its log, the store files
   it writes, the memory file a VMM writes. Before Linux 7.1 a removed memory cgroup stays
   allocated, dying, with its per-CPU statistics, until the last of those pages is freed,
   so every start adds one. fcvm's host kernel (7.3) moves them to the parent when the
   scope is removed, and frees the cgroup once its writeback is clean and a later removal
   hands its inodes on. Do not measure start or wake times on an older kernel (a pbox's stock
   Ubuntu kernel is one): there they rise with the host's dying cgroups.

`test_each_vm_and_memory_server_has_its_own_cgroup` (`tests/test_vm_cgroup.rs`) pins the
placement, the charge, `--no-swap` and removal; `test_removed_scopes_leave_no_dying_memory_cgroup`
pins rule 4 on the host it runs on.

### A SWEEP RUNS ONCE AN INTERVAL, AND THERE IS ONE GATE FOR ALL OF THEM

Removing what killed fcvm processes left means visiting every entry of a table: the VM
states, the owner records, a cgroup parent's scopes, the routed address leases. Each of the
four once ran in every start under a lock the other starts needed, and each bound the start
rate (#2077, #2126, #2178, #2202). `src/sweep.rs` is the one mechanism they share.

1. **A start sweeps only when it has the turn** (`sweep::turn_if_due`): no sweep began
   within the interval, in this boot, and no other process is sweeping. A start without
   the turn reads one stamp by name. The stamp is `<boot id> <CLOCK_BOOTTIME ns>`, so one
   kept on a disk never holds off the first sweep of the next boot.
2. **A table whose entries are made in two steps is held shared by starts and exclusively
   by the sweep** (`sweep::table`, `sweep::sweep_table`). The sweep asks for the lock only
   when it found something and waits at most 100 ms; what it found then waits for the
   next sweep.
3. **A new sweep is a `Sweep` constant in `sweep.rs`, listed in `sweep::ALL`, with a caller
   that runs the matrix** (`sweep::testing::caller_matrix!`, and `table_matrix!` for a
   table). Never write another stamp or another sweep lock by hand:
   `every_sweep_defined_here_is_listed` fails a sweep that is defined elsewhere or has no
   matrix caller.
4. **`FCVM_SWEEP_EVERY_MS` names sweeps** (`state=`, `reclaim=`, `cgroup-scopes=`,
   `routed-leases=`, and `*` for the rest). A test that must not meet a sweep holds off the
   ones it knows by name and sets `*=0`, so a sweep added later runs in every start there.

### Container Build Rules

**Container builds work naturally with layer caching.** No workarounds needed.

- Podman caches layers based on Containerfile content
- When you modify a line, that layer and all subsequent layers rebuild automatically
- Just run `make container-build` and let caching work
- NEVER use `--no-cache` or add dummy comments to invalidate cache

**Symlinks for sudo access**: The Containerfile creates symlinks in `/usr/local/bin/` so that `sudo cargo` works (sudo uses secure_path which includes `/usr/local/bin`). This matches how the host is configured.

Cargo.toml pins `fuse-backend-rs` and `fuser` to a Git commit (`rev`) for normal builds and CI.
Host builds do not need a sibling checkout. Container recipes retain the
`FUSE_BACKEND_RS` and `FUSER` source mounts, so those directories must exist;
an explicit backend override replaces that mount's source directory.
The local override is Make-only. To compile uncommitted changes in a local
checkout, opt in explicitly:
```bash
make build FUSE_BACKEND_RS_OVERRIDE=../fuse-backend-rs
make container-test FUSE_BACKEND_RS_OVERRIDE=../fuse-backend-rs
make clippy FUSE_BACKEND_RS_OVERRIDE=../fuse-backend-rs
```

The override uses a Cargo path patch, including local manifest dependency changes.
Container targets mount that checkout and rewrite the path for the inner build.
An override changes Cargo.lock to the local source; do not commit that local-only
lockfile change. After removing the override, `make dependency-metadata` resolves
the Git dependency again; review its lockfile diff before committing.
`make lint` audits the default Git dependency graph and rejects a local override:
the pinned cargo-deny version cannot receive the local Cargo patch configuration.
Use `make clippy` to lint local dependency development without that audit.
The standalone `scripts/run_fuse_pipe_tests.sh` uses the default Git dependency
and rejects a local override. For local FUSE tests, use
`make test-root FILTER='-p fuse-pipe' FUSE_BACKEND_RS_OVERRIDE=../fuse-backend-rs`.

### Container KVM Access (Rootless Podman)

`--device /dev/kvm` fails silently in rootless podman (ignores group membership). Use `-v` bind mount with `--group-add keep-groups` instead. See Makefile `CONTAINER_RUN` and [podman#16701](https://github.com/containers/podman/issues/16701).

### Monitoring Long-Running Tests

**Max 30 second sleeps** when waiting for results. Provide play-by-play updates as tests run.

### Preserving Logs from Failed Tests

Always include branch name in tee log filenames to avoid overwrites across branches/worktrees.

```bash
BRANCH=$(git branch --show-current)

# Standard run
make test-root 2>&1 | tee /tmp/test-${BRANCH}-root.log

# Filtered run
make test-root FILTER=<name> 2>&1 | tee /tmp/test-${BRANCH}-root-<name>.log
```

If a run fails, archive the log with test name + timestamp before re-running:

```bash
cp /tmp/test-${BRANCH}-root.log /tmp/fcvm-failed-${BRANCH}-root-test_exec_rootless-$(date +%Y%m%d-%H%M%S).log

# Continue with a fresh log file
make test-root 2>&1 | tee /tmp/test-${BRANCH}-root-run2.log
```

Optional automation:
```bash
if grep -q "FAIL\|TIMEOUT" /tmp/test-${BRANCH}-root.log; then
  cp /tmp/test-${BRANCH}-root.log /tmp/fcvm-failed-${BRANCH}-root-$(date +%Y%m%d-%H%M%S).log
fi
```

### Debugging fuse-pipe Tests

**ALWAYS run tests with debug logging enabled when debugging issues:**

```bash
# Full debug
RUST_LOG=debug make test-root FILTER=permission STREAM=1

# Component-focused
RUST_LOG="passthrough=debug,fuse_pipe=debug" make test-root FILTER=permission STREAM=1
RUST_LOG="fuse_backend_rs=debug" make test-root FILTER=permission STREAM=1
```

**Tracing targets:**
- `passthrough` - fuse-pipe passthrough operations
- `fuse_pipe` - fuse-pipe client/server
- `fuse_backend_rs` - fuse-backend-rs internals (uses `log` crate, bridged via tracing-log)

### Debugging Protocol Issues (ftruncate example)

When a FUSE operation fails unexpectedly, trace the full path from kernel to fuse-backend-rs:

1. **Add debug logging to passthrough handler** to see what parameters arrive:
   ```rust
   debug!(target: "passthrough", "setattr inode={} handle={:?} valid={:?}", inode, handle, valid);
   ```

2. **Run test with logging** to see the actual values:
   ```bash
   RUST_LOG='passthrough=debug' make test-root FILTER=permission STREAM=1
   ```

3. **Check if kernel sends parameter but protocol drops it** - e.g., `handle=None` when it should be `Some(1)` means the protocol layer isn't passing it through.

4. **Trace the path**: kernel → fuser → fuse-pipe client (`_fh` unused?) → protocol message → handler → passthrough → fuse-backend-rs

This pattern found the ftruncate bug: kernel sends `FATTR_FH` with file handle, but fuse-pipe's `VolumeRequest::Setattr` didn't have an `fh` field.

### Kernel Tracing (Ftrace)

Use `common::Ftrace` for KVM debugging:

```rust
let tracer = common::Ftrace::new()?;
tracer.enable_events(common::Ftrace::EVENTS_PSCI)?;
tracer.start()?;
// ... run VM ...
tracer.stop()?;
println!("{}", tracer.read_grep("kvm_exit", 50)?);
```

**Event sets:** `EVENTS_PSCI` (low noise), `EVENTS_INTERRUPTS`, `EVENTS_DETAILED` (noisy)

## CI and Testing

**See README.md for test categories, CI summary, and Makefile targets.** Run `make help` for full list.

Key points for development:
- CI runs on every PR: Host (bare metal) + Container (privileged)
- Manual trigger: `gh workflow run ci.yml --ref <branch>`
- Get in-progress logs: `gh api repos/OWNER/REPO/actions/runs/RUN_ID/jobs`

## PID-Based Process Management

**Core Principle:** All fcvm processes store their own PID (via `std::process::id()`), not child process PIDs.

### Process Types

1. **VM processes** (`fcvm podman run`) - `process_type`: "vm", health check: HTTP to guest
2. **Serve processes** (`fcvm snapshot serve`) - `process_type`: "serve", health check: process existence
3. **Clone processes** (`fcvm snapshot run`) - `process_type`: "clone", references parent via `serve_pid`

### State Management

```rust
pub struct VmConfig {
    pub snapshot_name: Option<String>,  // Which snapshot
    pub process_type: Option<String>,   // "vm" | "serve" | "clone"
    pub serve_pid: Option<u32>,         // For clones: parent serve PID
}

pub struct VmState {
    pub pid: Option<u32>,            // fcvm process PID (from std::process::id())
    pub pid_start_time: Option<u64>, // Process start time (clock ticks since boot)
}
```

**Concurrency model** — state files use per-VM flock for all mutations:
- `save_state()`: Overwrites entire file. Used for **initial creation** only (single writer).
  Records `pid_start_time` automatically from `/proc/<pid>/stat` field 22.
- `update_state(vm_id, |state| { ... })`: **Locked read-modify-write.** Loads current
  on-disk state, applies the closure, writes back. Used by all post-startup writers
  (health monitor, snapshot name recording) so concurrent updates are not clobbered.
  Returns `Ok(None)` if the state file was deleted (no-op, cannot resurrect).
- `delete_state()`: Acquires the per-VM flock, deletes the state file, then removes
  the lock file. A concurrent `update_state` either completes before deletion or
  finds no state file afterwards and becomes a no-op.
- `update_health_status()`: Thin wrapper around `update_state` that sets
  `health_status` and `exit_code`.

### Cleanup Architecture

On serve process exit (SIGTERM/SIGINT):
1. Query state manager for all VMs where `serve_pid == my_pid`
2. Kill each clone process: `kill -TERM <clone_pid>`
3. Remove socket file: `/mnt/fcvm-btrfs/uffd-{snapshot}-{pid}-{pid_start_time}.sock`
4. Delete serve state from state manager

### Stale State File Handling

**Problem**: State files persist when VMs crash (SIGKILL, test abort). When the OS reuses a PID, the old state file causes collisions when querying by PID.

**Solution:**

1. **PID start-time identity** (`pid_start_time` field): `save_state()` records the
   process's start time from `/proc/<pid>/stat` (field 22, clock ticks since boot).
   A (pid, start_time) pair uniquely identifies a process even after PID reuse.
   `load_state_by_pid()` and `cleanup_stale_state()` verify this: if the process
   at the recorded PID has a different start time, the state file is stale.

2. **A periodic sweep, not one per start.** The fast path of a start reads no other VM's
   state, so its cost does not grow with the number of VMs (with every state read on every
   start, a start waited 25 s on the name lock with 800 VMs up, bench/start-rate). Once a
   minute per state directory (`maybe_sweep`: the turn of `sweep::STATE`, behind
   `sweep.stamp` and `sweep.lock`), one launch runs `cleanup_stale_state()` after its claim; that launch
   pays for the scan, and no other start waits for it. The sweep removes the states of dead
   or replaced processes, and the PID entries, name tokens and claim directories that
   outlive them. Until it runs a stale state holds nothing: its owner is not live.

**Where** (`src/runtime_dir.rs`). VM states and the namespace pool describe running
processes and nothing else (a state names an fcvm process by PID and start time, and that
process dies with the host), so they are not user state a reboot must keep, and they live
in the runtime directory, apart from what does outlive a reboot: a VM's disk directory
`vm-disks/<bucket>/<vm_id>`, the owner records that reclaim it (`reclaim/`), snapshots and
their working sets, all in the data directory. Each VM's runtime directory
(`<runtime_dir>/vm/<16 hex digits of its id>`: its sockets, `pasta.pid`, the container
markers, the memory server's failure note) is there too: every one of those is a directory
entry a start creates, and in `vm-disks` each create waited for the running btrfs
transaction commit that clone disk snapshots start, 0.6 to 1.0 s a clone. The start records
both directories with its owner before it makes either (two `RuntimeDir` records), so a
sweep after a reboot, which emptied the tmpfs, still frees the disk directory. A start rewrites its state five times, and on btrfs every rewrite is
directory operations that join a transaction of the store's one tree: with state on the
store a clone waited 1,667 ms of its 2,212 ms of lock wait on the state buckets'
directory locks (512 clones at a time, 2026-11-25).

The runtime directory is `<place>/boot-<16 characters of the boot id>`, and `<place>` is
the first of:

1. `<base>/<key>` when `FCVM_RUNTIME_DIR`, else `paths.runtime_dir`, names a base (`<key>`
   is 16 hex digits of the SHA-256 of the data directory's canonical path);
2. `/run/fcvm-<uid of the data directory's owner>/<key>` when that base exists or the
   caller is root, who makes it for the owner (mode 0700). `sudo fcvm setup` (or `sudo
   fcvm setup --runtime-dir` alone) makes it and installs
   `/etc/tmpfiles.d/fcvm-<uid>.conf`, which makes it at every boot; removing that file
   undoes it;
3. `<data_dir>/run` otherwise: the default for a user with no root step, slower and
   safe.

- **Never `/dev/shm`, never `$XDG_RUNTIME_DIR`.** logind's `RemoveIPC` deletes a regular
  user's files in `/dev/shm` when that user's last login session ends, also while a
  service of that user runs. Measured on Ubuntu 24.04 (systemd 255), for a user without
  lingering: a file a service of the user held in `/dev/shm` was gone 12 s after one
  unrelated ssh login of that user ended, with the service still running; the same file
  in a root-made `/run/fcvm-<uid>` stayed. A user with lingering, a system user and root
  are exempt. `/run/user/<uid>` did not exist for the service before that login or after
  it. `scripts/probe-runtime-dir-logout.sh` is that measurement; it needs two user
  accounts and logind sessions, which no test lane has.
- **The place is chosen once per boot and the store records it.** The first command of a
  boot that writes a state chooses, and `<data_dir>/state/runtime` names the directory,
  the place, a random id and the boot; the directory's `store` file holds the id and the
  data directory. Every later command follows the store's record (`runtime_dir::locate`)
  and compares the two (`runtime_dir::bind`), so a base made later in the boot does not
  move a store whose VMs are running, and two first writers that located different
  places (root, and a user with no base) end in the one the first recorded. A record of
  another boot means a reboot: the first writer binds anew. A record of this boot whose
  directory this process does not see, or that holds no such id, is refused: a container
  has a `/run` of its own, and starting from an empty one would hand out names that are
  taken. `make container-test*` therefore names a short base on the store
  (`CONTAINER_RUNTIME_DIR`): the pool's pasta control sockets sit six levels under it and
  must fit `sockaddr_un`, which the pool checks when it starts.
- **The boot is in the path because two of the places can outlive a reboot** (the store,
  and a base an operator names on a disk). A state from before the reboot names a process
  of that boot; under another boot's directory nothing reads it, and the first writer
  after the reboot removes those directories. So a reboot leaves, as it does on main with
  state on btrfs, disks and owner records without a process, which reclaim collects, and
  no state that could be taken for a running VM.
- **Only the path functions know where it is.** A process's own: `paths::bind_runtime_dir`
  and then `paths::runtime_dir()` / `paths::state_dir()`; before the bind those return
  where this process would put it, which another first writer can change. Any other data
  directory, and every test and tool: `runtime_dir::bound_to(data_dir)`; a script:
  `fcvm ls --runtime-dir`, and `socket` in `fcvm netpool stats`. Nothing else builds a
  path to a state, a name slot or the pool's socket.
- **Ownership is checked on every command**: the directories fcvm made on the way to the
  states must be real directories owned by the store's owner or root that nobody else can
  write. What root makes there it hands to the owner.
- **`<data_dir>/state` holds only markers now**: `layout` (`3`), `runtime`, `runtime.lock`.
  Layouts 1 and 2 kept the states there. A VM of such a build that is still running
  refuses the store, naming it; what dead ones left is removed by the first writer's bind
  (layout 1's files under layout 1's `names.lock`), and a build that keeps states there
  refuses a `layout` of 3.
- A runtime directory under a base whose data directory no longer exists (tests make data
  directories under temporary paths) is removed by the state sweep (`remove_orphans`).
- **Clearing a runtime directory by hand** while the host stays up leaves its store bound
  to a directory that is gone, and the store's next command refuses: remove
  `<data_dir>/state/runtime` as well (`make clean-test-data` does both). To move a store
  from `<data_dir>/run` to a base made since, without a reboot: stop its VMs and
  remove `<data_dir>/run` and `<data_dir>/state/runtime`.
- **Which place a lane runs in.** `make setup-fcvm` runs as the user and makes no base,
  so the rootless lanes keep their states in `<data_dir>/run` and the root lanes
  (fcvm as root) under `/run/fcvm-0`. Both places are covered by test whatever the host:
  the unit tests of `src/runtime_dir.rs` bind each, and
  `root_and_the_stores_owner_each_start_on_a_runtime_directory_the_other_made` runs root
  and a store's owner through both, in both orders.

**Layout** (`src/state/manager.rs`, layout 4). No directory takes every VM's writes and no
lock is host-wide: a create or a rename holds its directory's lock exclusively, and with
every state in one directory under one `names.lock`, clones starting together queued on
both.

```
<runtime_dir>/state/                    # paths::state_dir(), in the runtime directory
├── layout                              # "4"
├── vms/<bb>/vm-abc123.json            # { vm_id, pid, pid_start_time, name, ... }
├── vms/<bb>/vm-abc123.json.lock       # per-VM flock; .json.tmp while a write runs
├── names/<bb>/<sha256 of name>/       # a name slot: a directory with one token in it
│   └── 5000.12345.vm-abc123            # the holder's <pid>.<start time>.<vm_id>
├── names/<bb>/.claim.<pid>.<start>.<vm_id>/  # a claim being built
├── pids/<bb>/5000.vm-abc123           # PID index entry (empty)
└── sweep.lock, sweep.stamp
```

- `<bb>` is the first byte of the SHA-256 of the key (vm_id, name, PID) as two hex digits
  (`bucket_of`, `crate::store_buckets::name`): the same in every process and build. 256
  buckets, each made by the first state that needs it, so in the fallback place, where
  the state directory is on the store, a bucket's inode lock is shared by one start in
  256 (#2240; `tests/test_start_dir_reads.rs` holds every store directory a start creates
  in to 64 buckets or more). Measured there on a c8g.metal-24xl (1000 clones, 256 at
  once, four runs a layout, interleaved), the start rate and the time to healthy were the
  same with 16 buckets and with 256: the wait moved from the network setup to the state
  writes. A listing reads each bucket right after opening it, one bucket open per listing
  thread: holding all 256 open at once grew the descriptor table, each growth an RCU
  grace period, and `fcvm ls` of an empty store took 39 ms. It takes 2.9 ms (2.6 ms with
  16 buckets).
- **A name is claimed by renaming a directory onto its slot** (`claim_name()`): the claim
  directory holds the claimer's token, and the kernel replaces a directory only with one
  that is absent or empty, so of any number of concurrent claims exactly one rename
  succeeds, with no lock. A slot in use names its holder in the token's file name. A live
  holder keeps the name; a dead one's state is deleted and its token unlinked by its own
  name, then the rename is tried again. `delete_state()` unlinks the VM's token and removes
  the slot if empty. Every step is conditional in the kernel, so it holds through a
  fuse-pipe mount, where a flock would not
  (`test_rename_directory_onto_directory_needs_an_empty_target`).
- `pids/<bb>/<pid>.<vm_id>` is written by `save_state()` under the VM's state lock;
  `load_state_by_pid()` reads the states its bucket names and scans everything only on a
  miss.
- The only flock on the start path is the VM's own `<vm_id>.json.lock`.
- **On a filesystem with blocks a state is published by exchange, not by a rename over the
  old one** (`publish_state`): `RENAME_EXCHANGE` of `<vm_id>.json.tmp` with
  `<vm_id>.json`, then the old state is unlinked. btrfs starts writing a file's data out
  inside a rename that replaces another file, with the directory locked, and with many
  clones starting together each such rename slept in the block layer. An exchange starts
  no I/O. On tmpfs, where the state directory is under `/run/fcvm-<uid>`, there is nothing to write
  out and the write is the rename alone (`rename_replaces`): two directory operations a
  write, not three.
- `list_vms()` opens and reads the buckets and the state files on up to 8 threads.
- **A manager works in the directories it opened** (`src/state/held.rs`): it opens the state
  directory once and keeps it with one bucket of each kind, opens a bucket from there without
  following a link, reads its owner from that descriptor, and names every file it makes,
  renames or removes relative to it, the conversion of older layouts included. A held
  directory that is removed is not looked for again: that manager's writes fail with ENOENT.
  A manager goes on in a bucket that was moved away until it uses another of that kind; the
  sweeps open what is at the path. Neither keeps a name to one VM after such a move, because
  the name's token went with the bucket: move one only while no VM of the store runs. What
  only reads by path: the listings of every VM (`list_vms`).
- Root and the state directory's owner share one state directory (privileged tests run as
  root beside unprivileged ones), so a directory root makes (`shared_dir`, a claim
  directory) is handed to the state directory's owner before it appears, and `sweep.stamp`
  is written like a lock file (0666). Nothing is made world-writable.
- **A store of layout 1** (`state/<vm_id>.json`, `name/`, `pid/`, `names.lock`) is refused
  by every command while a VM of it is running: the error lists each one's name and PID,
  and they are listed and stopped with the fcvm that started them (this build's `fcvm ls`
  is refused too, so it shows nothing of them). A VM of it that was killed leaves a state
  file that is not a running VM (its PID is gone, a zombie, or another process's by start
  time): a reader lists nothing and a launch removes it. The layout check of a command
  that only reads (`check_layout_for_read`) decides refuse or proceed and writes nothing,
  so `fcvm ls`, which only lists, needs no write access and removes nothing of an older
  launch in progress. A lookup by PID that misses still runs the sweep
  (`load_state_by_pid`), which removes stale states. A launch
  (`check_layout_for_write`) removes what layout 1 left with no VM running, under layout
  1's own `names.lock`, held across a second scan and the removal, and writes the marker;
  the lock file stays, so an older launch and a conversion always exclude each other.
  The marker's content is read: anything but this layout's number and layout 2's is
  refused. **A store of layout 2** (marker `2`, the same families in 16 buckets named by
  one hex digit) is refused the same way while a VM of it runs (a state is found through
  its file or its lock file, as in `list_vms`), and a launch with none running writes the
  marker `4` and then removes what of layout 2 belongs to no running VM, and each
  one-digit bucket that leaves empty (`remove_what_layout_2_left`). A layout 2 build
  refuses a store marked `4`. One whose launch checked the marker before it changed can
  still write a state afterwards: nothing of it is removed, and every layout check looks
  the 16 buckets of `vms/` up by name, so the next command refuses the store while that
  VM runs. **A store of layout 3** (marker `3`) has this layout's files; its fcvm takes a
  VM's snapshot lock in the VM's disk directory, where this layout takes it in the runtime
  directory, so a snapshot or `fcvm balloon` of this build would not wait for that fcvm's
  snapshot. Every command refuses it while a VM in `vms/` runs, and a launch with none
  running writes the marker `4`, which layout 3's build refuses. Nothing is removed: an
  exited VM's state is the sweep's. A layout 3 launch that checked the marker before it
  changed writes a state this build cannot tell from its own. Do not run two fcvm builds
  of different layouts on one store.
- **Liveness is read from the caller's own /proc** (`process_liveness`): a state directory
  is used from one PID namespace, which holds because each nesting level has its own data
  directory. Only "no such process" (or a zombie, or another start time) is dead; a /proc
  read that fails for another reason fails a name claim and removes nothing.
- **A state file a host crash left empty or cut short** is removed by the sweep when it
  was written before this boot (`/proc/stat` btime), and warned about once per process
  otherwise. No state file is synced. The one synced file is the layout marker
  (`write_layout_marker`), written once per store: an empty marker after a host crash
  would have every command refuse the store.

No master state file: `list_vms()` reads every bucket of `vms/`.

## Architecture

### Project Structure
```
src/
├── lib.rs            # Module exports (public API)
├── main.rs           # CLI dispatcher
├── paths.rs          # Path utilities for btrfs layout
├── health.rs         # Health monitoring
├── kvm_trace.rs      # KVM ftrace helper for debugging snapshot restore
├── utils.rs          # Process/system utility functions
├── cli/              # Command-line parsing
│   └── args.rs       # Clap structures
├── commands/         # Command implementations
├── state/            # VM state management
├── hypervisor/       # Pluggable hypervisor (VMM) abstraction (Firecracker + Cloud Hypervisor)
├── firecracker/      # Low-level Firecracker API client (Firecracker backend impl)
├── network/          # Networking layer (bridged + pasta + routed + egress proxy)
├── storage/          # Disk/snapshot management
├── uffd/             # UFFD memory sharing
├── volume/           # FUSE volume handling
└── setup/            # Setup subcommands

tests/
├── common/mod.rs              # Shared test utilities (VmFixture, poll_health_by_pid)
├── test_sanity.rs             # End-to-end VM sanity tests (rootless + bridged)
├── test_state_manager.rs      # State manager unit tests
├── test_health_monitor.rs     # Health monitoring tests
├── test_fuse_in_vm_matrix.rs  # In-VM pjdfstest (17 categories, parallel via nextest)
├── test_localhost_image.rs    # Local image tests
├── test_snapshot_clone.rs     # Snapshot/clone workflow tests
├── test_start_dir_reads.rs    # A start lists no directory that grows with the VMs alive
├── test_egress.rs             # Egress proxy tests (rootless + bridged, fresh + clone)
├── test_egress_stress.rs      # Egress proxy IPv4/IPv6 stress tests
└── test_egress_proxy_bench.rs # 8000-connection concurrent benchmark

fuse-pipe/tests/
├── integration.rs              # Basic FUSE operations (no root)
├── integration_root.rs         # FUSE operations requiring root
├── test_permission_edge_cases.rs # Permission/setattr edge cases
├── test_mount_stress.rs        # Mount/unmount stress tests
├── test_allow_other.rs         # AllowOther flag tests
├── test_unmount_race.rs        # Unmount race condition tests
├── pjdfstest_matrix_root.rs    # Host-side pjdfstest (17 categories, parallel)
└── pjdfstest_common.rs         # Shared pjdfstest utilities

fuse-pipe/benches/
├── throughput.rs    # I/O throughput benchmarks
├── operations.rs    # FUSE operation latency benchmarks
└── protocol.rs      # Wire protocol benchmarks
```

### Design Principles
- **Library + Binary pattern**: src/lib.rs exports all modules, src/main.rs is thin dispatcher
- **One file per command**: Easy to find, easy to test
- **Single binary**: `fcvm` with subcommands (guest agent `fc-agent` is separate)

## Implementation Status

### ✅ Completed

1. **Core Implementation** (2025-11-09)
   - Pluggable `Hypervisor` trait (`src/hypervisor/mod.rs`) selecting the VMM behind the same orchestration, with two backends: **Firecracker (default)** and **Cloud Hypervisor**, chosen via `--hypervisor firecracker|cloud-hypervisor` (#632)
   - Firecracker backend: API client using hyper + hyperlocal (Unix sockets); boot plan via MMDS
   - Cloud Hypervisor backend: cold boot + container run, snapshot/restore/clone via `--restore` with the snapshot's memory file mapped copy-on-write (`memory_restore_mode=copyonwrite`); boot plan via vsock (no MMDS). Built from the commit `[cloud_hypervisor]` pins: upstream main with one patch on a branch of ejc3/cloud-hypervisor, which stops the guest's counter across a pause in place on arm64 (#2173)
   - Dual networking modes: bridged (iptables) + rootless (pasta)
   - Storage layer with btrfs CoW disk management
   - VM state persistence
   - Guest agent (fc-agent) receives its boot plan via MMDS (Firecracker) or over vsock (Cloud Hypervisor)

2. **Snapshot/Clone Workflow** (2025-11-11, verified 2025-11-12)
   - Pause VM → Create Firecracker snapshot → Resume VM
   - UFFD memory server serves pages on-demand via Unix socket
   - Clone disks are btrfs copy-on-write copies; clone times are in PERFORMANCE.md, "Clone Benchmarks"
   - UFFD copy mode gives each clone its own copy of every faulted and replayed page; minor
     mode shares clean pages through one memfd, and File-backend clones through the page cache
   - **Memory per clone**: DESIGN.md, "Clone Memory Sharing", has four idle nginx clones per
     backend. `bench/chromium/results/20260808-corrected` measured 2 GiB Chromium guests, each
     sampled while it idled after one render, on a binary without working-set replay.
     As the slope of cgroup `memory.current` over 1 to 16 concurrent clones, it found
     257.8 MiB per clone in copy mode, 132.5 MiB in minor mode and 143.5 MiB
     file-backed. Its 2 MiB hugepage cell does not count the guest's hugepages and is
     not a per-clone cost (`bench/chromium/REVIEW.md`). With prefetch on (the default),
     a copy-mode clone also holds a private copy of every page in the recorded set.

3. **True Rootless Networking** (2025-11-25)
   - `--network rootless` (default): pasta, no root required
   - `--network bridged`: Network namespace + iptables, requires root
   - `--network routed`: veth + IPv6 kernel routing, requires root + IPv6 host
   - User and network namespaces made by the holder, `fcvm __netns-agent`, with external UID/GID mappings
   - Health checks use unique loopback IPs (127.x.y.z) per VM

4. **Hierarchical Logging** (2025-11-15)
   - Target tags showing process nesting
   - Smart color handling: TTY gets colors, pipes don't
   - Strips Firecracker timestamps and `[anonymous-instance:*]` prefixes

5. **Container Lifecycle Management** (2025-12-08)
   - Container exit code forwarding via vsock status channel (port 4999)
   - `--privileged` mode for containers requiring device access and mknod
   - Health monitoring detects stopped containers (`HealthStatus::Stopped`)
   - `fcvm podman run` returns non-zero exit code when container fails
   - State tracking includes `exit_code` field in `VmState`

6. **Supplementary Groups Forwarding** (2025-12-08)
   - fuse-pipe forwards supplementary groups through wire protocol
   - Enables proper permission checks for remote filesystems
   - Uses raw `SYS_setgroups` syscall for per-thread credential switching
   - Critical for vsock-based FUSE where server can't read /proc

7. **Resource Limits** (2025-12-08)
   - RLIMIT_NOFILE raised on startup: fc-agent to 65536, fcvm to the host's hard limit (at least
     65536, at most `fs.nr_open`), since a `--map` server holds a descriptor per inode the guest holds
   - Prevents EMFILE errors during parallel test execution
   - Required for large-scale POSIX compliance test suites

## Technical Reference

### Backend Requirements

fcvm runs two microVM backends behind a pluggable `Hypervisor` trait (`src/hypervisor/`), selected with `--hypervisor firecracker|cloud-hypervisor` (default: firecracker). Both cold-boot fcvm's kernel + initrd + rootfs and run a Podman container; fc-agent is injected at boot via initrd in both cases. Rootfs is Ubuntu 24.04 with systemd, Podman, and iproute2 for both.

**Firecracker** (default)
- **Kernel**: vmlinux or bzImage, boot args: `console=ttyS0 reboot=t panic=1 pci=off` on x86_64 (`reboot=k` on arm64)
- **Rootfs**: ext4 or btrfs (via `--rootfs-type`)

**Cloud Hypervisor** (ARM64)
- **Kernel**: ARM64 `Image` (PE) format (not vmlinux/bzImage), boot args: `console=hvc0 reboot=k panic=1` (virtio console, no `pci=off`)
- **Rootfs**: declared with `image_type=Raw` (CH does not take an ext4/btrfs filesystem-type flag)

### Network Modes

| Mode | Flag | Requires Root | Performance | Port Forwarding |
|------|------|---------------|-------------|-----------------|
| Rootless (default) | `--network rootless` | No | Good | pasta CLI flags (-t/-u) |
| Bridged | `--network bridged` | Yes | Better | iptables DNAT |
| Routed | `--network routed` | Yes (+ IPv6 host) | Best (kernel line rate) | TCP proxy on the mapping's HOSTIP, else loopback IP |

**Rootless Architecture:**
- Holder process is `fcvm __netns-agent` (`src/network/netns_agent.rs`): it unshares its user and network namespaces, UID/GID mappings are written externally, and it hands sockets made in the namespace to the fcvm that started it
- Linux bridge (br0) connects pasta0 and tap-fc for L2 forwarding
- Bridge preserves MAC addresses for proper pasta ARP/NDP learning
- Namespace IP (10.0.2.1) on bridge is the source of health checks, which connect from a socket the holder made
- Guest uses pasta network (10.0.2.100)
- Port forwarding via pasta CLI flags (-t/-u)
- The holder builds every link over netlink in one `build` request from fcvm (`netns_agent::build`, `src/network/rtnl.rs`); both TAPs are persistent, so the VMM and pasta attach to devices that exist. The bridge takes four netlink requests (create, MTU and `addrgenmode none` while it is down, up after its ports have joined, address) and each TAP one
- IPv6 is used when the host has a global IPv6 address (detected at launch, `src/network/pasta.rs`), with native DNS proxying
- `fcvm netpool serve --slots N` (`src/netpool/`) keeps N such namespaces and lends each to one restored clone at a time. The lease is the clone's connection to the pool, which the VMM inherits; the pool resets a returned namespace, checks it against the fingerprint taken at build (`src/network/fingerprint.rs`) and destroys one that differs. When the host changes under it (IPv6 address, resolver file, invoking user), the first claim for the new key makes it destroy its namespaces and build for the host as it is now; a stopping pool destroys them in batches within `--stop-budget-secs` (30 s by default). A pooled namespace's TAP is attached once, by its holder, and the VMM uses it through the queue it inherits (`NetworkConfig::tap_fd`, Firecracker's `host_dev_fd`): nothing may attach to a pooled TAP by name, and a VMM that takes no queue (Cloud Hypervisor, a Firecracker without `tap-fd` in its version) is never pooled. A clone with a published port, a cold boot and a clone with no pool build their own. A pooled clone's `holder_pid` is the pool's process: never signal it from a clone

**Routed Architecture** (`src/network/routed.rs`):
- veth pair connects VM namespace to host with native IPv6 kernel routing (no userspace proxy)
- Each VM gets a unique IPv6 derived from host's /64 subnet via hash of vm_id
- Network namespace with bridge (br0) connecting TAP and veth for L2 forwarding
- Proxy NDP on default interface makes VM IPv6 routable from network fabric
- ip6tables MASQUERADE for AWS VPC source/dest checks (skipped when `--ipv6-prefix` is set)
- With `--ipv6-prefix`, the host gets one ip6tables rule per prefix (`hairpin_rule`): `FORWARD -i <uplink> -o <uplink> -d <prefix> -j REJECT --reject-with icmp6-addr-unreachable`. The network routes the prefix to the host whether or not a VM holds an address, and a packet for an address no VM held left by the default route and came straight back until its hop limit ran out: 9,560 of the 10,291 packets captured for one address in 64 s were one SYN going out and in again (#2109). The rule answers that packet the first time it comes back and matches nothing else: what the host sends is not forwarded, and a VM's traffic enters or leaves by its veth. It is host configuration fcvm adds once per prefix per boot and never removes (`hold_hairpin_rule`). A record in `/run/fcvm/routed-ipv6` (`hairpin-<network>-<len>.rule`, tmpfs, so a reboot clears it with the ruleset) lists the uplinks it was added for, and a launch that finds its uplink there runs no process. The record is a hint: a ruleset reload (`nft flush ruleset`, a firewalld restart) removes the rule and not the record, and `rm /run/fcvm/routed-ipv6/hairpin-*.rule` makes the next routed launch add it again
- Port forwarding via built-in TCP proxy (setns + tokio relay). A mapping with a HOSTIP (`--publish '[::]:80:80'`) listens on that address, and `[::]` accepts IPv4 and IPv6 clients. A mapping without one listens on the VM's unique loopback IP (same allocation as rootless), which is allocated only when a mapping needs it
- IPv4 stays internal to namespace (health checks only); all external traffic uses IPv6
- Egress proxy is NOT used — IPv6 goes natively through the kernel stack
- A restore moves the guest to the clone's own address. A listener bound to the snapshot's
  address (not `::`) keeps answering on the clone's: fc-agent keeps that address on `lo`,
  deprecated, and DNATs the clone's address to it for the listener's port
  (`fc-agent/src/retired_address.rs`, `test_routed_clone_reaches_a_listener_on_the_snapshot_address`)
- `--ipv6-prefix` is also read from `FCVM_IPV6_PREFIX`. On a host whose own addresses are not a routable /64, set it to the host's delegated subnet: the routed tests pass no prefix, so without it they stop at "routed mode preflight check failed" before a VM boots

**Loopback IP Allocation** (`src/state/manager.rs`):
- Leased host-wide with an abstract Unix socket (`fcvm-loopback-<address>`), which exactly one process wins and the kernel releases when that process dies, so VMs of other data directories and other users skip it (#1882)
- The lease writes no state of its own, so a start writes its state five times, not six. A start leases before its name claim (`lease_loopback_ip_for_claim`), and the claim's write, the VM's first state, carries the address: a restore's published port listens on it before the restore writes the state again, and a VM is never listed without the address its ports are on. Until the claim has written the state the lease's guard gives the address back (a refused name, a dropped start); after it `delete_state` does
- The search starts at an address picked from the vm_id (127.0.0.2 to 127.0.255.254), so it takes no lock and reads no other VM's state

### btrfs CoW Reflinks

**Performance: `cp --reflink` 1.7 ms and `btrfs subvolume snapshot` 3.7 ms, against 344 ms for a full copy of 2.7 GiB (PERFORMANCE.md). A clone reflinks a snapshot disk of at most 128 extents and normally snapshots the subvolume of a larger one**

**Architecture:**
- All data under `/mnt/fcvm-btrfs/` — native btrfs used directly if host is btrfs, otherwise a loopback image is created (size from `paths.btrfs_size` in rootfs-config.toml, default 60G)
- Base rootfs: `/mnt/fcvm-btrfs/rootfs/layer2-{sha}.raw` (~10GB raw disk with Ubuntu 24.04 + Podman)
- VM disks: `/mnt/fcvm-btrfs/vm-disks/{bucket}/{vm_id}/disks/rootfs.raw` (sparse, expanded per `--rootfs-size`), in the VM's disk directory; its sockets are in its runtime directory on tmpfs (`<runtime_dir>/vm/<16 hex digits of the id>`)
- A snapshot keeps its disks (`disk.raw` and the extra disks) in `snapshots/{tag}/disk/`, a btrfs subvolume, and a
  clone's `disks/` directory is one subvolume snapshot of it with the disk renamed to `rootfs.raw`, made in fcvm's own
  process with `BTRFS_IOC_SNAP_CREATE_V2` (`snapshot_subvolume`; a start forks and execs no `btrfs` tool). A reflink
  copy of the disk is O(extents): 9 to 11 s per clone on a 154 GB www root disk with 860,177 extents, 11 of a 25 s
  restore ACK (2026-10-15); the subvolume snapshot costs one transaction commit whatever the extent count: 20 to 60 ms
  on a quiet host, 0.2 to 1.0 s on a shared devserver at load 14 to 46. The disks sit in their own
  subvolume because taking a snapshot flushes the source subvolume's dirty data first, and the memory image of a
  fresh snapshot can hold tens of GiB of it, while unlinking a shared file inside a snapshot costs one reference per
  extent (2.57 s for a 128 GiB memory image of 2,969,599 extents). Where the store cannot make a subvolume (not
  btrfs, or btrfs behind a FUSE map in a nested guest) `disk/` is an ordinary directory and the clone reflinks the
  disk as before, and so does an unprivileged clone of a snapshot another user made (a snapshot keeps every inode's
  owner, so it would get a disk it cannot write or remove). A clone of a disk known to
  have at most `CLONE_REFLINK_MAX_EXTENTS` (128) extents reflinks it into a plain directory. Every other clone takes
  the subvolume snapshot and falls back to a reflink only when the snapshot is refused, with one exception: while a snapshot
  create runs on the store, a clone of disks of at most `REFLINK_MAX_EXTENTS` extents reflinks, holding one of the
  store's 8 reflink slots (`src/storage/creates_in_flight.rs`, #2301), into a plain directory, since creating an empty
  subvolume waits on the same commit (#2338). The snapshot ends in a transaction commit, and
  that commit waits out what the create has dirtied: in `potatobench burst` at 8 wakes beside 8 sleeps (7.3.6-fcvm,
  three local NVMe disks in btrfs RAID0) the clone's disk step took 17 to 21 ms at the median and 55 to 62 ms at
  p90 as a subvolume snapshot, 19 and 28 to 30 ms as a reflink, and wakes took p50 140 to 152 ms, p90 233 ms against
  124 to 125 ms and 163 ms. A create also holds its paused source 70 to 130 ms on that commit when the source's disk
  directory is a subvolume, against 10 ms for the reflink of a reflinked clone's disk. On fcvm's host kernel (7.3.3-fcvm, one local NVMe device, a standalone microbenchmark of 2000
  operations, 2026-11-28) reflinks of an 871-extent file ran one after another at 230 to 250 per second at every
  concurrency from 1 to 512, from one file, 16 reflinked copies or 16 byte copies alike: they serialize on the root of
  the one subvolume tree the clones land in (`btrfs_lock_root_node < btrfs_insert_replace_extent < btrfs_clone`), and
  unlinking reflinked files queues on the same tree (150 to 300 per second). Subvolume snapshots ran at 1,500 per
  second alone (against 250 for reflinks), 7,000 at 16 at once and 13,800 at 128, because the snapshots that wait
  together share one commit. Through fcvm at C=512 the 8 clones of 2000 that took a reflink slot, when there were slots, took 4.8 to
  7.8 s each, the slowest 0.4% of the starts (p99 was 1.6 s). `rm -rf` removes
  subvolumes, so teardown is unchanged, but btrfs reclaims a removed subvolume's space on its cleaner thread after the rmdir returns, where an unlinked reflink
  freed its space at once; `df` right after many clone teardowns can read high for a while.
- Each snapshot directory is a btrfs subvolume too, and a diff snapshot is staged as a subvolume snapshot of its
  parent's directory, keeping only the parent's `memory.bin`, which the diff is then written into
  (`stage_from_parent_subvolume`, by the same ioctl). A memory file written by in-place diffs fragments: one
  written by eight of them held 11,824,233 extents, a reflink of it took 133 s and removing that copy 52 s, while the subvolume snapshot and
  its delete each finished within a second (2026-10-27). The parent's directory was synced when its own snapshot
  finished, so the flush a subvolume snapshot does first finds little. Snapshot directories are deleted with
  `btrfs subvolume delete` (`remove_snapshot_dir`), which detaches them at once, where `rm -rf` would drop the memory
  file's references one by one first. A parent that is not a subvolume (made before this, or on a store that cannot
  make one) is reflinked as before. An unprivileged user may delete a subvolume only on a filesystem mounted with
  `user_subvol_rm_allowed`; fcvm's own loopback store is mounted with it, and on a btrfs store mounted without it a
  rootless delete falls back to removing the files one by one.
- A disk that goes from one `--memory-dir` snapshot to the next (a potato player's) keeps the extents each life's
  scattered writes made, and counting and reflinking it while the VM is paused costs about 1.1 ms per 100 extents, the
  next wake's reflink nearly as much (#3049). `prepare_snapshot_disk_extents_pinned` therefore rewrites the 8 most
  crowded 256 KiB windows of a staged disk of more than 256 extents (`compact_crowded_windows`), with no sync and so no
  transaction commit. A defrag of the whole image took 63 to 80 ms, the 8 windows 4.7 ms.
- **A deleted subvolume is dropped when fcvm deletes it, not at the next 30 s tick** (#2266,
  `src/storage/cleaner.rs`). The cleaner thread runs when the transaction kthread wakes it, once a commit interval,
  so every generation a host's snapshot creates deleted in 30 s was dropped in one pass. A dead generation costs the
  cleaner one data reference drop per extent of its memory file (the diff written into the next generation copied
  every leaf): 6,008 at the median in `potatobench burst` at 8 wakes and 8 sleeps, about 4 million in 70 trials.
  The pass held btrfs's metadata reservations at their ceiling for 2 to 4 s, and every restore's `mkdir`, xattr and
  reflink waited on a reservation ticket behind it, 0.6 to 1.3 s, together. `remove_snapshot_dir` and a VM's teardown
  (a generation mapped by the VMM is queued only when the VMM exits) count the queued dead subvolumes
  (`BTRFS_IOC_SUBVOL_SYNC_WAIT`) and, when there are some, ask for a commit (`BTRFS_IOC_START_SYNC`), on whose pass the
  transaction kthread wakes the cleaner. The request is made by a helper, `fcvm __btrfs-kick` (comm
  `fcvm-btrfs-kick`), never by the deleting process: the request waits for its transaction to start committing, and
  one made while the kthread is in a commit of its own waits the kthread's whole 30 s interval. The helper is exec'd
  (none of the caller's mappings), moves itself to the cgroup its caller left for its VM scope before the exec (the
  scope's `rmdir` does not meet it), keeps none of the caller's descriptors but the lock, and is reaped by a thread
  of the caller. At most one is in flight per filesystem and data directory: it holds an exclusive `flock` on
  `<data_dir>/btrfs-kick-<filesystem uuid>.lock` (0600; the uuid from `BTRFS_IOC_FS_INFO`, which every subvolume
  shares; a symlink, a non-file or a file of two links at that path is refused, since root hands the file to the
  store's owner), and a caller that finds it held asks nothing. Only the fcvm binary starts it (`cleaner::enable`),
  not a library caller, and not with `FCVM_CGROUP_PARENT=none`: a harness that placed fcvm removes its cgroup once
  fcvm exits, and the helper would still be in it. It holds two descriptors on the store until it exits, so an `umount` of the store within one
  commit interval of a deletion can fail with EBUSY. The stray-VM checks (`scripts/lib/vm-evidence.sh`,
  `bench/chromium/corpus_mem.py`) leave it out. Made in the deleting process (#2277), teardowns waited 30.0 s in
  `btrfs_commit_transaction_async < btrfs_ioctl_start_sync`, and a bulk `snapshots prune --all` of 447 snapshots ran
  over 86 minutes on CI (#2307). Remounting the store with `commit=1` (a commit and a cleaner pass every
  second) measured worse: p50 142 ms and p99 354 ms, against 130 and 172 on the default in the same session.
- Each write into an in-place diff's memory file costs about the same whatever its length (0.2 to 0.4 ms on a
  file shared with its parent), so the save time follows the number of writes, and a diff of a 128 GiB guest is
  millions of runs of one or two pages. The Firecracker fork therefore writes clean gaps of up to 4 pages with the
  runs around them (in a userfaultfd-restored VM every clean page; elsewhere only pages the VM has mapped or, for
  file-backed memory, pages in the page cache). Measured on the v1.17.0-based pin and not repeated since: one
  15.7 GB diff of 2,025,511 runs, replayed into a copy of its parent's memory file, took 810 s as written and
  302 s bridged (839,660 writes, 25.5 GB), and a paused guest compared page by page with the file its diff wrote
  matched in all 3,608,512 mapped pages. In a userfaultfd-restored VM a bridged page the guest never touched is
  read through the memory server, so in copy mode it becomes private to the paused VM, and a save inside the
  clone's recording window adds it to the snapshot's working set, which later clones then replay.
- A snapshot's memory file is nodatacow (`chattr +C`, `create_memory_file_nodatacow`), so it is stored
  uncompressed even on a store mounted with `compress-force`: btrfs compresses only copy-on-write data. A
  compressed memory file makes every scattered 4 KiB read decompress its whole 128 KiB extent; replaying a
  72 GiB working set took 64 to 83 s compressed and 32 s uncompressed (128 GiB www guest, 2026-11-04). It costs
  disk: that file took 47 GiB compressed and takes 128 GiB uncompressed. A Full snapshot gets a new nodatacow
  file; a diff, in place or merged, keeps its parent's flag (so its copy of the parent can share extents), and a
  chain made before this stays compressed until its next Full snapshot.
- A diff written into a file that shares its parent's extents lands in new extents, and btrfs frees an extent
  only when no block of it is referenced, so once the parent is deleted the diff snapshot keeps the whole of
  every parent extent it still references: 189 GiB on disk for a 126 GiB memory file (#1810). `snapshots delete`
  and `snapshots prune` then rewrite each surviving snapshot linked to the deleted one by `parent_snapshot` as
  one sequential copy renamed over its memory file (`src/storage/compact.rs`), when the file shares no extent
  with another (a copy of shared data would take its space again; a sibling is rewritten once it is the last)
  and keeps at least one byte in eight more than it references. The copy keeps bytes, holes, owner, nodatacow
  flag and nanosecond mtime, so the recorded working set stays valid, and is not published if it cannot keep the
  file's owner and group. The copy and the rename run under the snapshot's generation lock shared and its
  `<tag>.stage-lock` exclusively, which every create holds shared on its parent: a create staging from the
  snapshot or replacing it meanwhile would carry the copy where its reclaim record does not follow, so it waits.
  The rename runs only after checking the file is the one copied and still shares nothing.
  `deleting_the_parent_frees_the_extents_its_diff_replaced` (tests/test_snapshot_memory_rewrite.rs) measures it.
- Initrd: `/mnt/fcvm-btrfs/initrd/fc-agent-{sha}.initrd` (injects fc-agent at boot)

**Per-VM Disk Sizing (`--rootfs-size`):**
- Default: `10G` — ensures at least 10G free space on root filesystem
- After btrfs reflink copy, `ensure_free_space()` auto-detects filesystem type: ext4 uses `dumpe2fs` + `truncate` + `resize2fs`; btrfs uses `btrfs dump-super` + `truncate` (guest resizes btrfs at boot)
- Sparse files: only written blocks use real disk space (50G file with 2G content uses ~2G)
- Included in `FirecrackerConfig.rootfs_size` → affects snapshot cache key (different sizes = different snapshots)
- Clones inherit parent's disk size naturally (reflink copies the already-resized file)
- Implementation: `src/storage/disk.rs::ensure_free_space()`, called from `src/commands/podman/vm_config.rs`

**Layer System:**
The rootfs is named after the SHA of a combined script that includes:
- Init script (embeds install script + setup script)
- Kernel URL
- Download script (packages + Ubuntu codename)

This ensures automatic cache invalidation when:
- The init logic, install script, or setup script changes
- The kernel URL changes (different kernel version)
- The package list or target Ubuntu version changes

**Package Download:**
Packages are downloaded using `podman run ubuntu:{codename}` with `apt-get install --download-only`.
This ensures packages match the target Ubuntu version (Noble/24.04), not the host OS.
The `codename` is specified in `rootfs-config.toml`.

**Setup Verification:**
Layer 2 setup writes a marker file `/etc/fcvm-setup-complete` and prints `FCVM_SETUP_COMPLETE` to serial console on successful completion.
After the setup VM exits, fcvm checks the serial console output for the completion marker.
If missing, setup fails with a clear error.

The initrd contains a statically-linked busybox and fc-agent binary, injected at boot before systemd.

**Setup**: Run `make setup-fcvm` before tests (called automatically by `make test-root` or `make container-test-all`).

**Content-Addressed Caching**

All assets are content-addressed - changing the input automatically creates new output:
- **Kernel**: Cached by URL hash. Different URL = new kernel.
- **Rootfs**: Cached by setup script SHA. Change script = new rootfs.
- **Initrd**: Cached by fc-agent binary SHA. Rebuild fc-agent = new initrd.

**NEVER manually delete cached assets.** Just rebuild and run `make setup-fcvm`:
```bash
# Change fc-agent code, then:
cargo build --release -p fc-agent
make setup-fcvm  # Creates new initrd with new SHA

# Change rootfs-config.toml, then:
make setup-fcvm  # Creates new rootfs with new SHA
```

**Custom Kernel (Nested Virtualization)**

Use `--kernel-profile` flag for named kernel configurations:
```bash
# Build nested kernel with CONFIG_KVM=y
fcvm setup --kernel-profile nested --build-kernels

# Run VM with nested kernel profile
sudo fcvm podman run --name my-vm --network bridged \
    --kernel-profile nested \
    nginx:alpine
```

**Kernel Build Architecture:**
- **Config is source of truth**: All kernel versions and build settings flow from `rootfs-config.toml`
- **No hardcoded versions**: Version numbers like `6.18.3` are ONLY in config, never in Rust code
- **Dynamic build scripts**: Rust generates build scripts on-the-fly (no `build.sh` or `build-host.sh` in source)
- **Config sync**: `make build` automatically syncs embedded config to `~/.config/fcvm/` via `fcvm setup --generate-config --force`
- **Content-addressed**: Kernel SHA computed from `build_inputs` patterns (config + patches)

Key config fields in `[kernel_profiles.nested.arm64]`:
```toml
kernel_version = "6.18.3"              # Version to download/build
kernel_repo = "ejc3/fcvm"           # GitHub repo for releases
build_inputs = ["kernel/nested.conf", "kernel/patches/*.patch"]  # Files for SHA
kernel_config = "kernel/nested.conf"   # Kernel .config
patches_dir = "kernel/patches"         # Directory with patches
```

**Creating/Editing Kernel Patches:**
```bash
make kernel-patch-create PROFILE=nested NAME=0004-my-fix FILE=fs/fuse/dir.c
make kernel-patch-edit PROFILE=nested PATCH=0002
make kernel-patch-validate PROFILE=nested
```

NEVER hand-write patches - the hunk counts will be wrong. Always use the helper script which generates proper `git format-patch` output.

When a patch change doesn't fix the issue, the bug is incomplete root cause analysis - not "needs a workaround". Adding workarounds (env vars, flags) masks bugs. Find and fix ALL causes.

### NEVER Assume - Always Investigate

**Disabling tests is NEVER acceptable.** When a test fails:
1. **Don't assume** the test is wrong or the limitation is fundamental
2. **Don't assume** someone else's workaround (like #[ignore]) was correct
3. **Investigate** the actual code path - read the library source
4. **Find the root cause** - there's usually a missing initialization or config

**Example anti-pattern (O_WRONLY + writeback cache):**
```
❌ WRONG: "O_WRONLY is fundamentally incompatible with writeback cache"
   → Added #[ignore] to test
   → Assumed the limitation was in FUSE kernel design

✅ CORRECT: Read fuse-backend-rs source code
   → Found get_writeback_open_flags() exists and promotes O_WRONLY → O_RDWR
   → But init() wasn't being called to enable the writeback flag
   → Fixed by calling inner.init(FsOptions::WRITEBACK_CACHE)
   → Test passes, no workaround needed
```

**The fix is almost always in the code, not in disabling tests.**

NEVER manually edit rootfs files. The setup script in `rootfs-config.toml` and `src/setup/rootfs.rs` control what gets installed.

### Memory Sharing (UFFD)

**Workflow:**
```bash
# 1. Start baseline VM
fcvm podman run --name baseline --network bridged nginx:alpine

# 2. Create snapshot from running VM
fcvm snapshot create --pid <baseline_pid> --tag my-snapshot

# 3. Start memory server (serves pages via UFFD)
fcvm snapshot serve my-snapshot    # Creates /mnt/fcvm-btrfs/uffd-my-snapshot-<pid>-<pid_start_time>.sock

# 4. Spawn clones from the memory server
fcvm snapshot run --pid <serve_pid> --name clone1
```

**How it works:**
- Two modes, chosen by `--uffd-mode` / `FCVM_UFFD_MODE` (default `copy`; an NV2
  snapshot is always served in copy mode):
  - `copy`: the server maps the snapshot file read-only, so the page cache holds one
    copy. Guest RAM is anonymous memory, and each fault is filled with `UFFDIO_COPY`,
    a private per-clone copy of the page. Once it has bound its socket, the server maps
    the file's holes (`SEEK_HOLE`) on a thread of its own and publishes the map when it is
    whole (`published the hole map` with `hole_mib` and `build_ms`). Until then every
    fault is served from the file, which reads a hole as zeros. The memory file is
    flushed first, on that thread, with FIEMAP's sync flag, because `fdatasync` does
    nothing on an overlay mounted `volatile`, as podman mounts a container's root with
    `--rm`; with `fdatasync` where there is no FIEMAP. fuse-pipe with the writeback cache in a
    nested L1 answers `SEEK_HOLE` from what it has written back. btrfs looks at every
    dirty run of the file for each seek and holds a lock meanwhile that page reads and
    the writeback need: a restore right after an import, with 13 GB of the memory file
    still dirty, served its clone nothing for 15 minutes. Once the map is published, a
    fault on a hole, or on a page the clone's balloon gave back, is answered with zeros
    and the file is not read. Long holes leave the userfaultfd at that moment
    (`src/uffd/handover.rs`), so the kernel answers a touch of them, with 2 MiB pages
    for a clone without dirty tracking. In what stays, a read fault gets
    `UFFDIO_ZEROPAGE`: the kernel's shared zero page, read-only, so it costs the clone
    no memory until the guest writes it, and that write is a copy-on-write fault the
    server never sees. A write fault gets a private copy of zeros, mapped writable, so
    the write does not fault again. So does every fault of an NV2 clone, because on
    arm64 that copy-on-write drops every nested stage-2 mapping (see "Copy-on-write on
    the File backend"), and every fault on hugetlb memory, which
    refuses `UFFDIO_ZEROPAGE`.
  - `minor`: at startup the server copies the snapshot into one memfd (all-zero 4 KiB
    pages stay holes), seals it, and passes a read-only descriptor to every clone's
    Firecracker over the handshake socket. Guest RAM maps it `MAP_PRIVATE`, and each
    minor fault is resolved with `UFFDIO_CONTINUE`, which maps the shared page
    read-only. Clean pages have one physical copy across all clones; a page a clone
    writes becomes private to it.
  - Copy mode answers demand faults on fault workers (`FCVM_UFFD_FAULT_WORKERS`, 0 for
    none; #1050): one pool per memory server, started when its first copy-mode clone
    connects and shared by every clone, the host's core count (at least 16, at most 256) by
    default. Each clone queues on a lane of its own (its userfaultfd, its gate, where its
    returns go), and a clone that ends stops its lane, waits for the fills a worker is in, and
    leaves its queued faults to be skipped unread. Sixteen threads started and joined for
    every clone cost the serve its `mmap_lock` and the host's `tasklist_lock` with hundreds
    of clones restoring at once. The handler reads events up to 64 at a time with one
    `read()` and decides each fault's answer. A fault whose answer is the snapshot's bytes,
    whose source page is in the host page cache (one `mincore`), and whose read held at most
    4 events (`HANDLER_COPY_MAX_READ`) is copied on the handler: handing it over cost more
    than the copy. That needs `mincore` to answer for the memory file, which it does only
    when the server owns the file, may write it, or is root (`may_ask_residency`); for
    another user's snapshot it reports every page cached, so there every fault is handed
    over. A burst of 2000 one-vCPU clones at 512 ran at 61 to 63 clones/s with every
    fault handed over and 153 to 157 with cached faults copied on the handler, and none of
    its reads held more than 4 events. From a larger read a cached fault goes to a worker, so
    a guest with many faulting vCPUs has its copies made in parallel. With every cached fault
    copied on the handler, a 32-vCPU guest faulting 6.5 M pages from an evicted memory file
    queued 3.29 M copies behind it, 97 percent from reads of 9 to 32 events, and took 17.3
    to 19.1 s against 14.1 to 15.1 s with every fault handed over; with the read-size limit
    it took 14.3 to 15.8 s against 14.5 to 14.9 s (another session). Each clone's exit
    logs a `fault routing` line: the faults copied on the handler, the faults handed to a
    worker, and every fault, each by the size of the read that returned it. Every other
    fault a free worker answers: it reads the source page, which is where a page that is
    not in the host page cache waits on the disk, and fills it. A read
    held up by the disk holds up one worker instead of every fault behind it, and the
    copies run on several threads. A worker takes the replay gate from its generation check
    through one fill, after the source read, so a REMOVE read after the answer was decided
    sends the job back to the handler, which decides it again as it does a parked fault's
    retry, and every REMOVE of a read is recorded before any fault of that read is
    answered. Faults on pages the balloon gave back, parked faults, fault-around (which
    turns the workers off), minor mode and every fault while working-set replay runs stay
    on the handler (#1694): replay copies from the handler's task between drains, so a fault
    answered there goes ahead of it, while one handed to a worker waited behind the replay
    workers' copies and reads. Measured in one session against handing them over, on the
    same 32 GiB guest: under page cache pressure with reads limited to 200 MiB/s, healthy in
    7.5 to 8.0 s against 91.8 s; with 16 processes allocating 1 GiB each during replay, 8.4 to
    8.5 s against 9.8 to 10.0 s; with no recorded set (no replay) unchanged, 12.6 to 13.2 s
    against 12.6 to 12.9 s. Sending only faults on uncached sources to the workers during
    replay won the allocation case (8.4 to 8.5 s) but not the pressure case (91.8 s). Measured on a 32 GiB,
    32-vCPU guest whose first heavy allocation after a restore reclaimed its page cache
    (6.5 M faults, memory file evicted, 1 ms read latency): 21.0 to 21.5 s with one event
    per read and no workers, 12.7 to 13.1 s with 8 to 32 workers; the same work run again
    in that guest took 1.0 s. With one event per read the workers gained 5 percent: the
    handler spent about 28 s of CPU per run in the kernel's read and wake paths.
- Server uses tokio AsyncFd to handle UFFD events non-blocking
- tokio::select! multiplexes: accept new VMs + monitor VM exits
- Each VM gets dedicated async task (JoinSet) for page faults
- All clone tasks share one `Arc<PageSource>`: the copy-mode mapping or the
  minor-mode memfd.
- A call that a page fault of the guest can wait for is logged as a warning once it has
  taken a second, and again each time it has taken twice as long (`src/uffd/stall.rs`): a
  read of the memory file, a copy into the guest, and the handler's wait for the copies in
  flight. A walk of the memory file's holes that takes so long is logged the same way, as
  information. Each call is marked where it is made, because its thread is inside the kernel
  and logs nothing. The server's thread `fcvm-stalls` looks at the marks.
- The serve runs until SIGTERM, or SIGINT when none of its clones is running (with
  clones running, a second SIGINT within 3 s), or until the server task fails.
  Shutdown stops this serve's clones first (SIGTERM, then SIGKILL after a timeout)
  and then cancels the server. The server stops accepting and keeps serving any
  still-connected clone until its Firecracker exit is seen through its pidfd.

**Memory efficiency:**
- UFFD path, copy mode: every page a clone faults, and with prefetch on (the
  default) every page of the replayed recorded set, is a private copy in that
  clone. Minor mode: faulted and replayed clean pages map the one shared memfd,
  and only pages a clone writes become private to it.
- File-backend restores (`snapshot run --snapshot`): clones genuinely share
  clean pages via the page cache (MAP_PRIVATE) — measured 3x 1GiB clones
  ≈ 230MiB total PSS, with or without dirty tracking (#632). Hugepage and NV2
  snapshots never take this path: `snapshot run --snapshot` restores them through
  an implicit UFFD server (`direct_restore_memory`)

### Working-Set Replay (`--uffd-prefetch`, default on)

Demand paging is the UFFD path's latency tax. Commit 86a05b9a (not on main) reports,
from a 2026-08-08 Chromium run that is not committed, ~56,300 faults per clone and
316 ms more request latency than a file-backed restore of the same image. Its ~5.6 us
per fault equals 316 ms divided by 56,300. The same message gives a pairwise page-set
Jaccard median of 0.927 across 8 clones, 82.2% of the union faulted by all 8, and 8.6%
of faults on the page after the previous fault. The only committed fault record is
`bench/chromium/results/faultbench-0813-073507-690998`. It used 2 GiB guests with
prefetch at its unrecorded default, and its trace holds demand faults only, so replayed
pages are absent from it. It gives a mean pairwise Jaccard of 0.69 in copy mode and
0.65 in minor mode (lowest pair 0.54), and 49% and 42% of the union faulted by every
restore. It also shows 1.9 to 5.0% of faults on the next page, and 45 to 59% of faults
per request in runs of 4 or more consecutive pages. Clones fault an overlapping set of
pages in a different order each time, so the server records the SET and replays it. On
the synthetic page, replay cut the request median from 762.6 to 477.9 ms on one golden
(`results/reqbench-134b408e1a3d42feb866bb4c5fed774c` off,
`results/reqbench-9c23e9d7da424351a390b5c1ddfd8e1d` on; commit e78350c5 names which run
had prefetch on). Fault-around (below) covers neighbouring pages and is measured
separately.

- **Record**: every demand fault within the clone's recording window marks its snapshot
  file offset in a 4 KiB-granular bitmap (32 KiB per GiB of guest RAM). A fault that is
  on a page the clone's balloon gave back when it is first read is the exception: it is
  answered with zeros and not recorded. A fault on a hole in the memory file (copy mode)
  is answered with zeros and recorded like any other. The window starts
  at the clone's UFFD handshake and defaults to 300 s (`--uffd-prefetch-record-window` /
  `FCVM_UFFD_PREFETCH_RECORD_WINDOW`; 0 records nothing; issue #858). Later faults are
  served but not recorded. Only a few clones record (#955; before, every clone's window was
  unioned in, so the set grew with every clone of a snapshot): at most
  `RECORDING_CLONES` (4) clones of a server record at once, and each of the 11 first-touch
  tiers freezes once four recordings have covered it. A recording covers a bounded tier when
  its fault service ran with the window open through that tier's upper bound (elapsed
  fault-service time, not workload success), and covers every tier when its window closed.
  An empty recording on an empty store does not count; once the store holds pages to replay,
  a covering recording with zero misses still counts so a complete set freezes at four. The
  sidecar carries per-tier counts (format version 4: a v3 sidecar is dropped with a warning
  and re-recorded on upgrade, and a v3 archive imports without a set under the existing
  version warning; an older serve sharing the snapshot rewrites v3 over it, which loses the
  hint and corrupts nothing). Under the sidecar flock, each publication checks the freshly
  read disk copy for frozen tiers, drops granules and stamp moves into any tier already
  frozen on disk, replaces its local copy of frozen tiers with the disk's, and adds its
  unpublished per-tier counts capped at four, so servers recording at once sum their counts
  and a wave passing four together is kept whole per tier. A serve stops admitting recorders
  once all 11 tiers are frozen. A publication the busy sidecar skipped is retried on the
  fault handler's 10 s progress tick, when the clone exits, and once more at shutdown, after
  the stopping server's writer has drained. The server logs `froze the recorded working set`
  once when every tier freezes; to re-record, stop the serve, delete the sidecar and start
  it again. A recording clone's
  bitmap is unioned into the serve process's in-memory set when its window closes, while the
  clone keeps running, or when it exits first, and scheduled onto one bounded, coalescing
  background writer. The writer publishes `<memory.bin>.working-set` (or `@NAME`, below) beside the snapshot under
  an `flock` + atomic rename, and only writes when the union or the count changed. Persistence is a performance hint: sidecar lock contention skips that
  publication attempt without delaying clone teardown or admission slots; the in-memory union
  remains available for the next request. A stopping server waits up to 10 s for publications
  already scheduled, after its last clone has gone: without the wait a serve stopped right
  after its clone exited published nothing, and four restores of a 128 GiB guest in a row
  replayed no set. `podman prepare` records a set for a snapshot that has none: it restores
  the snapshot once with `snapshot run --exec true` through a memory server and tears the
  clone down (`--no-record-working-set` skips it), so the first restore after a prepare
  replays a set (#955). Publication also takes the
  snapshot generation lock shared from the final image-identity check through the atomic
  rename. Snapshot replacement takes that lock exclusively, so it either finishes before the
  check (the old clone declines to publish) or waits until an active publication completes; it
  cannot land in between.
- **One set per workload (`--working-set-key NAME`)**: the server cannot tell what a clone will
  do or how long it will live, so without a key every serve of a snapshot shares one set, and a
  workload whose clones are held for minutes adds pages that every short clone then replays.
  Measured on a 256 MiB guest: a set of 8,883 pages grew to 17,249 (recordings 4, frozen) after
  1,000 long-held clones, 7,082 of the added pages first touched after 2 s (clusters at 2.8 to
  2.9 s and about 91.8 s), and the 1 s clones replaying it at 500 starts/s went into direct
  reclaim (329 healthy/s, an OOM kill, 0.50 CPU-s per start against 0.17).
  `snapshot serve --working-set-key NAME` (`FCVM_UFFD_WORKING_SET_KEY`, also the only way to
  key the implicit server inside `snapshot run`) records and replays `memory.bin.working-set@NAME`
  with its own `.lock`, under the same image key, generation lock, flock protocol, freeze count,
  byte cap and warm-up as the unkeyed set. NAME is `[a-z0-9][a-z0-9-]{0,62}`; anything else
  refuses the serve (or fails the restore at setup). A new key starts empty and is not seeded
  from the unkeyed set: its first clones demand-fault and record. Without a key the files and
  behaviour are what they were, including the growth above. Keyed sets are host-local: `snapshot
  export` leaves them behind like lock files, and `--inherit-working-set`, import, `podman
  prepare`'s recording and `snapshot create`'s probe use the unkeyed set only. The serve's
  working-set log lines carry `working_set_key` (`(none)` when unkeyed). Per-tier freezing
  applies inside each key, so a short-lived workload freezes the early tiers its clones cover
  instead of growing its own sidecar indefinitely.
- **First-touch order**: each recorded granule also keeps when it was first touched, in tenths
  of a second after its clone's handshake (`FirstTouch`, 2 bytes per granule; the sidecar is
  format version 2, and a version 1 file is dropped and re-recorded). Merging keeps the earlier
  time, so the set converges on when the guest first needs each page, and a merge that only
  makes a time earlier is published like one that adds granules. Replay and the warm-up walk the
  set in 11 tiers (the first half second, then doubling: 1 s, 2 s, 4 s and so on, the last also
  holding granules with no known time), ascending offset within a tier (`OrderedRuns`), so the
  pages the restore path and the first requests touch are mapped first rather than wherever
  their offset falls in a replay of tens of GiB.
- **Replay**: at handshake the recorded set is coalesced into runs, mapped into that clone's
  regions, aligned to its page size, and populated in 2 MiB `UFFDIO_COPY`/`UFFDIO_CONTINUE`
  chunks. Replay starts during the snapshot load, when Firecracker hands the server its
  userfaultfd (fcvm loads with `resume_vm: false`), but nothing waits for it: fcvm patches
  the root drive and resumes the guest as soon as the load returns, and replay continues
  while the guest runs. The handler drains pending demand faults before every populate
  call it makes itself, so a demand fault waits behind at most one of the handler's calls.
  Replay yields to the runtime once per batch (one 2 MiB chunk, or 32 populate calls when the
  runs are small), because a yield after every small copy cost more than the copy. In copy
  mode the copies of plain runs go to the server's replay pool (`--uffd-replay-threads`,
  `FCVM_UFFD_REPLAY_THREADS`; `snapshot serve` defaults to the host's core count up to 64, a
  restore's implicit server to 8 or the core count if lower): a large guest's
  set is millions of runs a few pages long (one 128 GiB guest: 2.36 M pages in 1.00 M runs,
  and merging runs across gaps of up to 4 pages would have cost 39 percent more pages), so
  replay is bound by `UFFDIO_COPY` calls, about 15 us each, and one thread took 15.3 s for
  that set while the guest demand-faulted 479,129 pages replay had not reached. The handler
  still plans the segments, steps over given-back pages and holes, copies zeros itself, and
  keeps serving demand faults, also while it waits for room in the workers' queue and for
  their last outcomes; the workers' copies run beside the handler's fault service, never ahead
  of it in the queue. A job is a batch of up to 64 runs, or one 2 MiB chunk of bytes, through
  a bounded queue: one queue slot, one wake of the handler and one outcome per batch, not per
  run. The pool is started once, when the server's first clone replays, and every clone
  copies on it through a lane of its own: the lane holds the clone's queue (the pool's
  threads times 4 jobs), a duplicate of its userfaultfd and its gate, and the pool's threads
  take jobs from the lanes round-robin, so a clone that queues one job waits behind one job
  of each other clone, not behind their whole sets. Starting eight threads per clone cost the
  serve 1035 ms of lock wait per clone (`mmap_lock` for the threads' stacks, `tasklist_lock`
  for their creation and exit) with 512 clones restoring at once. A clone whose replay ends,
  finished or not, takes its lane out of the pool with its queued jobs, and a thread inside
  one of its jobs stops at its next copy; a thread that finds a clone's VMM gone reports it on
  that clone's lane and keeps serving, and a job that panics is reported refused. A copy the
  kernel refuses
  while a REMOVE is queued and unread is retried a millisecond apart until it lands or the
  generation moves; if the retries do not clear the refusal within 2 s, the rest of the job
  falls back to demand paging. A clone on 2 MiB hugetlb pages copies one page per piece,
  since `UFFDIO_COPY` takes nothing smaller than the registered page. A balloon REMOVE the handler
  reads lets the kernel zap the range and accept copies into it again, so a run planned
  before it must not be copied after it: every job carries the generation it was planned
  under, the handler moves the generation when it records a REMOVE, a worker checks it before
  each copy, and a stale job goes back to the handler, which plans it again against the
  given-back pages, as it does with a job it still held when the generation moved. The check
  and the copy are kept apart from the read by a futex-backed gate (`ReplayGate`): the handler holds
  it across each event read and waits for the copies in flight first, a worker holds it from
  its check through one copy (at most 64 KiB on 4 KiB pages, one page on 2 MiB hugetlb
  pages), and a worker that finds the handler reading parks until the read ends. The uncontended
  fast path is one atomic CAS with zero syscalls; contended callers park on separate reader and
  copier bitsets (`FUTEX_WAIT_BITSET` / `FUTEX_WAKE_BITSET`, private) instead of spinning across
  blocking `UFFDIO_COPY` / `read_events` syscalls or preemptions (spinning burned 25 to 28 CPU-ms
  per start at 700 to 775 starts/s on 192 cores). The handler takes the gate only when the queue is
  readable (one `poll` before each chunk it plans). The runs of a planned range come out of a
  cursor (`PlainRuns`) one at a time, so a dense 128 GiB set, 2 M runs of 64 KiB, costs the
  fault server no list. A
  pool that cannot start means the handler copies alone, as it does in minor mode, and the
  next clone tries to start it again. The runs of a job that a REMOVE read while the workers are finished turned
  stale are left to demand paging, as a refused copy's are. The replay line carries `replay_threads`, `worker_jobs`,
  `worker_runs`, `worker_populated_mib` and `worker_jobs_replanned`. Every recorded run is
  planned. The plan is an iterator over the recorded bitmap, so planning costs no memory, its
  work is bounded by the image size, and no cap drops part of a large guest's set when it
  fragments into millions of runs. A recorded page the clone's balloon has given back
  by the time replay reaches it is stepped over. In copy mode a recorded page that is a
  hole in the memory file is filled with zeros without reading the file. A hole the
  snapshot generation's write set names (`storage::write_set`: the pages a clone writes
  soon after restore) gets a private copy of zeros. `snapshot create` records both sets
  for a cold snapshot with one probe clone, restored through a copy-mode server that
  records the working set and tracks the clone's writes with userfaultfd write-protection
  (`uffd::WriteTracker`); write-protection is registered for that probe only. Any
  other recorded hole is mapped to the kernel's shared zero page with one
  `UFFDIO_ZEROPAGE`, as a read fault on a hole is, so a replaying clone holds no memory
  for zeros it only reads. A write to the zero page is a copy-on-write fault, and on arm64
  its MMU-notifier invalidate unmaps the page from stage 2 and flushes the VM's TLB, in the
  vCPU or in the VMM thread whose block read lands there. Replaying one recorded set of a
  256 MiB guest at 2000 clones, 512 at once, on a c9gd.metal-48xl with main's host kernel,
  in two rounds, with the zero page for every hole: 717 and 756 clones a second, 0.202 and
  0.180 CPU-s a start. With the write set's holes private: 886 and 908 a second, 0.157 and
  0.144 CPU-s, and 9,550 and 9,292 private pages a clone against 9,554 and 9,311; the set
  named 208 of the 231 and 122 of the 135 holes a clone wrote. A generation with no write
  set (one from before the create's probe, or one whose create recorded none) gives every
  recorded hole the zero page. An NV2 clone, and hugetlb memory, get private copies of zeros
  for every hole.
  `hole_zero_filled_pages` on the replay line counts the recorded holes filled with zeros
  either way (also in `prefetched_pages`), `hole_written_private_pages` those of them the
  write set named, given private zeros, `hole_map_at_start` says
  whether the hole map was published when replay started (before it is, a recorded hole
  is replayed from the file), and the faults on holes are `hole_zero_filled` on the `VM
  exited` line, `holes_before_hand_over` those of them answered while the long holes were still
  being given to the kernel. In minor mode on shmem the backing memfd
  leaves the snapshot's all-zero pages unwritten (a hugetlb backing is written in full), and
  each stays a hole until a clone touches it, which fills it in the memfd with no fault
  reaching the server. `UFFDIO_CONTINUE` refuses a hole, and a refusal would give up the rest
  of the run, so for a recorded run of those pages replay asks the memfd (`mincore`) which are
  filled now, maps them, and steps over the rest. A later clone's MINOR fault on a filled hole
  is recorded like any other fault.
- **Page cache warm-up (copy mode)**: replay and demand faults both read the image through the
  serve's mapping, so with a cold page cache every source page is a synchronous major fault in
  the serve, ahead of the guest. One detached thread (`fcvm-ws-warm`, `src/uffd/warmup.rs`)
  calls `posix_fadvise(POSIX_FADV_WILLNEED)` on the recorded runs in ascending file offset,
  which is the order replay plans them in. A warm-up starts when the serve starts, and again
  when a clone is admitted while none is running, because the kernel evicts the image as
  clones grow under a long-lived serve. Measured on a 128 GiB guest (41.4 GiB recorded in
  3.39M runs, memory file evicted before every run): replay took 94.5 s and 87.7 s on main,
  32.3 s and 32.9 s with the warm-up when the clone connected as soon as the serve was ready,
  and 22.3 s when it connected after the warm-up had logged. Demand faults during replay fell
  from 992,535 to 562,321. The warm-up at serve start issued 3.49M requests in 18.4 s, and
  the one at clone admission, over an already cached set, took 0.8 s. A request for a page
  that is still cached measured 0.1 to 0.7 us, so walking a cached set of 3M runs costs that
  one thread between 0.3 and two seconds. Runs are never merged across a gap, so the warm-up
  requests exactly the recorded runs. What the kernel reads for a request is up to the
  filesystem: on btrfs with `compress-force=zstd`, a request for one 4 KiB page inside a
  compressed extent left 27 pages resident, the 128 KiB extent it sits in, and exactly 1 with
  incompressible data. A read fault on that page, with read-around off, left the same 27 and
  1, so replay's own reads bring in the same extents. A run longer than 128 KiB takes several
  calls, because the kernel truncates one readahead request to `max(io_pages, ra_pages)` and
  still returns 0: one call over a 64 MiB range left 1,024 of its 16,384 pages resident on
  btrfs with a 4 MiB window, and the same range in 128 KiB calls left all of them. A request
  returns when its read is queued, not when it completes, so whether a clone that connects
  during a warm-up finds its pages cached is a race, not a guarantee. Nothing waits for the
  thread: the ready record, clone admission, fault service and shutdown do not depend on it,
  and a refused request is counted with only the first logged. Cancelling the serve sets a
  flag the thread reads before every request, so at most one further request starts after
  the stop returns. Every warm-up logs one line: `asked the kernel to read the recorded
  working set into the page cache` with `trigger`, `runs`, `pages`, `failures` and
  `elapsed_ms`, or, for a fresh snapshot, that no working set is recorded yet. Minor mode
  reads the whole image into its memfd at startup, so it has nothing to warm, and
  `--uffd-prefetch off` starts no warm-up. Once its requests pass the free memory it started
  with (less a sixteenth of the host), the warm-up issues each one only within 1 GiB of the
  furthest point a running replay has reached, which replay reports after every chunk it
  copies, and waits while no replay runs (#1066). Without that, a warm-up far ahead of replay read pages the kernel evicted again
  before replay copied them: under a 200 MiB/s disk with 30 GiB of other active file pages
  and 3 GiB free, replay of an 18 GiB set read 29.6 to 32.3 GiB and took 150.5 to 164.0 s,
  against 18.0 GiB and 91.1 to 91.3 s paced. It also keeps at most 8 MiB of readahead
  outstanding (`IN_FLIGHT_BYTES`), so on a cold cache a running clone's major fault waits
  behind at most that much (#986, #1069). Known limits, with numbers, are in the module doc:
  a minor-mode server starting on the same image drops what it loaded.
- **Idle snapshots leave the page cache when a server starts** (`src/uffd/release.rs`, #1066):
  a server that starts asks the kernel to drop the memory file of every other snapshot that
  nothing is reading (`posix_fadvise(POSIX_FADV_DONTNEED)`, on a detached thread).
  Without it, a restore that follows restores of another snapshot reads its recorded set
  several times over: the kernel keeps the other snapshot's recently used pages and evicts
  the ones the new restore has just read. Measured on a 236 GB host with two snapshots of a
  128 GiB guest and recorded sets of 40 to 42 GiB: 180 s to guest ACK, 7m20s to healthy and
  465 GiB read with the other snapshot's file cached, against 65 s, 2m02s and 112 GiB with
  it dropped first. The reverse switch took 58 s, 4m20s and 254 GiB against 59 s, 1m51s and
  87 GiB. A dropped memory file costs its own next restore about 40 s to guest ACK (60 s
  cold against 24 s warm). In use is a shared `flock` on the memory file, held by a memory
  server from before it maps the file until it is dropped. A pass takes the lock
  exclusively, without waiting, around each drop, so two servers that start together cannot
  drop each other's file, and the lock goes when its holder dies. fcvm's state is not asked:
  a server writes its state after it has started reading, and a running VM also names the
  snapshots it was created from. A `snapshot run --snapshot` restore through Firecracker's
  File backend starts no server and releases nothing; its VM manager holds the mark, on a
  descriptor it owns, for as long as that VMM process runs (`VmManager::mark_memory_in_use`),
  so it ends when the VMM exits, is killed, or is replaced by a relaunch after a guest reboot,
  and a rejected load that the cache path follows with a delete and a cold boot keeps neither
  the mark nor the file open. A memory server keeps the descriptor it marked for its whole
  life, so its mark depends on no duplicate. A create works in `<tag>.creating` (the next
  generation) and `<tag>.old` (the one it replaces) while it holds `<tag>.lock` exclusively,
  and a tag may itself end in `.creating` or `.old`, so a pass tells them apart by the lock,
  not the name: it holds `<tag>.lock` shared, without waiting, while it works on such a
  directory, and leaves the directory alone when a create holds it.
- **Invalidation**: keyed by the exact `config.json` digest plus the memory image's
  (`len`, nanosecond `mtime`) identity, not a memory-image content hash — SHA-256 of a 2 GiB
  image measures 1.4 s at 1.5 GB/s here, which costs more than the mis-prefetch it would
  prevent. The config digest makes atomically installed generations distinct even under
  timestamp granularity. The inode and device are not in the key, so a store restored from a
  tar archive (`--format=posix`, which keeps nanosecond mtimes) keeps its sets. Safe because a working set only says WHICH offsets to copy; the BYTES always come
  from the file being served, so a stale set wastes a copy and can never corrupt a guest.
- **Inheritance (`snapshot create --inherit-working-set`)**: a new snapshot starts with no set,
  so its first restore faults in on demand every page the guest touches, and a recording pass
  has to run before restores are fast. With the flag, a Firecracker memory snapshot whose VM
  has a parent (the snapshot it was restored from or last snapshotted to) gets the parent's
  recorded set as its own sidecar. A snapshot of a restored clone is the parent's image with
  the clone's writes merged at the same offsets, so the parent's offsets name the same guest
  pages. The parent's set is read while the create still pins the parent's generation, and
  written into the new snapshot's sidecar before the create gives back that snapshot's
  generation lock, so a serve waiting on the lock loads the set when it starts. The write
  takes only the sidecar's own lock, because the create already holds the generation lock
  exclusively. A parent that is the target itself, a different image length, or any read or
  write failure logs a warning and leaves the snapshot without a set. The inherited
  set is a hint like any other, and it carries the parent's count of complete recordings
  (#955): a set the parent froze is replayed as it is, so a snapshot whose workload differs
  from its parent's keeps the parent's set until its sidecar is deleted, and a set with fewer
  than four takes recordings on top. Inheriting skips the recording pass; when the parent's
  set holds more than the child's workload touches, every clone pays for it in memory
  (#955), and deleting the sidecar makes the next serve record the snapshot's own set.
- **Import (`snapshot import`)**: an import writes a `config.json` with a new generation id and
  a memory image with a new mtime, so the archived sidecar's key is the key of nothing on the
  importing host. When the import reaches the sidecar's entry it compares the staged memory
  image's length with the manifest's, and holds the sidecar's bytes in memory only if they
  agree and the sidecar is no longer than a set of that length can be. Once the archive's
  trailer has verified, it decodes the held bytes under the exporting host's key, built from
  the digest of the archived `config.json` and the manifest's
  `memory {len, mtime_sec, mtime_nsec}` (`ImageKey::from_parts`). A set that decodes is
  written into the staging directory under the key of the staged config and memory image
  (`WorkingSetStore::seed_staged_generation`), after the config is written and before the
  directory is synced and renamed, so it needs no sidecar lock and a serve never sees the
  snapshot without it. The first clone restored through a memory server then replays it. A
  sidecar the import cannot use leaves the snapshot without a set and one warning with the
  reason, and the import still succeeds; DESIGN.md (`fcvm snapshot import`) lists the
  reasons. An archive with no sidecar is logged at info level.
- **Isolation**: replay touches pages the guest never asked for, so it must stay private.
  `UFFDIO_COPY` writes into the clone's own anonymous memory, and `UFFDIO_CONTINUE` installs a
  read-only PTE that copies on write. Proven by `prefetched_pages_are_private_to_each_clone`
  (mechanism level, milliseconds) and `test_snapshot_clone_working_set_replay` (two clones,
  cross-write invisibility, `memory.bin` byte-identical).
- **Measuring it**: the memory server logs `replayed recorded working set` with
  `prefetched_pages`, and `VM exited` with `fault_count`. Compare a recording clone against a
  replaying one; `--uffd-prefetch off` (or `FCVM_UFFD_PREFETCH=off`) gives an inert baseline
  arm — no recording, no replay, no files. In minor mode the replay line's
  `filled_holes_mapped` counts the pages replay mapped at holes earlier clones filled. On a
  host whose `transparent_hugepage/shmem_enabled` is not `never`, one touch of a hole fills up
  to 2 MiB of the memfd, so a recording clone's later touches there are faults it records and
  the count is above zero from the second clone on.
- **Replay trades memory for latency.** A replaying clone materialises the recorded set at
  restore instead of faulting it in as it runs. The set is a union over the recording
  windows of a generation's first few clones (above). With the guest's 120 s boot burst gone
  (#2052), clones of one workload record the same pages, so there the bound changes nothing;
  it bounds the set's growth where the clones' windows differ, and there it holds the set.
  In copy mode every replayed page is a private copy, so a clone also holds pages it would
  never have touched, including a clone that is created and destroyed at once (#955, #956).
  Turn replay off for workloads that spawn many clones which never run, or
  bound what each clone replays with `--uffd-prefetch-max-mib` (`FCVM_UFFD_PREFETCH_MAX_MIB`
  for the implicit server): replay stops planning once it has passed that much of the set,
  and the rest faults on demand (#955). Unbounded by default.

**End of clone (`PeerVmm`)**: a userfaultfd reports nothing when the process that created it
dies — measured on this kernel, `poll` returns 0/revents=0 forever and `read` returns EAGAIN —
because the server still holds its own reference. The server therefore obtains the connecting
Firecracker's pidfd atomically from the accepted socket with `SO_PEERPIDFD`, before handshake
or admission, and selects that exact handle alongside UFFD readiness. PIDs are never
re-resolved, so process reuse cannot redirect observation or the fail-closed SIGKILL. The pidfd
edge ends a normal handler and schedules the working-set union for best-effort background
publication. Handshake and page-fault service failures follow the existing fail-closed path and
terminate the pinned VMM rather than leaving its guest wedged on an unserved fault; hint load,
speculative-population, and persistence failures degrade to ordinary demand paging because they
do not stop fault service.

### Fault-Around (`--uffd-fault-around <BYTES>`, default off, experimental)

Replay covers the pages every clone touches. It cannot cover a clone that does fresh work right
after restore, because the memory that work allocates lands on different pages in every clone.
Measured on a 128 GiB guest before this option existed: the first real page render in a fresh
clone took 541 s while the clone demand-faulted 3.3 million pages (12.4 GiB), one userfaultfd
round trip each. The same render took 305 s in a clone whose recorded set already held those
pages (110 MiB faulted).

Fault-around trades memory for those round trips. The one measurement so far is mixed, which
is why the option is experimental. One snapshot of a 128 GiB guest, 64 KiB granules, a host
whose page cache cannot hold the memory file, and a fresh clone restored through a recording
of 4.07 million pages that covers the path to healthy and nothing else:

| | off | `--uffd-fault-around 65536` |
|---|---|---|
| restore to healthy | 2m23s | 4m07s |
| first real page, last byte | 518.4 s | 336.2 s |
| pages installed beyond the demanded ones | none | 17,545,557, 14.5 per fault |
| clone private memory during the first page | 14.5 to 27.0 GiB (earlier run) | 52.2 to 75.8 GiB |

The first page got 35 percent shorter, and the restore itself got slower and much larger.
Almost every granule held one demanded page. A locality projection made earlier, from a clone
that had run for a long time, put the cost at 2.1 times the memory for 7.6 times fewer faults
at 64 KiB. Touched pages are dense in such a clone and sparse right after a restore, so that
projection does not describe this period. The extra copies also sit in the fault loop while
the guest is recovering. On this workload a recorded set that already covered the first page
did better on both time and memory (304.7 s). Not measured: granules under 64 KiB,
fault-around held back until replay has finished, and a host whose page cache holds the
memory file.

One run with 2 MiB granules on the same host cost the restore more: 114.5 s to guest ACK and
4m44s to healthy, against 27.6 s and 2m23s with the option off. The cost to the restore grows
with the granule.

- **What it does**: copy mode only. On a demand fault the server copies the faulting page and
  wakes its vCPU exactly as it does without the option, so that fault's latency is unchanged.
  It then populates the rest of the granule that holds the page: the pages after it first,
  then the pages before it. The granule is `BYTES` aligned in snapshot file offsets and
  clipped to the memory region that took the fault. Pages that are already present are
  stepped over, and so are pages the clone's balloon gave back.
- **The trade is density**: every fault privately materialises the rest of its granule, bar
  pages the balloon gave back, whether or not the guest touches it. At 64 KiB that measured 14.5 extra pages per fault
  right after a restore. Idle clones are unaffected, because a clone that does not fault
  populates nothing.
- **When to use it**: as an experiment, on large guests whose clones do real work right after
  restore, where the time goes to round trips for pages no earlier clone touched and the
  memory is available. A recorded working set that covers the work is the better fix when
  one can exist. Leave it off for hosts packed for density.
- **Values**: 0 (off), or a power of two above the host page size through 2097152 (2 MiB).
  One host page is refused: it is the page a demand fault already serves, so the option
  would be on and do nothing. Anything else is a usage error, and so is a non-zero value
  with `--uffd-mode minor`, where it is not implemented: minor faults are resolved with
  `UFFDIO_CONTINUE` onto shared pages and have no populate step to extend. A hugepage
  clone's own page is already 2 MiB, so the option does nothing for it and the server logs
  that. `FCVM_UFFD_FAULT_AROUND` carries the same value to the implicit server inside
  `snapshot run`.
- **It is speculation, under replay's rule**: it goes through the chunk population replay
  uses (`prefetch::populate_chunk_counted`), and a refused copy, which includes the
  zero-progress `EAGAIN` while `mmap_changing` is raised, abandons that granule to demand
  paging. It never fails a clone. A vCPU that faults inside the granule meanwhile is woken by
  the populate itself, because `UFFDIO_COPY` wakes every sleeper in the range it installs.
  It stands down in four cases. While working-set replay runs it populates nothing: the
  recorded set is the better prediction, and with the memory file evicted, 64 KiB granules
  kept a 128 GiB guest's replay from finishing within 150 s, against 11.3 s without the
  option (#978). While any fault is parked it serves demanded pages only: a
  parked fault is retried between batches and fails the clone if it is still refused 2 s
  after it was parked or after the last REMOVE event read, so nothing optional may lengthen a
  batch. After a demand copy that found its page
  already present it populates nothing, because another populator owns that range. After a
  fault on a page the clone's balloon gave back, which is answered with zeros, it
  populates nothing either. A fault on a hole in the memory file is answered with zeros
  and gets fault-around like any other. A page of the granule that the balloon gave back,
  or that is a hole, is stepped over, and so is one whose source page is not in the host
  page cache (`mincore`), so fault-around never waits on the disk inside the handler.
- **Limitation: recording under the option is thin, and replay does not make up for it**:
  only the demanded page is recorded, and a page that fault-around installed is never
  recorded, because the guest never faults on it. So with the option on the recorded working
  set holds about one demanded page per granule: clone 1 faults on A and records A,
  clone 2 replays A alone, faults on B and records B, and so on, until four complete
  recordings freeze the set. Replay restores the
  recorded pages and nothing more, so it never restores what fault-around would have
  installed. That is a reason to record with the option off: a set recorded that way holds
  every page the guest faulted on, not one per granule.
- **Why replay does not expand recorded runs to their granules**: it would hide the
  limitation above, at a cost the measurement argues against. Right after a restore the
  demanded pages are sparse: at 64 KiB, 14.5 of the 16 pages of a granule were installed
  beyond demand. Expanding every recorded run would multiply the replayed memory by up to
  the granule factor, in a restore the option already slows. Not expanding costs one extra
  fault per missing page in every clone.
  `replay_populates_only_the_recorded_pages_with_fault_around_on` pins it.
- **What the option leaves behind**: the sidecar stays a record of demand, so it is still
  valid with the option off or with a smaller granule. It is thinner than a record made
  without the option, and each page missing from it costs one demand fault, once, after
  which it is recorded.
- **Measuring it**: at handler exit the serve logs `fault-around populated pages beyond the
  demanded ones` with `granules`, `extra_pages`, `extra_mib` and `refused_granules`, next to
  the existing `VM exited` line and its `fault_count`. Compare `fault_count` between an arm
  with the option and an arm without it, and read the memory cost from `extra_mib`.

### FUSE Parallelism (fuse-pipe)

**Kernel clone fd model (`FUSE_DEV_IOC_CLONE`):**

Each cloned fd is a complete request-response pipeline. A request dequeued from clone_fd_A is pinned to that fd — the response **must** be written back to clone_fd_A (`fuse_request_find()` searches only per-fd `fpq->processing`, not a global list).

| What | Serialized | Parallel |
|------|-----------|----------|
| Dequeue from `fiq->pending` | Yes — brief `fiq->lock` spinlock shared across ALL fds | N/A (one request dequeued at a time) |
| Copy request to userspace | No lock held | Yes — each fd copies independently |
| Process request | N/A | Yes — each thread processes its own request |
| Write response | Per-fd `fpq->lock` (no cross-fd contention) | Yes — each fd writes independently |
| FORGET/BATCH_FORGET | Fire-and-forget, no response written | Dequeued from shared `fiq->forget_list` |

Without clone fd, all threads share one fd and contend on both `fiq->lock` and the single `fpq->lock`.

**fuse-pipe layers:**

| Layer | Serialized | Parallel |
|-------|-----------|----------|
| Client reader threads (`mount.rs`) | Dequeue briefly serialized (kernel `fiq->lock`) | N threads with N cloned fds read/write independently |
| Multiplexer (socket) | Socket write serialized by channel | Request submission lock-free; responses routed by unique ID |
| Server socket reader (`pipelined.rs`) | Reads requests sequentially from socket | — |
| Server handler dispatch | — | Each request dispatched via `tokio::spawn` + `spawn_blocking`; concurrent on tokio blocking pool |

**Implication:** `FilesystemHandler` implementations (including `RemapFs`) must be thread-safe. Shared state requires atomic operations or lock-free data structures (e.g., `DashMap::entry()` for atomic check-and-insert).

### FUSE Passthrough Performance (fuse-pipe)

`make bench`; the numbers are in [PERFORMANCE.md](../PERFORMANCE.md#parallel-io-throughput).
Parallel 4 KiB reads were fastest at 16 readers; fsynced writes gain almost nothing past 64, the default.

## Build Instructions

Run `make help` for all targets. See README.md for details.

### How Setup Works

**Setup is explicit, not automatic.** VMs require kernel, rootfs, and initrd to exist before running.

**Two ways to set up:**

1. **`fcvm setup`** (explicit, works for all modes):
   - Downloads kernel and creates rootfs
   - Required before running VMs with bridged networking (root)

2. **`fcvm podman run --setup`** (rootless only):
   - Adds `--setup` flag to opt-in to auto-setup
   - Only works for rootless mode (no root)
   - Disallowed when running as root - use `fcvm setup` instead

**Without setup**, fcvm fails immediately if assets are missing:
```
ERROR fcvm: Error: setting up rootfs: Rootfs not found. Run 'fcvm setup' first, or use --setup flag.
```

**What `fcvm setup` does:**
1. Downloads the released default fcvm kernel selected by the explicit
   architecture profile (content-addressed by version, arch, and manifest SHA)
2. Downloads packages using `podman run ubuntu:noble` with `apt-get install --download-only`
   - Packages specified in `rootfs-config.toml` (podman, crun, fuse-overlayfs, skopeo, fuse3, haveged, chrony, strace)
   - Uses target Ubuntu version (noble/24.04) to get correct package versions
3. Creates Layer 2 rootfs (~10GB):
   - Downloads Ubuntu cloud image
   - Boots VM with packages embedded in initrd
   - Runs install script (dpkg) + setup script (config files, services)
   - Verifies setup completed by checking for `/etc/fcvm-setup-complete` marker file
4. Creates fc-agent initrd (embeds statically-linked fc-agent binary)

**Kernel source**: fcvm builds the pinned Linux release from an immutable
Firecracker base config. Default arm64 and amd64 fragments require FUSE plus
`CONFIG_INET_DIAG`, `CONFIG_INET_DIAG_DESTROY`, and `CONFIG_PACKET` for safe
snapshot socket cleanup.

### Data Layout

Paths are configured in `rootfs-config.toml` under `[paths]`:
- `assets_dir`: Content-addressed files (shared across nesting levels)
- `data_dir`: Mutable per-instance data (separate per nesting level)

```
assets_dir (default: /mnt/fcvm-btrfs)
├── kernels/vmlinux-{profile}-{version}-{arch}-{sha}.bin  # Released source kernel
├── rootfs/layer2-{sha}.raw       # Base image (~10GB, SHA of setup script)
├── initrd/fc-agent-{sha}.initrd  # fc-agent injection (SHA of binary)
├── image-cache/sha256:{digest}/  # Container image layers
└── cache/                        # Downloaded cloud images

data_dir (default: /mnt/fcvm-btrfs, override per nesting level)
├── vm-disks/{bucket}/{vm_id}/    # a VM's disk directory, paths::vm_disk_dir (bucket: first byte of sha256(vm_id), two hex digits)
│   ├── disks/                    # CoW reflink copies or a subvolume snapshot, extra disks, --disk-dir images
│   ├── disk-dir-staging/         # a --disk-dir copy while its image is built
│   ├── ch-restore/               # a Cloud Hypervisor clone's copy of its snapshot's files
│   └── firecracker.log, ch-console.log, container.log  # Firecracker's log at Debug and Cloud Hypervisor's, the CH console, a prepare's output
├── state/{layout,runtime}        # which runtime directory holds this store's VM states
├── reclaim/{euid}/<b>/{id}.json   # what a live fcvm made on the host, in buckets; a dead one's is reclaimed by the first launch 1 s or more after the last sweep began, or the next setup, snapshot import or export (src/reclaim.rs)
├── pmem/{sha}.img                # --pmem copies, one per image content and owner, read-only
├── pmem/{sha}.source             # symlink from an image's path and file identity to its copy
└── snapshots/{name}/             # Firecracker snapshots
    └── disk/                     # the snapshot's disks, a btrfs subvolume (clones snapshot it)

runtime_dir (/run/fcvm-<uid>/<key of data_dir>/boot-<boot>, or <data_dir>/run/boot-<boot>)
├── store                         # the data directory this serves, and the binding's id
├── state/vms/<bb>/{vm_id}.json   # VM state files, in 256 buckets
├── vm/<16 hex digits of vm_id>/  # a VM's runtime directory, paths::vm_runtime_dir: firecracker.sock,
│                                 # vsock.sock and vsock.sock_<port>, pasta.pid, container-ready,
│                                 # container-exit, the memory server's socket and failure note, rdp/,
│                                 # snapshot.lock (the per-VM snapshot lock), and Firecracker's
│                                 # firecracker.log below Debug, held to its last 1 MiB
└── netpool/<user>/               # the namespace pool's socket and lock
```

## Key Learnings

### Serial Console
- Problem: VM booted but no output after init
- Fix: Kernel boot args include `console=ttyS0` (done automatically)

### Clone Network Configuration
- Problem: Guest retains original static IP after snapshot restore
- Root cause: Firecracker's network override only changes TAP device name, not guest IP
- Fix: Configure TAP devices on SAME subnet as guest's original IP
```bash
# Wrong: TAP on different subnet than guest
ip addr add 172.16.201.1/24 dev tap-vm-c93e8  # Guest thinks it's 172.16.29.2

# Correct: TAP on same subnet as guest
ip addr add 172.16.29.1/24 dev tap-vm-c93e8   # Guest is 172.16.29.2
```
- Reference: https://github.com/firecracker-microvm/firecracker/blob/main/docs/snapshotting/network-for-clones.md

### KVM Requirements
- Firecracker REQUIRES `/dev/kvm`
- On AWS: c6g.metal (ARM64) or c5.metal (x86_64) work; c5.large does NOT
- On other clouds: use bare-metal or hosts with nested virtualization

### DNS Resolution in VMs
- VMs use host's DNS servers directly (read from `/etc/resolv.conf`)
- For systemd-resolved hosts, falls back to `/run/systemd/resolve/resolv.conf`
- At each boot and restore fcvm asks every server of the list at the same time and gives the guest those
  that answer, in the list's order (`src/network/silent_nameservers.rs`). A guest waits 5 s for a silent
  first server on every lookup. podman's pasta puts 169.254.1.1 first in a container and forwards it only to
  an IPv4 server of the host, so on a host with IPv6 servers alone nothing answers there. A silent server
  costs a launch 0.1 s. The snapshot key keeps the whole list. When none answers the guest gets them all
- Traffic flows: Guest → NAT → Host's DNS servers
- No dnsmasq required

### Container Resource Limits (EAGAIN Debugging)

**Symptom:** Tests fail with "Resource temporarily unavailable (os error 11)" or "fork/exec: resource temporarily unavailable"

**Debugging steps:**
1. Check dmesg for cgroup rejections:
   ```bash
   sudo dmesg | grep -i "fork rejected"
   # Look for: "cgroup: fork rejected by pids controller in /machine.slice/libpod-..."
   ```

2. Check actual process/thread counts (usually much lower than limits):
   ```bash
   ps aux | wc -l          # Process count
   ps -eLf | wc -l         # Thread count
   ps -eo user,nlwp,comm --sort=-nlwp | head -20  # Top by threads
   ```

3. Check container pids limit (NOT ulimit - cgroup is separate!):
   ```bash
   sudo podman run --rm alpine cat /sys/fs/cgroup/pids.max
   # Default: 2048 (way too low for parallel VM tests)
   ```

**Root cause:** Podman sets cgroup pids limit to 2048 by default. This is NOT the same as `ulimit -u` (nproc). The cgroup pids controller limits total processes/threads in the container.

**Fix:** Use `--pids-limit=65536` in container run command (already in Makefile).

### Pipe Buffer Deadlock in Tests (CRITICAL)

**Problem:** Tests hang indefinitely when spawning fcvm with `Stdio::piped()` but not reading the pipes.

**Root cause:**
- Linux pipe buffer is 64KB
- fcvm outputs 100+ lines of Firecracker serial console logs
- When buffer fills, child process blocks on `write()` syscall
- This prevents ALL async tasks in the child (including health monitor) from running
- Result: VM never becomes "healthy", test times out

**Symptoms:**
- Test works manually with `| tee /tmp/log` (because tee consumes output)
- Test hangs when run via `cargo test`
- State file timestamp never updates (health monitor blocked)
- VM is actually running fine, just not being monitored

**Fix:** NEVER use `Stdio::piped()` unless you actively consume the output. Use the `spawn_fcvm()` helper which uses `Stdio::inherit()`:

```rust
// WRONG - will deadlock!
let child = tokio::process::Command::new(&fcvm_path)
    .args([...])
    .stdout(Stdio::piped())  // Never read = deadlock
    .stderr(Stdio::piped())  // Never read = deadlock
    .spawn()?;

// CORRECT - use the helper
let (mut child, pid) = common::spawn_fcvm(&["podman", "run", "--name", &vm_name, ...]).await?;
```

**The helper enforces:**
- `Stdio::inherit()` for stdout/stderr - output goes to parent (visible with `--nocapture`)
- No deadlock because parent's stdout/stderr handle the data
- Consistent error handling and PID extraction

## Exec Command Flags

`fcvm exec` uses `-i` and `-t` separately, matching podman/docker:
- `-t`: allocate PTY (for colors/formatting)
- `-i`: forward stdin
- `-it`: both (interactive shell)
- neither: plain exec

### `fcvm exec` LANDS IN THE CONTAINER BY DEFAULT. The guest needs `--vm`.

```
-c, --container    Execute inside container (default)
    --vm           Execute in the VM instead of inside the container
```

A bare `fcvm exec --pid <pid> -- <cmd>` runs in the **container**, not the guest OS.
They are different machines with different tooling, so a diagnostic aimed at the wrong
one comes back EMPTY rather than wrong, which reads like a finding:

| | container (`nginx:alpine`) | guest (Ubuntu 24.04, `--vm`) |
|---|---|---|
| `iptables` | absent | `/usr/sbin/iptables` |
| `bash` / `ss` / `curl` | absent | `/usr/bin/{bash,ss,curl}` |
| `sh`, `wget`, `netstat` | busybox | present |

On 2026-08-15 that cost several rounds of a flake hunt. Netfilter probes returned
nothing, and the conclusion written down was "the guest rootfs carries no iptables and no
nft, so guest netfilter state is unreadable" - a statement about alpine, presented as a
fact about Ubuntu, and committed as a code comment. The rules were readable the whole
time, and reading them is what exonerated the loopback containment DROP (packet counter
still 0 at failure) and moved the search to the virtio-net RX path.

Two rules follow:

1. **An empty probe result is not evidence. It is a broken probe until proven otherwise.**
   Run every diagnostic against a HEALTHY VM first and confirm it returns real output.
   Both of these looked like findings and were defects in the instrument: `exit=127` from
   `curl` in a guest image that has no curl, and `exit=127` from passing a whole command
   line as one argv - `fcvm exec -- 'ss -ltn | head'` execs that string as a program
   name, so it needs `sh -c` as separate arguments.
2. **Use absolute paths.** exec hands over a minimal PATH: `iptables` fails where
   `/usr/sbin/iptables` works.

The same split exists in the test helpers: `exec_in_vm(pid, &cmd)` versus
`exec_in_container(pid, &cmd)` (`tests/common/mod.rs`).

**NO backward compatibility wrappers.** When the API changed from `run_tty_mode(stream)` to `run_tty_mode(stream, interactive)`, all callers were updated directly - no deprecated functions or compatibility shims.

## References
- Main documentation: `README.md`
- Performance guide: `PERFORMANCE.md`
- Design specification: `DESIGN.md`
- Firecracker docs: https://github.com/firecracker-microvm/firecracker/blob/main/docs/getting-started.md
