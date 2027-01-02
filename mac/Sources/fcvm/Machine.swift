// One macOS VM by Apple's Virtualization.framework, from a directory with `disk.img` and `nvram.bin`.
import Foundation
import Virtualization

@MainActor final class Machine: NSObject, VZVirtualMachineDelegate {
  private var vm: VZVirtualMachine?
  private let disk: URL
  /// Called once, with nil when the guest shut down and with the reason when the framework gave up on the VM.
  var ended: ((String?) -> Void)?
  var isRunning: Bool { vm?.state == .running }

  /// `slot` 1 or 2 plugs in that card alone; nil plugs in both, for a VM that will be saved.
  init(_ spec: Spec, dir: URL, slot: Int?) throws {
    guard let ecid = Data(base64Encoded: spec.ecid).flatMap(VZMacMachineIdentifier.init(dataRepresentation:)),
      let model = Data(base64Encoded: spec.hardwareModel).flatMap(VZMacHardwareModel.init(dataRepresentation:))
    else { throw Failure("config.json: ecid or hardwareModel is not what the framework writes") }
    guard model.isSupported else { throw Failure("this Mac cannot run the image's hardware model") }
    let platform = VZMacPlatformConfiguration()
    platform.machineIdentifier = ecid
    platform.hardwareModel = model
    platform.auxiliaryStorage = VZMacAuxiliaryStorage(url: dir.appending(path: "nvram.bin"))

    // A change to any device below makes older saves unusable: raise Spec.currentFormat with it.
    let v = VZVirtualMachineConfiguration()
    v.platform = platform
    v.bootLoader = VZMacOSBootLoader()
    v.cpuCount = spec.cpus
    v.memorySize = spec.memoryMiB << 20
    let screen = VZMacGraphicsDeviceConfiguration()
    screen.displays = [VZMacGraphicsDisplayConfiguration(widthInPixels: 1024, heightInPixels: 768, pixelsPerInch: 80)]
    v.graphicsDevices = [screen]
    v.keyboards = [VZMacKeyboardConfiguration()]
    v.pointingDevices = [VZMacTrackpadConfiguration()]
    v.entropyDevices = [VZVirtioEntropyDeviceConfiguration()]
    v.networkDevices = Spec.cards.enumerated().map { i, mac in
      let card = VZVirtioNetworkDeviceConfiguration()
      card.macAddress = VZMACAddress(string: mac)!
      card.attachment = slot == nil || slot == i + 1 ? VZNATNetworkDeviceAttachment() : nil
      return card
    }
    // For a disk that is plugged in after the start: see `attach`.
    v.usbControllers = [VZXHCIControllerConfiguration()]
    disk = dir.appending(path: "disk.img")
    v.storageDevices = [
      VZVirtioBlockDeviceConfiguration(
        attachment: try VZDiskImageStorageDeviceAttachment(url: disk, readOnly: false, cachingMode: .cached, synchronizationMode: .fsync))
    ]
    try v.validate()
    try v.validateSaveRestoreSupport()
    vm = VZVirtualMachine(configuration: v)
    super.init()
    vm!.delegate = self
  }

  private func live() throws -> VZVirtualMachine {
    guard let vm else { throw Failure("the VM has ended") }
    return vm
  }

  func start() async throws { try await live().start() }

  func restore(_ memory: URL) async throws {
    try await live().restoreMachineStateFrom(url: memory)
    try await live().resume()
  }

  /// Plugs in the disk image `image`, as a USB disk that the guest mounts by itself.
  func attach(_ image: URL) async throws {
    let config = VZUSBMassStorageDeviceConfiguration(attachment: try VZDiskImageStorageDeviceAttachment(url: image, readOnly: false))
    try await live().usbControllers[0].attach(device: VZUSBMassStorageDevice(configuration: config))
  }

  /// Pauses the VM and writes its memory and devices. After a failure the VM runs on if it can: see `isRunning`.
  func save(_ memory: URL) async throws {
    try await live().pause()
    do { try await live().saveMachineStateTo(url: memory) } catch {
      try? await live().resume()
      throw error
    }
  }

  /// Ends the VM and waits until nothing has its disk open. Only then are the disk's files complete, and only then
  /// does macOS allow another VM in its place.
  func end(patience: Duration = .seconds(30)) async throws {
    ended = nil
    if let vm, vm.canStop { try? await vm.stop() }
    vm = nil
    try await closed(disk, patience: patience)
  }

  nonisolated func guestDidStop(_ vm: VZVirtualMachine) { report(nil) }
  nonisolated func virtualMachine(_ vm: VZVirtualMachine, didStopWithError error: any Error) { report("\(error)") }

  nonisolated private func report(_ why: String?) {
    Task { @MainActor in
      let told = ended
      ended = nil
      told?(why)
    }
  }
}
