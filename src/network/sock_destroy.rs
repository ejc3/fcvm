//! Destroy every TCP socket of the calling process's network namespace.
//!
//! A pooled namespace outlives the processes that used it. A TCP connection one of them
//! had to the guest does not end when its descriptor closes: the kernel keeps the socket to
//! retransmit what the guest never acknowledged, for minutes, and those segments would reach
//! the next guest at the same address. `SOCK_DESTROY` (`CONFIG_INET_DIAG_DESTROY`) drops a
//! socket at once and sends nothing more. The namespace's reset destroys every one of them
//! instead of tracking which sockets a VM's processes made.
//!
//! What this does not reach: a TCP socket that is not bound, listening or connected is in
//! none of the kernel's tables, so the listing does not show it. The holder hands such
//! sockets to the clone's fcvm process (`netns_agent`, `tcp4` and `tcp6`) for health probes
//! and published ports. One that a process still holds after its lease has ended could be
//! connected later, to whichever guest then has the address. fcvm closes them when it exits,
//! and the lease ends only when the clone and its VMM have both closed it, so the holder of
//! such a socket would be a process fcvm passed it to on purpose; fcvm passes it to none.

use super::rtnl::Rtnl;
use std::io;

const NETLINK_SOCK_DIAG: libc::c_int = 4;
const SOCK_DIAG_BY_FAMILY: u16 = 20;
const SOCK_DESTROY: u16 = 21;
/// `sizeof(struct inet_diag_sockid)`: ports, addresses, interface, cookie.
const SOCKID_LEN: usize = 48;
/// The socket's identity within `struct inet_diag_msg`: after family, state, timer, retrans.
const MSG_SOCKID_AT: usize = 4;

/// `struct inet_diag_req_v2` for TCP sockets of `family` in every state.
fn request(family: u8, sockid: &[u8]) -> Vec<u8> {
    let mut request = vec![family, libc::IPPROTO_TCP as u8, 0, 0];
    request.extend_from_slice(&u32::MAX.to_ne_bytes());
    request.extend_from_slice(sockid);
    request
}

/// The calling thread's: `/proc/self` is the thread group leader, which stays in the host's
/// namespace when one thread enters a VM's (`namespace::within_namespace`).
const SOCKSTAT_PATH: &str = "/proc/thread-self/net/sockstat";
const SOCKSTAT6_PATH: &str = "/proc/thread-self/net/sockstat6";

/// Parse `TCP: inuse <N> ... tw <T>` from `/proc/thread-self/net/sockstat`.
///
/// Returns `None` if either counter is missing or unparseable, which causes the caller
/// to fall back to the unconditional `SOCK_DIAG_BY_FAMILY` dump.
fn parse_sockstat_v4(text: &str) -> Option<(u64, u64)> {
    for line in text.lines() {
        let mut words = line.split_whitespace();
        if words.next() != Some("TCP:") {
            continue;
        }
        let mut inuse = None;
        let mut tw = None;
        while let (Some(key), Some(val)) = (words.next(), words.next()) {
            match key {
                "inuse" => inuse = val.parse::<u64>().ok(),
                "tw" => tw = val.parse::<u64>().ok(),
                _ => {}
            }
        }
        return match (inuse, tw) {
            (Some(i), Some(t)) => Some((i, t)),
            _ => None,
        };
    }
    None
}

/// Parse `TCP6: inuse <N>` from `/proc/thread-self/net/sockstat6`.
fn parse_sockstat_v6(text: &str) -> Option<u64> {
    for line in text.lines() {
        let mut words = line.split_whitespace();
        if words.next() != Some("TCP6:") {
            continue;
        }
        while let (Some(key), Some(val)) = (words.next(), words.next()) {
            if key == "inuse" {
                return val.parse::<u64>().ok();
            }
        }
    }
    None
}

fn read_sockstat_v4(path: &str) -> Option<(u64, u64)> {
    let text = std::fs::read_to_string(path).ok()?;
    parse_sockstat_v4(&text)
}

