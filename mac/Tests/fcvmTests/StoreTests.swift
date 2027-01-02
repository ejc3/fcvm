import Foundation
import Testing

@testable import fcvm

struct StoreTests {
  let store: Store

  init() throws {
    store = try Store(root: FileManager.default.temporaryDirectory.appending(path: "fcvm-test-\(UUID().uuidString)"))
  }

  /// A VM's directory as `Owner` leaves it while it runs.
  func vm(_ id: String, name: String) throws -> Lock {
    let dir = store.vms.appending(path: id)
    try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: false)
    try writeJSON(State(id: id, name: name, pid: getpid(), snapshot: nil, slot: nil), dir.appending(path: "state.json"))
    return try #require(try Lock(dir.appending(path: "lock")))
  }

  func exists(_ url: URL) -> Bool { FileManager.default.fileExists(atPath: url.path) }

  @Test func aLockExcludesUntilItIsReleased() throws {
    let first = try #require(try store.lock("slot-1"))
    #expect(try store.lock("slot-1") == nil)
    #expect(try store.lock("slot-1", shared: true) == nil)
    first.release()
    let reader = try #require(try store.lock("slot-1", shared: true))
    #expect(try store.lock("slot-1", shared: true) != nil)
    #expect(try store.lock("slot-1") == nil)
    reader.release()
  }

  @Test func reclaimRemovesAKilledVMAndItsHalfMadeSnapshotAndKeepsALiveOne() async throws {
    let live = try vm("live", name: "a")
    try vm("dead", name: "b").release()
    for name in [".live", ".dead", "kept"] {
      try FileManager.default.createDirectory(at: store.snapshot(name), withIntermediateDirectories: false)
    }
    #expect(try store.running().map(\.name) == ["a"])
    try await store.reclaim()
    #expect(exists(store.vms.appending(path: "live")) && !exists(store.vms.appending(path: "dead")))
    #expect(exists(store.snapshot(".live")) && !exists(store.snapshot(".dead")) && exists(store.snapshot("kept")))
    live.release()
  }

  @Test func reclaimWaitsForTheProcessThatStillHasTheDiskOpen() async throws {
    try vm("dead", name: "b").release()
    let disk = store.vms.appending(path: "dead/disk.img")
    try Data("disk".utf8).write(to: disk)
    let helper = Process()
    helper.executableURL = URL(filePath: "/bin/cat")
    helper.standardInput = Pipe()
    helper.standardError = try FileHandle(forUpdating: disk)
    try helper.run()
    #expect(users(of: disk) == [helper.processIdentifier])
    await #expect(throws: Failure.self) { try await store.reclaim(patience: .milliseconds(200)) }
    #expect(exists(disk))
    helper.terminate()
    helper.waitUntilExit()
    try await store.reclaim()
    #expect(!exists(disk))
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
    let a = try Arguments(["--name", "n", "--mem=8", "tag", "--stop", "--", "--name", "x"], flags: ["name", "mem"], switches: ["stop"])
    #expect(a.values == ["name": "n", "mem": "8", "stop": ""] && a.plain == ["tag"] && a.command == ["--name", "x"])
    for bad in [["--other", "1"], ["--name"], ["--name", "a", "--name", "b"], ["--stop=1"]] {
      #expect(throws: Failure.self) { try Arguments(bad, flags: ["name"], switches: ["stop"]) }
    }
    #expect(throws: Failure.self) { try a.number("mem", 1, 10...20) }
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
