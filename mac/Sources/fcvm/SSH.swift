// Commands in the guest, by the system's ssh.
import Foundation

struct SSH: Codable, Equatable {
  let user, key, address, knownHosts: String
  /// A VM made from a bundle may have a host key nobody has seen. A copy must show the key its snapshot recorded.
  let trustNewHost: Bool

  var arguments: [String] {
    [
      "-F", "/dev/null", "-i", key, "-o", "IdentitiesOnly=yes", "-o", "BatchMode=yes", "-o", "LogLevel=ERROR",
      "-o", "UserKnownHostsFile=\"\(knownHosts)\"", "-o", "GlobalKnownHostsFile=/dev/null", "-o", "HostKeyAlias=fcvm-guest",
      "-o", "StrictHostKeyChecking=\(trustNewHost ? "accept-new" : "yes")", "-o", "ConnectTimeout=3",
      "-o", "ServerAliveInterval=5", "-o", "ServerAliveCountMax=3", "\(user)@\(address)",
    ]
  }

  /// Runs `words` in the guest with this process's stdin, stdout and stderr, and returns the exit status (255 when ssh
  /// itself failed, 128 and the signal's number when it was killed). The ssh process ends with the task, and after
  /// `limit` when there is one: a guest can take a connection and never run the command.
  func run(_ words: [String], quiet: Bool = false, limit: TimeInterval? = nil, started: (@Sendable (Process) -> Void)? = nil) async throws -> Int32 {
    let ssh = Process()
    ssh.executableURL = URL(filePath: "/usr/bin/ssh")
    ssh.arguments = arguments + ["--"] + [words.map(quoted).joined(separator: " ")]
    if quiet {
      ssh.standardInput = FileHandle.nullDevice
      ssh.standardOutput = FileHandle.nullDevice
      ssh.standardError = FileHandle.nullDevice
    }
    return try await withTaskCancellationHandler {
      try await withCheckedThrowingContinuation { done in
        ssh.terminationHandler = { p in
          done.resume(returning: p.terminationReason == .exit ? p.terminationStatus : 128 + p.terminationStatus)
        }
        do { try ssh.run() } catch {
          ssh.terminationHandler = nil
          done.resume(throwing: error)
          return
        }
        if Task.isCancelled { ssh.terminate() }
        if let limit { DispatchQueue.global().asyncAfter(deadline: .now() + limit) { if ssh.isRunning { ssh.terminate() } } }
        started?(ssh)
      }
    } onCancel: {
      if ssh.isRunning { ssh.terminate() }
    }
  }
}
