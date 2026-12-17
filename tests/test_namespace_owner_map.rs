//! Root launching a VM of another user's store without sudo (a service, `su -`) maps that
//! store's owner into the namespace holder's user namespace, so the VMM can bind its sockets
//! in the owner's runtime directory, under `/run/fcvm-<uid>`, mode 0700.

use anyhow::{Context, Result};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

/// A Unix socket bound, from inside root's namespace holder, in a 0700 directory of the data
/// directory's owner, with no sudo invoker in the environment.
///
/// RED ON THE PREVIOUS TREE: the holder mapped only root and its subordinate range, so
/// root's capability to override file permissions did not reach the owner's directory and
/// the bind failed with EACCES.
#[tokio::test]
#[cfg_attr(not(feature = "privileged-tests"), ignore)]
async fn root_without_sudo_binds_in_the_store_owners_runtime_directory() -> Result<()> {
    anyhow::ensure!(
        nix::unistd::geteuid().is_root(),
        "this test is root launching a VM of another user's store"
    );
    // Root without a sudo invoker: nextest runs each test in a process of its own, and the
    // invoker is read once, on first use, from SUDO_USER.
    for var in ["SUDO_USER", "SUDO_UID", "SUDO_GID", "SUDO_COMMAND"] {
        std::env::remove_var(var);
    }
    let owner = (65534u32, 65534u32);
    let root = tempfile::tempdir().context("a temporary directory")?;
    let data = root.path().join("data");
    std::fs::create_dir(&data)?;
    std::os::unix::fs::chown(&data, Some(owner.0), Some(owner.1))?;
    std::env::set_var("FCVM_DATA_DIR", &data);
    let runtime = root.path().join("owner-runtime");
    std::fs::create_dir(&runtime)?;
    std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700))?;
    std::os::unix::fs::chown(&runtime, Some(owner.0), Some(owner.1))?;

    let (mut holder, pid) = fcvm::commands::common::spawn_namespace_holder()
        .await
        .context("starting the namespace holder")?;
    let socket = runtime.join("vsock.sock");
    let bound = std::fs::File::open(format!("/proc/{pid}/ns/user"))
        .context("opening the holder's user namespace")
        .and_then(|userns| {
            bind_in(&userns, &socket).with_context(|| {
                format!(
                    "binding {} from inside the holder's user namespace",
                    socket.display()
                )
            })
        });
    let _ = holder.kill().await;
    let _ = holder.wait().await;
    bound?;
    anyhow::ensure!(
        socket.exists(),
        "the bind succeeded and left no socket at {}",
        socket.display()
    );
    Ok(())
}

/// Bind a Unix socket at `path` from a child that has joined the user namespace `userns`;
/// the bind's error, if any, is the spawn's.
fn bind_in(userns: &std::fs::File, path: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::process::CommandExt;
    let ns = userns.as_raw_fd();
    let bytes = path.as_os_str().as_bytes().to_vec();
    let mut command = std::process::Command::new("/bin/true");
    // SAFETY: the closure runs in the forked child before exec and makes only system calls
    // (setns, socket, bind) on values it owns.
    unsafe {
        command.pre_exec(move || {
            if libc::setns(ns, libc::CLONE_NEWUSER) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            let fd = libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0);
            if fd < 0 {
                return Err(std::io::Error::last_os_error());
            }
            let mut addr: libc::sockaddr_un = std::mem::zeroed();
            addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
            if bytes.len() >= addr.sun_path.len() {
                return Err(std::io::Error::from_raw_os_error(libc::ENAMETOOLONG));
            }
            for (slot, byte) in addr.sun_path.iter_mut().zip(&bytes) {
                *slot = *byte as libc::c_char;
            }
            let length = std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t;
            if libc::bind(fd, std::ptr::addr_of!(addr).cast(), length) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let status = command.status()?;
    if status.success() {
        Ok(())
    } else {
        Err(std::io::Error::other(format!("/bin/true exited {status}")))
    }
}
