pub mod container_runtime;
mod cpio;
pub mod guest_files;
pub mod kernel;
pub mod libseccomp;
pub mod nvidia;
pub mod pasta;
pub mod rootfs;
pub mod storage;
pub mod vmm_artifacts;

use anyhow::{bail, Context, Result};
use nix::fcntl::{Flock, FlockArg, OFlag};
use std::path::Path;
use tracing::{debug, warn};

/// The user who invoked sudo, resolved from SUDO_USER via passwd.
///
/// `None` when not running as root, when SUDO_USER is unset (a genuine root
/// login, container CI), or when the name does not resolve. Memoized: euid,
/// SUDO_USER, and the passwd entry are process-constant, and the store paths
/// consult this on every entry they create.
pub(crate) fn sudo_invoker() -> Option<&'static nix::unistd::User> {
    static INVOKER: std::sync::OnceLock<Option<nix::unistd::User>> = std::sync::OnceLock::new();
    INVOKER
        .get_or_init(|| {
            if !nix::unistd::Uid::effective().is_root() {
                return None;
            }
            let sudo_user = std::env::var("SUDO_USER").ok()?;
            match nix::unistd::User::from_name(&sudo_user) {
                Ok(Some(user)) => Some(user),
                Ok(None) => {
                    warn!(%sudo_user, "SUDO_USER not found in passwd; store entries stay root-owned");
                    None
                }
                Err(err) => {
                    warn!(%sudo_user, %err, "passwd lookup for SUDO_USER failed; store entries stay root-owned");
                    None
                }
            }
        })
        .as_ref()
}

/// Open a store entry for an ownership hand-back, refusing to follow symlinks.
///
/// The hand-back runs as root inside a user-owned tree, so a path-based chown
/// would follow a symlink the user planted and change the ownership of
/// whatever it points at. Opening with O_NOFOLLOW and chowning the descriptor
/// makes that impossible: a symlink fails the open (ELOOP) and is skipped.
fn open_store_entry_nofollow(path: &Path) -> nix::Result<std::os::fd::OwnedFd> {
    nix::fcntl::open(
        path,
        OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        nix::sys::stat::Mode::empty(),
    )
}

/// Hand a content-addressed store entry back to the user who invoked sudo.
///
/// The stores under assets_dir (kernels, pasta, libseccomp, firecracker,
/// cloud-hypervisor, initrd, rootfs, cache; the list lives in src/paths.rs and in
/// scripts/normalize-store-ownership.sh) belong to the operator; root only
/// writes there on the operator's behalf (`sudo fcvm setup`). Anything root
/// leaves behind blocks the next rootless run from writing: a failed root
/// build left a root-owned firecracker/ directory and 0600 lock file on a CI
/// runner, and every rootless setup on that machine then died with EACCES
/// opening the lock.
///
/// No-op unless running as root with SUDO_USER set. Failure is logged rather
/// than propagated: a store on a fuse-pipe mapped directory (nested runs map
/// the host store into the guest) legitimately refuses chown while everything
/// else works, and a genuinely lost hand-back surfaces at the next rootless
/// write with a clear EACCES rather than silently.
pub(crate) fn give_store_entry_to_invoker(path: &Path) {
    give_store_entry_to(path, sudo_invoker());
}

/// Hand a store entry to `user`, or leave it alone when there is none.
///
/// [`give_store_entry_to_invoker`] passes the sudo invoker. Tests pass a user
/// directly, because this crate's tests never set `SUDO_USER` (see
/// `test_env`).
pub(crate) fn give_store_entry_to(path: &Path, user: Option<&nix::unistd::User>) {
    if user.is_none() {
        return;
    }
    let fd = match open_store_entry_nofollow(path) {
        Ok(fd) => fd,
        Err(err) => {
            warn!(
                path = %path.display(),
                %err,
                "not handing store entry back (symlink or unreadable)"
            );
            return;
        }
    };
    give_store_fd_to(&fd, path, user);
}

