//! Gives the container of a restored clone the guest's name servers.
//!
//! podman copies the guest's `/etc/resolv.conf` into a file of the container's when the
//! container starts. A restore rewrites the guest's own file with the restoring host's
//! servers ([`crate::network::apply_restore_dns`]), and the container kept those of the
//! host that made the snapshot.
//!
//! The container's file is replaced only when podman made it and it holds a list that the
//! guest itself had: the one it had until this restore, or the one it booted with, which
//! the container still has when an fc-agent that left it alone restored it before. A
//! container with a file of its own mounted there, or with other servers in podman's file,
//! was given them on purpose and keeps them.

use crate::network::GuestResolvers;
use anyhow::{bail, Context, Result};
use std::fs::File;
use std::io::{ErrorKind, Read};
use std::os::fd::FromRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

/// The most read of any of the files here.
const LIMIT: u64 = 8 * 1024 * 1024;

/// Replace the container's name servers with the guest's, where the module's rule allows.
/// Nothing is done before the container exists: podman gives it the guest's file then.
pub fn follow_guest(guest: &GuestResolvers) -> Result<()> {
    let Some(runtime) = crate::container::container_runtime() else {
        return Ok(());
    };
    let id = match crate::container::captured_container_id() {
        Some(id) => id.to_string(),
        None => match read(&runtime.id_file)? {
            Some((_, id)) => id.trim().to_string(),
            None => return Ok(()),
        },
    };
    if !crate::container::is_container_id(&id) {
        bail!("the recorded id of fcvm-container is not a container id");
    }
    replace(&runtime.crun_root, &id, guest)
}

/// [`follow_guest`] for container `id`, whose state crun keeps under `crun_root`.
fn replace(crun_root: &Path, id: &str, guest: &GuestResolvers) -> Result<()> {
    // Absent when the container is not running: podman makes the file anew at its start.
    let Some((_, config)) = read(&crun_root.join(id).join("config.json"))? else {
        return Ok(());
    };
    let Some(path) = podmans_resolv_conf(&config, id)? else {
        eprintln!("[fc-agent] the container has a resolv.conf of its own and keeps it");
        return Ok(());
    };
    let Some((file, current)) = read(&path)? else {
        return Ok(());
    };
    if current == guest.now {
        return Ok(());
    }
    if !came_from_the_guest(&current, guest) {
        eprintln!("[fc-agent] the container was given name servers of its own and keeps them");
        return Ok(());
    }
    // The file stays the same one, because it is mounted into the container. One write,
    // padded to the old length, so that no reader finds it empty or cut off.
    let padding = "\n".repeat(current.len().saturating_sub(guest.now.len()));
    file.write_all_at(format!("{}{padding}", guest.now).as_bytes(), 0)
        .and_then(|()| file.set_len(guest.now.len() as u64))
        .with_context(|| format!("writing {}", path.display()))?;
    eprintln!(
        "[fc-agent] wrote the container's resolv.conf: {}",
        guest.now.trim().replace('\n', " ; ")
    );
    Ok(())
}

/// The file podman made for the container's `/etc/resolv.conf`, from the config crun holds
/// for the container. None when something else is mounted there, or nothing.
fn podmans_resolv_conf(config: &str, id: &str) -> Result<Option<PathBuf>> {
    let config: serde_json::Value =
        serde_json::from_str(config).context("parsing the container's config.json")?;
    let source = config
        .get("mounts")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        // The last mount at a path is the one the container sees.
        .rfind(|mount| {
            mount
                .get("destination")
                .is_some_and(|d| d == "/etc/resolv.conf")
        })
        .and_then(|mount| mount.get("source")?.as_str());
    let made_by_podman = format!("/{id}/userdata/resolv.conf");
    Ok(source
        .filter(|source| source.ends_with(&made_by_podman))
        .map(PathBuf::from))
}

/// Whether the container's file says what a list says that the guest had before this
/// restore.
fn came_from_the_guest(container: &str, guest: &GuestResolvers) -> bool {
    [&guest.before, &guest.booted]
        .into_iter()
        .flatten()
        .any(|list| settings(list) == settings(container))
}

/// What a resolv.conf sets: the servers, the search domains and the options. podman writes
/// the lines in an order of its own and drops comments, so the files are not compared as
/// text.
fn settings(body: &str) -> [Vec<&str>; 3] {
    let (mut servers, mut search, mut options) = (Vec::new(), Vec::new(), Vec::new());
    for line in body.lines() {
        let mut words = line.split_whitespace();
        match words.next() {
            Some("nameserver") => servers.extend(words.next()),
            // The last of these two lines is the one in force.
            Some("search") => search = words.collect(),
            Some("domain") => search = words.take(1).collect(),
            Some("options") => options.extend(words),
            _ => {}
        }
    }
    [servers, search, options]
}

