// What a VM is made of. A restore needs exactly what was saved, so all of it is stored with the snapshot.
import Foundation

/// The bundle a VM is first made from: `disk.img`, `nvram.bin` and this, as `config.json`.
struct Bundle: Codable {
  let ecid, hardwareModel: String
}

struct Spec: Codable, Equatable {
  /// Raised when `Machine` changes a device, which makes older saves unusable.
  static let currentFormat = 1

  var format = Spec.currentFormat
  var ecid, hardwareModel: String
  var cpus: Int
  var memoryMiB: UInt64
  var sshUser, sshKey: String
  /// Names the identity that macOS gives a VM when it is started from an image. Every snapshot of that VM has it, and so has
  /// every snapshot of a copy. macOS lets one VM at a time use it: the restore of a second one fails.
  var key = UUID().uuidString
  /// The macOS build and Mac model that made the save. Apple restores a save only where it was made.
  var hostBuild = Spec.sysctl("kern.osversion"), hostModel = Spec.sysctl("hw.model")

  /// One card for each VM macOS allows at a time. A copy has only its slot's card plugged in, so two copies of a save
  /// never share an address and nothing in the guest changes.
  static let cards = ["1e:9a:05:bc:7d:51", "1e:9a:05:bc:7d:52"]

  static func sysctl(_ name: String) -> String {
    var size = 0
    sysctlbyname(name, nil, &size, nil, 0)
    var text = [UInt8](repeating: 0, count: size)
    sysctlbyname(name, &text, &size, nil, 0)
    return String(decoding: text.prefix { $0 != 0 }, as: UTF8.self)
  }

  /// Says why this save cannot be restored here, before a slot is taken or a file is copied.
  func checkRestorable(build: String = Spec.sysctl("kern.osversion"), model: String = Spec.sysctl("hw.model")) throws {
    guard format == Spec.currentFormat else { throw Failure("the snapshot was made by another version of fcvm: make it again") }
    guard hostBuild == build, hostModel == model else {
      throw Failure("the snapshot was made on \(hostModel) with macOS build \(hostBuild), and this is \(model) with \(build): make it again")
    }
  }
}

struct State: Codable {
  enum Status: String, Codable, CaseIterable { case starting, ready, saving, ended }
  let id, name: String
  let pid: pid_t
  let snapshot: String?
  let key: String
  /// 1 or 2 for a copy; nil for a VM being prepared, which has both cards.
  let slot: Int?
  var status: Status = .starting
  var address: String?
}

/// vmnet writes MAC addresses without leading zeros (`1e:9a:5:...`).
func shortMAC(_ mac: String) -> String {
  mac.split(separator: ":").map { String(UInt8($0, radix: 16) ?? 0, radix: 16) }.joined(separator: ":")
}

/// The address macOS last leased to `mac`, from the text of `/var/db/dhcpd_leases`. Later entries are older.
func leasedAddress(_ mac: String, in leases: String) -> String? {
  for entry in leases.components(separatedBy: "}") where entry.contains("hw_address=1,\(shortMAC(mac))\n") {
    for line in entry.split(separator: "\n") {
      let line = line.trimmingCharacters(in: .whitespaces)
      if line.hasPrefix("ip_address=") { return String(line.dropFirst("ip_address=".count)) }
    }
  }
  return nil
}

/// One word for the guest's shell, whatever is in it.
func quoted(_ word: String) -> String { "'" + word.replacingOccurrences(of: "'", with: "'\\''") + "'" }
