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
    /// The descriptors systemd passed this agent, by name, until the agent takes them.
    passed: Mutex<HashMap<String, OwnedFd>>,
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
                taken.insert(name, owned);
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

/// The descriptor systemd passed under `name`, taken out of the store's hand-over: a second
/// call for the same name returns None.
pub fn take(name: &str) -> Option<OwnedFd> {
    STORE.get()?.passed.lock().unwrap().remove(name)
}

/// Hand `fd` to systemd's store under `name`. Fails when the unit takes no notifications.
pub fn keep(name: &str, fd: &impl AsRawFd) -> anyhow::Result<()> {
    let socket = STORE
        .get()
        .and_then(|store| store.notify_socket.as_deref())
        .ok_or_else(|| anyhow::anyhow!("systemd gave this agent no NOTIFY_SOCKET"))?;
    send_fdstore(socket, name, fd.as_raw_fd())
}

/// Send systemd at `socket` the notification that stores `fd` under `name`.
fn send_fdstore(socket: &str, name: &str, fd: RawFd) -> anyhow::Result<()> {
    use anyhow::Context;
    use nix::sys::socket::{
        sendmsg, socket as make_socket, AddressFamily, ControlMessage, MsgFlags, SockFlag,
        SockType, UnixAddr,
    };
    anyhow::ensure!(
        !name.is_empty() && !name.contains(':') && name.len() <= 255,
        "{name:?} is not a descriptor store name"
    );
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
    let message = format!("FDSTORE=1\nFDNAME={name}\n");
    let iov = [std::io::IoSlice::new(message.as_bytes())];
    let fds = [fd];
    let rights = [ControlMessage::ScmRights(&fds)];
    sendmsg(
        sender.as_raw_fd(),
        &iov,
        &rights,
        MsgFlags::empty(),
        Some(&address),
    )
    .with_context(|| format!("storing {name:?} with systemd at {socket:?}"))?;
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
}