/// [`give_store_entry_to`] for an entry already open, which the pmem store hands to the
/// invoker it was opened for before it publishes the entry. `path` names it in the log.
pub(crate) fn give_store_fd_to(
    fd: &impl std::os::fd::AsFd,
    path: &Path,
    user: Option<&nix::unistd::User>,
) {
    let Some(user) = user else {
        return;
    };
    if let Err(err) = nix::unistd::fchown(fd, Some(user.uid), Some(user.gid)) {
        warn!(
            path = %path.display(),
            invoker = %user.name,
            %err,
            "failed to hand store entry back to the invoking user"
        );
    }
}

/// Publish a completed store artifact: atomically rename the staged temp onto
/// the content-addressed final path, then hand it back to the sudo invoker.
///
/// Every store builder stages to a temp name and renames, so an interrupted
/// build never leaves a partial artifact behind; this owns the rename half of
/// that ritual so the ownership hand-back cannot be forgotten at a call site.
pub(crate) async fn publish_store_entry(temp: &Path, dest: &Path, what: &str) -> Result<()> {
    tokio::fs::rename(temp, dest)
        .await
        .with_context(|| format!("renaming {what} into {}", dest.display()))?;
    give_store_entry_to_invoker(dest);
    Ok(())
}

/// A sibling of `final_path` that is unique to this builder, to stage a store entry
/// in before renaming it onto `final_path`.
///
/// The stores are shared across VMs: nested runs `--map` the host store into every
/// L1. The store lock ([`lock_store_dir`]) is a `flock`, and a fuse-pipe mount
/// negotiates no `FUSE_FLOCK_LOCKS`, so each guest kernel grants it locally and two
/// VMs building the same entry both hold it. A temp name shared by builders lets
/// one VM write, remove or rename the other's in-flight file. The name carries a
/// uuid, not a pid, because separate PID namespaces reuse pids. It sits in the
/// final path's directory, so the rename stays on one filesystem and is atomic, and
/// two builders of one content-addressed entry renaming in turn leave a complete
/// entry either way.
pub(crate) fn store_temp_path(final_path: &Path) -> std::path::PathBuf {
    let mut name = final_path
        .file_name()
        .map(|name| name.to_os_string())
        .unwrap_or_default();
    name.push(format!(".{}.tmp", uuid::Uuid::new_v4()));
    final_path.with_file_name(name)
}

/// A store temp ([`store_temp_path`]), file or directory, that is removed when
/// dropped unless it was published.
///
/// A fixed temp name was overwritten by the next build, so a failed build left at
/// most one behind. A unique name is never reused, so every failure path (including
/// a `?` return and a cancelled future) has to remove its own, and dropping the
/// guard does that.
///
/// A SIGKILLed build drops nothing, so the temp is recorded with an owner of its own
/// before it exists (`crate::reclaim`), and the next sweep removes it.
pub(crate) struct StoreTemp {
    path: std::path::PathBuf,
    published: bool,
    owner: Option<crate::reclaim::Owner>,
}

impl StoreTemp {
    /// Name a unique temp beside `final_path` and record it. Nothing is created.
    pub(crate) fn new(final_path: &Path) -> Result<Self> {
        Self::new_in(&crate::reclaim::owner_dir()?, final_path)
    }

    /// [`StoreTemp::new`] with its record in the owner directory `owners`.
    pub(crate) fn new_in(owners: &Path, final_path: &Path) -> Result<Self> {
        Self::new_named_in(owners, &store_temp_path(final_path))
    }

    /// A temp at `path`, a name that nobody else uses, with its record in `owners`.
    pub(crate) fn new_named_in(owners: &Path, path: &Path) -> Result<Self> {
        let path = path.to_path_buf();
        let owner = crate::reclaim::Owner::begin_in(
            owners,
            &format!("store-temp-{}", uuid::Uuid::new_v4().simple()),
        )?;
        owner.record(crate::reclaim::Resource::Temp { path: path.clone() })?;
        Ok(Self {
            path,
            published: false,
            owner: Some(owner),
        })
    }

