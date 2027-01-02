# What a snapshot's tag names

A snapshot is a directory named by its tag. A create gathers the next one in `<tag>.creating` and gives it the name. It can
fail or be killed at any step, and the next launch sweeps up after it.

`Spec.lean` is that as a step function: `create_snapshot_core`, `publish_snapshot_dir` and `replace_dir` in
`src/commands/common.rs`, `SnapshotStagingRecord` and `undo_snapshot_staging` in `src/reclaim.rs`. `Proofs.lean` proves, for
any order of creates, failures, kills, sweeps and deletes (`Tag.good`):

- A tag that has a snapshot names a whole one, at every moment.
- With no create at work, what is left beside the tag is in a record, and a sweep removes it (`Tag.swept`).
- When a create that moves its VM has ended it, the whole snapshot is there until it is published or the create is killed.

Whatever an earlier create left, the next one can go through (`Tag.goes_on`).

`Breaks.lean` has a run that ends badly without each rule, and the build fails when a rule has none:

| Rule | Without it |
|---|---|
| `swaps`: the new snapshot and the old one trade names in one step | killed between two renames, the tag has no snapshot, and the next create removes the old one. fcvm did this |
| `recordsFirst`: a create records its staging directory before it makes it | a killed create leaves a directory that nobody knows of |
| `locks`: a sweep removes it only under the tag's lock | one create is killed, and its record costs the next one a snapshot about to be published, of a VM that has ended |
| `forgetsLast`: the record goes only when the directory is gone | the old snapshot stays when it cannot be removed |
| `readies`: a create that moves its VM ends it last | a later step fails, and the create removes the only copy. fcvm did this for a memory file in `--memory-dir` |

## How the code is held to it

`replacing_a_snapshot_never_leaves_its_tag_without_one` fails on the two renames.
`a_vm_is_dead_before_its_snapshot_is_there_and_claimed_before_it_runs` reads the order of the steps in the source.
`tests/test_reclaim.rs` kills a create on each side of the swap, and sweeps.

## What it takes for granted

- `renameat2(RENAME_EXCHANGE)` happens whole or not at all. Tried on btrfs with two subvolumes, which a snapshot's directory
  is there. A power cut is not modelled.
- The system gives a lock back when its process is gone.
- The one rename that is left when the VM has ended does not fail. If it does, or the create is killed there, the VM is
  lost (`MoveVerify`). A filesystem without `RENAME_EXCHANGE`, such as NFS, refuses it where the tag has a snapshot.
- Nobody uses `<tag>.creating` as a tag of its own. New tags with that ending are refused.

Left out: what becomes of the VM when a save fails (`--stop` ends it, `--move` lets it run on); the memory file in `--memory-dir` and its two records;
a delete that is cut short leaves a part of the snapshot under its tag, which a restore refuses; a base that other
snapshots are overlays on; and a memory file that a create writes over its parent's (`src/storage/in_place.rs`), where a kill
costs both, as `--consume-parent` says.
