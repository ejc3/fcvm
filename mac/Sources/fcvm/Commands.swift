// The command line.
import Foundation

let usage = """
  fcvm vm run --name NAME --disk BUNDLE --ssh-user USER --ssh-key FILE [--cpu N] [--mem MIB] [-- COMMAND...]
  fcvm snapshot create --pid PID --tag TAG --stop
  fcvm snapshot run --snapshot TAG [--name NAME] [-- COMMAND...]
  fcvm snapshots delete TAG
  fcvm snapshots ls
  fcvm exec --pid PID -- COMMAND...
  fcvm ls
  """

/// `--flag value`, `--flag=value`, bare `switches` and `wanted` plain words, then the command after `--`.
struct Arguments {
  var values: [String: String] = [:]
  var plain: [String] = []
  var command: [String] = []

  init(_ words: [String], flags: Set<String>, switches: Set<String> = [], plain wanted: Int = 0) throws {
    var rest = words[...]
    while let word = rest.popFirst() {
      if word == "--" {
        command = Array(rest)
        break
      }
      guard word.hasPrefix("--") else {
        plain.append(word)
        continue
      }
      let parts = word.dropFirst(2).split(separator: "=", maxSplits: 1, omittingEmptySubsequences: false).map(String.init)
      guard values[parts[0]] == nil else { throw Failure("--\(parts[0]) is given twice") }
      if switches.contains(parts[0]), parts.count == 1 {
        values[parts[0]] = ""
      } else if flags.contains(parts[0]), let value = parts.count == 2 ? parts[1] : rest.popFirst() {
        values[parts[0]] = value
      } else {
        throw Failure("\(word) is not a flag of this command, or has no value\n\(usage)")
      }
    }
    guard plain.count == wanted else { throw Failure("\(plain.count) plain words where this command takes \(wanted)\n\(usage)") }
  }

  func need(_ flag: String) throws -> String {
    guard let value = values[flag], !value.isEmpty else { throw Failure("--\(flag) is required\n\(usage)") }
    return value
  }

  func number(_ flag: String, _ standard: Int, _ range: ClosedRange<Int>) throws -> Int {
    guard let text = values[flag] else { return standard }
    guard let n = Int(text), range.contains(n) else { throw Failure("--\(flag) takes a number from \(range.lowerBound) to \(range.upperBound)") }
    return n
  }
}

func socket(_ store: Store, _ pid: String) throws -> String {
  guard let vm = try store.running().first(where: { String($0.pid) == pid }) else { throw Failure("no VM is run by process \(pid)") }
  return try Control.path(vm.id)
}

func run(_ words: [String]) async throws -> Int32 {
  let store = try Store.standard()
  let rest = Array(words.dropFirst(2))
  switch (words.first, words.dropFirst().first) {
  case ("vm", "run"):
    let a = try Arguments(rest, flags: ["name", "disk", "cpu", "mem", "ssh-user", "ssh-key"])
    let bundle = URL(filePath: try a.need("disk"), directoryHint: .isDirectory).standardizedFileURL
    let made = try readJSON(Bundle.self, bundle.appending(path: "config.json"))
    let key = URL(filePath: try a.need("ssh-key")).standardizedFileURL.path
    guard access(key, R_OK) == 0 else { throw Failure("--ssh-key \(key): \(errnoText())") }
    let spec = Spec(
      ecid: made.ecid, hardwareModel: made.hardwareModel, cpus: try a.number("cpu", 6, 2...64),
      memoryMiB: UInt64(try a.number("mem", 10240, 4096...1_048_576)), sshUser: try checked(try a.need("ssh-user"), "user"), sshKey: key)
    guard try users(of: bundle.appending(path: "disk.img")).isEmpty else { throw Failure("the image in \(bundle.path) is in use by another program") }
    return try await Owner.run(
      store, name: try checked(try a.need("name"), "name"), from: .bundle(bundle, spec), command: a.command, patience: .seconds(300))
  case ("snapshot", "create"):
    let a = try Arguments(rest, flags: ["pid", "tag"], switches: ["stop"])
    let tag = try checked(try a.need("tag"), "tag")
    guard a.values["stop"] != nil else { throw Failure("a macOS VM ends when it is saved: say so with --stop") }
    let (_, connection) = try Control.ask(try socket(store, try a.need("pid")), Request(what: .save, tag: tag))
    close(connection)
    print(tag)
    return 0
  case ("snapshot", "run"):
    let a = try Arguments(rest, flags: ["snapshot", "name"])
    let tag = try checked(try a.need("snapshot"), "snapshot")
    return try await Owner.run(
      store, name: try checked(a.values["name"] ?? "\(tag.prefix(50))-\(getpid())", "name"), from: .snapshot(tag), command: a.command, patience: .seconds(60))
  case ("snapshots", "delete"):
    let a = try Arguments(rest, flags: [], plain: 1)
    let tag = try checked(a.plain[0], "snapshot")
    guard let lock = try store.lock(tag: tag) else { throw Failure("snapshot \(tag) is in use") }
    defer { lock.release() }
    guard FileManager.default.fileExists(atPath: store.snapshot(tag).path) else { throw Failure("there is no snapshot \(tag)") }
    // Renamed first, so that a remove cut short never leaves half a snapshot under its name.
    let gone = store.snapshots.appending(path: ".rm-\(tag)")
    try? FileManager.default.removeItem(at: gone)
    guard rename(store.snapshot(tag).path, gone.path) == 0 else { throw Failure("removing \(tag): \(errnoText())") }
    try FileManager.default.removeItem(at: gone)
    return 0
  case ("snapshots", "ls"):
    for dir in try FileManager.default.contentsOfDirectory(atPath: store.snapshots.path).sorted() where !dir.hasPrefix(".") { print(dir) }
    return 0
  case ("exec", _):
    let a = try Arguments(Array(words.dropFirst()), flags: ["pid"])
    guard !a.command.isEmpty else { throw Failure("no command\n\(usage)") }
    let (reply, connection) = try Control.ask(try socket(store, try a.need("pid")), Request(what: .address))
    let work = Task {
      try await reply.ssh!.run(a.command) { ssh in
        // The VM's end closes the connection. The address may then belong to another VM, so the command goes with it.
        Thread.detachNewThread {
          _ = Control.readLine(connection)
          ssh.terminate()
        }
      }
    }
    let signals = onSignals { _ in work.cancel() }
    defer { signals.forEach { $0.cancel() } }
    return try await work.value
  case ("ls", _):
    let encoder = JSONEncoder()
    encoder.outputFormatting = [.prettyPrinted, .sortedKeys]
    print(String(decoding: try encoder.encode(try store.running()), as: UTF8.self))
    return 0
  default:
    FileHandle.standardError.write(Data((usage + "\n").utf8))
    return 64
  }
}