    /// Delete the record once the temp is published or removed.
    fn discard_record(&mut self) {
        if let Some(owner) = self.owner.take() {
            if let Err(err) = owner.discard() {
                warn!(path = %self.path.display(), err = %format!("{err:#}"), "deleting a store temp's record");
            }
        }
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// A handle a helper that writes the temp inherits, so its record stays live while
    /// the helper runs even if this process is killed (`crate::reclaim::Holder`).
    pub(crate) fn holder(&self) -> Result<crate::reclaim::Holder> {
        self.owner
            .as_ref()
            .context("a published or removed store temp has no owner")?
            .holder()
    }

    /// A command for a helper that writes this temp (curl, tar, mkfs, a build script). It
    /// inherits the temp's owner lock (`holder`), so the record stays live, and no reclaim pass
    /// removes the temp under it, until the helper exits, even when this process is killed
    /// first (#1316).
    pub(crate) fn command(
        &self,
        program: impl AsRef<std::ffi::OsStr>,
    ) -> Result<tokio::process::Command> {
        let mut command = tokio::process::Command::new(program);
        self.holder()?.hold_in(&mut command);
        Ok(command)
    }

    /// Rename the temp onto `dest` and hand it back to the sudo invoker.
    ///
    /// A rename replaces a file or an empty directory atomically, but fails on a
    /// directory that holds entries (ENOTEMPTY or EEXIST). For a content-addressed
    /// directory that means another builder published the same entry first: theirs
    /// is kept, this temp is removed, and the publish succeeds.
    pub(crate) async fn publish(mut self, dest: &Path, what: &str) -> Result<()> {
        match tokio::fs::rename(&self.path, dest).await {
            Ok(()) => {
                self.published = true;
                self.discard_record();
                give_store_entry_to_invoker(dest);
                Ok(())
            }
            Err(err)
                if matches!(err.raw_os_error(), Some(libc::ENOTEMPTY | libc::EEXIST))
                    && dest.is_dir() =>
            {
                tracing::info!(
                    path = %dest.display(),
                    "{what} was published by another builder; keeping it"
                );
                Ok(())
            }
            Err(err) => {
                Err(err).with_context(|| format!("renaming {what} into {}", dest.display()))
            }
        }
    }
}

impl StoreTemp {
    /// Keep the temp under its own name, which is now the published one.
    pub(crate) fn keep(mut self) {
        self.published = true;
        self.discard_record();
    }

    /// Rename the temp onto `dest` without handing the file to the sudo invoker: it keeps
    /// this process's uid, for a file only this user may own, such as root's record of a
    /// stored package's digest.
    pub(crate) fn rename_into(mut self, dest: &Path) -> std::io::Result<()> {
        std::fs::rename(&self.path, dest)?;
        self.published = true;
        self.discard_record();
        Ok(())
    }
}

impl Drop for StoreTemp {
    fn drop(&mut self) {
        if self.published {
            return;
        }
        let removed = match std::fs::symlink_metadata(&self.path) {
            Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(&self.path),
            Ok(_) => std::fs::remove_file(&self.path),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err),
        };
        match removed {
            Ok(()) => self.discard_record(),
            // The record stays, and the next sweep tries again.
            Err(err) => {
                warn!(path = %self.path.display(), %err, "removing an unpublished store temp")
            }
        }
    }
}

