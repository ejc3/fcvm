import Foundation

do {
  exit(try await run(Array(CommandLine.arguments.dropFirst())))
} catch {
  FileHandle.standardError.write(Data("fcvm: \(error)\n".utf8))
  exit(1)
}
