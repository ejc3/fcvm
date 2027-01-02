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
  static func run(_ store: Store, name: String, from origin: Origin, attach: URL? = nil, command: [String], patience: Duration) async throws -> Int32 {
    var spec: Spec, source: URL, tag: String?, reading: Lock?
    switch origin {
    case .bundle(let bundle, let made):
      (spec, source) = (made, bundle)
    case .snapshot(let t):
      tag = t
      guard FileManager.default.fileExists(atPath: store.snapshot(t).path) else { throw Failure("there is no snapshot \(t)") }
      guard let shared = try store.lock(tag: t, shared: true) else { throw Failure("snapshot \(t) is being made or removed") }
      (reading, source) = (shared, store.snapshot(t))
      guard FileManager.default.fileExists(atPath: source.path) else { throw Failure("there is no snapshot \(t)") }
      spec = try readJSON(Spec.self, source.appending(path: "config.json"))
      try spec.checkRestorable()
    }

    // A VM that will be saved has both cards plugged in, so it takes both slots.
    guard let (slots, slot) = try await store.slots(both: tag == nil) else {
      throw Failure(tag == nil ? "a VM to be saved needs both slots, and another VM is running" : "two VMs are running, and macOS allows no more")
    }

    let id = UUID().uuidString.replacing("-", with: "").prefix(16).lowercased()
    let dir = store.vms.appending(path: id), state = State(id: id, name: name, pid: getpid(), snapshot: tag, key: spec.key, slot: slot)
    let naming = try store.names()
    guard try !store.running().contains(where: { $0.name == name }) else { throw Failure("a VM named \(name) is running") }
    if tag != nil { try await store.alone(spec.key) }
    for n in slot.map({ [$0] }) ?? [1, 2] { try store.use(n, for: dir) }
    try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: false, attributes: [.posixPermissions: 0o700])
    let mine = try Lock(dir.appending(path: "lock"), wait: true)!
    try writeJSON(state, dir.appending(path: "state.json"))
    naming.release()
    let owner = Owner(store, spec, state, dir, [mine], slots)
    let status: Int32
    do {
      status = try await owner.live(source, reading, attach, command, patience)
    } catch {
      try await owner.finish()
      throw error
    }
    try await owner.finish()
    return status
  }

  private func live(_ source: URL, _ reading: Lock?, _ attach: URL?, _ command: [String], _ patience: Duration) async throws -> Int32 {
    let signals = onSignals { [end] in end.yield(.signalled($0)) }
    defer { signals.forEach { $0.cancel() } }

    try clone(source.appending(path: "disk.img"), dir.appending(path: "disk.img"))
    try clone(source.appending(path: "nvram.bin"), dir.appending(path: "nvram.bin"))
    if state.snapshot != nil { try clone(source.appending(path: "known_hosts"), dir.appending(path: "known_hosts")) }
    if let attach { try clone(attach, attached) }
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
    let work = Task { await self.work(command, attach != nil, patience) }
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
  private func work(_ command: [String], _ attaches: Bool, _ patience: Duration) async {
    let began = ContinuousClock.now
    do {
      var ssh: SSH?
      while ssh == nil {
        if Task.isCancelled { return }
        guard ContinuousClock.now - began < patience else { throw Failure("the guest did not answer ssh within \(patience)") }
        if let candidate = find(), try await candidate.run(["true"], quiet: true, limit: 10) == 0 { ssh = candidate } else { try await Task.sleep(for: .milliseconds(20)) }
      }
      if attaches { try await attach(ssh!) }
      guard let ready = state.status.after(.answers) else { return }
      state.status = ready
      state.address = ssh!.address
      try writeJSON(state, dir.appending(path: "state.json"))
      FileHandle.standardError.write(Data("fcvm: \(state.name) is ready at \(ssh!.address) (process \(getpid()))\n".utf8))
      guard !command.isEmpty else { return }
      end.yield(.command(try await ssh!.run(command)))
    } catch { end.yield(.failed("\(error)")) }
  }

  /// The VM's own copy of the image of --attach.
  private var attached: URL { dir.appending(path: "attached.img") }

  /// Plugs the disk in, and waits until the guest has a new volume: it mounts one by itself, a moment later.
  private func attach(_ ssh: SSH) async throws {
    let volumes = "mount | grep ' on /Volumes/'", before = "/tmp/fcvm-volumes"
    _ = try await ssh.run(["sh", "-c", "\(volumes) > \(before)"], quiet: true, limit: 10)
    try await machine!.attach(attached)
    let wait = "for i in $(seq 600); do \(volumes) | cmp -s - \(before) || exit 0; sleep 0.05; done; exit 1"
    guard try await ssh.run(["sh", "-c", wait], quiet: true, limit: 60) == 0 else { throw Failure("the guest mounted no volume of the image of --attach") }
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
    guard !FileManager.default.fileExists(atPath: attached.path) else {
      throw Failure("a VM with a disk from --attach cannot be saved: copy what it needs from there to its own disk in a VM without one")
    }
    guard let saving = state.status.after(.save) else { throw Failure("\(state.name) is \(state.status.rawValue)") }
    guard let writing = try store.lock(tag: tag) else { throw Failure("snapshot \(tag) is in use") }
    defer { writing.release() }
    let final = store.snapshot(tag)
    guard !FileManager.default.fileExists(atPath: final.path) else { throw Failure("snapshot \(tag) exists: remove it first") }
    let leases = (try? String(contentsOfFile: "/var/db/dhcpd_leases", encoding: .utf8)) ?? ""
    // A copy has one card plugged in. Its snapshot's VM had both, and the guest asks again for each that is plugged in.
    for card in Spec.cards where state.slot == nil && leasedAddress(card, in: leases) == nil { throw Failure("the guest has no address on card \(card) yet") }
    state.status = saving
    let why: String
    let outcome = await Save(store: store, dir: dir, final: final).run(machine!, spec, sync: { [self] in
      guard let ssh = find(), try await ssh.run(["sync"], quiet: true, limit: 60) == 0 else { throw Failure("the guest does not answer ssh") }
    })
    state.status = state.status.after(outcome.event)!
    switch outcome {
    case .made:
      slots.forEach { $0.release() }
      return
    case .runsOn(let error):
      end.yield(.notSaved)
      why = error
    case .ended(let error):
      end.yield(.failed(error))
      why = error
    }
    throw Failure(why)
  }

  /// Ends the VM and removes its files, unless a save failed that needs them. A helper that will not end keeps them, for the slot's next VM to wait on.
  private func finish() async throws {
    if let path = try? Control.path(state.id) { unlink(path) }
    // A copy that wants to start waits for this one from here on, and is not refused.
    state.status = .ended
    try? writeJSON(state, dir.appending(path: "state.json"))
    try await machine?.end()
    machine = nil
    if try !store.isKept(dir) { try? FileManager.default.removeItem(at: dir) }
  }
}
