// A program run with this process's terminal. Foundation's Process starts its program in a process group of its own, and
// the terminal stops a program in another group when it reads.
import Foundation

final class Child: @unchecked Sendable {
  let pid: pid_t
  private let lock = NSLock()
  private var ended = false

  /// Starts `words[0]`. It has this process's stdin, stdout and stderr and its process group, so Ctrl-C reaches both. A
  /// `quiet` one has neither. No other open file is passed on, and it does not ignore what this process ignores.
  init(_ words: [String], quiet: Bool) throws {
    var files: posix_spawn_file_actions_t?, settings: posix_spawnattr_t?, reset = sigset_t(), none = sigset_t()
    posix_spawn_file_actions_init(&files)
    posix_spawnattr_init(&settings)
    sigemptyset(&reset)
    sigemptyset(&none)
    defer {
      posix_spawn_file_actions_destroy(&files)
      posix_spawnattr_destroy(&settings)
    }
    for fd: Int32 in 0...2 {
      if quiet { posix_spawn_file_actions_addopen(&files, fd, "/dev/null", O_RDWR, 0) } else { posix_spawn_file_actions_addinherit_np(&files, fd) }
    }
    for number in [SIGHUP, SIGINT, SIGTERM, SIGPIPE] { sigaddset(&reset, number) }
    posix_spawnattr_setsigdefault(&settings, &reset)
    // The threads Swift runs tasks on block signals, and a program starts with what its starter blocks.
    posix_spawnattr_setsigmask(&settings, &none)
    posix_spawnattr_setpgroup(&settings, 0)
    posix_spawnattr_setflags(&settings, Int16(POSIX_SPAWN_CLOEXEC_DEFAULT | POSIX_SPAWN_SETSIGDEF | POSIX_SPAWN_SETSIGMASK | (quiet ? POSIX_SPAWN_SETPGROUP : 0)))
    var arguments = words.map { strdup($0) } + [nil], made: pid_t = 0
    defer { arguments.forEach { free($0) } }
    let failed = posix_spawn(&made, words[0], &files, &settings, &arguments, environ)
    guard failed == 0 else { throw Failure("starting \(words[0]): \(String(cString: strerror(failed)))") }
    pid = made
  }

  func terminate() {
    lock.withLock { if !ended { kill(pid, SIGTERM) } }
  }

  /// The exit status, or 128 and the number of the signal that killed it. Called once.
  func wait() async -> Int32 {
    await withCheckedContinuation { done in
      Thread.detachNewThread { [self] in
        // Left for `waitpid` to collect, so that `terminate` cannot reach a later process with this number.
        var info = siginfo_t(), status: Int32 = 0
        while waitid(P_PID, id_t(pid), &info, WEXITED | WNOWAIT) != 0, errno == EINTR {}
        lock.withLock {
          while waitpid(pid, &status, 0) < 0, errno == EINTR {}
          ended = true
        }
        done.resume(returning: status & 0x7f == 0 ? (status >> 8) & 0xff : 128 + (status & 0x7f))
      }
    }
  }
}

/// Calls `body` for SIGTERM, SIGINT and SIGHUP in place of ending the process, until the result is cancelled.
func onSignals(_ body: @escaping @Sendable (Int32) -> Void) -> [DispatchSourceSignal] {
  [SIGTERM, SIGINT, SIGHUP].map { number in
    signal(number, SIG_IGN)
    let source = DispatchSource.makeSignalSource(signal: number, queue: .main)
    source.setEventHandler { body(number) }
    source.resume()
    return source
  }
}

/// Something that can be asked to stop before it is known how.
final class Stop: @unchecked Sendable {
  private let lock = NSLock()
  private var asked = false
  private var how: (@Sendable () -> Void)?

  func now() {
    lock.withLock { asked = true; return how }?()
  }

  func then(_ body: @escaping @Sendable () -> Void) {
    if lock.withLock({ how = body; return asked }) { body() }
  }
}