fn read_sockstat_v6(path: &str) -> Option<u64> {
    match std::fs::read_to_string(path) {
        Ok(text) => parse_sockstat_v6(&text),
        // Kernel booted with IPv6 disabled (`ipv6.disable=1`): no AF_INET6 sockets exist.
        Err(error) if error.kind() == io::ErrorKind::NotFound => Some(0),
        Err(_) => None,
    }
}

/// Decide whether `AF_INET` and `AF_INET6` need `SOCK_DIAG_BY_FAMILY` dumps from the
/// per-namespace counters.
///
/// Linux `tcp_diag_dump()` walks `tcp_hashinfo.lhash2` and the host-wide
/// `tcp_hashinfo.ehash`. Every hashed IPv4 TCP socket (except `inet_timewait_sock`)
/// increments `TCP: inuse`, every hashed IPv6 TCP socket (including dual-stack
/// IPv4-mapped IPv6) increments `TCP6: inuse`, and every `inet_timewait_sock`
/// (`TCP_TIME_WAIT` and orphan `TCP_FIN_WAIT2`) for BOTH families increments `TCP: tw`.
/// A `TCP_NEW_SYN_RECV` request socket only exists while its parent `LISTEN` socket is
/// hashed (`inuse >= 1`).
///
/// Read order invariant: in `tcp_time_wait()`, the kernel increments `tw` before
/// unhashing the parent socket and decrementing `inuse`. Sampling `inuse` strictly
/// before `tw` ensures a concurrent `sk -> TIME_WAIT` transition cannot be observed as
/// `(0, 0)`. Because Linux's `sockstat_seq_show` passes both `inuse` and `tw` reads as
/// arguments to one `seq_printf`, C argument evaluation order is unspecified and a single
/// `sockstat` read may evaluate `tw` before `inuse`. [`decide_initial_dumps`] enforces
/// the order across syscalls: it reads `sockstat6` before `sockstat`, and whenever the
/// first `sockstat` read returns `(0, 0)` it confirms `tw` with a second `sockstat`
/// read strictly after the first completes.
fn families_needing_dump(v4: Option<(u64, u64)>, v6_inuse: Option<u64>) -> (bool, bool) {
    let need_v4 = !matches!(v4, Some((0, 0)));
    let need_v6 = !matches!((v6_inuse, v4), (Some(0), Some((_, 0))));
    (need_v4, need_v6)
}

