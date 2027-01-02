import Foundation
import Testing

@testable import fcvm

struct StoreTests {
  let store: Store

  init() throws {
    let root = FileManager.default.temporaryDirectory.appending(path: "fcvm-test-\(UUID().uuidString)")
    store = try Store(root: root, slots: root.appending(path: "slots"))
  }

  /// A VM in slot `n`, with files as `Owner` leaves them while it runs. Its process ends when the lock is released.
  func vm(_ n: Int, name: String, in other: Store? = nil, with key: String = "k") throws -> (dir: URL, lock: Lock) {
    let dir = (other ?? store).vms.appending(path: name)
    try store.use(n, for: dir)
    try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: false)
    try writeJSON(State(id: name, name: name, pid: getpid(), snapshot: nil, key: key, slot: n), dir.appending(path: "state.json"))
    try Data("disk".utf8).write(to: dir.appending(path: "disk.img"))
    return (dir, try #require(try Lock(dir.appending(path: "lock"))))
  }

  func exists(_ url: URL) -> Bool { FileManager.default.fileExists(atPath: url.path) }

  @Test func aLockExcludesUntilItIsReleased() throws {
    let first = try #require(try store.lock(tag: "t"))
    #expect(try store.lock(tag: "t") == nil)
    #expect(try store.lock(tag: "t", shared: true) == nil)
    first.release()
    let reader = try #require(try store.lock(tag: "t", shared: true))
    #expect(try store.lock(tag: "t", shared: true) != nil)
    #expect(try store.lock(tag: "t") == nil)
    reader.release()
  }