/// Run a build child as the user who invoked sudo instead of as root.
///
/// The store builders clone repos and run the operator's toolchains. As root
/// those misbehave: the rustup shim keys its toolchain lookup off $HOME, so it
/// tries to download a whole toolchain into /root/.rustup (observed live), and
/// everything the build writes — checkout, target/, registry cache — lands
/// root-owned. Dropping the child to the invoking user makes the build behave
/// exactly as if the operator ran it themselves; root keeps only the store
/// lock and the install into the shared store.
///
/// The drop is complete: supplementary groups, gid, then uid, in one
/// pre-exec, so the child holds none of root's group privileges. CARGO_HOME
/// and RUSTUP_HOME are cleared so a value inherited from root's environment
/// cannot point the build at root-owned trees.
///
/// No-op unless running as root with a resolvable SUDO_USER.
pub(crate) fn run_build_as_sudo_invoker(
    cmd: &mut tokio::process::Command,
) -> &mut tokio::process::Command {
    let Some(user) = sudo_invoker() else {
        return cmd;
    };
    cmd.env("HOME", &user.dir);
    cmd.env_remove("CARGO_HOME");
    cmd.env_remove("RUSTUP_HOME");
    let uid = user.uid;
    let gid = user.gid;
    unsafe {
        cmd.pre_exec(move || {
            let errno_to_io = |e: nix::errno::Errno| std::io::Error::from_raw_os_error(e as i32);
            nix::unistd::setgroups(&[gid]).map_err(errno_to_io)?;
            nix::unistd::setgid(gid).map_err(errno_to_io)?;
            nix::unistd::setuid(uid).map_err(errno_to_io)?;
            Ok(())
        });
    }
    cmd
}

/// A command whose environment a container engine reads: std's and tokio's `Command`.
pub(crate) trait EngineCommand {
    fn set_env(&mut self, name: &str, value: &str);
}

impl EngineCommand for std::process::Command {
    fn set_env(&mut self, name: &str, value: &str) {
        self.env(name, value);
    }
}

impl EngineCommand for tokio::process::Command {
    fn set_env(&mut self, name: &str, value: &str) {
        self.env(name, value);
    }
}

/// Give the container that `engine` runs the variable `name` = `value`, by name only: `-e
/// <name>` goes into `args` and the value into the engine's own environment, which podman
/// and docker read for a name given without a value. A proxy URL can carry credentials, and
/// an argument is readable by every local user (`/proc/<pid>/cmdline`) and shown by anything
/// that prints the command line.
pub(crate) fn container_env(
    engine: &mut impl EngineCommand,
    args: &mut Vec<String>,
    name: &str,
    value: &str,
) {
    args.extend(["-e".to_string(), name.to_string()]);
    engine.set_env(name, value);
}

/// Create the store directory holding `lock_path` and take an exclusive flock
/// on it.
///
/// Every store builder (kernel, pasta, firecracker, cloud-hypervisor, rootfs,
/// initrd) serializes concurrent builds of the same artifact this way. The
/// directory and lock file are handed back to the sudo invoker immediately on
/// creation, so a root-invoked build that later fails cannot leave entries a
/// rootless run is unable to open.
pub(crate) async fn lock_store_dir(lock_path: &Path, what: &str) -> Result<Flock<std::fs::File>> {
    let dir = lock_path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("store lock {} has no parent", lock_path.display()))?;
    crate::paths::ensure_dir_async(dir)
        .await
        .with_context(|| format!("creating {what} directory"))?;
    give_store_entry_to_invoker(dir);

    use std::os::unix::fs::OpenOptionsExt;
    let lock_fd = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(lock_path)
        .with_context(|| format!("opening {what} lock file"))?;
    give_store_entry_to_invoker(lock_path);

    match Flock::lock(lock_fd, FlockArg::LockExclusiveNonblock) {
        Ok(lock) => Ok(lock),
        Err((lock_fd, nix::errno::Errno::EWOULDBLOCK)) => {
            failpoint::note("lock.wait", lock_path.display());
            Flock::lock(lock_fd, FlockArg::LockExclusive)
                .map_err(|(_, err)| err)
                .with_context(|| format!("acquiring exclusive lock for {what}"))
        }
        Err((_, err)) => Err(err).with_context(|| format!("acquiring exclusive lock for {what}")),
    }
}

/// Delay before the second attempt of an archive download; it doubles for the third.
pub(crate) const ARCHIVE_RETRY_DELAY: std::time::Duration = std::time::Duration::from_secs(2);

