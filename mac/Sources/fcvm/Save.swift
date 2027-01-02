// Making a snapshot of a VM, which ends the VM.
import Foundation

@MainActor protocol Saveable {
  var isRunning: Bool { get }
  /// Pauses the VM and writes its memory. After a failure the VM runs on if it can.
  func save(_ memory: URL) async throws
  /// Ends the VM and waits until nothing has its disk open.
  func end() async throws
}

extension Machine: Saveable {
  func end() async throws { try await end(patience: .seconds(30)) }
}

@MainActor struct Save {
  let store: Store
  /// The VM's directory, and the snapshot to make.
  let dir, final: URL

  enum Outcome {
    case made
    /// The VM runs as before.
    case runsOn(String)
    /// The VM has ended and there is no snapshot. What is left of it is kept.
    case ended(String)

    var event: Event {
      switch self {
      case .made: .made
      case .runsOn: .runsOn
      case .ended: .lost
      }
    }
  }

  /// The caller holds the snapshot's lock.
  func run(_ vm: some Saveable, _ spec: Spec, sync: () async throws -> Void) async -> Outcome {
    let staging = store.staging(dir)
    do {
      try await sync()
      try FileManager.default.createDirectory(at: staging, withIntermediateDirectories: false, attributes: [.posixPermissions: 0o700])
      try writeJSON(spec, staging.appending(path: "config.json"))
      // From here these files may be all there is of the VM. Written first, because a full disk may take no more later.
      try store.keep(dir)
      try await vm.save(staging.appending(path: "memory"))
    } catch {
      // The memory is incomplete, and room for it may be what was missing.
      try? FileManager.default.removeItem(at: staging)
      guard vm.isRunning else { return .ended("saving failed and the VM did not run on: \(error)\(left())") }
      store.release(dir)
      return .runsOn("saving: \(error)")
    }
    do {
      try await vm.end()
      for file in ["disk.img", "nvram.bin", "known_hosts"] {
        try FileManager.default.moveItem(at: dir.appending(path: file), to: staging.appending(path: file))
      }
      guard rename(staging.path, final.path) == 0 else { throw Failure("publishing \(final.lastPathComponent): \(errnoText())") }
    } catch {
      return .ended("the VM ended and its snapshot was not made: \(error)\(left())")
    }
    store.release(dir)
    return .made
  }

  private func left() -> String {
    let there = [dir, store.staging(dir)].filter { FileManager.default.fileExists(atPath: $0.path) }.map(\.path)
    return (try? store.isKept(dir)) == false ? "" : ". Its files are in \(there.joined(separator: " and "))"
  }
}
