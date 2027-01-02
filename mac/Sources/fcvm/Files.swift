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

  /// Held while a snapshot is read (shared), made or removed.
  func lock(tag: String, shared: Bool = false) throws -> Lock? { try Lock(locks.appending(path: "tag-\(tag)"), shared: shared) }

  private func last(_ n: Int) -> URL? {
    (try? String(contentsOf: slots.appending(path: "\(n).vm"), encoding: .utf8)).map { URL(filePath: $0, directoryHint: .isDirectory) }
  }

  /// Takes slot `n`, or returns nil when a VM has it. What the slot's last VM left is removed first, if it was killed:
  /// its directory, and a snapshot it had begun. Its helper process may still be running, and this waits for it.
  func slot(_ n: Int, patience: Duration = .seconds(30)) async throws -> Lock? {
    guard let lock = try Lock(slots.appending(path: "\(n)")) else { return nil }
    guard let dir = last(n), dir.deletingLastPathComponent().lastPathComponent == "vms" else { return lock }
    try await closed(dir.appending(path: "disk.img"), patience: patience)
    if isKept(dir) {
      FileHandle.standardError.write(Data("fcvm: a save did not finish, and the VM's files are kept in \(dir.path) and \(staging(dir).path)\n".utf8))
      return lock
    }
    try? FileManager.default.removeItem(at: staging(dir))
    try? FileManager.default.removeItem(at: dir)
    return lock
  }

  /// Both slots, or the first free one and its number. Nil when they are taken. A VM that needs both takes slot 1 first
  /// and stops when it is taken, so that of two such VMs one always starts.
  func slots(both: Bool) async throws -> ([Lock], Int?)? {
    guard both else {
      for n in 1...2 { if let lock = try await slot(n) { return ([lock], n) } }
      return nil
    }
    guard let first = try await slot(1), let second = try await slot(2) else { return nil }
    return ([first, second], nil)
  }

  /// Nothing removes the files of a VM marked this way, or the snapshot it had begun.
  func keep(_ dir: URL) throws { try Data().write(to: dir.appending(path: "keep")) }
  func release(_ dir: URL) { try? FileManager.default.removeItem(at: dir.appending(path: "keep")) }
  func isKept(_ dir: URL) -> Bool { FileManager.default.fileExists(atPath: dir.appending(path: "keep").path) }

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
    for dir in (1...2).compactMap(last) {
      // The directory can go at any moment, and then the VM has ended.
      guard let state = try? readJSON(State.self, dir.appending(path: "state.json")), !found.contains(where: { $0.id == state.id }) else { continue }
      do {
        if try Lock(dir.appending(path: "lock"), shared: true) == nil { found.append(state) }
      } catch where !FileManager.default.fileExists(atPath: dir.path) { continue }
    }
    return found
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
