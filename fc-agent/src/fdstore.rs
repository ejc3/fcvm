//! The agent's listening sockets kept in systemd's file descriptor store (#2305).
//!
//! An agent that dies is restarted by systemd a second later (`RestartSec=1`) and takes its
//! container over (#2158). The egress proxy's REDIRECT rules stay in the kernel across that
//! second, and a listening socket that went with the dead agent made every connection the
//! guest opened in it a refusal: the kernel resets a SYN for a port nothing listens on.
//! The agent therefore hands each socket the proxy listens on to systemd
//! (`FileDescriptorStoreMax=` in the unit, `sd_notify` with `FDSTORE=1`), and systemd keeps
//! it open while the agent is restarted and passes it to the next agent (`LISTEN_FDS`).
//! A connection made in between waits in the socket's accept queue until the next agent
//! accepts it.
//!
//! What the store does not keep: a connection the dead agent had accepted. Its other end
//! was the dead agent's, and it ends with it.

use std::collections::HashMap;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::{Mutex, OnceLock};

/// The name the egress proxy's IPv4 listener is stored under.
pub const EGRESS_PROXY_V4: &str = "egress-proxy-v4";
/// The name the egress proxy's IPv6 listener is stored under.
pub const EGRESS_PROXY_V6: &str = "egress-proxy-v6";

/// The first descriptor systemd passes (`SD_LISTEN_FDS_START`).
const LISTEN_FDS_START: RawFd = 3;

struct Store {
    /// Where systemd takes notifications (`NOTIFY_SOCKET`), if the unit takes them.
    notify_socket: Option<String>,
    /// The descriptors systemd passed this agent, by name, in the order it passed them,
    /// until the agent takes them. A name can come more than once: a store whose removal
    /// did not land holds an older descriptor beside the one that replaced it.
    passed: Mutex<HashMap<String, Vec<OwnedFd>>>,
}

static STORE: OnceLock<Store> = OnceLock::new();

