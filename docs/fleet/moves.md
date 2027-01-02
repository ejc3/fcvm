# Moves: the demo of a VM that migrates between hosts

A page of fcvm.dev where one VM migrates between two hosts while two TCP connections stay open: the
visitor's own, into the VM, and one that the VM holds to a server on the internet. The visitor can
migrate the VM, upgrade a proxy or kill one. When nobody does, the demo does it by itself: three migrations,
then an upgrade, one step every few seconds. The page says what comes next.

What is shown is `fcvm proxy` ([docs/proxy.md](../proxy.md)) as anybody can run it. Nothing in the
demo may do what its documentation does not say.

## Machines

One VPC, one availability zone, x86_64, stock Ubuntu 24.04 images.

| Role | Type | Runs |
|---|---|---|
| host A, host B | c8i.large (nested KVM) | `fcvm`, and the VM on one of them |
| proxy 1, proxy 2 | t3a.micro | `fcvm proxy serve --store s3://...`, BIRD |
| router | t3a.micro | BIRD, nftables, `moves-director` |
| echo | t3a.nano | `moves-echo` |

Only the router and the echo server have public IPv4 addresses. The router has two: one for the
director and one that is the VM's. The others reach S3 through a gateway endpoint and nothing else. The
router reaches the echo server by its public address, through the internet gateway.

The router and each proxy are joined by a GRE tunnel between their private addresses, and BIRD and BFD
run over it. So VPC routing never sees the VM's 100.64 address, and source/destination checks stay on.
A proxy sends what comes from that prefix into its tunnel, by a rule and a default route of its own.
The router has a route that drops the prefix, takes only /32 routes from the proxies, prefers by MED,
and does all address translation and connection tracking. The proxies run without `--nat`.

Each machine's first boot fetches one bundle from S3, named by its SHA-256, and a file with its own
keys and settings, which say its role. It runs the bundle's `fleet/moves/machine/setup`, which starts the
role's units. `fleet/moves/machine/bundle` makes the bundle: `fcvm`, an older `fcvm` to upgrade the
proxies from and to, Firecracker, BIRD, the ACME client, the demo's programs and the base. The base is an
ordinary rootless snapshot of the VM, a guest with 256 MB, with port 8443 published, which the router's
port 443 leads to. It is made on the hosts' CPU type, because a snapshot restores only on a CPU like the
one it was made on. So a host needs a btrfs volume and no kernel, root file system or container tool. A
new bundle replaces the machines.

## The two connections

- **In.** The browser opens `wss://vm.moves.fcvm.dev/`. The router changes the destination address to
  the VM's (100.64.x.x) and routes the packets to the proxy that BGP prefers. TCP and TLS end in the
  VM. The name has only an IPv4 address, because the proxy is IPv4 only. A network with IPv6 alone reaches
  it through its NAT64. The browser sends ten numbered lines a second and the VM sends each back.
  The browser counts what came back in order, and measures each silence itself.
- **Out.** The VM opens one plain TCP connection to the echo server, through the proxy and the
  router's source NAT, and does the same. The VM tells each browser the count and the age over the
  first connection. It has no name server. It knows the echo server by 192.0.2.7, which is in the base and
  which the router leads to the real one, so one bundle serves staging and production.

The page shows the VM's public IPv4 address, which the site's server looks up by that name. If nobody answers
it shows the last one it knew, or the name. It also shows how long the director's last migration took.

Nothing that the page shows about a connection comes from the director: a number on the page was
measured at an end of the connection. Each connection has an id, made by the VM. When one is opened
again, its id changes, its counts start at 0 and the page says so.

## The director

`moves-director` on the router serves `wss://moves.fcvm.dev/events`. It tells every page the same
state: where the VM is, which proxy the router sends to (its own route, read from the kernel), each proxy's
build and state, the step that runs and what comes next. It takes three commands from a
page: `move`, `upgrade`, `kill`.

- One step at a time, for everybody. A command while a step runs, or within 2 s after one, is refused.
  One address may send one command in 5 s and have four connections, and the director takes 500.
  Everybody sees who asked only as "a visitor".
