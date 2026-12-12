//! The GPU tests ready the host's GPUs themselves, through `make gpu-host`.
//!
//! A GPU run refuses a GPU that has no lock file under /var/lib/fcvm/gpu, and a rootless
//! run cannot create one; a GPU restore takes its prefilled memory from surplus hugepages
//! and falls back to the File backend when the host allows none. On a fleet host its boot
//! does both (fleet/ami/host/bind-vfio.sh). Any other host running `make gpu-residue-test`
//! or `make bench-gpu-restore` failed at the first VM ("has no lock file"), and a restore
//! there never took the prefilled path. `gpu-host` runs the fleet's script and creates the
//! caller's hugepage spare directory (a fleet agent runs as root and makes its own; a
//! rootless restore cannot create one under /dev/hugepages and falls back to the File
//! backend), and every GPU test target depends on it.
//!
//! That makes a host-wide change (rebinding GPUs) a dependency of the test targets, so the
//! script is run here against a fake /sys, /proc and /dev (FCVM_GPU_HOST_ROOT): a second
//! run must change nothing, and it must refuse to unbind a GPU a process has open.

use std::collections::BTreeMap;
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

fn read(rel: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(rel);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("reading {}: {e}", path.display()))
}

/// The prerequisite line of `target` (`target: ...`), not its `private SHELL` line.
fn prerequisites(makefile: &str, target: &str) -> String {
    let head = format!("{target}:");
    let lines: Vec<&str> = makefile
        .lines()
        .filter(|l| l.starts_with(&head) && !l.contains("private SHELL"))
        .collect();
    assert_eq!(
        lines.len(),
        1,
        "{target} has one prerequisite line: {lines:?}"
    );
    lines[0][head.len()..].to_string()
}

#[test]
fn gpu_host_runs_the_fleet_hosts_gpu_setup() {
    let makefile = read("Makefile");
    let mut lines = makefile.lines().skip_while(|l| *l != "gpu-host:");
    assert_eq!(
        lines.next(),
        Some("gpu-host:"),
        "the Makefile has no gpu-host target"
    );
    assert_eq!(lines.next(), Some("\tsudo ./fleet/ami/host/bind-vfio.sh"));
    // The caller's hugepage spare directory, owned by the caller, created only when missing.
    let rest: String = lines
        .take_while(|l| l.starts_with('\t'))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(rest.contains("d=/dev/hugepages/fcvm-$$(id -u)"), "{rest}");
    assert!(
        rest.contains(
            r#"test -d "$$d" || { sudo install -d -m 0755 -o "$$(id -u)" -g "$$(id -g)" "$$d""#
        ),
        "gpu-host does not create the caller's spare directory when it is missing: {rest}"
    );
    assert!(
        makefile.contains(" gpu-host "),
        "gpu-host is in the .PHONY list"
    );
}

/// `gpu-host` changes host-wide state, so a target that cannot run without `GPU` takes it
/// only when `GPU` is set: `make gpu-residue-test` with no `GPU` must stop at its usage
/// line without rebinding anything.
#[test]
fn targets_that_need_gpu_change_the_host_only_when_it_is_given() {
    let makefile = read("Makefile");
    for target in ["gpu-residue-test", "gpu-routed-test", "phone-test"] {
        let prereqs = prerequisites(&makefile, target);
        assert!(
            prereqs
                .trim_start()
                .starts_with("$(if $(strip $(GPU)),gpu-host "),
            "{target} takes gpu-host even when GPU is unset: {prereqs:?}"
        );
    }
}

#[test]
fn every_gpu_test_target_depends_on_gpu_host() {
    let makefile = read("Makefile");
    for target in [
        "gpu-residue-test",
        "gpu-routed-test",
        "bench-gpu-restore",
        "phone-test",
    ] {
        let prereqs = prerequisites(&makefile, target);
        assert!(
            prereqs
                .split(|c: char| c.is_whitespace() || c == ',' || c == ')')
                .any(|w| w == "gpu-host"),
            "{target} does not depend on gpu-host: {prereqs:?}"
        );
    }
}

