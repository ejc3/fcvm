// What a VM's process does in each case. `verify/SlotVerify` proves that these answers are safe, and a test compares them
// with its table.
import Foundation

enum Event: CaseIterable {
  /// The guest takes commands, a save is asked for,
  case answers, save
  /// the snapshot is made, there is none and the VM runs on, there is none and the VM has ended.
  case made, runsOn, lost
}

extension State.Status {
  /// The VM's next status, or nil when this cannot be asked of it, or happen to it, now.
  func after(_ event: Event) -> State.Status? {
    switch (self, event) {
    case (.starting, .answers), (.saving, .runsOn): .ready
    case (.ready, .save): .saving
    case (.saving, .made), (.saving, .lost): .ended
    default: nil
    }
  }
}

/// What to do with what a slot's last VM left.
enum Left {
  case wait, keep, remove

  /// `helper`: somebody has its disk open. `files`: its disk or an unfinished snapshot is there.
  init(helper: Bool, mark: Bool, files: Bool) { self = helper ? .wait : mark && files ? .keep : .remove }
}

/// Whether a copy of a snapshot may start, by another VM. A snapshot has its VM's identity key, and macOS lets one VM at a
/// time use it: the restore of a second copy fails.
enum Turn {
  case go, wait, refuse

  init(sameSnapshot: Bool, alive: Bool, helper: Bool) { self = !sameSnapshot ? .go : alive ? .refuse : helper ? .wait : .go }
}
