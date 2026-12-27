//! What a clone and the pool say to each other, over a `SOCK_SEQPACKET` connection.
//!
//! The clone sends one [`Claim`]. The pool answers with one [`Reply`]; an `ok` carries
//! four descriptors, in this order: the namespace's user namespace, its network namespace,
//! the clone's channel to the namespace's holder, and the queue the namespace's TAP is
//! attached by. After that the connection carries
//! nothing: it is the lease, and it ends when every process holding it has exited.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use vmm_sys_util::sock_ctrl_msg::ScmSocket;

/// The VMM's TAP in every pooled namespace. A namespace is not made for one VM, so the name
/// cannot carry a VM's id.
pub const TAP: &str = "tap-pool";

/// The longest message either side sends.
pub const MAX_MESSAGE: usize = 4096;

/// Descriptors an `ok` reply carries.
pub const GRANT_FDS: usize = 4;
const _: () = assert!(GRANT_FDS <= crate::network::netns_agent::MAX_PACKET_FDS);

/// The area of the runtime directory that holds each user's pool directory.
const AREA: &str = "netpool";

/// Names a pool apart from the user's shared one: a pool started with it serves only clones
/// started with it. `fcvm serve` gives its pool and its sandboxes one, so that the end of one
/// server's pool never takes another's sandboxes with it.
pub const NAME_ENV: &str = "FCVM_NETPOOL_NAME";

/// The directory of a pool's namespaces in the pool's own. A starting pool removes it.
pub const SLOTS_DIR: &str = "slots";

/// `dir`, or the directory in it of the pool `name`, made if it is missing. Nobody else can
/// make or replace it: `dir` is this user's alone.
fn named(dir: PathBuf, name: Option<&str>) -> Result<PathBuf> {
    let Some(name) = name.filter(|name| !name.is_empty()) else {
        return Ok(dir);
    };
    anyhow::ensure!(
        name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'),
        "{NAME_ENV}={name:?}: a pool's name is letters, digits and dashes"
    );
    anyhow::ensure!(
        name != SLOTS_DIR,
        "{NAME_ENV}={name:?}: the shared pool keeps its namespaces in a directory of that name"
    );
    let dir = dir.join(name);
    match std::fs::create_dir(&dir) {
        Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => {
            Err(error).with_context(|| format!("creating {}", dir.display()))
        }
        _ => Ok(dir),
    }
}

/// This user's pool directory, `<runtime_dir>/netpool/<user>/` (or [`NAME_ENV`]'s in it), made if it is missing: mode
/// 0700 and refused when anyone else can write it, like the owner records' directory. Root
/// and a user share a data directory and never a pool: their namespaces map different ids.
///
/// In the runtime directory (`crate::runtime_dir`), not on the store: the socket and the
/// lock are objects of the pool process, and a clone's claim is a lookup there.
pub fn dir() -> Result<PathBuf> {
    crate::paths::bind_runtime_dir(crate::runtime_dir::Access::Write)?;
    let dir = crate::reclaim::owner_dir_under(&crate::paths::runtime_dir(), AREA)?;
    named(dir, std::env::var(NAME_ENV).ok().as_deref())
}

/// The pool directory if some user's pool has ever run for this data directory since the
/// host booted, without making anything: a clone on a host with no pool pays one `stat`.
pub fn existing_dir() -> Result<Option<PathBuf>> {
    if !crate::paths::bind_runtime_dir(crate::runtime_dir::Access::Read)? {
        return Ok(None);
    }
    let runtime_dir = crate::paths::runtime_dir();
    match std::fs::symlink_metadata(runtime_dir.join(AREA)) {
        Ok(_) => dir().map(Some),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => {
            Err(error).with_context(|| format!("looking for {AREA} in the runtime directory"))
        }
    }
}

pub fn socket_path(dir: &Path) -> PathBuf {
    dir.join("pool.sock")
}

pub fn lock_path(dir: &Path) -> PathBuf {
    dir.join("pool.lock")
}

/// What a client asks of the pool, one request per connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "request", rename_all = "snake_case")]
pub enum Request {
    /// A clone's request for a namespace.
    Claim {
        /// What the clone's namespace must be like
        /// ([`crate::network::PastaNetwork::pool_key`]). The pool lends a namespace only
        /// to a clone whose key is its own.
        key: String,
    },
    /// What the pool holds and has done so far.
    Stats,
}

