# macOS VMs

`mac/` is fcvm for Apple silicon Macs. It runs macOS VMs through Apple's Virtualization.framework, saves a prepared VM
once, and restores copies of it. The use is iOS testing: a copy starts with Xcode, booted simulators and warm caches.

Measured on a 12-core M2 Pro with 32 GB, macOS 27.2.1, with the test programs this was built from. The VMs had 10 GB,
6 CPUs and two booted iPhone simulators each, and the save was 3.1 GB. The work was 16 UI tests of an open source app,
chosen because each had passed in such a VM before. With two VMs, each ran eight of them. One run each:

| | guest answers ssh | all 16 tests done | passed |
|---|---|---|---|
| one copy | 5.7 s | 296 s | 16 |
| two copies at once | 10.1 s | 261 s | 16 |
| two VMs started from nothing | 10.5 s, simulators booted at 75 s | 579 s | 13 |

The simulators in the last row were still busy after they booted, which slowed the tests. Three of them failed.

## Use

```sh
mac/build.sh                     # needs Xcode; signs ad hoc, no Apple account
fcvm vm run --name base --disk BUNDLE --ssh-user USER --ssh-key FILE
fcvm exec --pid PID -- COMMAND   # prepare it
fcvm snapshot create --pid PID --tag ready --stop
fcvm snapshot run --snapshot ready -- COMMAND
```

`BUNDLE` is a directory with `disk.img`, `nvram.bin` and a `config.json` that holds `ecid` and `hardwareModel` as the
framework writes them, in base64. A Tart VM's directory has this form. The guest needs Remote Login on, and the key in
its `authorized_keys`. `snapshot run -- COMMAND` ends the copy when the command does and returns its exit status.

The data directory is `~/Library/Application Support/fcvm`, or `FCVM_DATA_DIR`. It must be on the same APFS volume as
the bundle.

It is a Swift package of its own, outside the Cargo workspace. The Linux code is namespaces, KVM, btrfs and userfaultfd,
none of which macOS has, so the two share the commands and no code.

## Rules

1. **One process owns one VM**, from its first file to its last, and does everything to it. Other commands ask it
   through a Unix socket in the user's private temporary directory. A client that goes away changes nothing.
2. **Two VMs.** macOS allows two macOS VMs at a time. fcvm takes slot 1 or 2 with `flock`. VMs of other programs count
   against Apple's limit and hold no slot, so the framework's own error is reported then.
3. **One network card per slot.** Every VM has two cards with fixed addresses. A VM made from a bundle has both plugged
   in, and takes both slots for it. A copy has only its slot's card plugged in. Two copies of a save therefore never
   share an address, and nothing in the guest changes. What does not work: another MAC address in the configuration
   (the restore fails), and changing it in the guest (macOS ignores it).
4. **The framework's helper process outlives its VM's owner for a moment.** It still counts against the limit and still
   writes to the disk. An owner waits until nobody has the disk open. After an owner is killed, the next VM takes the
   slot, waits for the same thing, and removes the directory.
5. **A snapshot is the memory, the disk, the firmware's storage and the configuration, taken together.** The disk is
   complete only after the helper has ended, so saving ends the VM: `--stop` is required. The files are gathered in a
   directory named after the VM and published with one rename. An existing tag is refused.
6. **A save is restored where it was made.** fcvm records the macOS build and the Mac's model and refuses a restore
   anywhere else, before it takes a slot.
7. **Commands go by ssh.** The guest answered about 0.25 s after it resumed. The host channel (vsock) refused
   connections for about 4.5 s. A copy must show the host key its snapshot recorded. A command in flight ends with its
   VM, because the address may go to another VM next.

Copies of one save have one machine identifier. Apple advises against running such VMs together. Two did run together
here, without a fault seen in a few minutes of tests.

## Not done

Saving a VM that keeps running, more than one copy per slot kept waiting, Linux guests, and installing macOS from Apple's
restore image.
