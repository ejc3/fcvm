// The socket a VM's owner answers on. One JSON line in, one out. A connection left open is told of the VM's end by its
// close, so a command in flight never goes on to another VM that took the same address.
import Foundation

struct Request: Codable {
  enum What: String, Codable { case address, save }
  let what: What
  var tag: String?
}

struct Reply: Codable {
  var error: String?
  var ssh: SSH?
}

enum Control {
  /// `sockaddr_un` holds 103 bytes, and a data directory can be longer, so sockets live in the user's private temporary
  /// directory.
  static func path(_ id: String) throws -> String {
    var text = [CChar](repeating: 0, count: 1024)
    let size = confstr(_CS_DARWIN_USER_TEMP_DIR, &text, text.count)
    guard size > 1, size <= text.count else { throw Failure("no private temporary directory: \(errnoText())") }
    return String(decoding: text.prefix(size - 1).map(UInt8.init(bitPattern:)), as: UTF8.self) + "fcvm-\(id).sock"
  }

  private static func withAddress<T>(_ path: String, _ body: (UnsafePointer<sockaddr>, socklen_t) -> T) throws -> T {
    var address = sockaddr_un()
    address.sun_family = sa_family_t(AF_UNIX)
    let bytes = Array(path.utf8)
    guard bytes.count < MemoryLayout.size(ofValue: address.sun_path) else { throw Failure("the socket path is too long: \(path)") }
    withUnsafeMutableBytes(of: &address.sun_path) { $0.copyBytes(from: bytes) }
    return withUnsafePointer(to: &address) {
      $0.withMemoryRebound(to: sockaddr.self, capacity: 1) { body($0, socklen_t(MemoryLayout<sockaddr_un>.size)) }
    }
  }

  private static func newSocket() throws -> Int32 {
    let fd = socket(AF_UNIX, SOCK_STREAM, 0)
    guard fd >= 0 else { throw Failure("socket: \(errnoText())") }
    _ = fcntl(fd, F_SETFD, FD_CLOEXEC)
    var on: Int32 = 1
    setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &on, socklen_t(MemoryLayout<Int32>.size))
    return fd
  }

  static func readLine(_ fd: Int32, limit: Int = 65536) -> Data? {
    var line = Data(), byte: UInt8 = 0
    while line.count < limit {
      let n = read(fd, &byte, 1)
      if n < 0 && errno == EINTR { continue }
      guard n == 1 else { return nil }
      if byte == 10 { return line }
      line.append(byte)
    }
    return nil
  }

  static func writeLine(_ fd: Int32, _ value: some Encodable) {
    guard var data = try? JSONEncoder().encode(value) else { return }
    data.append(10)
    data.withUnsafeBytes { bytes in
      var sent = 0
      while sent < bytes.count {
        let n = write(fd, bytes.baseAddress! + sent, bytes.count - sent)
        if n < 0 && errno == EINTR { continue }
        if n <= 0 { return }
        sent += n
      }
    }
  }

  /// Answers until the process ends. Each connection has a thread, so a slow client holds up nobody. `sent` runs once an
  /// answer has been written, or could not be.
  static func serve(
    _ path: String, _ answer: @escaping @Sendable (Request) async -> Reply, sent: @escaping @Sendable (Request, Reply) -> Void
  ) throws {
    let fd = try newSocket()
    unlink(path)
    let bound = try withAddress(path) { bind(fd, $0, $1) }
    guard bound == 0, chmod(path, 0o600) == 0, listen(fd, 16) == 0 else { throw Failure("listening on \(path): \(errnoText())") }
    Thread.detachNewThread {
      while true {
        let client = accept(fd, nil, nil)
        if client < 0 { if errno == EINTR || errno == ECONNABORTED { continue } else { return } }
        _ = fcntl(client, F_SETFD, FD_CLOEXEC)
        var on: Int32 = 1
        setsockopt(client, SOL_SOCKET, SO_NOSIGPIPE, &on, socklen_t(MemoryLayout<Int32>.size))
        Thread.detachNewThread {
          defer { close(client) }
          while let line = readLine(client) {
            guard let request = try? JSONDecoder().decode(Request.self, from: line) else { return }
            let done = DispatchSemaphore(value: 0)
            Task {
              let reply = await answer(request)
              writeLine(client, reply)
              sent(request, reply)
              done.signal()
            }
            done.wait()
          }
        }
      }
    }
  }

  /// Sends one request. The connection is returned open.
  static func ask(_ path: String, _ request: Request) throws -> (reply: Reply, connection: Int32) {
    let fd = try newSocket()
    let connected = try withAddress(path) { connect(fd, $0, $1) }
    guard connected == 0 else {
      defer { close(fd) }
      throw Failure("the VM's fcvm does not answer: \(errnoText())")
    }
    writeLine(fd, request)
    guard let line = readLine(fd) else {
      close(fd)
      throw Failure("the VM ended before it answered")
    }
    let reply = try JSONDecoder().decode(Reply.self, from: line)
    if let error = reply.error {
      close(fd)
      throw Failure(error)
    }
    return (reply, fd)
  }
}
