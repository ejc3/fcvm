// Where VMs and snapshots live, and the locks that say who owns what.
import Foundation

struct Failure: Error, CustomStringConvertible {
  let description: String
  init(_ text: String) { description = text }
}

func errnoText() -> String { String(cString: strerror(errno)) }

/// An exclusive or shared `flock`, held until `release` or the end of the process, however it ends.
final class Lock {
  private var fd: Int32

  /// nil when somebody else holds it in a way that excludes this one. Without `create` the file has to be there.
  init?(_ path: URL, shared: Bool = false, wait: Bool = false, create: Bool = true) throws {
    fd = open(path.path, O_RDWR | O_CLOEXEC | (create ? O_CREAT : 0), 0o600)
    guard fd >= 0 else { throw Failure("opening \(path.path): \(errnoText())") }
    while flock(fd, (shared ? LOCK_SH : LOCK_EX) | (wait ? 0 : LOCK_NB)) != 0 {
      if errno == EINTR { continue }
      let busy = errno == EWOULDBLOCK, text = errnoText()
      close(fd)
      fd = -1
      if busy { return nil }
      throw Failure("locking \(path.path): \(text)")
    }
  }

  /// Unlocked and then closed: a program that is being started at this moment has a copy of every open file, and the lock
  /// would stay until that one is closed too.
  func release() {
    if fd >= 0 {
      flock(fd, LOCK_UN)
      close(fd)
    }
    fd = -1
  }

  deinit { release() }
}

/// A copy-on-write copy. A volume that cannot make one is an error: a full copy of a Mac's disk takes minutes. A link is
/// refused, because a clone of it would still name the original, and the VM would write there.
func clone(_ from: URL, _ to: URL) throws {
  var info = stat()
  guard lstat(from.path, &info) == 0 else { throw Failure("\(from.path): \(errnoText())") }
  guard info.st_mode & S_IFMT == S_IFREG else { throw Failure("\(from.path) is not an ordinary file") }
  guard clonefile(from.path, to.path, UInt32(CLONE_NOFOLLOW)) == 0 else {
    throw Failure("cloning \(from.path) to \(to.path): \(errnoText()) (both must be on one APFS volume)")
  }
}

/// The processes that have `path` open, this one left out. A file that is gone has none.
func users(of path: URL) throws -> [pid_t] {
  var pids = [pid_t](repeating: 0, count: 256)
  errno = 0
  let bytes = proc_listpidspath(UInt32(PROC_ALL_PIDS), 0, path.path, 0, &pids, Int32(pids.count * MemoryLayout<pid_t>.size))
  if bytes < 0 {
    if errno == ENOENT { return [] }
    throw Failure("finding who has \(path.path) open: \(errnoText())")
  }
  return pids.prefix(Int(bytes) / MemoryLayout<pid_t>.size).filter { $0 > 0 && $0 != getpid() }
}

/// What `body` returns, or nil when the file it is about is not there.
@discardableResult func unlessAbsent<T>(_ body: () throws -> T) throws -> T? {
  do { return try body() } catch let error as CocoaError where [.fileNoSuchFile, .fileReadNoSuchFile].contains(error.code) { return nil }
}

/// Waits until nobody has `disk` open. The framework's helper process can outlive the process that made its VM. Until it
/// ends it writes to the disk, has the VM's network card, and counts against Apple's limit.
func closed(_ disk: URL, patience: Duration = .seconds(30)) async throws {
  let deadline = ContinuousClock.now + patience
  while case let pids = try users(of: disk), !pids.isEmpty {
    guard ContinuousClock.now < deadline else { throw Failure("process \(pids) still has \(disk.path) open") }
    try await Task.sleep(for: .milliseconds(10))
  }
}

/// A name that is one path component and one word in a shell.
func checked(_ name: String, _ what: String) throws -> String {
  let allowed = name.utf8.allSatisfy { c in
    (48...57).contains(c) || (65...90).contains(c) || (97...122).contains(c) || c == 45 || c == 46 || c == 95
  }
  guard allowed, (1...63).contains(name.utf8.count), name.first != ".", name.first != "-" else {
    throw Failure("\(what) \"\(name)\": use 1 to 63 letters, digits, '-', '_' or '.', starting with a letter, a digit or '_'")
  }
  return name
}