fn dump_and_destroy_family(diag: &mut Rtnl, family: u8) -> io::Result<usize> {
    let mut destroyed = 0;
    let sockets = diag.dump(SOCK_DIAG_BY_FAMILY, &request(family, &[0u8; SOCKID_LEN]))?;
    for socket in sockets {
        let Some(sockid) = socket
            .payload
            .get(MSG_SOCKID_AT..MSG_SOCKID_AT + SOCKID_LEN)
        else {
            continue;
        };
        match diag.change(SOCK_DESTROY, 0, &request(family, sockid)) {
            Ok(()) => destroyed += 1,
            Err(error) if error.raw_os_error() == Some(libc::ENOENT) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(destroyed)
}

/// Destroy every TCP socket in this namespace, in any state, and return how many there
/// were. A socket that went away between the listing and its destruction is not an error.
pub fn destroy_tcp_sockets() -> io::Result<usize> {
    destroy_tcp_sockets_report().map(|(destroyed, _dumps)| destroyed)
}

fn decide_initial_dumps(
    mut read_v6: impl FnMut() -> Option<u64>,
    mut read_v4: impl FnMut() -> Option<(u64, u64)>,
) -> (bool, bool, Option<u64>) {
    let v6_inuse = read_v6();
    let v4 = read_v4();
    // If read 1 saw `(0, 0)`, confirm `tw` in a second `sockstat` read strictly after
    // read 1 completed so reverse argument evaluation in `sockstat_seq_show` (`tw`
    // before `inuse`) cannot hide an IPv4 `sk -> TIME_WAIT` transition.
    let v4_confirmed = match v4 {
        Some((0, 0)) => read_v4(),
        other => other,
    };
    let (need_v4, need_v6) = families_needing_dump(v4_confirmed, v6_inuse);
    (need_v4, need_v6, v6_inuse)
}

fn destroy_tcp_sockets_report() -> io::Result<(usize, usize)> {
    let (need_v4, mut need_v6, v6_inuse) = decide_initial_dumps(
        || read_sockstat_v6(SOCKSTAT6_PATH),
        || read_sockstat_v4(SOCKSTAT_PATH),
    );
    if !need_v4 && !need_v6 {
        return Ok((0, 0));
    }

    let mut diag = Rtnl::open_protocol(NETLINK_SOCK_DIAG)?;
    let mut destroyed = 0;
    let mut dumps = 0;

    if need_v4 {
        dumps += 1;
        destroyed += dump_and_destroy_family(&mut diag, libc::AF_INET as u8)?;
        // If `AF_INET6` was only scheduled because `tw > 0` (while `v6_inuse == 0`),
        // re-read `v6_inuse` then `tw` (preserving the read-order invariant): when
        // `AF_INET` destroyed the timewait socket(s) and `tw` is now 0, skip `AF_INET6`.
        if need_v6 && v6_inuse == Some(0) {
            let v6_after = read_sockstat_v6(SOCKSTAT6_PATH);
            let v4_after = read_sockstat_v4(SOCKSTAT_PATH);
            let (_, still_need_v6) = families_needing_dump(v4_after, v6_after);
            need_v6 = still_need_v6;
        }
    }

    if need_v6 {
        dumps += 1;
        destroyed += dump_and_destroy_family(&mut diag, libc::AF_INET6 as u8)?;
    }

    Ok((destroyed, dumps))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The request is the kernel's `inet_diag_req_v2`: 8 bytes of selector, then the
    /// 48-byte socket identity.
    #[test]
    fn the_request_is_an_inet_diag_req_v2() {
        let all = request(libc::AF_INET as u8, &[0u8; SOCKID_LEN]);
        assert_eq!(all.len(), 56);
        assert_eq!(&all[..8], &[2, 6, 0, 0, 0xff, 0xff, 0xff, 0xff]);
        let one = request(libc::AF_INET6 as u8, &[7u8; SOCKID_LEN]);
        assert_eq!(one[0], 10);
        assert_eq!(&one[8..], &[7u8; SOCKID_LEN]);
    }

    const HELPER_ENV: &str = "FCVM_SOCK_DESTROY_NETNS_HELPER";
    const PARENT_NETNS_ENV: &str = "FCVM_SOCK_DESTROY_PARENT_NETNS";

    #[test]
    fn destroy_tcp_sockets_skips_empty_families_and_destroys_all_states() {
        let exe = std::env::current_exe().expect("current test binary");
        let parent_netns =
            std::fs::read_link("/proc/self/ns/net").expect("reading parent netns inode");
        let mut cmd = std::process::Command::new("unshare");
        cmd.args([
            "--user",
            "--map-root-user",
            "--net",
            exe.to_str().unwrap(),
            "--exact",
            "network::sock_destroy::tests::netns_sock_destroy_helper",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(HELPER_ENV, "1")
        .env(PARENT_NETNS_ENV, parent_netns.as_os_str());
        crate::test_child::die_with_the_spawning_thread(&mut cmd);
        let output = cmd.output().expect("spawning unshare netns helper");
        assert!(
            output.status.success(),
            "netns helper failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    #[ignore = "internal netns helper invoked via unshare"]
    fn netns_sock_destroy_helper() {
        use std::net::{TcpListener, TcpStream};
        use std::time::{Duration, Instant};

        if std::env::var_os(HELPER_ENV).is_none() {
            return;
        }
        let parent_netns = std::env::var_os(PARENT_NETNS_ENV)
            .expect("PARENT_NETNS_ENV must be set for netns helper");
        let self_netns = std::fs::read_link("/proc/self/ns/net").expect("reading self netns inode");
        assert_ne!(
            self_netns.as_os_str(),
            parent_netns,
            "refusing to run destroy_tcp_sockets in the parent network namespace"
        );

        let wait_for_sockstat = |expected_v4: (u64, u64), expected_v6: u64, label: &str| {
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                let v6 = read_sockstat_v6(SOCKSTAT6_PATH);
                let v4 = read_sockstat_v4(SOCKSTAT_PATH);
                if v4 == Some(expected_v4) && v6 == Some(expected_v6) {
                    return;
                }
                assert!(
                    Instant::now() < deadline,
                    "{label}: expected v4={expected_v4:?} v6={expected_v6}, got v4={v4:?} v6={v6:?}"
                );
                std::thread::sleep(Duration::from_millis(1));
            }
        };

        let status = std::process::Command::new("ip")
            .args(["link", "set", "lo", "up"])
            .status()
            .expect("bringing up loopback");
        assert!(status.success(), "ip link set lo up failed");

        // 0. The sockets of the calling thread's namespace, which `within_namespace` entered,
        // while the thread group leader's has none.
        std::thread::spawn(|| {
            nix::sched::unshare(nix::sched::CloneFlags::CLONE_NEWNET).expect("a namespace");
            let _listener = TcpListener::bind("0.0.0.0:0").expect("bind in the thread's netns");
            let (destroyed, _) = destroy_tcp_sockets_report().expect("the thread's netns");
            assert_eq!(destroyed, 1, "the thread's namespace was not looked at");
        })
        .join()
        .expect("the thread in a namespace of its own");

        // 1. Empty namespace: 0 dumps, 0 destroyed.
        let (destroyed, dumps) = destroy_tcp_sockets_report().expect("empty netns");
        assert_eq!(destroyed, 0, "empty netns destroyed unexpected sockets");
        assert_eq!(
            dumps, 0,
            "empty netns must skip NETLINK_SOCK_DIAG dumps (got {dumps})"
        );

        // 2. IPv4-only LISTEN + ESTABLISHED: 1 dump (AF_INET only), all sockets unhashed.
        // Destroying one end of a loopback pair sends RST to the peer, so the peer may
        // return ENOENT (already closed) when SOCK_DESTROY reaches it.
        let listener4 = TcpListener::bind("127.0.0.1:0").expect("bind v4");
        let addr4 = listener4.local_addr().unwrap();
        let _client4 = TcpStream::connect(addr4).expect("connect v4");
        let _server4 = listener4.accept().expect("accept v4");
        let (destroyed, dumps) = destroy_tcp_sockets_report().expect("v4 sockets");
        assert!(
            destroyed >= 2,
            "expected >= 2 IPv4 sockets destroyed, got {destroyed}"
        );
        assert_eq!(
            dumps, 1,
            "IPv4-only netns must skip AF_INET6 dump (got {dumps})"
        );
        assert_eq!(
            read_sockstat_v4(SOCKSTAT_PATH),
            Some((0, 0)),
            "all IPv4 sockets must be unhashed after destroy_tcp_sockets"
        );
        drop((_client4, _server4, listener4));

        // 3. IPv4 TIME_WAIT only: AF_INET dumps and destroys it; AF_INET6 is skipped
        // once tw drops to 0.
        {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            let a = l.local_addr().unwrap();
            let c = TcpStream::connect(a).unwrap();
            let (s, _) = l.accept().unwrap();
            drop(c);
            wait_for_sockstat((2, 1), 0, "v4 active close enters FIN_WAIT2 timewait");
            drop(s);
            drop(l);
            wait_for_sockstat((0, 1), 0, "v4 TIME_WAIT settled");
        }
        let (destroyed, dumps) = destroy_tcp_sockets_report().expect("v4 TIME_WAIT");
        assert_eq!(destroyed, 1, "expected 1 IPv4 TIME_WAIT socket destroyed");
        assert_eq!(
            dumps, 1,
            "IPv4 TIME_WAIT cleanup must skip AF_INET6 once tw returns to 0 (got {dumps})"
        );
        assert_eq!(read_sockstat_v4(SOCKSTAT_PATH), Some((0, 0)));

        // 4. IPv6-only LISTEN + ESTABLISHED: 1 dump (AF_INET6 only), all sockets unhashed.
        let listener6 = TcpListener::bind("[::1]:0").expect("bind v6");
        let addr6 = listener6.local_addr().unwrap();
        let _client6 = TcpStream::connect(addr6).expect("connect v6");
        let _server6 = listener6.accept().expect("accept v6");
        let (destroyed, dumps) = destroy_tcp_sockets_report().expect("v6 sockets");
        assert!(
            destroyed >= 2,
            "expected >= 2 IPv6 sockets destroyed, got {destroyed}"
        );
        assert_eq!(
            dumps, 1,
            "IPv6-only netns must skip AF_INET dump (got {dumps})"
        );
        assert_eq!(read_sockstat_v6(SOCKSTAT6_PATH), Some(0));
        assert_eq!(read_sockstat_v4(SOCKSTAT_PATH), Some((0, 0)));
        drop((_client6, _server6, listener6));

        // 5. IPv6 TIME_WAIT only: tw > 0 triggers AF_INET (0 destroyed, tw still 1) then
        // AF_INET6 destroys it (destroyed == 1, tw returns to 0).
        {
            let l = TcpListener::bind("[::1]:0").unwrap();
            let a = l.local_addr().unwrap();
            let c = TcpStream::connect(a).unwrap();
            let (s, _) = l.accept().unwrap();
            drop(c);
            wait_for_sockstat((0, 1), 2, "v6 active close enters FIN_WAIT2 timewait");
            drop(s);
            drop(l);
            wait_for_sockstat((0, 1), 0, "v6 TIME_WAIT settled");
        }
        let (destroyed, dumps) = destroy_tcp_sockets_report().expect("v6 TIME_WAIT");
        assert_eq!(destroyed, 1, "expected 1 IPv6 TIME_WAIT socket destroyed");
        assert_eq!(
            dumps, 2,
            "IPv6 TIME_WAIT requires checking AF_INET then AF_INET6"
        );
        assert_eq!(read_sockstat_v4(SOCKSTAT_PATH), Some((0, 0)));

        // 6. Clean namespace again: 0 dumps, 0 destroyed.
        let (destroyed, dumps) = destroy_tcp_sockets_report().expect("clean again");
        assert_eq!(destroyed, 0);
        assert_eq!(dumps, 0);
    }

    #[test]
    fn parse_sockstat_extracts_inuse_and_tw_and_fails_safe_on_malformed() {
        let sample = "\
sockets: used 4
TCP: inuse 3 orphan 1 tw 2 alloc 94 mem 5
UDP: inuse 0 mem 1
RAW: inuse 0
FRAG: inuse 0 memory 0
";
        assert_eq!(parse_sockstat_v4(sample), Some((3, 2)));
        assert_eq!(
            parse_sockstat_v4("TCP: inuse 0 orphan 0 tw 0 alloc 10 mem 0\n"),
            Some((0, 0))
        );
        // Missing `tw` or `inuse` or unparseable value -> None (fall back to full dump).
        assert_eq!(parse_sockstat_v4("TCP: inuse 0 orphan 0\n"), None);
        assert_eq!(parse_sockstat_v4("TCP: tw 0\n"), None);
        assert_eq!(parse_sockstat_v4("TCP: inuse nope tw 0\n"), None);
        assert_eq!(parse_sockstat_v4("UDP: inuse 0\n"), None);
        assert_eq!(parse_sockstat_v4(""), None);

        let sample6 = "TCP6: inuse 7\nUDP6: inuse 0\nRAW6: inuse 0\nFRAG6: inuse 0 memory 0\n";
        assert_eq!(parse_sockstat_v6(sample6), Some(7));
        assert_eq!(parse_sockstat_v6("TCP6: inuse 0\n"), Some(0));
        assert_eq!(parse_sockstat_v6("UDP6: inuse 0\n"), None);
        assert_eq!(parse_sockstat_v6("TCP6: inuse nope\n"), None);
        assert_eq!(parse_sockstat_v6(""), None);
    }

    #[test]
    fn families_needing_dump_fails_safe_on_unknown_counters() {
        assert_eq!(families_needing_dump(Some((0, 0)), Some(0)), (false, false));
        assert_eq!(families_needing_dump(Some((1, 0)), Some(0)), (true, false));
        assert_eq!(families_needing_dump(Some((0, 0)), Some(1)), (false, true));
        // `tw` covers both families, so `tw > 0` schedules both initially.
        assert_eq!(families_needing_dump(Some((0, 1)), Some(0)), (true, true));
        // Unknown v4 counter also hides `tw`, so both families must be dumped.
        assert_eq!(families_needing_dump(None, Some(0)), (true, true));
        // Unknown v6 counter only forces v6 when v4 is known empty.
        assert_eq!(families_needing_dump(Some((0, 0)), None), (false, true));
        assert_eq!(families_needing_dump(None, None), (true, true));
    }

    /// Exhaustively verify every interleaving between a concurrent kernel
    /// `sk -> TIME_WAIT` transition (`tw += 1` happens-before `inuse -= 1`) and
    /// `decide_initial_dumps`, INCLUDING reverse C argument evaluation order in
    /// `sockstat_seq_show` (`tw` evaluated BEFORE `inuse` inside a single `sockstat`
    /// read): no interleaving can skip the dump for the transitioning family.
    #[test]
    fn prove_read_inuse_before_tw_cannot_miss_timewait_transition() {
        // Kernel writer states for a single transitioning socket:
        //   0: initial        (inuse = 1, tw = 0)
        //   1: after tw += 1  (inuse = 1, tw = 1)
        //   2: after inuse-=1 (inuse = 0, tw = 1)
        let states = [(1u64, 0u64), (1, 1), (0, 1)];

        // Case A: IPv4 socket transitioning while `sockstat` may evaluate `inuse` and
        // `tw` in EITHER order (a <= b for inuse-then-tw, OR b <= a for tw-then-inuse).
        // A second `sockstat` read starts at or after max(s_inuse1, s_tw1).
        for s_inuse1 in 0..states.len() {
            for s_tw1 in 0..states.len() {
                let after_read1 = s_inuse1.max(s_tw1);
                for s_inuse2 in after_read1..states.len() {
                    for s_tw2 in after_read1..states.len() {
                        let mut calls = 0usize;
                        let (need_v4, _, _) = decide_initial_dumps(
                            || Some(0),
                            || {
                                calls += 1;
                                if calls == 1 {
                                    Some((states[s_inuse1].0, states[s_tw1].1))
                                } else {
                                    Some((states[s_inuse2].0, states[s_tw2].1))
                                }
                            },
                        );
                        assert!(
                            need_v4,
                            "missed IPv4 transition at r1=(inuse@{s_inuse1}, tw@{s_tw1}), \
                             r2=(inuse@{s_inuse2}, tw@{s_tw2})"
                        );
                    }
                }
            }
        }

        // Case B: IPv6 socket transitioning while `sockstat6` is read before `sockstat`
        // (so `sockstat` read 1's `tw` is strictly at or after `s_v6`).
        for s_v6 in 0..states.len() {
            for s_tw1 in s_v6..states.len() {
                for s_tw2 in s_tw1..states.len() {
                    let mut calls = 0usize;
                    let (_, need_v6, _) = decide_initial_dumps(
                        || Some(states[s_v6].0),
                        || {
                            calls += 1;
                            if calls == 1 {
                                Some((0, states[s_tw1].1))
                            } else {
                                Some((0, states[s_tw2].1))
                            }
                        },
                    );
                    assert!(
                        need_v6,
                        "missed IPv6 transition at v6@{s_v6}, tw1@{s_tw1}, tw2@{s_tw2}"
                    );
                }
            }
        }
    }
}
