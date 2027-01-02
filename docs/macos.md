# macOS VMs

`mac/` is fcvm for Apple silicon Macs. It runs macOS VMs through Apple's Virtualization.framework, saves a prepared VM
once, and restores copies of it. It is meant for iOS testing: prepare a VM with Xcode and booted simulators, save it, and
each copy starts in that state.

These figures come from the prototype that preceded `mac/`, and have not been measured again with this fcvm. They were
taken on a 12-core M2 Pro with 32 GB and macOS 27.2.1, from the start of copying the disk. The VMs had 10 GB, 6 CPUs and
two booted iPhone simulators each, and the save was 3.1 GB. The work was 16 UI tests of an open source app, chosen
because each had passed in such a VM before. With two VMs, each ran eight of them, and the two copies were of two saves, each from a VM of its own. One run each:

| | guest answers ssh | all 16 tests done | passed |
|---|---|---|---|
| one copy | 5.7 s | 296 s | 16 |
| two copies at once, of two saves | 10.1 s | 261 s | 16 |
| two VMs started from nothing | 10.5 s, simulators booted at 75 s | 579 s | 13 |

The simulators in the last row were still busy after they booted, which slowed the tests. Three of them failed.

## Use

You need macOS 15 or later and Xcode. No Apple account is needed.

```sh
FCVM=$(mac/build.sh | tail -1)
$FCVM vm run --name base --disk BUNDLE --ssh-user USER --ssh-key FILE    # stays in the foreground
```

It prints `fcvm: base is ready at ADDRESS (process PID)`. From a second terminal:

```sh
FCVM=mac/.build/release/fcvm
$FCVM exec --pid PID -- COMMAND                      # prepare the VM
$FCVM snapshot create --pid PID --tag ready --stop   # save it; the VM ends
$FCVM snapshot run --snapshot ready -- COMMAND       # one copy, for one command
```

**A VM's disk goes when the VM does.** A VM works on a copy of the disk, and the bundle is never written. The copy is
deleted when the command finishes, on Ctrl-C or another signal, and when the guest shuts down. `snapshot create` is the
only way to keep a VM's disk, so copy results out before a `snapshot run` command returns.

- `BUNDLE` is a directory with `disk.img`, `nvram.bin` and a `config.json` that holds `ecid` and `hardwareModel` as the
  framework writes them, in base64. A Tart VM's directory has this form. Stop that VM first; its CPU, memory and network
  settings are not used.
- The guest needs Remote Login on, and the public half of `--ssh-key` in USER's `authorized_keys`. The key must work
  without a passphrase. A snapshot records the key's path, so leave the file there.
- `--cpu` (6) and `--mem` (10240 MiB) are set at `vm run` and stored with the snapshot.
- A copy can be saved too, with `snapshot run --snapshot TAG --name NAME` and then `snapshot create`. So the next snapshot
  starts from the last one: install the new build of an app in a copy and save that, and nothing is booted again.
- `snapshot run --attach IMAGE` plugs in a disk image as a USB disk. The VM gets its own copy-on-write copy, and the image
  is never written. An image with a volume `work` is at `/Volumes/work` when the VM is ready, and a command can use it at
  once. Make one with `hdiutil create -size 20g -fs APFS -volname work work.dmg`. Each copy of a snapshot can have another
  image, such as the app that it is to test.
- Each word of COMMAND reaches the guest as one argument. For a pipe, use `sh -c '...'`. Input, output and the exit
  status are the command's. ssh's own failure is 255.
- `ls` prints the running VMs as JSON. `snapshots ls` and `snapshots delete TAG` list and remove snapshots.
- The data directory is `~/Library/Application Support/fcvm`, or `FCVM_DATA_DIR`. It must be on the bundle's APFS volume.

It is a Swift package of its own, outside the Cargo workspace. The Linux code is namespaces, KVM, btrfs and userfaultfd,
none of which macOS has. The two share the names of the main commands, and no code.

## Rules

1. **One process owns one VM**, from its first file to its last. Other commands ask it through a Unix socket in the
   user's private temporary directory. A save goes on when the client that asked for it goes away.
2. **Two VMs.** macOS allows two macOS VMs at a time. fcvm takes slot 1 or 2 with `flock`, whatever the data directory.
   VMs of other programs count against Apple's limit and hold no slot, so the framework's own error is reported then.
3. **One network card per slot.** Every VM has two cards with fixed MAC addresses, and macOS gives each an IP address.
   A VM made from a bundle has both plugged in, takes both slots for it, and can be saved once both have an address. A
   copy has only its slot's card plugged in. Two copies therefore never share an address, and nothing in the
   guest changes. The two cards are the account's: do not run copies from two accounts of one Mac at once. What does
   not work: another MAC address in the configuration (the restore fails), and changing it in the guest (macOS ignores
   it).
4. **The framework's helper process outlives its VM's owner for a moment.** It still counts against the limit and still
   writes to the disk, so an owner waits until nobody has the disk open. A slot records its VM's directory. After an
   owner is killed, the next VM in the slot waits for the helper too, and then removes that directory and any snapshot
   it had begun, whichever data directory they are in. Nothing searches for VMs.
5. **A snapshot is the memory, the disk, the firmware's storage and the configuration, taken together.** The disk is
   complete only after the helper has ended, so saving ends the VM: `--stop` is required. The files are gathered in a
   directory named after the VM and published with one rename. An existing tag is refused. If the VM ends and
   there is no snapshot, what is left of it is kept and the error says where.
6. **A save needs the same macOS build and Mac model.** fcvm records both and refuses a restore when either differs,
   before it takes a slot. So a macOS update means making every snapshot again. Apple may also refuse a save on another
   Mac of the same model.
7. **Commands go by ssh.** In five restores the guest answered 0.2 to 0.3 s after it resumed. The host channel (vsock)
   refused connections for 4.4 to 4.9 s in three. A copy must show the host key its snapshot recorded. A command in
   flight ends with its VM, because the address may go to another VM next.

**One copy of a snapshot runs at a time.** macOS gives a VM an identity key when it is started from a bundle, the save holds
it, and one VM at a time can use it: the restore of a second copy failed each time (3 of 3, "invalid argument"). fcvm
refuses the second copy and says so. To run two at once, prepare two snapshots, each from its own `vm run`. They can be of
one bundle.

[`verify/SlotVerify`](../verify/SlotVerify/README.md) has a proof of the rules about slots, records and files, and a test
holds the Swift to it.

## Not done

Saving a VM that keeps running, saving a VM with an attached disk, Linux guests, and installing macOS from Apple's
restore image.