/// Download a pinned source archive to `dest` from the first of `urls` that
/// serves bytes with `sha256`. `what` names the archive in the error (pasta,
/// libseccomp). Each URL gets three attempts, `retry_delay` apart (doubling),
/// so one dropped TLS handshake costs a retry, not the setup (#1008). The
/// checksum decides what is built, never the host it came from. The download
/// runs as the sudo invoker, like the build that reads it.
pub(crate) async fn fetch_verified_archive(
    what: &str,
    urls: &[String],
    sha256: &str,
    dest: &Path,
    retry_delay: std::time::Duration,
) -> Result<()> {
    use sha2::{Digest, Sha256};
    let mut failures = Vec::new();
    for url in urls {
        let mut delay = retry_delay;
        for attempt in 1..=3 {
            let download = run_build_as_sudo_invoker(tokio::process::Command::new("curl").args([
                "-fsSL",
                "--connect-timeout",
                "20",
                "--max-time",
                "600",
                "-o",
            ]))
            .arg(dest)
            .arg(url)
            .output()
            .await
            .context("running curl (is curl installed?)")?;
            let outcome = if !download.status.success() {
                format!(
                    "curl {}: {}",
                    download.status,
                    String::from_utf8_lossy(&download.stderr).trim()
                )
            } else {
                let bytes = tokio::fs::read(dest)
                    .await
                    .with_context(|| format!("reading {}", dest.display()))?;
                let got = hex::encode(Sha256::digest(&bytes));
                if got == sha256 {
                    return Ok(());
                }
                format!("sha256 {got}, want {sha256}")
            };
            debug!(what, url, attempt, outcome, "source archive attempt failed");
            failures.push(format!("{url} (attempt {attempt}): {outcome}"));
            let _ = tokio::fs::remove_file(dest).await;
            if attempt < 3 {
                tokio::time::sleep(delay).await;
                delay *= 2;
            }
        }
    }
    bail!(
        "no source served the pinned {what} archive (sha256 {sha256}):\n  {}",
        failures.join("\n  ")
    )
}

pub use kernel::{
    ensure_cloud_hypervisor, ensure_kernel, ensure_profile_firecracker,
    get_configured_firecracker_for_profile, get_firecracker_for_profile, get_kernel_path,
    get_kernel_url_hash, get_profile_firecracker_path, install_host_kernel,
    rebuild_kernel_from_source,
};
pub use libseccomp::{ensure_libseccomp, libseccomp_dir_for_config, LibseccompConfig};
pub use nvidia::{
    ensure_nvidia_driver_image, get_nvidia_driver_image_path, profile_module_type,
    profile_nvidia_driver_image, ModuleType,
};
pub use pasta::{ensure_pasta, get_pasta_for_config};
pub use rootfs::profile_kernel_is_fcvms;
pub use rootfs::{
    configured_profile_firecracker_commit, embedded_profile_firecracker_commit,
    ensure_fc_agent_initrd, ensure_rootfs, firecracker_args_enable_nv2, get_kernel_profile,
    resolve_rootfs_type, KernelProfile,
};
pub use storage::ensure_storage;

#[cfg(test)]
mod store_ownership_tests {
    use super::*;

    #[test]
    fn give_store_entry_is_a_no_op_without_root() {
        // Must never error or alter anything when running unprivileged —
        // this is the path every rootless setup takes.
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("entry");
        std::fs::write(&file, b"x").unwrap();
        let before = std::fs::metadata(&file).unwrap();
        give_store_entry_to_invoker(&file);
        let after = std::fs::metadata(&file).unwrap();
        use std::os::unix::fs::MetadataExt;
        assert_eq!(before.uid(), after.uid());
        assert_eq!(before.gid(), after.gid());
    }

    #[test]
    fn ownership_handback_refuses_symlinks() {
        // A path-based chown would follow a symlink planted in the
        // user-owned store and change the ownership of its target; the
        // hand-back must open the entry itself or skip it.
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("target");
        std::fs::write(&target, b"x").unwrap();
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(open_store_entry_nofollow(&link).is_err());
        assert!(open_store_entry_nofollow(&target).is_ok());
        assert!(open_store_entry_nofollow(tmp.path()).is_ok());
    }

