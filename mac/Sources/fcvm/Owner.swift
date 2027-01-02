// The process that owns one VM, from its first file to its last.
import Foundation

@MainActor final class Owner {
  private let store: Store
  private var spec: Spec
  private var state: State
  private let dir: URL
  private var machine: Machine?
  /// Held until this process ends, and by then the VM's helper is gone: see `finish`.
  private let locks: [Lock]
  private let finished: AsyncStream<Ending>
  private let end: AsyncStream<Ending>.Continuation

  enum Ending { case stopped(String), signalled(Int32), saved, command(Int32), failed(String) }

  /// What a VM starts from.
  enum Origin {
    case bundle(URL, Spec)
    case snapshot(String)
  }

  private init(_ store: Store, _ spec: Spec, _ state: State, _ dir: URL, _ locks: [Lock]) {
    (self.store, self.spec, self.state, self.dir, self.locks) = (store, spec, state, dir, locks)
    (finished, end) = AsyncStream.makeStream()
  }

  /// Runs a VM to its end and returns the process's exit status.
  static func run(_ store: Store, name: String, from origin: Origin, command: [String], patience: Duration) async throws -> Int32 {
    var locks: [Lock] = []
    var spec: Spec, source: URL, tag: String?, reading: Lock?
    switch origin {
    case .bundle(let bundle, let made):
      (spec, source) = (made, bundle)
    case .snapshot(let t):
      tag = t
      guard FileManager.default.fileExists(atPath: store.snapshot(t).path) else { throw Failure("there is no snapshot \(t)") }
      guard let shared = try store.lock("tag-\(t)", shared: true) else { throw Failure("snapshot \(t) is being made or removed") }
      (reading, source) = (shared, store.snapshot(t))
      guard FileManager.default.fileExists(atPath: source.path) else { throw Failure("there is no snapshot \(t)") }
      spec = try readJSON(Spec.self, source.appending(path: "config.json"))
      try spec.checkRestorable()
    }

    // A VM that will be saved has both cards plugged in, so it takes both slots.
    var slot: Int?
    for n in 1...2 {
      guard let lock = try store.lock("slot-\(n)") else { continue }
      locks.append(lock)
      if tag != nil { slot = n; break }
    }
    guard locks.count == (tag == nil ? 2 : 1) else {
      throw Failure(tag == nil ? "a VM to be saved needs both slots, and another VM is running" : "two VMs are running, and macOS allows no more")
    }
    try await store.reclaim()

    let id = UUID().uuidString.prefix(8).lowercased()
    let dir = store.vms.appending(path: id), state = State(id: id, name: name, pid: getpid(), snapshot: tag, slot: slot)
    let adding = try store.directory()
    guard try !store.running().contains(where: { $0.name == name }) else { throw Failure("a VM named \(name) is running") }
    try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: false, attributes: [.posixPermissions: 0o700])
    guard let mine = try Lock(dir.appending(path: "lock")) else { throw Failure("another fcvm took this VM's new directory: run it again") }
    locks.append(mine)
    try writeJSON(state, dir.appending(path: "state.json"))
    adding.release()
    let owner = Owner(store, spec, state, dir, locks)
    let status: Int32
    do {
      status = try await owner.live(source, reading, command, patience)
    } catch {
      try await owner.finish()
      throw error
    }
    try await owner.finish()
    return status
  }

  private func live(_ source: URL, _ reading: Lock?, _ command: [String], _ patience: Duration) async throws -> Int32 {
    let signals = [SIGTERM, SIGINT, SIGHUP].map { number in
      signal(number, SIG_IGN)
      let source = DispatchSource.makeSignalSource(signal: number, queue: .main)
      source.setEventHandler { [end] in end.yield(.signalled(number)) }
      source.resume()
      return source
    }
    defer { signals.forEach { $0.cancel() } }

    try clone(source.appending(path: "disk.img"), dir.appending(path: "disk.img"))
    try clone(source.appending(path: "nvram.bin"), dir.appending(path: "nvram.bin"))
    if state.snapshot != nil { try clone(source.appending(path: "known_hosts"), dir.appending(path: "known_hosts")) }
    let machine = try Machine(spec, dir: dir, slot: state.slot)
    self.machine = machine
    machine.ended = { [end] in end.yield(.stopped($0)) }
    if state.snapshot != nil { try await machine.restore(source.appending(path: "memory")) } else { try await machine.start() }
    reading?.release()

    try Control.serve(Control.path(state.id)) { [weak self] request in
      await self?.answer(request) ?? Reply(error: "the VM has ended")
    }
    let work = Task { await self.work(command, patience) }
    defer { work.cancel() }
    for await ending in finished {
      switch ending {
      case .stopped(let why):
        if state.status == .saving { continue }
        if command.isEmpty && state.status == .ready { return 0 }
        throw Failure(why)
      case .signalled(let number): return 128 + number
      case .saved: return 0
      case .command(let status): return status
      case .failed(let why): throw Failure(why)
      }
    }
    return 0
  }

  /// Waits for the guest to take a command, says so, and runs the one given.
  private func work(_ command: [String], _ patience: Duration) async {
    let began = ContinuousClock.now
    do {
      var ssh: SSH?
      while ssh == nil {
        if Task.isCancelled { return }
        guard ContinuousClock.now - began < patience else { throw Failure("the guest did not answer ssh within \(patience)") }
        if let candidate = find(), try await candidate.run(["true"], quiet: true) == 0 { ssh = candidate } else { try await Task.sleep(for: .milliseconds(20)) }
      }
      state.status = .ready
      state.address = ssh!.address
      try writeJSON(state, dir.appending(path: "state.json"))
      FileHandle.standardError.write(Data("fcvm: \(state.name) is ready at \(ssh!.address) (process \(getpid()))\n".utf8))
      guard !command.isEmpty else { return }
      end.yield(.command(try await ssh!.run(command)))
    } catch { end.yield(.failed("\(error)")) }
  }

  /// How to reach the guest, once macOS has given one of its cards an address.
  private func find() -> SSH? {
    guard let leases = try? String(contentsOfFile: "/var/db/dhcpd_leases", encoding: .utf8),
      let address = leasedAddress(Spec.cards[(state.slot ?? 1) - 1], in: leases)
    else { return nil }
    return SSH(
      user: spec.sshUser, key: spec.sshKey, address: address, knownHosts: dir.appending(path: "known_hosts").path,
      trustNewHost: state.snapshot == nil)
  }

  private func answer(_ request: Request) async -> Reply {
    switch request.what {
    case .address:
      guard state.status == .ready, let ssh = find() else { return Reply(error: "\(state.name) is \(state.status.rawValue)") }
      return Reply(ssh: ssh)
    case .save:
      do {
        try await save(checked(request.tag ?? "", "tag"))
        return Reply()
      } catch { return Reply(error: "\(error)") }
    }
  }

  /// Makes snapshot `tag` of this VM and ends the VM. This process does all of it, so a client that goes away changes
  /// nothing. The snapshot appears with one rename. Until the VM is paused and written, a failure leaves it running.
  private func save(_ tag: String) async throws {
    guard state.slot == nil else { throw Failure("a copy of a snapshot has one network card plugged in: save a VM made by `fcvm vm run`") }
    guard state.status == .ready else { throw Failure("\(state.name) is \(state.status.rawValue)") }
    guard let writing = try store.lock("tag-\(tag)") else { throw Failure("snapshot \(tag) is in use") }
    defer { writing.release() }
    let final = store.snapshot(tag)
    guard !FileManager.default.fileExists(atPath: final.path) else { throw Failure("snapshot \(tag) exists: remove it first") }
    let leases = (try? String(contentsOfFile: "/var/db/dhcpd_leases", encoding: .utf8)) ?? ""
    for card in Spec.cards where leasedAddress(card, in: leases) == nil { throw Failure("the guest has no address on card \(card) yet") }
    state.status = .saving
    let staging = store.snapshots.appending(path: ".\(state.id)")
    do {
      guard let ssh = find(), try await ssh.run(["sync"], quiet: true) == 0 else { throw Failure("the guest does not answer ssh") }
      try FileManager.default.createDirectory(at: staging, withIntermediateDirectories: false, attributes: [.posixPermissions: 0o700])
      try await machine!.save(staging.appending(path: "memory"))
    } catch {
      try? FileManager.default.removeItem(at: staging)
      state.status = .ready
      throw Failure("saving: \(error)")
    }
    do {
      try await machine!.end()
      for file in ["disk.img", "nvram.bin", "known_hosts"] {
        try FileManager.default.moveItem(at: dir.appending(path: file), to: staging.appending(path: file))
      }
      try writeJSON(spec, staging.appending(path: "config.json"))
      guard rename(staging.path, final.path) == 0 else { throw Failure("publishing \(tag): \(errnoText())") }
    } catch {
      try? FileManager.default.removeItem(at: staging)
      end.yield(.failed("the VM ended and its snapshot was not made: \(error)"))
      throw error
    }
    // The answer goes out before the process does.
    Task {
      try? await Task.sleep(for: .milliseconds(200))
      end.yield(.saved)
    }
  }

  /// Ends the VM and removes its files. A helper that will not end keeps them, for the next VM's `reclaim` to wait on.
  private func finish() async throws {
    if let path = try? Control.path(state.id) { unlink(path) }
    try await machine?.end()
    machine = nil
    try? FileManager.default.removeItem(at: dir)
  }
}