/// A file's contents or link target, mode, inode, modification and change times.
type Stamp = (String, u32, u64, (i64, i64), (i64, i64));

const NVIDIA_HELD: &str = "0000:02:00.0";
const NVIDIA_FREE: &str = "0000:01:00.0";
const NVIDIA_BOUND: &str = "0000:03:00.0";

/// A fake host under a temporary directory, laid out where bind-vfio.sh looks.
struct FakeHost {
    dir: tempfile::TempDir,
    stubs: PathBuf,
}

impl FakeHost {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let stubs = dir.path().join("stubs");
        let host = FakeHost { stubs, dir };
        for drv in ["vfio-pci", "nvidia", "e1000e"] {
            host.mkdir(&format!("sys/bus/pci/drivers/{drv}"));
        }
        host.write("sys/bus/pci/drivers_probe", "");
        host.write("proc/meminfo", "MemTotal:        8388608 kB\n");
        host.write("proc/sys/vm/nr_overcommit_hugepages", "0\n");
        host.write(
            "proc/cmdline",
            "root=/dev/nvme0n1p1 intel_iommu=on iommu=pt\n",
        );
        host.mkdir("dev/vfio");
        // A device on another vendor's driver, which the script must leave alone.
        host.device("0000:00:1f.6", "0x8086", "e1000e", "(null)", 1);
        // modprobe and udevadm record their calls instead of touching the dev box, and the
        // script sees an x86_64 host whatever the test runs on.
        std::fs::create_dir_all(&host.stubs).unwrap();
        let uname = host.stubs.join("uname");
        std::fs::write(&uname, "#!/bin/sh\necho x86_64\n").unwrap();
        std::fs::set_permissions(&uname, std::fs::Permissions::from_mode(0o755)).unwrap();
        for tool in ["modprobe", "udevadm"] {
            let path = host.stubs.join(tool);
            let log = host.dir.path().join("calls");
            std::fs::write(
                &path,
                format!("#!/bin/sh\necho {tool} \"$@\" >> '{}'\n", log.display()),
            )
            .unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        host
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.dir.path().join("root").join(rel)
    }

    fn mkdir(&self, rel: &str) {
        std::fs::create_dir_all(self.path(rel)).unwrap();
    }

    fn write(&self, rel: &str, contents: &str) {
        let path = self.path(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }

    fn read(&self, rel: &str) -> String {
        std::fs::read_to_string(self.path(rel)).unwrap()
    }

    /// A PCI function on `driver`, alone in IOMMU group `group`, whose /dev/vfio node
    /// is a character device (a link to /dev/null) as vfio-pci would create.
    fn device(&self, sbdf: &str, vendor: &str, driver: &str, overridden: &str, group: u32) {
        let dev = format!("sys/bus/pci/devices/{sbdf}");
        self.write(&format!("{dev}/vendor"), &format!("{vendor}\n"));
        self.write(
            &format!("{dev}/driver_override"),
            &format!("{overridden}\n"),
        );
        symlink(
            self.path(&format!("sys/bus/pci/drivers/{driver}")),
            self.path(&format!("{dev}/driver")),
        )
        .unwrap();
        let grp = format!("sys/kernel/iommu_groups/{group}");
        self.mkdir(&format!("{grp}/devices"));
        symlink(self.path(&grp), self.path(&format!("{dev}/iommu_group"))).unwrap();
        symlink(self.path(&dev), self.path(&format!("{grp}/devices/{sbdf}"))).unwrap();
        if driver == "vfio-pci" {
            symlink("/dev/null", self.path(&format!("dev/vfio/{group}"))).unwrap();
        }
    }

    /// An nvidia-driver GPU whose /dev/nvidia<minor> process `pid` has open.
    fn nvidia_holder(&self, sbdf: &str, minor: u32, pid: u32, comm: &str) {
        self.write(
            &format!("proc/driver/nvidia/gpus/{sbdf}/information"),
            &format!("Model: \t\t Tesla T4\nDevice Minor: \t {minor}\n"),
        );
        self.write(&format!("proc/{pid}/comm"), &format!("{comm}\n"));
        self.mkdir(&format!("proc/{pid}/fd"));
        symlink(
            format!("/dev/nvidia{minor}"),
            self.path(&format!("proc/{pid}/fd/7")),
        )
        .unwrap();
    }

    fn run(&self) -> (bool, String) {
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("fleet/ami/host/bind-vfio.sh");
        let path = format!(
            "{}:{}",
            self.stubs.display(),
            std::env::var("PATH").unwrap()
        );
        let out = Command::new("bash")
            .arg(&script)
            .env("FCVM_GPU_HOST_ROOT", self.path(""))
            .env("PATH", path)
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        (out.status.success(), text)
    }

    fn calls(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("calls")).unwrap_or_default()
    }

