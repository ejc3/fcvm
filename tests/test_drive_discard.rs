//! A guest gives a drive's free blocks back, so that a deleted file does not stay in the VM's
//! disk and in every snapshot made of it.

#![cfg(feature = "integration-fast")]

mod common;

use anyhow::{Context, Result};
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;

const FILE_MIB: u64 = 256;

/// The file behind the root drive of the VM whose fcvm process is `fcvm_pid`.
fn root_disk_of(fcvm_pid: u32) -> Result<PathBuf> {
    let vmm = match common::firecracker_children(fcvm_pid)[..] {
        [vmm] => vmm,
        ref other => anyhow::bail!("firecracker children of {fcvm_pid}: {other:?}"),
    };
    for fd in std::fs::read_dir(format!("/proc/{vmm}/fd"))? {
        let fd = fd?.path();
        if std::fs::read_link(&fd).is_ok_and(|path| path.ends_with("disks/rootfs.raw")) {
            return Ok(fd);
        }
    }
    anyhow::bail!("firecracker {vmm} has no rootfs.raw open")
}

/// How much of the file the host has allocated, in MiB.
fn allocated_mib(disk: &PathBuf) -> Result<u64> {
    let file = std::fs::File::open(disk).with_context(|| format!("opening {disk:?}"))?;
    file.sync_all()?;
    Ok(file.metadata()?.blocks() * 512 / (1 << 20))
}

/// With online discard off, a file written and deleted in the guest leaves the host's file as
/// large as it made it. An `fstrim` of the guest's root gives that space back, and what the
/// guest still has reads the same afterwards, from the drive.
///
/// The root is mounted with `discard`, with which ext4 gives a deleted file back by itself a
/// moment after the commit. The first `fstrim` takes away what booting left behind, which
/// would otherwise be counted as the file's.
///
/// `confine` runs the same under the confined policy: the discard is served by the drive's
/// worker thread, and a call its `blk_worker` category lacks stops the VMM.
async fn fstrim_gives_a_deleted_file_back(confine: bool) -> Result<()> {
    if confine {
        if let Some(refusal) = common::confine_host_refusal() {
            // `test_confine_rootless_vm` asserts the refusal itself.
            println!("this host cannot confine ({refusal}): nothing to run here");
            return Ok(());
        }
    }
    let (name, ..) = common::unique_names(if confine {
        "confine-discard"
    } else {
        "drive-discard"
    });
    let mut args = vec!["podman", "run", "--name", &name, "--no-snapshot"];
    if confine {
        args.push("--confine");
    }
    args.push(common::TEST_IMAGE);
    let (mut child, pid) = common::spawn_fcvm_with_logs(&args, &name).await?;
    let checked = async {
        common::poll_health_by_pid(pid, 300).await?;
        let disk = root_disk_of(pid)?;
        let write = format!(
            "set -e; fstrim /; mount -o remount,nodiscard /; cd /var/tmp; dd if=/dev/urandom of=kept bs=1M count=16 conv=fsync 2>/dev/null; \
             sha256sum kept > sums; \
             dd if=/dev/urandom of=deleted bs=1M count={FILE_MIB} conv=fsync 2>/dev/null; \
             rm deleted; sync"
        );
        common::exec_in_vm(pid, &[&write]).await?;
        let before = allocated_mib(&disk)?;
        let said = common::exec_in_vm(pid, &["fstrim -v /"]).await?;
        let after = allocated_mib(&disk)?;
        anyhow::ensure!(
            after + FILE_MIB * 9 / 10 <= before,
            "the disk had {before} MiB on the host before the fstrim and {after} after it: {said}"
        );
        let read = "cd /var/tmp && echo 3 > /proc/sys/vm/drop_caches && sha256sum -c sums";
        let said = common::exec_in_vm(pid, &[read]).await?;
        anyhow::ensure!(said.trim().ends_with("kept: OK"), "{said}");
        if confine {
            for vmm in common::firecracker_children(pid) {
                let failures = common::vmm_confinement_failures(vmm);
                anyhow::ensure!(failures.is_empty(), "not confined: {failures:?}");
            }
        }
        Ok(())
    }
    .await;
    common::kill_process(pid).await;
    let _ = child.wait().await;
    checked
}

#[tokio::test]
async fn test_fstrim_in_the_guest_gives_a_deleted_file_back() -> Result<()> {
    fstrim_gives_a_deleted_file_back(false).await
}

#[tokio::test]
async fn test_confine_fstrim_in_the_guest_gives_a_deleted_file_back() -> Result<()> {
    fstrim_gives_a_deleted_file_back(true).await
}
