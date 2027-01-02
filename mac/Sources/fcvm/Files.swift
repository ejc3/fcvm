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

  /// nil when somebody else holds it in a way that excludes this one.
  init?(_ path: URL, shared: Bool = false, wait: Bool = false) throws {
    fd = open(path.path, O_RDWR | O_CREAT | O_CLOEXEC, 0o600)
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

  func release() {
    if fd >= 0 { close(fd) }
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
  /// The slots' locks. They are the account's, whatever the data directory, because the two network cards are.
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

  /// Takes slot `n`, or returns nil when a VM has it. A slot names its VM's disk, so the next VM can wait for the helper
  /// of one that was killed.
  func slot(_ n: Int, patience: Duration = .seconds(30)) async throws -> Lock? {
    guard let lock = try Lock(slots.appending(path: "\(n)")) else { return nil }
    if let last = try? String(contentsOf: slots.appending(path: "\(n).disk"), encoding: .utf8) {
      try await closed(URL(filePath: last), patience: patience)
    }
    return lock
  }

  /// Called with the slot taken and before its VM is made.
  func use(_ n: Int, for disk: URL) throws { try Data(disk.path.utf8).write(to: slots.appending(path: "\(n).disk"), options: .atomic) }

  func lock(_ name: String, shared: Bool = false) throws -> Lock? {
    try Lock(locks.appending(path: name), shared: shared)
  }

  /// Held for the moment it takes to add a VM's directory or to find an abandoned one, never while waiting.
  func directory() throws -> Lock { try Lock(locks.appending(path: "directory"), wait: true)! }

  func snapshot(_ tag: String) -> URL { snapshots.appending(path: tag) }

  /// The running VMs, each with its directory. One whose process was killed is not listed: nobody holds its lock.
  func running() throws -> [State] {
    try FileManager.default.contentsOfDirectory(at: vms, includingPropertiesForKeys: nil).compactMap { dir in
      guard FileManager.default.fileExists(atPath: dir.appending(path: "lock").path), try Lock(dir.appending(path: "lock"), shared: true) == nil
      else { return nil }
      return try? readJSON(State.self, dir.appending(path: "state.json"))
    }.sorted { $0.name < $1.name }
  }

  /// Removes what killed processes left: the directories of VMs that nobody holds and nobody has open, saves that were
  /// cut short, and snapshots that were being removed.
  func reclaim() throws {
    for dir in try FileManager.default.contentsOfDirectory(at: vms, includingPropertiesForKeys: nil) {
      let adding = try directory()
      let abandoned = FileManager.default.fileExists(atPath: dir.path) ? try Lock(dir.appending(path: "lock")) : nil
      adding.release()
      guard let abandoned else { continue }
      if try users(of: dir.appending(path: "disk.img")).isEmpty { try? FileManager.default.removeItem(at: dir) }
      abandoned.release()
    }
    for dir in try FileManager.default.contentsOfDirectory(at: snapshots, includingPropertiesForKeys: nil) {
      let name = dir.lastPathComponent
      let id = name.hasPrefix(Store.saving) ? String(name.dropFirst(Store.saving.count)) : nil
      // A save works in a directory named after its VM, and the VM's directory is there until the save is done.
      if name.hasPrefix(Store.removing) || id.map({ !FileManager.default.fileExists(atPath: vms.appending(path: $0).path) }) == true {
        try? FileManager.default.removeItem(at: dir)
      }
    }
  }

  static let saving = ".save-", removing = ".rm-"
}

func writeJSON(_ value: some Encodable, _ to: URL) throws {
  let encoder = JSONEncoder()
  encoder.outputFormatting = [.prettyPrinted, .sortedKeys, .withoutEscapingSlashes]
  try encoder.encode(value).write(to: to, options: .atomic)
}

func readJSON<T: Decodable>(_ type: T.Type, _ from: URL) throws -> T {
  try JSONDecoder().decode(type, from: Data(contentsOf: from))
}
