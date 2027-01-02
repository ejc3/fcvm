# The two VM slots of fcvm for macOS

macOS allows two macOS VMs at a time, and a saved VM knows its network card. So fcvm has two slots, each with a lock, a card
and a record of the VM last made in it. Each VM has a process of its own, and a helper process of Apple's framework that can
outlive it. Processes can be killed between any two steps.

`Spec.lean` is that as a step function: `mac/Sources/fcvm/Owner.swift` (a VM's process) and `Files.swift` (`Store`).
`Proofs.lean` proves, for any number of VMs and any order of starts, saves, stops, failures, kills and helpers that end late
(`Slot.good`):

- No network card is plugged into two VMs.
- Nobody moves or removes a disk that a helper has open.
- A VM that was ended to be saved is a snapshot, or its files are still there.
- The files of a VM whose process is gone were kept on purpose, or a slot's record leads to them.
- VMs do not turn each other away with nobody served.

And once the earlier processes and helpers are gone, a new VM can always run (`Slot.starts_again`).

`Breaks.lean` has a run that ends badly without each rule, and the build fails when a rule has none:

| Rule | Without it |
|---|---|
| `inOrder`: a VM that needs both slots takes slot 1 first, and stops when it is taken | two VMs take one each, and both give up |
| `waits`: the next VM waits until nobody has the last one's disk open | two VMs have one card |
| `cleans`: it removes what that VM left before it writes its own record | a disk nothing leads to |
| `recordsFirst`: a VM writes its record before it makes its directory | the same |
| `ends`: a process waits for its own VM's helper before it touches the disk | the disk is removed under it |
| `marksFirst`: a save marks the directory before it ends the VM | a kill, and the next VM removes the only copy |
| `heeds`: nobody removes what is marked | a save that fails removes the only copy |
| `unmarksLast`: the mark goes only when the snapshot is there | the same as `marksFirst` |

## What it leaves out and assumes

- `flock` is given back when its process is gone, and a rename happens whole or not at all. A power cut is not modelled.
- When nobody has the disk open, the helper is gone and its card is free. That was measured, not proved.
- VMs of other programs, which count against Apple's limit and hold no slot.
- A snapshot being read, made or removed by two commands (the tag's lock), and two VMs of one name.
- That the Swift code does what the model does. The tests in `mac/Tests` cover the rules one at a time.