    /// Every file under the fake root: contents (or link target), mode, inode and
    /// modification time, so any write, replacement or chmod shows as a difference.
    fn snapshot(&self) -> BTreeMap<PathBuf, Stamp> {
        fn walk(dir: &Path, out: &mut BTreeMap<PathBuf, Stamp>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                let meta = std::fs::symlink_metadata(&path).unwrap();
                let body = if meta.file_type().is_symlink() {
                    format!("-> {}", std::fs::read_link(&path).unwrap().display())
                } else if meta.is_file() {
                    std::fs::read_to_string(&path).unwrap()
                } else {
                    String::new()
                };
                let key = (
                    body,
                    meta.mode(),
                    meta.ino(),
                    (meta.mtime(), meta.mtime_nsec()),
                    (meta.ctime(), meta.ctime_nsec()),
                );
                out.insert(path.clone(), key);
                if meta.is_dir() {
                    walk(&path, out);
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(&self.path(""), &mut out);
        out
    }
}

/// A host already bound but missing its lock files and hugepage ceiling: the first run
/// says what it creates and sets, and the second changes nothing and says so.
#[test]
fn a_second_run_changes_nothing() {
    let host = FakeHost::new();
    host.device(NVIDIA_BOUND, "0x10de", "vfio-pci", "vfio-pci", 3);

    let (ok, first) = host.run();
    assert!(ok, "first run failed:\n{first}");
    for change in [
        "created /var/lib/fcvm/gpu",
        &format!("created /var/lib/fcvm/gpu/{NVIDIA_BOUND}.lock (mode 0644)"),
        &format!("created /var/lib/fcvm/gpu/{NVIDIA_BOUND}.handoff (mode 0644)"),
        "vm.nr_overcommit_hugepages 0 -> 3072",
    ] {
        assert!(
            first.contains(change),
            "first run did not report `{change}`:\n{first}"
        );
    }
    assert_eq!(
        host.read("proc/sys/vm/nr_overcommit_hugepages").trim(),
        "3072"
    );
    let lock = host.path(&format!("var/lib/fcvm/gpu/{NVIDIA_BOUND}.lock"));
    assert_eq!(
        std::fs::metadata(&lock).unwrap().permissions().mode() & 0o777,
        0o644
    );
    assert!(
        !host.calls().contains("modprobe"),
        "vfio-pci was loaded: {}",
        host.calls()
    );

    let before = host.snapshot();
    let calls_before = host.calls();
    let (ok, second) = host.run();
    assert!(ok, "second run failed:\n{second}");
    assert!(
        second.contains("nothing to change"),
        "second run reported changes:\n{second}"
    );
    assert!(
        !second.contains("created") && !second.contains("->"),
        "{second}"
    );
    let after = host.snapshot();
    for (path, was) in &before {
        assert_eq!(
            after.get(path),
            Some(was),
            "the second run changed {}",
            path.display()
        );
    }
    assert_eq!(after.len(), before.len(), "the second run created files");
    assert_eq!(
        host.calls(),
        calls_before,
        "the second run called modprobe or udevadm"
    );
}

/// A GPU on the nvidia driver that a process has open is left on nvidia, with the holder
/// named, while a free one beside it is still bound. The free GPU sorts first, so a write
/// to the held GPU's unbind file would be the last one there.
#[test]
fn it_refuses_to_unbind_a_gpu_a_process_has_open() {
    let host = FakeHost::new();
    host.device(NVIDIA_FREE, "0x10de", "nvidia", "(null)", 11);
    host.device(NVIDIA_HELD, "0x10de", "nvidia", "(null)", 12);
    host.nvidia_holder(NVIDIA_HELD, 1, 4242, "nvidia-persiste");
    // Another process with another GPU's node open is not a holder of this one.
    host.nvidia_holder(NVIDIA_FREE, 0, 4343, "unrelated");
    std::fs::remove_file(host.path("proc/4343/fd/7")).unwrap();
    symlink("/dev/nvidia9", host.path("proc/4343/fd/7")).unwrap();

    let (ok, out) = host.run();
    assert!(!ok, "a run that left a GPU on nvidia succeeded:\n{out}");
    assert!(
        out.contains(&format!(
            "refusing to unbind {NVIDIA_HELD} from nvidia: 4242 (nvidia-persiste) has /dev/nvidia1 open"
        )),
        "{out}"
    );
    assert!(
        !out.contains("4343"),
        "a process holding another node was named:\n{out}"
    );
    assert_eq!(
        host.read(&format!(
            "sys/bus/pci/devices/{NVIDIA_HELD}/driver_override"
        ))
        .trim(),
        "(null)",
        "the held GPU's driver_override was changed"
    );
    assert_eq!(
        host.read("sys/bus/pci/drivers/nvidia/unbind"),
        format!("{NVIDIA_FREE}\n")
    );
    assert_eq!(
        host.read("sys/bus/pci/drivers_probe"),
        format!("{NVIDIA_FREE}\n")
    );
    assert_eq!(
        host.read(&format!(
            "sys/bus/pci/devices/{NVIDIA_FREE}/driver_override"
        ))
        .trim(),
        "vfio-pci"
    );
    assert!(
        out.contains(&format!("{NVIDIA_FREE}: unbound from nvidia")),
        "{out}"
    );
    assert!(host.calls().contains("udevadm settle"), "{}", host.calls());
    assert_eq!(
        host.read("sys/bus/pci/devices/0000:00:1f.6/driver_override")
            .trim(),
        "(null)",
        "a non-NVIDIA device was touched"
    );
}

/// fcvm takes a GPU on an Intel or an AMD IOMMU (src/gpu/mod.rs reads the device's IOMMU
/// group), so the script does too: an AMD host whose GPU is on vfio-pci in a group is
/// passable with no `intel_iommu=on`, and a GPU with no group is not, on either vendor.
#[test]
fn an_amd_iommu_host_is_passable() {
    let host = FakeHost::new();
    host.write(
        "proc/cmdline",
        "root=/dev/nvme0n1p1 amd_iommu=on iommu=pt\n",
    );
    host.device(NVIDIA_BOUND, "0x10de", "vfio-pci", "vfio-pci", 3);
    let (ok, out) = host.run();
    assert!(ok, "an AMD IOMMU host with a passable GPU failed:\n{out}");

    std::fs::remove_file(host.path(&format!("sys/bus/pci/devices/{NVIDIA_BOUND}/iommu_group")))
        .unwrap();
    let (ok, out) = host.run();
    assert!(!ok, "a GPU with no IOMMU group passed:\n{out}");
    assert!(
        out.contains(&format!(
            "{NVIDIA_BOUND} has no IOMMU group; the host IOMMU is off (x86: boot with intel_iommu=on or amd_iommu=on)"
        )),
        "{out}"
    );
}