/// Take what systemd passed this process: the descriptors of the store and where to send
/// notifications. Removes `NOTIFY_SOCKET` and the `LISTEN_*` variables from the
/// environment, so nothing the agent starts sees them (podman passes a `NOTIFY_SOCKET` on
/// into the container), and makes the passed descriptors close-on-exec. Call before the
/// agent starts any process. A second call changes nothing.
pub fn init() {
    STORE.get_or_init(|| {
        let var = |name: &str| std::env::var(name).ok();
        let notify_socket = var("NOTIFY_SOCKET").filter(|socket| !socket.is_empty());
        let passed = passed_descriptors(
            var("LISTEN_PID").as_deref(),
            var("LISTEN_FDS").as_deref(),
            var("LISTEN_FDNAMES").as_deref(),
            std::process::id(),
        );
        for name in [
            "NOTIFY_SOCKET",
            "LISTEN_PID",
            "LISTEN_FDS",
            "LISTEN_FDNAMES",
        ] {
            std::env::remove_var(name);
        }
        let mut taken = HashMap::new();
        for (fd, name) in passed {
            // SAFETY: systemd passed `fd` to this process for it to own, and nothing else
            // in this process has taken it: this runs once, before any other descriptor
            // above 2 is handed out by name.
            let owned = unsafe { OwnedFd::from_raw_fd(fd) };
            // SAFETY: `owned` is open.
            unsafe { libc::fcntl(owned.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
            if let Some(name) = name {
                eprintln!("[fc-agent] systemd passed {name:?} from its descriptor store");
                taken.entry(name).or_insert_with(Vec::new).push(owned);
            }
        }
        Store {
            notify_socket,
            passed: Mutex::new(taken),
        }
    });
}

/// The descriptors systemd's `LISTEN_PID`, `LISTEN_FDS` and `LISTEN_FDNAMES` describe for
/// the process `pid`, with their names. None when the variables are not this process's.
fn passed_descriptors(
    listen_pid: Option<&str>,
    listen_fds: Option<&str>,
    listen_fdnames: Option<&str>,
    pid: u32,
) -> Vec<(RawFd, Option<String>)> {
    if listen_pid.and_then(|p| p.parse::<u32>().ok()) != Some(pid) {
        return Vec::new();
    }
    let Some(count) = listen_fds.and_then(|n| n.parse::<RawFd>().ok()) else {
        return Vec::new();
    };
    let names: Vec<&str> = listen_fdnames
        .map(|n| n.split(':').collect())
        .unwrap_or_default();
    (0..count.max(0))
        .map(|i| {
            let name = names
                .get(i as usize)
                .filter(|name| !name.is_empty())
                .map(|name| name.to_string());
            (LISTEN_FDS_START + i, name)
        })
        .collect()
}

/// The descriptors systemd passed under `name`, in the order it passed them, taken out of
/// the store's hand-over: a second call for the same name returns none.
pub fn take(name: &str) -> Vec<OwnedFd> {
    STORE
        .get()
        .and_then(|store| store.passed.lock().unwrap().remove(name))
        .unwrap_or_default()
}

/// Hand `fd` to systemd's store under `name`. Fails when the unit takes no notifications.
pub fn keep(name: &str, fd: &impl AsRawFd) -> anyhow::Result<()> {
    let socket = STORE
        .get()
        .and_then(|store| store.notify_socket.as_deref())
        .ok_or_else(|| anyhow::anyhow!("systemd gave this agent no NOTIFY_SOCKET"))?;
    send_fdstore(socket, name, fd.as_raw_fd())
}

/// How long `forget` waits for systemd to read its request.
const FORGET_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// Ask systemd to close and drop every descriptor it stores under `name`, store `fd` under
/// `name` in their place when there is one, and wait until systemd has read both requests.
/// It blocks for up to `FORGET_WAIT`: call it off the async runtime. A descriptor the agent
/// was passed and does not use stays in the store otherwise: it holds what it is bound to (a
/// stored listener holds its port against the agent's own bind) and a slot of
/// `FileDescriptorStoreMax=`, and the next agent is passed it again beside whatever replaced
/// it. Storing the replacement before the wait leaves no moment in which the store lacks it.
pub fn forget(name: &str, fd: Option<RawFd>) -> anyhow::Result<()> {
    let socket = STORE
        .get()
        .and_then(|store| store.notify_socket.as_deref())
        .ok_or_else(|| anyhow::anyhow!("systemd gave this agent no NOTIFY_SOCKET"))?;
    forget_at(socket, name, fd, FORGET_WAIT)
}

/// `forget` with systemd at `socket`. systemd reads its notifications in order, so once it
/// has closed the pipe end sent with `BARRIER=1` (sd_notify_barrier) it has read the
/// requests before it. It acts on them only from the unit's main process
/// (`NotifyAccess=main`), which the agent is in `FC_AGENT_SERVICE`; the strace unit takes no
/// notifications, so the agent there is given no `NOTIFY_SOCKET` and stores nothing.
fn forget_at(
    socket: &str,
    name: &str,
    fd: Option<RawFd>,
    wait: std::time::Duration,
) -> anyhow::Result<()> {
    use anyhow::Context;
    check_name(name)?;
    notify(socket, &format!("FDSTOREREMOVE=1\nFDNAME={name}\n"), None)
        .with_context(|| format!("removing {name:?} from systemd's store at {socket:?}"))?;
    if let Some(fd) = fd {
        send_fdstore(socket, name, fd)?;
    }
    let (read_end, write_end) =
        nix::unistd::pipe2(nix::fcntl::OFlag::O_CLOEXEC).context("making the barrier's pipe")?;
    notify(socket, "BARRIER=1\n", Some(write_end.as_raw_fd()))
        .with_context(|| format!("sending systemd at {socket:?} a barrier"))?;
    drop(write_end);
    let mut fds = [libc::pollfd {
        fd: read_end.as_raw_fd(),
        events: 0,
        revents: 0,
    }];
    let deadline = std::time::Instant::now() + wait;
    loop {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        let timeout = libc::c_int::try_from(left.as_millis()).unwrap_or(libc::c_int::MAX);
        // SAFETY: `fds` holds one open descriptor and outlives the call.
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), 1, timeout) };
        if rc < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        anyhow::ensure!(
            rc >= 0,
            "waiting for systemd: {}",
            std::io::Error::last_os_error()
        );
        anyhow::ensure!(
            rc > 0,
            "systemd at {socket:?} did not read the removal of {name:?} within {wait:?}"
        );
        return Ok(());
    }
}

/// Send systemd at `socket` the notification that stores `fd` under `name`.
fn send_fdstore(socket: &str, name: &str, fd: RawFd) -> anyhow::Result<()> {
    use anyhow::Context;
    check_name(name)?;
    notify(socket, &format!("FDSTORE=1\nFDNAME={name}\n"), Some(fd))
        .with_context(|| format!("storing {name:?} with systemd at {socket:?}"))
}

