// swift-tools-version: 6.0
import PackageDescription

let package = Package(
  name: "fcvm",
  platforms: [.macOS(.v15)],
  targets: [
    .executableTarget(name: "fcvm"),
    .testTarget(name: "fcvmTests", dependencies: ["fcvm"]),
  ]
)