/// The pool's namespaces by state, and its counters since it started.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Stats {
    /// Slots with nothing built (`fcvm netpool serve --ready`).
    pub idle: usize,
    pub building: usize,
    pub ready: usize,
    pub leased: usize,
    pub resetting: usize,
    pub destroying: usize,
    /// Claims waiting for a namespace that is being reset.
    pub waiting: usize,
    /// Namespaces built, first builds and replacements.
    pub builds: u64,
    /// Namespaces destroyed.
    pub destroys: u64,
    /// Claims answered with a namespace, and of those with a recycled one (generation 2
    /// or more).
    pub grants: u64,
    pub recycled_grants: u64,
    /// Of the grants, those whose claim waited for the namespace's reset.
    pub waited_grants: u64,
    /// Claims answered with no namespace.
    pub misses: u64,
    /// Resets that ended with a matching fingerprint.
    pub resets: u64,
    /// How long those resets took, from the lease's end to the namespace being ready: the
    /// sum in microseconds (saturating at `u64::MAX`), and a histogram whose bucket `i`
    /// counts the resets that took from 2^i to 2^(i+1) microseconds (the last bucket takes
    /// everything longer).
    pub reset_us_total: u64,
    pub reset_us_log2: [u64; RESET_BUCKETS],
}

/// Buckets of [`Stats::reset_us_log2`]: up to 2^24 microseconds, 16.8 s.
pub const RESET_BUCKETS: usize = 24;

impl Stats {
    /// Count one reset that took `micros`.
    pub fn record_reset(&mut self, micros: u64) {
        self.resets += 1;
        self.reset_us_total = self.reset_us_total.saturating_add(micros);
        let bucket = (63 - micros.max(1).leading_zeros() as usize).min(RESET_BUCKETS - 1);
        self.reset_us_log2[bucket] += 1;
    }

    /// The upper edge, in microseconds, of the bucket the `quantile` (0 to 1) of the resets
    /// falls in, or `None` before the first reset.
    pub fn reset_us_quantile(&self, quantile: f64) -> Option<u64> {
        let wanted = (self.resets as f64 * quantile).ceil().max(1.0) as u64;
        let mut seen = 0;
        for (bucket, &count) in self.reset_us_log2.iter().enumerate() {
            seen += count;
            if count > 0 && seen >= wanted {
                return Some(1u64 << (bucket + 1));
            }
        }
        None
    }
}

/// The namespace a claim was answered with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Grant {
    /// The namespace's holder. It is the pool's process, not the clone's.
    pub holder_pid: u32,
    /// The VMM's TAP in the namespace.
    pub tap: String,
    /// How many leases the namespace has had, this one included.
    pub generation: u64,
    /// The pool's number for the namespace.
    pub slot: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reply", rename_all = "snake_case")]
pub enum Reply {
    Ok(Grant),
    /// The pool has nothing for this claim; the clone builds its own namespace.
    Miss {
        reason: String,
    },
    /// Boxed: the counters are several times the size of the other replies.
    Stats(Box<Stats>),
}

/// Register `socket` with the runtime, for waiting until it is readable or writable.
pub fn watch(socket: UnixStream) -> std::io::Result<tokio::io::unix::AsyncFd<UnixStream>> {
    // SAFETY: the `AsyncFd` owns the socket, which closes only on drop or when it is taken
    // back out whole (`into_inner`), and nothing replaces it through `get_mut`.
    unsafe { tokio::io::unix::AsyncFd::register(socket) }.map_err(std::io::Error::from)
}

/// Send `message` and `fds` as one packet.
pub fn send(socket: &UnixStream, message: &[u8], fds: &[RawFd]) -> std::io::Result<()> {
    socket
        .send_with_fds(&[message], fds)
        .map(drop)
        .map_err(|error| std::io::Error::from_raw_os_error(error.errno()))
}

