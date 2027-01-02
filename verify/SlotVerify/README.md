# The two VM slots of fcvm for macOS

macOS allows two macOS VMs at a time, and a saved VM knows its network card and holds an identity key that one VM at a time
can use. So fcvm has two slots, each with a lock, a card and a record of the VM last made in it. Each VM has a process of its
own, and a helper process of Apple's framework that can outlive it. Processes can be killed between any two steps, and every
call to the system can fail.

`Spec.lean` is that as a step function: `Owner.swift`, `Save.swift` and `Files.swift` (`Store`) in `mac/Sources/fcvm`.
`Proofs.lean` proves, for any number of VMs and any order of starts, saves, stops, failures, kills and helpers that end late
(`Slot.good`):

- No network card is plugged into two VMs, and no two VMs use one key. macOS makes the key when a VM is started from an
  image, and the VM's snapshots and the snapshots of their copies all have it.
- Nobody moves or removes a disk that a helper has open.
- A VM that ended while it was saved is a snapshot, or its files are still there.
- The files of a VM whose process is gone were kept on purpose, or a slot's record leads to them.
- Of two VMs that need both slots, neither has the slot that the other waits for. Nobody is turned away by a VM that is gone.

From every such state in which the earlier processes and helpers are gone, a new VM can run (`Slot.starts_again`).

`Breaks.lean` has a run that ends badly without each rule, and the build fails when a rule has none:

| Rule | Without it |
|---|---|
| `inOrder`: a VM that needs both slots takes slot 1 first, and stops when it is taken | two VMs have one each, and both give up |
| `waits`: the next VM waits until nobody has the last one's disk open | two VMs have one card |
| `cleans`: it removes what that VM left before it writes its own record | a disk nothing leads to |
| `insists`: it does not go on when that fails | the same |
| `oneCopy`: one VM with a key runs at a time | two VMs use one key, and macOS refuses the second |
| `recordsFirst`: a VM writes its record before it makes its directory | a disk nothing leads to |
| `ends`: a process waits for its own VM's helper before it touches the disk | the disk is removed under it |
| `marksFirst`: a save marks the directory before it ends the VM | a kill, and the next VM removes the only copy |
| `asksFirst`: when the memory cannot be written, the mark goes only if the VM runs on | the VM's files are removed |
| `once`: a VM that has ended takes no other save | the second save removes what the first one left |
| `heeds`: nobody removes what is marked | a save that fails removes the only copy |
| `unmarksLast`: the mark goes only when the snapshot is there | the same as `marksFirst` |
| `unlocks`: a lock that is given back is free at once | a VM that has left still has its slot |

## How the code is tied to it

`mac/Sources/fcvm/Decisions.swift` has the three decisions: a VM's next status, what to do with what a slot's last VM left,
and whether a copy may start. `table.txt` has the model's answer in all 36 cases, and `theOwnerDecidesAsTheModelDoes` compares
the Swift with it. `Slot.follows` proves that the model's saves go by that table. The order of the steps is not compared. Tests
with a fake VM cover it for a save (the mark before the end, the files after it), and nothing but reading covers it for a start.

## What it assumes, and how each was checked

| Assumption | Checked |
|---|---|
| The system gives a lock back when its process is gone, although a program it started still runs, and `LOCK_UN` frees it although one being started has a copy | `aProgramThatIsRunningDoesNotHaveItsParentsLocks`, `aReleasedLockIsFreeWhileAProgramBeingStartedHasACopy`, `theNextVMInASlotRemovesWhatAKilledOneLeftInAnyDataDirectory` |
| When nobody has the disk open, the helper is gone and its card is free | measured: a copy started in the place of one that was killed |
| Two VMs with one key cannot run together, and two with a key each can, also from one image | measured on macOS 27: the second restore of one snapshot fails, 3 of 3; snapshots of two VMs started from one image ran 16 tests side by side |
| A rename happens whole or not at all | the file system's promise. A power cut is not modelled |

Left out: VMs of other programs, which count against Apple's limit and hold no slot; a second account on the Mac, which has
slots of its own and the same two cards; the small directory, without a disk, that is left when a process is killed just
after it published a snapshot; a snapshot being read, made or removed by two commands (the tag's lock); and two VMs
of one name.

What is kept stays until somebody removes it: the next VM in the slot says where it is and writes over the record.
