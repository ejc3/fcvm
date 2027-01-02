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
  func vm(_ n: Int, name: String, in other: Store? = nil) throws -> (dir: URL, lock: Lock) {
    let dir = (other ?? store).vms.appending(path: name)
    try store.use(n, for: dir)
    try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: false)
    try writeJSON(State(id: name, name: name, pid: getpid(), snapshot: nil, slot: n), dir.appending(path: "state.json"))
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