  @Test func aReleasedLockIsFreeWhileAProgramBeingStartedHasACopy() throws {
    let lock = try #require(try store.lock(tag: "copied")), path = store.locks.appending(path: "tag-copied").path
    let held = try #require((0..<getdtablesize()).first { fd in
      var name = [CChar](repeating: 0, count: Int(MAXPATHLEN))
      return fcntl(fd, F_GETPATH, &name) == 0 && String(decoding: name.prefix { $0 != 0 }.map(UInt8.init(bitPattern:)), as: UTF8.self).hasSuffix(path)
    })
    let copy = dup(held)
    defer { close(copy) }
    lock.release()
    #expect(try store.lock(tag: "copied") != nil)
  }

  @Test func onlyVMsWhoseProcessIsThereAreRunning() throws {
    let a = try vm(1, name: "a"), b = try vm(2, name: "b")
    #expect(try store.running().map(\.name) == ["a", "b"])
    b.lock.release()
    #expect(try store.running().map(\.name) == ["a"])
    try FileManager.default.removeItem(at: a.dir)
    #expect(try store.running().isEmpty)
    a.lock.release()
  }

  @Test func aVMThatTakesBothSlotsIsListedOnce() throws {
    let base = try vm(1, name: "base")
    try store.use(2, for: base.dir)
    #expect(try store.running().map(\.name) == ["base"])
    base.lock.release()
  }

  @Test func theNextVMInASlotRemovesWhatAKilledOneLeftInAnyDataDirectory() async throws {
    let other = try Store(root: store.root.appending(path: "other"), slots: store.slots)
    let dead = try vm(1, name: "dead", in: other), live = try vm(2, name: "live")
    dead.lock.release()
    for dir in [store.staging(dead.dir), store.staging(live.dir), other.snapshot("kept")] {
      try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: false)
    }
    let slot = try #require(try await store.slot(1))
    #expect(!exists(dead.dir) && !exists(store.staging(dead.dir)) && exists(other.snapshot("kept")))
    #expect(exists(live.dir) && exists(store.staging(live.dir)))
    #expect(try await other.slot(1) == nil)
    slot.release()
    live.lock.release()
  }

  @Test func theNextVMInASlotRemovesTheSocketOfAKilledOne() async throws {
    let dead = try vm(1, name: "dead-\(UUID().uuidString.prefix(8))"), path = try Control.path(dead.dir.lastPathComponent)
    try Data().write(to: URL(filePath: path))
    defer { unlink(path) }
    dead.lock.release()
    #expect(try await store.slot(1) != nil)
    #expect(!FileManager.default.fileExists(atPath: path))
  }

  @Test func removingASnapshotAgainFinishesARemoveThatWasCutShort() throws {
    let half = store.snapshots.appending(path: ".rm-t")
    try FileManager.default.createDirectory(at: half, withIntermediateDirectories: false)
    try store.remove(tag: "t")
    #expect(!exists(half))
    #expect(throws: Failure.self) { try store.remove(tag: "t") }
    for dir in [half, store.snapshot("t")] { try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: false) }
    try store.remove(tag: "t")
    #expect(!exists(half) && !exists(store.snapshot("t")))
  }

  @Test(arguments: [["ls", "extra"], ["snapshots", "ls", "extra"]])
  func aListTakesNoWords(_ words: [String]) async { await #expect(throws: Failure.self) { try await run(words) } }

  @Test func aStopBeforeThereIsSomethingToStopIsNotLost() async throws {
    let stop = Stop()
    stop.now()
    let sleeping = try Child(["/bin/sleep", "100"], quiet: true)
    stop.then { sleeping.terminate() }
    #expect(await sleeping.wait() == 128 + SIGTERM)
  }

  @Test func aSlotWaitsForTheProcessThatStillHasTheDiskOpen() async throws {
    let dead = try vm(1, name: "dead")
    dead.lock.release()
    let disk = dead.dir.appending(path: "disk.img"), helper = Process()
    helper.executableURL = URL(filePath: "/bin/cat")
    helper.standardInput = Pipe()
    helper.standardError = try FileHandle(forUpdating: disk)
    try helper.run()
    #expect(try users(of: disk) == [helper.processIdentifier])
    await #expect(throws: Failure.self) { try await store.slot(1, patience: .milliseconds(200)) }
    #expect(exists(disk))
    helper.terminate()
    helper.waitUntilExit()
    #expect(try await store.slot(1) != nil)
    #expect(!exists(disk))
  }

  @Test func aVMWhoseSaveDidNotFinishKeepsItsFiles() async throws {
    let dead = try vm(1, name: "dead")
    try store.keep(dead.dir)
    try FileManager.default.createDirectory(at: store.staging(dead.dir), withIntermediateDirectories: false)
    dead.lock.release()
    #expect(try await store.slot(1) != nil)
    #expect(exists(dead.dir.appending(path: "disk.img")) && exists(store.staging(dead.dir)))
  }

  @Test(arguments: ["", "not a path", "/somewhere/else"])
  func aSlotWhoseRecordNamesNoVMIsNotGivenOut(_ record: String) async throws {
    try Data(record.utf8).write(to: store.slots.appending(path: "1.vm"))
    await #expect(throws: Failure.self) { try await store.slot(1) }
  }

  @Test func aSlotIsNotGivenOutWhileWhatWasLeftCannotBeRemoved() async throws {
    let dead = try vm(1, name: "dead")
    dead.lock.release()
    chmod(store.vms.path, 0o500)
    await #expect(throws: (any Error).self) { try await store.slot(1) }
    chmod(store.vms.path, 0o700)
    #expect(try await store.slot(1) != nil)
    #expect(!exists(dead.dir))
  }

  /// A VM that ends or runs on as the test says, and looks at its files when it is ended.
  @MainActor final class Fake: Saveable {
    var isRunning = true
    var saves = true, resumes = true, ends = true
    var atEnd: () -> Void = {}
    func save(_ memory: URL) async throws {
      try Data("memory".utf8).write(to: memory)
      isRunning = false
      guard saves else {
        isRunning = resumes
        throw Failure("no room")
      }
    }
    func end() async throws {
      atEnd()
      guard ends else { throw Failure("the helper stays") }
    }
  }

  @MainActor func save(_ fake: Fake, _ name: String = "base") async throws -> (outcome: Save.Outcome, dir: URL) {
    let made = try vm(1, name: name)
    for file in ["nvram.bin", "known_hosts"] { try Data(file.utf8).write(to: made.dir.appending(path: file)) }
    // A kill or a failure from here on must find the mark, and the helper still writes to the disk.
    fake.atEnd = { [store] in #expect((try? store.isKept(made.dir)) == true && FileManager.default.fileExists(atPath: made.dir.appending(path: "disk.img").path)) }
    let spec = Spec(ecid: "e", hardwareModel: "h", cpus: 2, memoryMiB: 4096, sshUser: "u", sshKey: "k")
    let outcome = await Save(store: store, dir: made.dir, final: store.snapshot("t")).run(fake, spec) {}
    made.lock.release()
    return (outcome, made.dir)
  }

  @Test @MainActor func aSaveMakesAWholeSnapshot() async throws {
    let (outcome, dir) = try await save(Fake())
    guard case .made = outcome else { Issue.record("\(outcome)"); return }
    #expect(try FileManager.default.contentsOfDirectory(atPath: store.snapshot("t").path).sorted() == ["config.json", "disk.img", "known_hosts", "memory", "nvram.bin"])
    #expect(try !store.isKept(dir))
  }

  @Test @MainActor func aVMThatRunsOnAfterAFailedSaveIsAsBefore() async throws {
    let fake = Fake()
    fake.saves = false
    let (outcome, dir) = try await save(fake)
    guard case .runsOn = outcome else { Issue.record("\(outcome)"); return }
    #expect(try !store.isKept(dir) && !exists(store.staging(dir)) && exists(dir.appending(path: "disk.img")))
  }

  @Test(arguments: [true, false]) @MainActor func whatIsLeftOfAVMThatEndedWithoutASnapshotIsKept(_ saves: Bool) async throws {
    let fake = Fake()
    (fake.saves, fake.resumes, fake.ends) = (saves, false, false)
    let (outcome, dir) = try await save(fake)
    guard case .ended(let why) = outcome else { Issue.record("\(outcome)"); return }
    #expect(why.contains(dir.path))
    #expect(try await store.slot(1) != nil)
    #expect(exists(dir.appending(path: "disk.img")))
    #expect(exists(store.staging(dir).appending(path: "memory")) == saves)
  }

  @Test func aCopyTakesTheOtherSlotWhenOneCannotBeGivenOut() async throws {
    try Data("unreadable".utf8).write(to: store.slots.appending(path: "1.vm"))
    let taken = try await store.slots(both: false)
    #expect(taken?.1 == 2)
    await #expect(throws: Failure.self) { try await store.slots(both: false) }
    _ = taken
  }

  /// `verify/SlotVerify/Table.lean` writes the same lines from the model that is proved.
  @Test func theOwnerDecidesAsTheModelDoes() throws {
    let all = [false, true]
    func yes(_ what: String, _ b: Bool) -> String { b ? what : "no \(what)" }
    var lines: [String] = []
    for s in State.Status.allCases { for e in Event.allCases { lines.append("\(s), \(e): \(s.after(e).map { "\($0)" } ?? "refused")") } }
    for h in all { for m in all { for f in all { lines.append("left: \(yes("helper", h)), \(yes("mark", m)), \(yes("files", f)): \(Left(helper: h, mark: m, files: f))") } } }
    for s in all { for a in all { for h in all { lines.append("other: \(yes("same key", s)), \(yes("alive", a)), \(yes("helper", h)): \(Turn(sameKey: s, alive: a, helper: h))") } } }
    let table = URL(filePath: #filePath).appending(path: "../../../../verify/SlotVerify/table.txt").standardizedFileURL
    #expect(try String(contentsOf: table, encoding: .utf8) == lines.map { $0 + "\n" }.joined())
  }

  @Test func oneVMWithAKeyRunsAtATime() async throws {
    let copy = try vm(1, name: "copy", with: "t")
    await #expect(throws: Failure.self) { try await store.alone("t") }
    try await store.alone("other")
    copy.lock.release()
    // Killed, and its helper has the disk open.
    let helper = Process()
    helper.executableURL = URL(filePath: "/usr/bin/tail")
    helper.arguments = ["-f", copy.dir.appending(path: "disk.img").path]
    helper.standardOutput = FileHandle.nullDevice
    try helper.run()
    while try users(of: copy.dir.appending(path: "disk.img")).isEmpty { try await Task.sleep(for: .milliseconds(5)) }
    await #expect(throws: Failure.self) { try await store.alone("t", patience: .milliseconds(50)) }
    helper.terminate()
    try await store.alone("t")
  }

  @Test func aCopyWaitsForOneThatIsEnding() async throws {
    let copy = try vm(1, name: "copy", with: "t")
    var state = try readJSON(State.self, copy.dir.appending(path: "state.json"))
    state.status = .ended
    try writeJSON(state, copy.dir.appending(path: "state.json"))
    try await store.alone("t")
  }

  @Test func lookingForRunningVMsPutsNothingInADirectoryThatIsBeingRemoved() throws {
    let leaving = try vm(1, name: "leaving")
    leaving.lock.release()
    try FileManager.default.removeItem(at: leaving.dir.appending(path: "lock"))
    #expect(try store.running().isEmpty)
    #expect(!exists(leaving.dir.appending(path: "lock")))
  }

  /// As when a VM's process is killed while its ssh runs: nothing unlocks, and the file is closed.
  @Test func aProgramThatIsRunningDoesNotHaveItsParentsLocks() throws {
    let path = store.root.appending(path: "held"), fd = open(path.path, O_RDWR | O_CREAT | O_CLOEXEC, 0o600)
    #expect(flock(fd, LOCK_EX | LOCK_NB) == 0)
    let child = try Child(["/bin/sleep", "60"], quiet: true)
    defer { child.terminate() }
    close(fd)
    #expect(try Lock(path) != nil)
  }

  @Test func aMarkLeftAfterASnapshotWasPublishedKeepsNothing() async throws {
    let dead = try vm(1, name: "dead")
    try store.keep(dead.dir)
    try FileManager.default.removeItem(at: dead.dir.appending(path: "disk.img"))
    dead.lock.release()
    #expect(try await store.slot(1) != nil)
    #expect(!exists(dead.dir))
  }

  @Test func ofTwoVMsThatNeedBothSlotsOneStarts() async throws {
    let store = store
    for _ in 1...300 {
      async let a = store.slots(both: true) != nil
      async let b = store.slots(both: true) != nil
      let won = try await [a, b]
      #expect(won.contains(true))
    }
  }

  @Test func aLinkedDiskIsRefused() throws {
    let disk = store.root.appending(path: "disk"), link = store.root.appending(path: "link"), copy = store.root.appending(path: "copy")
    try Data("disk".utf8).write(to: disk)
    try FileManager.default.createSymbolicLink(at: link, withDestinationURL: disk)
    #expect(throws: Failure.self) { try clone(link, copy) }
    #expect(!exists(copy))
    try clone(disk, copy)
    #expect(exists(copy))
  }
}

struct SpecTests {
  let spec = Spec(ecid: "", hardwareModel: "", cpus: 6, memoryMiB: 10240, sshUser: "u", sshKey: "k", hostBuild: "27A1", hostModel: "Mac1,1")

  @Test func aSaveIsRefusedOnAnotherBuildModelOrFormat() throws {
    try spec.checkRestorable(build: "27A1", model: "Mac1,1")
    #expect(throws: Failure.self) { try spec.checkRestorable(build: "27B2", model: "Mac1,1") }
    #expect(throws: Failure.self) { try spec.checkRestorable(build: "27A1", model: "Mac2,1") }
    var old = spec
    old.format = 0
    #expect(throws: Failure.self) { try old.checkRestorable(build: "27A1", model: "Mac1,1") }
  }

  @Test func aCardsAddressComesFromItsOwnLease() {
    let leases = """
      {
      \tname=vm
      \tip_address=192.168.64.7
      \thw_address=1,1e:9a:5:bc:7d:52
      \tlease=0x6b390217
      }
      {
      \tname=vm
      \tip_address=192.168.64.6
      \thw_address=1,1e:9a:5:bc:7d:5
      \tlease=0x6b39020e
      }
      """
    #expect(leasedAddress(Spec.cards[1], in: leases) == "192.168.64.7")
    #expect(leasedAddress(Spec.cards[0], in: leases) == nil)  // ...:5 is not ...:51
  }

  @Test(arguments: ["", ".hidden", "-x", "a/b", "../up", "a b", "é", String(repeating: "a", count: 64)])
  func aNameThatIsNotOneWordIsRefused(_ name: String) { #expect(throws: Failure.self) { try checked(name, "name") } }

  @Test(arguments: ["a", "Base_1.2-x", String(repeating: "a", count: 63)])
  func anOrdinaryNameIsTaken(_ name: String) throws { #expect(try checked(name, "name") == name) }

  @Test func flagsValuesAndTheCommandAreSplit() throws {
    let a = try Arguments(["--name", "n", "--mem=8", "tag", "--stop", "--", "--name", "x"], flags: ["name", "mem"], switches: ["stop"], plain: 1)
    #expect(a.values == ["name": "n", "mem": "8", "stop": ""] && a.plain == ["tag"] && a.command == ["--name", "x"])
    for bad in [["--other", "1"], ["--name"], ["--name", "a", "--name", "b"], ["--stop=1"], ["echo", "hello"]] {
      #expect(throws: Failure.self) { try Arguments(bad, flags: ["name"], switches: ["stop"]) }
    }
    #expect(throws: Failure.self) { try a.number("mem", 1, 10...20) }
  }

  @Test func aCommandSharesTheTerminalsGroupAndAQuietOneDoesNot() async throws {
    let before = signal(SIGTERM, SIG_IGN)
    defer { signal(SIGTERM, before) }
    for quiet in [false, true] {
      let child = try Child(["/bin/sleep", "60"], quiet: quiet)
      #expect(getpgid(child.pid) == (quiet ? child.pid : getpgrp()))
      child.terminate()
      #expect(await child.wait() == 128 + SIGTERM)
      child.terminate()
    }
    #expect(await (try Child(["/bin/sh", "-c", "exit 7"], quiet: true)).wait() == 7)
  }

  @Test func aWordReachesTheGuestsShellWhole() throws {
    let shell = Process(), out = Pipe()
    shell.executableURL = URL(filePath: "/bin/sh")
    shell.arguments = ["-c", "printf %s " + quoted("it's $HOME \"`x`\" \\ \n*")]
    shell.standardOutput = out
    try shell.run()
    #expect(String(decoding: try #require(try out.fileHandleForReading.readToEnd()), as: UTF8.self) == "it's $HOME \"`x`\" \\ \n*")
  }
}