- Without a page connected nothing moves. The VM and both its connections stay.
- **Two days without a page end it.** The demo runs all the time after a deploy, and its machines stop
  when no page has connected for 48 hours. The router tells CloudWatch every minute whether a page was
  connected (`fleet/moves/machine/seen`), so the 48 hours are counted outside the machines. A function
  reads that once an hour and stops them. A page that does not reach the director within 3 seconds
  asks the same function (`FLEET_MOVES_WAKE_URL`), which starts them if they are stopped and answers
  `{"v":1,"state":"starting"}`, or `running`. The page then says that it takes a minute or two. That VM is a
  new one. Anyone can start them that way, and nothing else: it costs what a visit costs.
- A **move** is the documented one for a VM that moves often. Each host has the base and a unit that
  runs `snapshot hold` on it. The VM starts on one of them with `snapshot run --snapshot base
  --memory-base PATH` and both proxies. Then, each time:
  `snapshot create --move --overlay` on the one host, `tar` over ssh to the other, `snapshot import
  --overlay DIR --on base --tag T` and `snapshot run --snapshot T --memory-base PATH` there. When the
  VM runs there, the tag before and the copied directory are deleted on both hosts.
- An **upgrade** stops the proxy that carries the traffic and starts the other build of the two in the
  bundle. The page shows the build it ran and the build it runs. A bundle is not made of two builds
  that do not understand each other. A **kill** is SIGKILL to the same one, and systemd starts it again.
- Neither begins unless the host has a tunnel to the other proxy. The step ends
  when that proxy has a tunnel again. If that takes over 30 s, the first build is started again and
  there are no upgrades until both have a tunnel.
- The director runs these over ssh with a key that only it holds, and each machine's `authorized_keys`
  allows one program, which takes those commands and nothing else. `proxy forget` is one of them, and
  runs on a proxy: only the proxies can read the store.

## When something fails

Every role's machine has a fixed private address, which EC2 gives to a new machine only when the one
before has ended. So a host that answers is the only one of its role. After any failure the director asks
both hosts what they have and decides:

1. A host has the VM: it is there.
2. A host does not answer, or has a VM that starts or is being saved: wait, and say so on the page.
3. Both answer and have none: the newest saved snapshot is restored, where it was going or else where it
   is. That is safe to try, because the proxies refuse a snapshot that has been claimed.
4. There is none, or it has been tried wherever it is: the VM is lost. A host starts a new one from the
   base, a proxy forgets the old address, and the router points at the new one.

A move is the same: the director has the VM saved and sent, asks both hosts, and decides, with the
other host in mind. There is no second way to start a VM.

Each question has a number, which is the time, and each command says which question it follows. A host
does only what follows from the last question it answered, and one thing at most is done after each
question. A host says that it has a VM from the moment that it starts one: the VM's own processes hold a
lock for as long as one of them lives. [`verify/DirectorVerify`](../../verify/DirectorVerify/README.md)
proves that with these rules the hosts never both have a VM, however late a command arrives and
whatever dies or is replaced, and that no rule can shut the way to one that runs. A start or a save
that hangs is not covered: its host stays busy, and the director waits and says so.

"Tried" means that fcvm ran and could not restore the snapshot. A command that did not get there does
not count. If a new VM does not start on one host, the other is asked next.

| What | What follows |
|---|---|
| A host cannot be reached | Moves are refused, also when it is found out just before the VM would be saved. If the VM was there, it is lost once the host's successor answers without it. |
| A host gets a spot notice | If the VM is there it moves at once, as far as the time allows. |
| A proxy's machine is lost | The other one carries the traffic, and there are no upgrades until it is replaced. |
| The router is replaced | Every connection ends, and the page connects again. |
| The director restarts | It reads where the VM is from the hosts. It keeps nothing of its own. |

## Certificates and secrets

The router asks Let's Encrypt for two certificates, one per name, over HTTP on port 80, and keeps them on
its disk. A replaced router asks again, which Let's Encrypt allows five times a week for a name. The VM gets only its own name's. It is not in the base: the host
gives it to the guest through `fcvm exec` after a new VM starts, and again when it is renewed. The
fleet's wildcard key is not used here. The proxies' and hosts' certificates (`fcvm proxy certs`) are
made once. Every machine reads its own file of keys in the bucket, and no other's.

A visitor can send the VM only lines for it to return, of at most 128 bytes. The VM closes a
connection that sends more than 40 lines a second on average or is 700 behind, and takes 500 at most.
The router takes eight connections from one address. The echo server takes connections only from the
router. When the VM is full the page says so and shows the rest of the demo.

## The page

Its title is "This VM migrates between two hosts and its connections stay open."