    #[tokio::test]
    async fn lock_store_dir_creates_dir_and_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("firecracker");
        let flock = lock_store_dir(&dir.join("x.lock"), "test store")
            .await
            .unwrap();
        assert!(dir.is_dir());
        assert!(dir.join("x.lock").is_file());
        flock.unlock().map_err(|(_, e)| e).unwrap();
    }

    /// #1316: a helper that writes a store temp holds the temp's owner lock, so a reclaim pass
    /// cannot remove the temp while the helper still writes it, even after setup is killed.
    /// The helper inherits the lock as an open descriptor of the owner's lock file.
    #[tokio::test]
    async fn a_helper_writing_a_store_temp_holds_its_owner_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let owners = tmp.path().join("owners");
        let temp = StoreTemp::new_in(
            &crate::reclaim::owner_dir_in(&owners).unwrap(),
            &tmp.path().join("kernel.bin"),
        )
        .unwrap();
        let mut child = temp
            .command("sleep")
            .unwrap()
            .arg("600")
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let pid = child.id().unwrap();
        let held: Vec<std::path::PathBuf> = std::fs::read_dir(format!("/proc/{pid}/fd"))
            .unwrap()
            .filter_map(|fd| std::fs::read_link(fd.ok()?.path()).ok())
            .filter(|target| target.starts_with(&owners))
            .collect();
        child.kill().await.unwrap();
        assert!(
            held.len() == 1 && held[0].extension().is_some_and(|e| e == "lock"),
            "the helper holds {held:?} of the owner directory, not its owner's lock file"
        );
    }

    /// #1316: setup spawns every helper that writes a store temp through
    /// `StoreTemp::command`, so it holds the temp's owner lock. A function that makes a temp
    /// and spawns a plain command is either a new writer that needs it or belongs in the
    /// list below with the reason it does not.
    #[test]
    fn helpers_of_functions_that_make_store_temps_hold_their_locks() {
        // git and cargo build a checkout of their own; the temp is written by a copy here.
        const NOT_WRITERS: &[&str] = &["ensure_cloud_hypervisor"];
        for (file, source) in [
            ("src/setup/kernel.rs", include_str!("kernel.rs")),
            ("src/setup/rootfs.rs", include_str!("rootfs.rs")),
        ] {
            let source = &source[..source
                .find("\n#[cfg(test)]\nmod tests")
                .unwrap_or(source.len())];
            let mut rest = source;
            while let Some(at) = rest.find("fn ") {
                let after = &rest[at + 3..];
                let name: String = after
                    .chars()
                    .take_while(|c| c.is_alphanumeric() || *c == '_')
                    .collect();
                let Some(open) = after.find('{') else { break };
                if after[..open].contains(';') {
                    rest = &after[after.find(';').unwrap()..];
                    continue;
                }
                let mut depth = 0;
                let mut end = open;
                for (i, c) in after[open..].char_indices() {
                    match c {
                        '{' => depth += 1,
                        '}' => {
                            depth -= 1;
                            if depth == 0 {
                                end = open + i;
                                break;
                            }
                        }
                        _ => {}
                    }
                }
                let body = &after[open..end];
                if body.contains("StoreTemp::new(") && !NOT_WRITERS.contains(&name.as_str()) {
                    assert!(
                        !body.contains("Command::new("),
                        "{file} {name} makes a store temp and spawns a helper without its lock"
                    );
                }
                rest = &after[end..];
            }
        }
    }

    #[test]
    fn store_temps_are_unique_uuid_keyed_siblings() {
        let final_path = Path::new("/store/rootfs/layer2-abc.raw");
        let a = store_temp_path(final_path);
        let b = store_temp_path(final_path);
        assert_ne!(a, b, "two builders of one entry must not share a temp");
        for temp in [&a, &b] {
            assert_eq!(temp.parent(), final_path.parent(), "{}", temp.display());
            let name = temp.file_name().unwrap().to_str().unwrap();
            let key = name
                .strip_prefix("layer2-abc.raw.")
                .and_then(|rest| rest.strip_suffix(".tmp"))
                .unwrap_or_else(|| panic!("unexpected temp name {name}"));
            // A uuid, not the pid: separate PID namespaces reuse pids.
            uuid::Uuid::parse_str(key)
                .unwrap_or_else(|e| panic!("temp key {key} is not a uuid: {e}"));
        }
    }

    #[tokio::test]
    async fn an_unpublished_store_temp_is_removed_on_drop() {
        let tmp = tempfile::tempdir().unwrap();
        let records = tempfile::tempdir().unwrap();
        let owners = crate::reclaim::owner_dir_in(records.path()).unwrap();
        let file = StoreTemp::new_in(&owners, &tmp.path().join("kernel.bin")).unwrap();
        std::fs::write(file.path(), b"partial").unwrap();
        let dir = StoreTemp::new_in(&owners, &tmp.path().join("packages-abc")).unwrap();
        std::fs::create_dir_all(dir.path().join("nested")).unwrap();
        std::fs::write(dir.path().join("nested/a.deb"), b"x").unwrap();
        let never_created = StoreTemp::new_in(&owners, &tmp.path().join("missing")).unwrap();
        let paths = [file.path().to_path_buf(), dir.path().to_path_buf()];
        drop((file, dir, never_created));
        for path in paths {
            assert!(!path.exists(), "{} was left behind", path.display());
        }
        let left: Vec<_> = std::fs::read_dir(tmp.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert!(left.is_empty(), "{left:?}");
        assert_eq!(
            crate::reclaim::record_files(&owners).len(),
            0,
            "the temps' records were left"
        );
    }

    #[tokio::test]
    async fn store_temp_publish_renames_into_place() {
        let tmp = tempfile::tempdir().unwrap();
        let records = tempfile::tempdir().unwrap();
        let owners = crate::reclaim::owner_dir_in(records.path()).unwrap();
        let dest = tmp.path().join("artifact.bin");
        std::fs::write(&dest, b"old").unwrap();
        let temp = StoreTemp::new_in(&owners, &dest).unwrap();
        let staged = temp.path().to_path_buf();
        std::fs::write(&staged, b"new").unwrap();
        temp.publish(&dest, "test artifact").await.unwrap();
        assert!(!staged.exists());
        assert_eq!(std::fs::read(&dest).unwrap(), b"new");
    }

    /// Two builders in different kernels download the same package set into their
    /// own temps and publish them in turn: the second finds the first's directory
    /// in place, keeps it, and removes its own temp.
    #[tokio::test]
    async fn two_builders_publish_one_directory_entry() {
        let tmp = tempfile::tempdir().unwrap();
        let records = tempfile::tempdir().unwrap();
        let owners = crate::reclaim::owner_dir_in(records.path()).unwrap();
        let dest = tmp.path().join("packages-abc");
        let first = StoreTemp::new_in(&owners, &dest).unwrap();
        let second = StoreTemp::new_in(&owners, &dest).unwrap();
        for (temp, body) in [(&first, b"first"), (&second, b"other")] {
            std::fs::create_dir_all(temp.path()).unwrap();
            std::fs::write(temp.path().join("a.deb"), body).unwrap();
        }
        let second_path = second.path().to_path_buf();
        first.publish(&dest, "packages").await.unwrap();
        second.publish(&dest, "packages").await.unwrap();
        assert_eq!(std::fs::read(dest.join("a.deb")).unwrap(), b"first");
        assert!(
            !second_path.exists(),
            "the losing builder's temp was left behind"
        );
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 1);
        assert_eq!(
            crate::reclaim::record_files(&owners).len(),
            0,
            "records were left"
        );
    }

    #[tokio::test]
    async fn publish_store_entry_renames_into_place() {
        let tmp = tempfile::tempdir().unwrap();
        let staged = tmp.path().join("artifact.tmp");
        std::fs::write(&staged, b"bytes").unwrap();
        let dest = tmp.path().join("artifact.bin");
        publish_store_entry(&staged, &dest, "test artifact")
            .await
            .unwrap();
        assert!(!staged.exists());
        assert_eq!(std::fs::read(&dest).unwrap(), b"bytes");
    }
}

