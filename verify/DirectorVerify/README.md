# The director of the moves demo

One VM, two hosts that can run it, and a director that asks both hosts what they have and then has
one of them do one thing ([`docs/fleet/moves.md`](../../docs/fleet/moves.md)). It asks over ssh. A
command may arrive after the director has given it up, or after a new director has taken its place,
or never, and a host works on when its connection is gone.

[`MoveVerify`](../MoveVerify/README.md) proves that one snapshot becomes one VM. It says nothing of
a second VM that is started anew, with an address of its own, because the first was taken for lost.
That is what this model is about.

## What is proved

With no bound on how often anything happens (`Proofs.lean`):

| Theorem | What it says |
|---|---|
| `good` | The two hosts never both have a VM that starts, runs or is being saved |
| `alone` | A start that a host would still heed finds nothing on either host |
| `comes_back` | No rule shuts the way: from any state, looks, answers and a start that get through lead to a VM that runs |
| `decide_restores` | What it restores is the newest snapshot on either host, on one that has it, holds the base and has not tried it, and only if both hosts say that they have nothing |
| `decide_waits` | It waits only for a host that does not answer, is busy or lacks the base |
| `decide_gives_up` | It starts a new VM only if both hosts say that they have nothing, and there is no snapshot or the newest has been tried wherever it is |

`comes_back` is about the steps, not about `decide`: it says that a way exists, not that the director
takes it. That needs messages to get through in the end, a host that has died to be replaced, each
host to hold the base, and every start and save to end. A `snapshot run` or a `snapshot create` that
hangs keeps its host busy, and then the director waits.

`decide` is compared with the Rust: `table.fnv` is the digest of its answer to every pair of small
looks, and `the_director_decides_as_the_model_does` in `fleet/moves/src/plan.rs` makes the same.

## Each rule is needed

`Breaks.lean` has, for each field of `Rules`, a run without it that ends with a VM on
both hosts, where one that starts or is being saved counts.

| Without | What happens |
|---|---|
| `both` | The host that has the VM does not answer, and the other starts one |
| `last` | A start is late. The director looks again and has the other host start the VM. Both starts arrive |
| `once` | After one look both hosts start the VM |
| `starting` | A host says that it has no VM until the guest runs |
| `saving` | A VM has ended to be moved, its snapshot is not there yet, and a new one is started in its place |

## What is assumed

- A host handles a question or a command's start in one step (a lock), and says that it has a VM or
  is busy from that step until the last process of it has ended. The kernel holds the lock for the
  processes.
- Looks have numbers that no director has used before. They are times in milliseconds, and a host
  answers a number only once and only upwards, so a clock that was set back costs a look.
- Nobody removes a host's `work/runs`, which is the lock, while a VM runs.
- "Tried" means that fcvm ran on that host and could not restore the snapshot. A command that did
  not get there does not count.
- A machine that is replaced is gone before its successor answers, and what was on its way to it does
  not reach the successor.
- There is one director at a time, or several whose numbers are all different.

## What is not in the model

- Which proxy is upgraded or killed, and when: `Plan` and `World::refuses`, with tests of their own.
- How long anything takes.
