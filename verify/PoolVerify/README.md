# The network pool's bookkeeping (`verify/PoolVerify`)

A Lean 4 model of `fcvm netpool serve`: the slot table (`src/netpool/slots.rs`) and the rules by
which `src/netpool/server.rs` drives it (`may_build`, `Pool::claim`, the lease's end, `SURPLUS`,
waiting claims). Lean core only. The proofs hold for every number of slots, every `keep` and every
order of events.

## Files

- `Spec.lean`: the state (each slot, the ready queue, the waiting count, and the wakes of
  `Pool::lent` and `Pool::freed` that nothing has acted on), one `step` per event, and the three
  rules `Breaks.lean` drops.
- `Proofs.lean`: `reachable_inv`, and what follows from it.
- `Breaks.lean`: one counterexample for each dropped rule, checked by the kernel.
- `Table.lean`, `table.fnv`: the table's transitions, for the comparison with the Rust.
- `Axioms.lean`: the axiom sweep, and the check that `table.fnv` is the model's.

## What is proved

| Theorem | Says |
|---|---|
| `one_lease`, `queue_agrees` | a lease is on one namespace and its number is not reused; the ready queue is the ready namespaces, each once |
| `lent_is_clean` | a claim that is served gets a namespace that no tenant has had since it was last built, or reset and verified |
| `at_most` | at most `n` namespaces exist, and at most `2 * keep` are free or about to be |
| `progress`, `own_run_bounded`, `own_serves`, `settled` | with `keep >= 1`, while a claim waits the pool has a step of its own to take, every run of such steps ends, a claim leaves the waiting count in one only by being served, and where the run ends none waits |
| `settled` | where the pool's own work ends, no namespace is half built, reset or destroyed, and between `min keep (n - leased)` and `2 * keep` are free |

Every property above holds for the model of the code as written.

## Assumptions

- Builds and resets finish. A build that fails leaves its slot building and is tried again, so
  `progress` assumes that some attempt succeeds. A failed reset is the event `fail`.
- The pool's own steps are `tryBuild`, `buildOk`, `resetOk`, `destroyed` and `wake`. The theorems
  about a settled pool say nothing about how long it takes, and a claim's 500 ms bound is the event
  `giveUp`, which can come first.
- The server runs on one thread, so a step is what it does between two awaits.
- A `tokio::sync::Notify` is one pending wake, a bit. Tokio stores one when nobody waits and wakes
  one more waiter for each call when some do, so the model never has more wakes than tokio.

## Conformance with the code

The server's rules are read from `server.rs` by hand; nothing compares them with it. The table is
compared: `the_table_does_what_the_model_does` in `slots.rs` walks every state three slots reach
(keeping one and two free), makes every call on each, and holds the text of the results to
`table.fnv`, which `Axioms.lean` holds to the model. That is every transition of three slots, not
a proof about the Rust for other sizes.

Not modelled: the pool stopping, the grant to a lessee, the host changing beyond `rekey` and
`fail`, and time.