#[cfg(test)]
mod archive_tests {
    use super::*;
    use sha2::{Digest, Sha256};

    /// One archive, two sources: the first does not answer (or serves other
    /// bytes) and the second serves the pinned archive. The fetch takes the
    /// second, and fails only when no source serves the pinned bytes (#1008).
    #[tokio::test]
    async fn a_source_archive_falls_through_to_the_next_source() {
        let dir = tempfile::tempdir().unwrap();
        let good = dir.path().join("good.tar.xz");
        let other = dir.path().join("other.tar.xz");
        std::fs::write(&good, b"the pinned archive").unwrap();
        std::fs::write(&other, b"some other archive").unwrap();
        let sha = hex::encode(Sha256::digest(b"the pinned archive"));
        let url = |path: &Path| format!("file://{}", path.display());
        let absent = url(&dir.path().join("absent.tar.xz"));
        let dest = dir.path().join("dest.tar.xz");
        let no_wait = std::time::Duration::ZERO;

        for first in [absent.clone(), url(&other)] {
            fetch_verified_archive("pasta", &[first.clone(), url(&good)], &sha, &dest, no_wait)
                .await
                .unwrap_or_else(|e| panic!("{first} then the pinned archive: {e:#}"));
            assert_eq!(std::fs::read(&dest).unwrap(), b"the pinned archive");
        }

        let err = fetch_verified_archive(
            "pasta",
            &[absent.clone(), url(&other)],
            &sha,
            &dest,
            no_wait,
        )
        .await
        .expect_err("no source served the pinned archive");
        let text = format!("{err:#}");
        assert!(
            text.contains(&absent) && text.contains("other.tar.xz") && text.contains("pasta"),
            "{text}"
        );
        assert!(
            !dest.exists(),
            "a rejected download was left at {}",
            dest.display()
        );
    }
}