/// Open `path` for reading and writing, and read it. None when there is no file that
/// podman can have made.
///
/// A container user's podman keeps these files where that user can write, and the file
/// podman mounts can belong to a subordinate uid, so only root can write it. No symbolic
/// link is followed anywhere in the path and only a regular file is read, so the user
/// cannot lead the agent to another file. What else stands there is the user's own, and
/// is left as it is: it must not keep the VM from being restored.
fn read(path: &Path) -> Result<Option<(File, String)>> {
    let left = |what: &str| {
        let path = path.display();
        eprintln!("[fc-agent] {path} is {what} and is left as it is");
        Ok(None)
    };
    let file = match open_without_links(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) if error.raw_os_error() == Some(libc::ELOOP) => {
            return left("reached through a symbolic link")
        }
        // A directory and a socket cannot be opened for writing.
        Err(error) if matches!(error.raw_os_error(), Some(libc::EISDIR | libc::ENXIO)) => {
            return left("no regular file")
        }
        Err(error) => return Err(error).with_context(|| format!("opening {}", path.display())),
    };
    let what = || format!("reading {}", path.display());
    if !file.metadata().with_context(what)?.is_file() {
        return left("no regular file");
    }
    let mut body = Vec::new();
    (&file)
        .take(LIMIT)
        .read_to_end(&mut body)
        .with_context(what)?;
    if body.len() as u64 == LIMIT {
        return left("too large");
    }
    match String::from_utf8(body) {
        Ok(body) => Ok(Some((file, body))),
        Err(_) => left("no text"),
    }
}

fn open_without_links(path: &Path) -> std::io::Result<File> {
    let path = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: open_how is plain data, and all zeroes is a valid value of it.
    let mut how: libc::open_how = unsafe { std::mem::zeroed() };
    // Not blocking, because opening a FIFO would wait for its other end.
    how.flags = (libc::O_RDWR | libc::O_CLOEXEC | libc::O_NONBLOCK) as u64;
    how.resolve = libc::RESOLVE_NO_SYMLINKS as _;
    // SAFETY: the path is NUL-terminated, and `how` is a valid open_how of the given size.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            libc::AT_FDCWD,
            path.as_ptr(),
            &how,
            std::mem::size_of::<libc::open_how>(),
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: the kernel just returned this descriptor, and nothing else owns it.
    Ok(unsafe { File::from_raw_fd(fd as _) })
}

#[cfg(test)]
mod tests {
    use super::*;

    const BAKED: &str = "search a.example\nnameserver 169.254.1.1\nnameserver 2001:db8::a\n";
    const HERE: &str = "nameserver 2001:db8::b\n";

    struct Container {
        dir: tempfile::TempDir,
        id: String,
        resolv_conf: PathBuf,
    }

    /// A container as podman and crun leave it, with `body` in podman's resolv.conf and
    /// `mounted` (or podman's file) at `/etc/resolv.conf`.
    fn container(body: &str, mounted: Option<&str>) -> Container {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let id = "ab".repeat(32);
        let userdata = root.join("overlay-containers").join(&id).join("userdata");
        let resolv_conf = userdata.join("resolv.conf");
        std::fs::create_dir_all(&userdata).unwrap();
        std::fs::write(&resolv_conf, body).unwrap();
        let source = mounted.unwrap_or(resolv_conf.to_str().unwrap());
        let config = serde_json::json!({"mounts": [
            {"destination": "/proc", "source": "proc"},
            {"destination": "/etc/resolv.conf", "source": source},
        ]});
        std::fs::create_dir_all(root.join(&id)).unwrap();
        std::fs::write(root.join(&id).join("config.json"), config.to_string()).unwrap();
        Container {
            dir,
            id,
            resolv_conf,
        }
    }

    impl Container {
        /// The container's file after a restore of a guest that had `before`, booted with
        /// `booted` and now has [`HERE`].
        fn restored(&self, before: &str, booted: &str) -> String {
            let guest = GuestResolvers {
                before: Some(before.to_string()),
                booted: Some(booted.to_string()),
                now: HERE.to_string(),
            };
            let root = self.dir.path().canonicalize().unwrap();
            replace(&root, &self.id, &guest).unwrap();
            std::fs::read_to_string(&self.resolv_conf).unwrap()
        }
    }

