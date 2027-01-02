# A VM that moves between hosts with its connections

A VM's half of each connection is in its memory. `snapshot create --move` saves that memory and
ends the VM, `snapshot run --proxy` restores it on another host, and `fcvm proxy` passes the
packets to whichever host has the VM. What the proxies go by is one small document per VM, which
says who may run it. This model is about that flow: who gets the VM, and what becomes of its
connections.

`make verify` checks it with the other models, in about a second.

## What is proved

For the design (`asDesigned`), in every state that any order of events leads to, with no bound on
the number of moves, hosts, proxies, packets or bytes (`Proofs.lean`):

| Theorem | What it says |
|---|---|
| `good` | Only the holder in the document runs, so there is one guest. It fits its peer: each has received a prefix of what the other wrote, and has let go only of bytes that the other has received. The session of a VM that runs, or waits saved, has not ended. Who was refused would always be refused |
| `keeps` | Nothing that either end has written or taken in is undone later, by a move or anything else |
| `move_works` | While a snapshot is unclaimed there is a way to run it, whatever failed before |
| `answer_again` | A host that has the VM and was not told can ask again and run it |
| `settles` | While the VM runs there is a way for each end to get everything the other wrote |
| `Route.reached` | A router's settled choice has a tunnel from the VM's host if any proxy has one, though others still believe in older tunnels |
| `Route.symmetric` | What comes back takes the way the VM's host last turned to, for a host that has turned fewer than 4096 times at one epoch. The Rust metric tells epochs apart up to 2^20 |
| `Depart.good`, `Depart.gets_there` | `snapshot create --move` gives up only on a VM whose session its host ends. Once it has marked the VM as moving, whatever its calls answer and whoever interrupts it, it gets to a snapshot |
| `lost_for_good` | A VM whose holder died and left no image never runs again, anywhere |

`move_works`, `answer_again` and `settles` say that a way exists, not that it is taken: that needs
messages to get through in the end.

## Each rule is needed

`Breaks.lean` has, for each field of `Rules`, a run of the model without that rule that ends in a
state that is not `Good`. `Axioms.lean` states all of them from the list of fields, so a rule
without its run does not build. Most are faults that reviewers found in earlier designs.

| Without | What happens |
|---|---|
| `shared` | Two proxies with a document each give the VM to two hosts |
| `compares` | A proxy that was stopped after reading writes over a newer document |
| `claimsFirst` | Guests run while their claims are on their way |
| `killsFirst` | A snapshot is published, and the VM it is of runs on |
| `dropsImage` | The VM ran on after it was saved, and the old image is published |
| `checksHolder` | Two hosts ask for one epoch and both get it |
| `asksOwn` | A host that was too late asks for the next epoch with the old snapshot |
| `repeats` | The answer is lost, and the host that has the VM is refused |
| `endsOwn` | A host that never had the VM ends it |
| `refusesFresh` | A proxy refuses from memory a host that could have had the VM |
| `keepsMoved` | The host of a VM that moved ends it |
| `heedsOver` | The VM's host marks it as over just before the move does, and the move goes on |
| `once` | A host starts a second VMM with the nonce of its first |

`Depart.lean` has the same for a kill that finds the VMM gone and is taken for a failure
(`breaks_goneIsKilled`), and for a Ctrl-C between the VM's end and its snapshot (`breaks_deaf`).

`Route.lean` has the same for announcing alike with and without a tunnel (`breaks_alike`),
announcing a tunnel without its age (`breaks_stale`) or a host's choice without its age
(`breaks_switched`), and one address for several VMs
(`breaks_shared`).

## What is assumed

- A store does not forget a write it has answered. `Store` syncs the file and its directory first, or has S3's answer. An old copy that is put back breaks this.
- Hosts are honest: the epoch and nonce a host sends are those of its snapshot and its VMM.
- Nonces are random and never repeat, and no two processes have one at the same time.
- The mark that a VM moves or is over is set in one step, by whichever comes first
  (`crate::proxy::last_word`).
- An image is restored byte for byte.
- Each end follows TCP: it sends again only what was not acknowledged, and takes bytes in order.
  The stream is one established connection, without sequence wrap, windows, FIN or RST.

## What is not in the model

- An end that gives up because the other was silent for too long.
- **A VM can be lost.** If a host asks for a VM and dies, and a proxy gets the request, the VM was
  that host's (`a_claim_can_be_wasted`): nobody else can tell whether it ran there. The same goes for
  a host that dies, or a `snapshot create` that gets SIGKILL or a disk error, between ending the VM and
  publishing its snapshot.
- A session can be left open: a VM that was marked as moving and let run on does not end its
  session when it ends. `fcvm proxy forget` does.
- The first document of a VM, which is made only if its address has none, and an address given to
  another VM after `fcvm proxy forget`: `Doc.claim` and `Doc.finish` check which VM is meant, and the
  table below covers that.
- How long routers and proxies take to notice a change.
- UDP and ICMP, whose packets a move can lose.

## How it is tied to the code

`Table.lean` writes what every small document answers to every request, `table.fnv` holds that text's
digest, and `the_document_does_what_the_model_does` in `src/proxy/document.rs` writes the same text
from the Rust. The order of the steps of a move and of a restore is read from the code, not
generated from it.