fn check_name(name: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        !name.is_empty() && !name.contains(':') && name.len() <= 255,
        "{name:?} is not a descriptor store name"
    );
    Ok(())
}

/// Send systemd at `socket` one notification, with `fd` attached when there is one.
fn notify(socket: &str, message: &str, fd: Option<RawFd>) -> anyhow::Result<()> {
    use anyhow::Context;
    use nix::sys::socket::{
        sendmsg, socket as make_socket, AddressFamily, ControlMessage, MsgFlags, SockFlag,
        SockType, UnixAddr,
    };
    let address = match socket.strip_prefix('@') {
        Some(abstract_name) => UnixAddr::new_abstract(abstract_name.as_bytes()),
        None => UnixAddr::new(socket),
    }
    .with_context(|| format!("NOTIFY_SOCKET {socket:?}"))?;
    let sender = make_socket(
        AddressFamily::Unix,
        SockType::Datagram,
        SockFlag::SOCK_CLOEXEC,
        None,
    )
    .context("making a socket to notify systemd")?;
    let iov = [std::io::IoSlice::new(message.as_bytes())];
    let fds: Vec<RawFd> = fd.into_iter().collect();
    let rights = [ControlMessage::ScmRights(&fds)];
    let cmsgs: &[ControlMessage] = if fds.is_empty() { &[] } else { &rights };
    sendmsg(
        sender.as_raw_fd(),
        &iov,
        cmsgs,
        MsgFlags::empty(),
        Some(&address),
    )
    .context("sending the notification")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_descriptors_are_named_in_the_order_systemd_passes_them() {
        assert_eq!(
            passed_descriptors(
                Some("42"),
                Some("2"),
                Some("egress-proxy-v4:egress-proxy-v6"),
                42
            ),
            [
                (3, Some("egress-proxy-v4".to_string())),
                (4, Some("egress-proxy-v6".to_string()))
            ]
        );
        assert_eq!(
            passed_descriptors(Some("42"), Some("2"), Some("only-one"), 42),
            [(3, Some("only-one".to_string())), (4, None)]
        );
    }

    /// Variables another process was given (a wrapper that started the agent as its child)
    /// pass nothing to this one.
    #[test]
    fn descriptors_passed_to_another_process_are_not_taken() {
        assert!(passed_descriptors(Some("41"), Some("2"), None, 42).is_empty());
        assert!(passed_descriptors(None, Some("2"), None, 42).is_empty());
        assert!(passed_descriptors(Some("42"), None, None, 42).is_empty());
    }

    /// What systemd receives: one datagram that asks it to store the descriptor under the
    /// name, with the descriptor itself attached.
    #[test]
    fn a_kept_descriptor_reaches_the_notify_socket_with_its_name() {
        use nix::sys::socket::{recvmsg, ControlMessageOwned, MsgFlags, UnixAddr};
        use std::os::unix::net::UnixDatagram;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notify");
        let systemd = UnixDatagram::bind(&path).unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        send_fdstore(
            path.to_str().unwrap(),
            EGRESS_PROXY_V4,
            listener.as_raw_fd(),
        )
        .unwrap();

        let mut buf = [0u8; 256];
        let mut iov = [std::io::IoSliceMut::new(&mut buf)];
        let mut space = nix::cmsg_space!([RawFd; 1]);
        let msg = recvmsg::<UnixAddr>(
            systemd.as_raw_fd(),
            &mut iov,
            Some(&mut space),
            MsgFlags::empty(),
        )
        .unwrap();
        let fds: Vec<RawFd> = msg
            .cmsgs()
            .unwrap()
            .flat_map(|cmsg| match cmsg {
                ControlMessageOwned::ScmRights(fds) => fds,
                _ => Vec::new(),
            })
            .collect();
        let len = msg.bytes;
        assert_eq!(
            std::str::from_utf8(&buf[..len]).unwrap(),
            "FDSTORE=1\nFDNAME=egress-proxy-v4\n"
        );
        assert_eq!(fds.len(), 1);
        // SAFETY: the descriptor arrived with the message and is this test's.
        let received = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let received = std::net::TcpListener::from(received);
        assert_eq!(
            received.local_addr().unwrap(),
            listener.local_addr().unwrap(),
            "the stored descriptor is not the listener"
        );
    }

    /// One datagram from the agent at the fake systemd: its text and the descriptors it
    /// carried.
    fn receive(systemd: &std::os::unix::net::UnixDatagram) -> (String, Vec<OwnedFd>) {
        use nix::sys::socket::{recvmsg, ControlMessageOwned, MsgFlags, UnixAddr};
        let mut buf = [0u8; 256];
        let mut iov = [std::io::IoSliceMut::new(&mut buf)];
        let mut space = nix::cmsg_space!([RawFd; 1]);
        let msg = recvmsg::<UnixAddr>(
            systemd.as_raw_fd(),
            &mut iov,
            Some(&mut space),
            MsgFlags::empty(),
        )
        .unwrap();
        let fds = msg
            .cmsgs()
            .unwrap()
            .flat_map(|cmsg| match cmsg {
                ControlMessageOwned::ScmRights(fds) => fds,
                _ => Vec::new(),
            })
            // SAFETY: each descriptor arrived with the message and is this test's.
            .map(|fd| unsafe { OwnedFd::from_raw_fd(fd) })
            .collect();
        let len = msg.bytes;
        (std::str::from_utf8(&buf[..len]).unwrap().to_string(), fds)
    }

    /// Forgetting a name asks systemd to remove it, then sends a barrier and returns only
    /// once systemd has closed the barrier's descriptor, which it does after it has acted on
    /// every notification before it.
    #[test]
    fn a_forgotten_name_is_removed_and_waits_for_systemd_to_read_it() {
        use std::os::unix::net::UnixDatagram;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notify");
        let systemd = UnixDatagram::bind(&path).unwrap();
        let socket = path.to_str().unwrap().to_string();
        let systemd_side = std::thread::spawn(move || {
            let (removal, fds) = receive(&systemd);
            assert!(fds.is_empty(), "the removal carried a descriptor");
            let (barrier, fds) = receive(&systemd);
            assert_eq!(fds.len(), 1, "the barrier carried no descriptor");
            // systemd closes the barrier's descriptor once it has read it.
            drop(fds);
            (removal, barrier)
        });
        forget_at(
            &socket,
            EGRESS_PROXY_V4,
            None,
            std::time::Duration::from_secs(120),
        )
        .unwrap();
        let (removal, barrier) = systemd_side.join().unwrap();
        assert_eq!(removal, "FDSTOREREMOVE=1\nFDNAME=egress-proxy-v4\n");
        assert_eq!(barrier, "BARRIER=1\n");
    }

    /// A systemd that never reads the request fails the forget at its bound rather than
    /// holding the agent.
    #[test]
    fn a_forget_that_systemd_never_reads_fails_at_its_bound() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notify");
        let _systemd = std::os::unix::net::UnixDatagram::bind(&path).unwrap();
        let error = forget_at(
            path.to_str().unwrap(),
            EGRESS_PROXY_V4,
            None,
            std::time::Duration::from_millis(50),
        )
        .unwrap_err();
        assert!(
            format!("{error:#}").contains("did not read the removal"),
            "{error:#}"
        );
    }

    /// A replacement is removal, then the new descriptor under the same name, then the
    /// barrier: systemd holds the replacement from the moment it reads the removal.
    #[test]
    fn a_replacement_is_stored_before_the_wait() {
        use std::os::unix::net::UnixDatagram;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notify");
        let systemd = UnixDatagram::bind(&path).unwrap();
        let socket = path.to_str().unwrap().to_string();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let expected = listener.local_addr().unwrap();
        let systemd_side = std::thread::spawn(move || {
            let (removal, _) = receive(&systemd);
            let (store, stored) = receive(&systemd);
            let (barrier, _) = receive(&systemd);
            (removal, store, stored, barrier)
        });
        forget_at(
            &socket,
            EGRESS_PROXY_V4,
            Some(listener.as_raw_fd()),
            std::time::Duration::from_secs(120),
        )
        .unwrap();
        let (removal, store, mut stored, barrier) = systemd_side.join().unwrap();
        assert_eq!(removal, "FDSTOREREMOVE=1\nFDNAME=egress-proxy-v4\n");
        assert_eq!(store, "FDSTORE=1\nFDNAME=egress-proxy-v4\n");
        assert_eq!(barrier, "BARRIER=1\n");
        assert_eq!(stored.len(), 1);
        let stored = std::net::TcpListener::from(stored.remove(0));
        assert_eq!(stored.local_addr().unwrap(), expected);
    }
}