    #[test]
    fn a_container_with_the_guests_name_servers_gets_the_new_ones() {
        // podman's copy: another order of the lines, and no comment.
        let guests =
            "# a comment\nnameserver 169.254.1.1\nnameserver 2001:db8::a\nsearch a.example\n";
        let container_ = container(BAKED, None);
        let mounted = File::open(&container_.resolv_conf).unwrap();
        assert_eq!(container_.restored(guests, guests), HERE);
        // The container sees it: the file is the one that is mounted.
        let mut seen = String::new();
        (&mounted).read_to_string(&mut seen).unwrap();
        assert_eq!(seen, HERE);
        // Restored before by an fc-agent that changed the guest's file alone.
        let other = "nameserver 2001:db8::c\n";
        assert_eq!(container(BAKED, None).restored(other, BAKED), HERE);
        // A second restore on the same host finds nothing to do.
        assert_eq!(container(HERE, None).restored(HERE, BAKED), HERE);
    }

    #[test]
    fn a_container_that_was_given_its_name_servers_keeps_them() {
        for own in [
            "nameserver 2001:db8::53\n",
            // One of the guest's two, and the guest's two with another search domain.
            "search a.example\nnameserver 2001:db8::a\n",
            "search b.example\nnameserver 169.254.1.1\nnameserver 2001:db8::a\n",
            // The guest's lines, and one that sets another domain or an option.
            "search a.example\nnameserver 169.254.1.1\nnameserver 2001:db8::a\ndomain b.example\n",
            "search a.example\nnameserver 169.254.1.1\nnameserver 2001:db8::a\noptions ndots:5\n",
        ] {
            assert_eq!(container(own, None).restored(BAKED, BAKED), own);
        }
        // A file of the workload's mounted there, whatever podman's own holds.
        let mounted = container(BAKED, Some("/data/resolv.conf"));
        assert_eq!(mounted.restored(BAKED, BAKED), BAKED);
    }

    /// The container's user can put anything where podman keeps its file. The restore goes
    /// on, and neither that nor what a link leads to is written.
    #[test]
    fn what_the_user_put_in_podmans_place_is_left_as_it_is() {
        let restore = |container: &Container| {
            let guest = GuestResolvers {
                before: Some(BAKED.to_string()),
                booted: None,
                now: HERE.to_string(),
            };
            let root = container.dir.path().canonicalize().unwrap();
            replace(&root, &container.id, &guest).unwrap();
        };
        // A link to a file with the guest's own list, in place of the file and of its folder.
        let linked = container(BAKED, None);
        let secret = linked.dir.path().join("secret");
        std::fs::create_dir(&secret).unwrap();
        std::fs::write(secret.join("resolv.conf"), BAKED).unwrap();
        std::fs::remove_file(&linked.resolv_conf).unwrap();
        std::os::unix::fs::symlink(secret.join("resolv.conf"), &linked.resolv_conf).unwrap();
        restore(&linked);
        let userdata = linked.resolv_conf.parent().unwrap();
        std::fs::remove_dir_all(userdata).unwrap();
        std::os::unix::fs::symlink(&secret, userdata).unwrap();
        restore(&linked);
        let kept = std::fs::read_to_string(secret.join("resolv.conf")).unwrap();
        assert_eq!(kept, BAKED);

        let fifo = container(BAKED, None);
        std::fs::remove_file(&fifo.resolv_conf).unwrap();
        nix::unistd::mkfifo(&fifo.resolv_conf, nix::sys::stat::Mode::S_IRWXU).unwrap();
        restore(&fifo);

        let directory = container(BAKED, None);
        std::fs::remove_file(&directory.resolv_conf).unwrap();
        std::fs::create_dir(&directory.resolv_conf).unwrap();
        restore(&directory);

        let binary = container(BAKED, None);
        std::fs::write(&binary.resolv_conf, b"nameserver \xff\n").unwrap();
        restore(&binary);
        assert_eq!(
            std::fs::read(&binary.resolv_conf).unwrap(),
            b"nameserver \xff\n"
        );
    }

    #[test]
    fn a_container_that_does_not_run_is_left_alone() {
        let container_ = container(BAKED, None);
        let root = container_.dir.path().canonicalize().unwrap();
        std::fs::remove_file(root.join(&container_.id).join("config.json")).unwrap();
        assert_eq!(container_.restored(BAKED, BAKED), BAKED);
    }
}