struct Store {
  let root: URL
  /// The account's two slots, whatever the data directory, because the two network cards are the account's. Each has a
  /// lock its VM holds and a record of that VM's directory, so nothing ever searches for VMs.
  let slots: URL
  var vms: URL { root.appending(path: "vms") }
  var snapshots: URL { root.appending(path: "snapshots") }
  var locks: URL { root.appending(path: "locks") }

  init(root: URL, slots: URL) throws {
    (self.root, self.slots) = (root, slots)
    for dir in [vms, snapshots, locks, slots] {
      try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o700])
    }
  }

  static func standard() throws -> Store {
    let own = URL.applicationSupportDirectory.appending(path: "fcvm"), slots = own.appending(path: "slots")
    if let dir = ProcessInfo.processInfo.environment["FCVM_DATA_DIR"], !dir.isEmpty {
      return try Store(root: URL(filePath: dir, directoryHint: .isDirectory), slots: slots)
    }
    return try Store(root: own, slots: slots)
  }

  func snapshot(_ tag: String) -> URL { snapshots.appending(path: tag) }

  /// Removes a snapshot whose lock the caller holds. It is renamed first, so that a remove cut short never leaves half a
  /// snapshot under its name, and the next remove of that name finishes it.
  func remove(tag: String) throws {
    let gone = snapshots.appending(path: ".rm-\(tag)"), files = FileManager.default
    let unfinished = files.fileExists(atPath: gone.path)
    if unfinished { try files.removeItem(at: gone) }
    guard rename(snapshot(tag).path, gone.path) == 0 else {
      if errno == ENOENT, unfinished { return }
      throw Failure(errno == ENOENT ? "there is no snapshot \(tag)" : "removing \(tag): \(errnoText())")
    }
    try files.removeItem(at: gone)
  }

  /// Held while a snapshot is read (shared), made or removed.
  func lock(tag: String, shared: Bool = false) throws -> Lock? { try Lock(locks.appending(path: "tag-\(tag)"), shared: shared) }

  /// The VM last made in slot `n`. Nil when there was none: a record that cannot be read is an error, because that VM's
  /// helper may still run.
  private func last(_ n: Int) throws -> URL? {
    let record = slots.appending(path: "\(n).vm")
    guard let text = try unlessAbsent({ try String(contentsOf: record, encoding: .utf8) }) else { return nil }
    let dir = URL(filePath: text, directoryHint: .isDirectory)
    guard text.hasPrefix("/"), dir.deletingLastPathComponent().lastPathComponent == "vms" else {
      throw Failure("\(record.path) does not name a VM's directory")
    }
    return dir
  }

  /// Takes slot `n`, or returns nil when a VM has it. What the slot's last VM left is removed first, if it was killed:
  /// its directory, and a snapshot it had begun. Its helper process may still be running, and this waits for it.
  func slot(_ n: Int, patience: Duration = .seconds(30)) async throws -> Lock? {
    guard let lock = try Lock(slots.appending(path: "\(n)")) else { return nil }
    guard let dir = try last(n) else { return lock }
    let disk = dir.appending(path: "disk.img"), files = FileManager.default
    if Left(helper: try !users(of: disk).isEmpty, mark: false, files: false) == .wait { try await closed(disk, patience: patience) }
    if let path = try? Control.path(dir.lastPathComponent) { unlink(path) }
    // A mark on a directory without the disk is from a kill after the snapshot was published.
    if Left(helper: false, mark: try isKept(dir), files: [disk, staging(dir)].contains { files.fileExists(atPath: $0.path) }) == .keep {
      FileHandle.standardError.write(Data("fcvm: a save did not finish, and the VM's files are kept in \(dir.path) and \(staging(dir).path)\n".utf8))
      return lock
    }
    // The record is all that leads to these, so the slot is not given out until they are gone.
    for left in [staging(dir), dir] { try unlessAbsent { try files.removeItem(at: left) } }
    return lock
  }

  /// Both slots, or the first free one and its number. Nil when they are taken. A VM that needs both takes slot 1 first
  /// and stops when it is taken, so that of two such VMs one always starts.
  func slots(both: Bool, patience: Duration = .seconds(30)) async throws -> ([Lock], Int?)? {
    guard both else {
      // A slot that cannot be given out, because its last VM's helper stays, is no reason not to take the other.
      var failed: (any Error)?
      for n in 1...2 {
        do { if let lock = try await slot(n, patience: patience) { return ([lock], n) } } catch { failed = error }
      }
      if let failed { throw failed }
      return nil
    }
    guard let first = try await slot(1, patience: patience), let second = try await slot(2, patience: patience) else { return nil }
    return ([first, second], nil)
  }

  /// Nothing removes the files of a VM marked this way, or the snapshot it had begun.
  func keep(_ dir: URL) throws { try Data().write(to: dir.appending(path: "keep")) }
  func release(_ dir: URL) { try? FileManager.default.removeItem(at: dir.appending(path: "keep")) }
  func isKept(_ dir: URL) throws -> Bool {
    let mark = dir.appending(path: "keep").path
    if access(mark, F_OK) == 0 { return true }
    guard errno == ENOENT else { throw Failure("\(mark): \(errnoText())") }
    return false
  }

  /// Records the VM about to be made in slot `n`, before its directory is, so that a kill at any later point leaves a
  /// way to find it.
  func use(_ n: Int, for dir: URL) throws { try Data(dir.path.utf8).write(to: slots.appending(path: "\(n).vm"), options: .atomic) }

  /// Where the VM in `dir` gathers a snapshot before it is published.
  func staging(_ dir: URL) -> URL {
    dir.deletingLastPathComponent().deletingLastPathComponent().appending(path: "snapshots/.save-\(dir.lastPathComponent)")
  }

  /// The running VMs: those in the slots whose process still holds its directory's lock.
  func running() throws -> [State] {
    var found: [State] = []
    for dir in try (1...2).compactMap(last) {
      // The directory can go at any moment, and then the VM has ended.
      guard let state = try? readJSON(State.self, dir.appending(path: "state.json")), !found.contains(where: { $0.id == state.id }) else { continue }
      do {
        // Made here, the file would be in the way of whoever is removing the directory.
        if try Lock(dir.appending(path: "lock"), shared: true, create: false) == nil { found.append(state) }
      } catch where !FileManager.default.fileExists(atPath: dir.appending(path: "lock").path) { continue }
    }
    return found
  }

  /// Returns when a copy with `key` may start, or throws when another VM with it runs. One that is ending, or whose process
  /// was killed, has a slot's record, and its helper may still use the key. The caller holds `names`.
  func alone(_ key: String, patience: Duration = .seconds(30)) async throws {
    for dir in try (1...2).compactMap(last) {
      guard let state = try? readJSON(State.self, dir.appending(path: "state.json")) else { continue }
      let disk = dir.appending(path: "disk.img"), alive = try state.status != .ended && running().contains { $0.id == state.id }
      switch Turn(sameKey: state.key == key, alive: alive, helper: try !users(of: disk).isEmpty) {
      case .go: continue
      case .wait: try await closed(disk, patience: patience)
      case .refuse:
        throw Failure("\(state.name) runs from the same `fcvm vm run`, and macOS runs one of its copies at a time: for two VMs at once, make a snapshot from each of two `fcvm vm run`s")
      }
    }
  }

  /// Held between looking for a name among the running VMs and adding a VM of that name.
  func names() throws -> Lock { try Lock(slots.appending(path: "names"), wait: true)! }
}

func writeJSON(_ value: some Encodable, _ to: URL) throws {
  let encoder = JSONEncoder()
  encoder.outputFormatting = [.prettyPrinted, .sortedKeys, .withoutEscapingSlashes]
  try encoder.encode(value).write(to: to, options: .atomic)
}

func readJSON<T: Decodable>(_ type: T.Type, _ from: URL) throws -> T {
  try JSONDecoder().decode(type, from: Data(contentsOf: from))
}