`fleet/web`: the mode `moves`, two WebSockets, and a drawing. It uses no part of the coordinator. If
the director cannot be reached the page says so and keeps trying.

The drawing shows a migration in four steps, which a list beside it explains: the VM runs, it is stopped and
saved, the changes go over, the other host starts it. The director says when the VM is stopped and when it runs again. The
page reckons the steps between from how long the last one took, and shows the VM on the other host as starting
until the director says that it runs. A visitor can also play the steps slowly or
look at one: the drawing then keeps what it showed, while the demo goes on. What it says of a proxy's BGP route
comes from the router's own route to the VM and from the proxy's tunnel; no MED is read.

## Messages

All of them are WebSocket text messages.

**The VM's socket** (`wss://vm.moves.fcvm.dev/`). The VM's first message, and one each second after it,
says how its own connection does:

```json
{"v": 1, "conn": "5f0c...", "out": {"conn": "91ab...", "up": true, "lines": 48210, "lost": 0, "age_ms": 4821000}}
```

`conn` is the id of this connection and `out.conn` that of the VM's. `age_ms` is by the VM's clock,
which stands still while it moves, so the VM measures no silence. Everything the browser sends is a
decimal number, one more each time from 0, and comes back as it is. The VM closes with 1013 when it is
full and 1008 when a browser breaks the limits.

**The echo server** takes TCP on port 7007 and returns every byte. The VM sends it lines: a decimal
number from 0, a newline, ten a second. `lost` counts numbers that did not come back in their turn, and
should never be anything but 0.

**The director's socket** (`wss://moves.fcvm.dev/events`). It sends the whole state when a page connects
and after every change:

```json
{"v": 1, "now": 1798856798123, "viewers": 3,
 "vm": {"at": "a", "state": "running", "since": 1798851536000},
 "hosts": {"a": {"up": true}, "b": {"up": true}},
 "proxies": [{"state": "carries", "build": "1a2b3c4"}, {"state": "ready", "build": "5d6e7f8"}],
 "step": null,
 "next": {"kind": "move", "at": 1798856802000},
 "last": {"kind": "upgrade", "ok": true, "by": "visitor", "proxy": 1, "from": "5d6e7f8", "to": "1a2b3c4", "took_ms": 410},
 "moved_ms": 940,
 "refused": {"upgrade": "Proxy 2 is being replaced"}}
```

- Times are milliseconds since 1970 by the director's clock; `now` is the time of the message.
- `vm.state` is `running`, `moving` or `starting`. `vm.at` is the host it is on, or while it moves the one
  it goes to. `since` is the start of this VM.
- A proxy's `state` is `carries`, `ready`, `starting` or `gone`. Its `build` is null while its machine does
  not answer.
- `step` has the shape of `last` without `ok` and `took_ms`, and `since`. A move has `from` and `to`, which
  are hosts, and no `proxy`.
- A move's step begins with a look at both hosts, and `vm.state` is `moving` from when the VM is told to
  stop. Its `took_ms` is from there until the director sees the VM run; that of a proxy's step is the whole
  step. `moved_ms` is that of the last move that worked, whatever came after it.
- `next` is null while a step runs, and while nothing will happen by itself.
- `refused` has an entry for each of `move`, `upgrade` and `kill` that cannot be done now, for a reason
  other than a step that runs.

A page sends `{"do": "move"}`, `{"do": "upgrade"}` or `{"do": "kill"}`. Only a command that is refused is
answered, and only to the page that sent it: `{"v": 1, "no": "Something else is running"}`.

## Invariants, each of which becomes a test

1. On a connection that keeps its id, every line comes back once and in order across any sequence of
   moves, upgrades and kills.
2. At most one step runs at a time, whoever asks.
3. With no page connected, no step starts. With one connected and no command, the next step is
   announced, and after three moves an upgrade follows.
4. After each row of the table above the demo moves again without anybody's help.
5. A page that shows a count shows one that an end of the connection made.

## Order of work

1. `fleet/moves`: guest, echo server, director, host program. Tests with processes on one machine.
2. The whole demo on one machine in network namespaces, with the topology above, a data directory per
   host and the overlay path, which `bench/proxy-lab` does not run. Nothing else is built before this
   works for an hour.
3. The page, with a mock of the two sockets.
4. The bundle and a run on two c8i.large, with the pauses measured.
5. Terraform in ejc3/aws, the smoke test on the viewer's path, staging, production.
