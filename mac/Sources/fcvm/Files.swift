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

/// A copy-on-write copy. A volume that cannot make one is an error: a full copy of a Mac's disk takes minutes.
func clone(_ from: URL, _ to: URL) throws {
  guard clonefile(from.path, to.path, UInt32(CLONE_NOFOLLOW)) == 0 else {
    throw Failure("cloning \(from.path) to \(to.path): \(errnoText()) (both must be on one APFS volume)")
  }
}

/// The processes that have `path` open, this one left out.
func users(of path: URL) -> [pid_t] {
  var pids = [pid_t](repeating: 0, count: 256)
  let size = Int32(pids.count * MemoryLayout<pid_t>.size)
  let bytes = proc_listpidspath(UInt32(PROC_ALL_PIDS), 0, path.path, 0, &pids, size)
  return pids.prefix(max(0, Int(bytes)) / MemoryLayout<pid_t>.size).filter { $0 > 0 && $0 != getpid() }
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
  var vms: URL { root.appending(path: "vms") }
  var snapshots: URL { root.appending(path: "snapshots") }
  var locks: URL { root.appending(path: "locks") }

  init(root: URL) throws {
    self.root = root
    for dir in [vms, snapshots, locks] {
      try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o700])
    }
  }

  static func standard() throws -> Store {
    if let dir = ProcessInfo.processInfo.environment["FCVM_DATA_DIR"], !dir.isEmpty {
      return try Store(root: URL(filePath: dir, directoryHint: .isDirectory))
    }
    return try Store(root: .applicationSupportDirectory.appending(path: "fcvm"))
  }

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

  /// Removes what killed VMs left. A VM's directory is abandoned when nobody holds its lock. The framework's helper can
  /// outlive the process that made the VM, and it still counts against Apple's limit and writes to the disk, so this
  /// waits for it. Call it with the slot already taken: the slot's last VM is then gone.
  func reclaim(patience: Duration = .seconds(30)) async throws {
    let deadline = ContinuousClock.now + patience
    for dir in try FileManager.default.contentsOfDirectory(at: vms, includingPropertiesForKeys: nil) {
      let adding = try directory()
      let abandoned = FileManager.default.fileExists(atPath: dir.path) ? try Lock(dir.appending(path: "lock")) : nil
      adding.release()
      guard let abandoned else { continue }
      while !users(of: dir.appending(path: "disk.img")).isEmpty {
        guard ContinuousClock.now < deadline else {
          throw Failure("a VM whose fcvm was killed is still running: process \(users(of: dir.appending(path: "disk.img")))")
        }
        try await Task.sleep(for: .milliseconds(50))
      }
      try? FileManager.default.removeItem(at: dir)
      abandoned.release()
    }
    for dir in try FileManager.default.contentsOfDirectory(at: snapshots, includingPropertiesForKeys: nil)
    where dir.lastPathComponent.hasPrefix(".") {
      // A save's staging directory is named after its VM, which is gone when its directory is.
      let id = String(dir.lastPathComponent.dropFirst())
      if !FileManager.default.fileExists(atPath: vms.appending(path: id).path) { try? FileManager.default.removeItem(at: dir) }
    }
  }
}

func writeJSON(_ value: some Encodable, _ to: URL) throws {
  let encoder = JSONEncoder()
  encoder.outputFormatting = [.prettyPrinted, .sortedKeys, .withoutEscapingSlashes]
  try encoder.encode(value).write(to: to, options: .atomic)
}

func readJSON<T: Decodable>(_ type: T.Type, _ from: URL) throws -> T {
  try JSONDecoder().decode(type, from: Data(contentsOf: from))
}