/// One packet and the descriptors that came with it, each close-on-exec, or `None` at
/// end-of-file ([`crate::network::netns_agent::receive_packet`]).
///
/// A read of no bytes is end-of-file only when the peer has hung up. A peer can also send
/// a packet of no bytes, which reads the same; taken for end-of-file it would end a lease
/// whose holder is running. It is a malformed packet (`InvalidData`).
pub fn receive(socket: &UnixStream) -> std::io::Result<Option<(Vec<u8>, Vec<OwnedFd>)>> {
    let mut buffer = [0u8; MAX_MESSAGE];
    let (len, fds) = crate::network::netns_agent::receive_packet(socket, &mut buffer)?;
    if len == 0 && fds.is_empty() {
        let mut poll = libc::pollfd {
            fd: socket.as_raw_fd(),
            events: libc::POLLRDHUP,
            revents: 0,
        };
        // SAFETY: `poll` is one valid pollfd for the whole call, which does not wait.
        if unsafe { libc::poll(&mut poll, 1, 0) } < 0 {
            return Err(std::io::Error::last_os_error());
        }
        if poll.revents & (libc::POLLHUP | libc::POLLRDHUP | libc::POLLERR) != 0 {
            return Ok(None);
        }
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "an empty packet",
        ));
    }
    Ok(Some((buffer[..len].to_vec(), fds)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_named_pool_has_a_directory_of_its_own() {
        let user = tempfile::tempdir().unwrap();
        let dir = |name| named(user.path().to_path_buf(), name);
        assert_eq!(dir(None).unwrap(), user.path());
        assert_eq!(dir(Some("")).unwrap(), user.path());
        for _ in 0..2 {
            let own = dir(Some("serve-8090")).unwrap();
            assert_eq!(own, user.path().join("serve-8090"));
            assert!(own.is_dir());
        }
        for bad in ["..", "a/b", "slots/0", "a.b", "slots"] {
            assert!(dir(Some(bad)).is_err(), "{bad}");
        }
    }

    /// A packet of no bytes is not the end of the connection: only a peer that hung up
    /// is.
    #[test]
    fn an_empty_packet_is_not_end_of_file() {
        let (a, b) = crate::network::netns_agent::channel().unwrap();
        send(&a, b"", &[]).unwrap();
        let malformed = receive(&b).unwrap_err();
        assert_eq!(malformed.kind(), std::io::ErrorKind::InvalidData);
        send(&a, b"next", &[]).unwrap();
        assert_eq!(receive(&b).unwrap().unwrap().0, b"next");
        drop(a);
        assert!(receive(&b).unwrap().is_none());
    }

    #[test]
    fn resets_are_counted_in_power_of_two_buckets() {
        let mut stats = Stats::default();
        assert_eq!(stats.reset_us_quantile(0.99), None);
        for micros in [900, 1000, 1100, 3000, 70_000] {
            stats.record_reset(micros);
        }
        assert_eq!((stats.resets, stats.reset_us_total), (5, 76_000));
        assert_eq!(stats.reset_us_log2[9], 2, "512 to 1023");
        assert_eq!(stats.reset_us_log2[10], 1, "1024 to 2047");
        assert_eq!(stats.reset_us_quantile(0.5), Some(2048));
        assert_eq!(stats.reset_us_quantile(0.99), Some(131_072));
        stats.record_reset(u64::MAX);
        assert_eq!(stats.reset_us_log2[RESET_BUCKETS - 1], 1);
        assert_eq!(
            stats.reset_us_total,
            u64::MAX,
            "the total saturates rather than wrapping"
        );
    }

    #[test]
    fn replies_round_trip_as_tagged_json() {
        let grant = Reply::Ok(Grant {
            holder_pid: 7,
            tap: TAP.into(),
            generation: 2,
            slot: 3,
        });
        let text = serde_json::to_string(&grant).unwrap();
        assert_eq!(
            text,
            r#"{"reply":"ok","holder_pid":7,"tap":"tap-pool","generation":2,"slot":3}"#
        );
        assert_eq!(serde_json::from_str::<Reply>(&text).unwrap(), grant);
        let miss = Reply::Miss {
            reason: "no free namespace".into(),
        };
        assert_eq!(
            serde_json::from_str::<Reply>(&serde_json::to_string(&miss).unwrap()).unwrap(),
            miss
        );
    }

    /// A packet's descriptors arrive with it, close-on-exec, and a closed peer reads as
    /// end-of-file.
    #[test]
    fn a_packet_carries_its_descriptors() {
        let (a, b) = crate::network::netns_agent::channel().unwrap();
        let files: Vec<std::fs::File> = (0..GRANT_FDS)
            .map(|_| std::fs::File::open("/dev/null").unwrap())
            .collect();
        let raw: Vec<RawFd> = files.iter().map(|f| f.as_raw_fd()).collect();
        send(&a, b"hello", &raw).unwrap();
        let (message, fds) = receive(&b).unwrap().unwrap();
        assert_eq!(message, b"hello");
        assert_eq!(fds.len(), GRANT_FDS);
        for fd in &fds {
            // SAFETY: fcntl with F_GETFD takes no pointers.
            let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFD) };
            assert_eq!(flags & libc::FD_CLOEXEC, libc::FD_CLOEXEC);
        }
        drop(a);
        assert!(receive(&b).unwrap().is_none());
    }
}
