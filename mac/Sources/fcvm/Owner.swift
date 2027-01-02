// The process that owns one VM, from its first file to its last.
import Foundation

@MainActor final class Owner {
  private let store: Store
  private var spec: Spec
  private var state: State
  private let dir: URL
  private var machine: Machine?
  /// Held until the VM's helper is gone: see `finish`. A save lets go of the slots when its snapshot is out.
  private let locks: [Lock], slots: [Lock]
  private let finished: AsyncStream<Ending>
  private let end: AsyncStream<Ending>.Continuation

  enum Ending { case shutDown, signalled(Int32), command(Int32), failed(String), saved, notSaved }

  /// What a VM starts from.
  enum Origin {
    case bundle(URL, Spec)
    case snapshot(String)
  }

  private init(_ store: Store, _ spec: Spec, _ state: State, _ dir: URL, _ locks: [Lock], _ slots: [Lock]) {
    (self.store, self.spec, self.state, self.dir, self.locks, self.slots) = (store, spec, state, dir, locks, slots)
    (finished, end) = AsyncStream.makeStream()
  }

  /// Runs a VM to its end and returns the process's exit status.
  static func run(_ store: Store, name: String, from origin: Origin, command: [String], patience: Duration) async throws -> Int32 {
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
    var slot: Int?, slots: [Lock] = []
    for n in 1...2 {
      guard let lock = try await store.slot(n) else { continue }
      slots.append(lock)
      if tag != nil { slot = n; break }
    }
    guard slots.count == (tag == nil ? 2 : 1) else {
      throw Failure(tag == nil ? "a VM to be saved needs both slots, and another VM is running" : "two VMs are running, and macOS allows no more")
    }
    try store.reclaim()

    let id = UUID().uuidString.prefix(8).lowercased()
    let dir = store.vms.appending(path: id), state = State(id: id, name: name, pid: getpid(), snapshot: tag, slot: slot)
    let adding = try store.directory()
    guard try !store.running().contains(where: { $0.name == name }) else { throw Failure("a VM named \(name) is running") }
    try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: false, attributes: [.posixPermissions: 0o700])
    guard let mine = try Lock(dir.appending(path: "lock")) else { throw Failure("another fcvm took this VM's new directory: run it again") }
    for n in slot.map({ [$0] }) ?? [1, 2] { try store.use(n, for: dir.appending(path: "disk.img")) }
    try writeJSON(state, dir.appending(path: "state.json"))
    adding.release()
    let owner = Owner(store, spec, state, dir, [mine], slots)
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
    machine.ended = { [end] why in end.yield(why.map { .failed("the VM failed: \($0)") } ?? .shutDown) }
    if state.snapshot != nil { try await machine.restore(source.appending(path: "memory")) } else { try await machine.start() }
    reading?.release()

    try Control.serve(Control.path(state.id)) { [weak self] request in
      await self?.answer(request) ?? Reply(error: "the VM has ended")
    } sent: { [end] request, reply in
      // The process goes only after the client has its answer.
      if request.what == .save, reply.error == nil { end.yield(.saved) }
    }
    let work = Task { await self.work(command, patience) }
    defer { work.cancel() }
    var held: Ending?
    for await ending in finished {
      // A save has the VM to itself. What ends the VM meanwhile waits for it.
      switch ending {
      case .saved: return 0
      case .notSaved where held == nil: continue
      case .notSaved: break
      default:
        if state.status == .saving {
          held = held ?? ending
          continue
        }
        held = ending
      }
      switch held! {
      case .shutDown:
        guard command.isEmpty, state.status == .ready else { throw Failure("the guest shut down") }
        return 0
      case .signalled(let number): return 128 + number
      case .command(let status): return status
      case .failed(let why): throw Failure(why)
      case .saved, .notSaved: return 0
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
        if let candidate = find(), try await candidate.run(["true"], quiet: true, limit: 10) == 0 { ssh = candidate } else { try await Task.sleep(for: .milliseconds(20)) }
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
    let staging = store.snapshots.appending(path: Store.saving + state.id)
    do {
      guard let ssh = find(), try await ssh.run(["sync"], quiet: true, limit: 60) == 0 else { throw Failure("the guest does not answer ssh") }
      try FileManager.default.createDirectory(at: staging, withIntermediateDirectories: false, attributes: [.posixPermissions: 0o700])
      try writeJSON(spec, staging.appending(path: "config.json"))
      try await machine!.save(staging.appending(path: "memory"))
    } catch {
      try? FileManager.default.removeItem(at: staging)
      state.status = .ready
      end.yield(machine!.isRunning ? .notSaved : .failed("the VM did not run on after a save that failed: \(error)"))
      throw Failure("saving: \(error)")
    }
    do {
      try await machine!.end()
      for file in ["disk.img", "nvram.bin", "known_hosts"] {
        try FileManager.default.moveItem(at: dir.appending(path: file), to: staging.appending(path: file))
      }
      guard rename(staging.path, final.path) == 0 else { throw Failure("publishing \(tag): \(errnoText())") }
    } catch {
      // The VM has ended and these files are all there is of it, so they stay, out of `reclaim`'s reach.
      let kept = store.root.appending(path: "failed-\(state.id)")
      try? FileManager.default.createDirectory(at: kept, withIntermediateDirectories: true)
      try? FileManager.default.moveItem(at: staging, to: kept.appending(path: "snapshot"))
      try? FileManager.default.moveItem(at: dir, to: kept.appending(path: "vm"))
      let why = "the VM ended and its snapshot was not made: \(error). Its files are in \(kept.path)"
      state.status = .ready
      end.yield(.failed(why))
      throw Failure(why)
    }
    slots.forEach { $0.release() }
  }

  /// Ends the VM and removes its files. A helper that will not end keeps them, for the next VM's `reclaim` to wait on.
  private func finish() async throws {
    if let path = try? Control.path(state.id) { unlink(path) }
    try await machine?.end()
    machine = nil
    try? FileManager.default.removeItem(at: dir)
  }
}