#[cfg(test)]
mod container_env_tests {
    const PROXY: &str = "http://agent:s3cret@tunnel.example:3128";

    /// `container_env` puts the name on the engine's command line and the value, a proxy URL
    /// with credentials here, in the engine's environment only.
    #[test]
    fn container_env_keeps_the_value_off_the_command_line() {
        let mut engine = std::process::Command::new("podman");
        let mut args = vec!["run".to_string()];
        super::container_env(&mut engine, &mut args, "https_proxy", PROXY);
        assert_eq!(args, ["run", "-e", "https_proxy"]);
        assert!(
            engine
                .get_envs()
                .any(|(name, value)| name == "https_proxy"
                    && value == Some(std::ffi::OsStr::new(PROXY))),
            "the engine's environment has no https_proxy"
        );
    }

    /// Every caller in setup that gives a container a variable goes through `container_env`:
    /// the package download, its test, and the container runtime build driver, which does the
    /// same in shell. A `-e` with `name=value` puts the value, a proxy URL's credentials
    /// included, on the engine's command line. The driver's own run is checked in
    /// `the_build_driver_hands_the_host_proxy_to_the_builder`.
    #[test]
    fn setup_gives_containers_their_environment_by_name_only() {
        for (file, source) in [
            ("src/setup/rootfs.rs", include_str!("rootfs.rs")),
            (
                "src/setup/container_runtime.rs",
                include_str!("container_runtime.rs"),
            ),
        ] {
            for (n, line) in source.lines().enumerate() {
                assert!(
                    !line.contains(concat!("format!(\"{name}", "={value}\")")),
                    "{file}:{} passes a container variable with its value: {line}",
                    n + 1
                );
            }
            let loops = source
                .matches("for (name, value) in &transport.env")
                .count();
            let helper = source.matches("container_env(&mut").count();
            assert_eq!(
                loops, helper,
                "{file}: a transport.env loop does not use container_env"
            );
        }
        let driver = include_str!("../../scripts/container-runtime-build.sh");
        assert!(
            !driver.contains("-e \"$var="),
            "the runtime build driver passes a container variable with its value"
        );
    }
}
