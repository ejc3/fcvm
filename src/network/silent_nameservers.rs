//! Finds the host's name servers that do not answer.
//!
//! A guest asks the first server of its list first and waits (5 s by default) before it
//! asks the next, for every lookup. podman's pasta puts 169.254.1.1 first in a
//! container's resolv.conf and forwards what is sent there to the machine's first IPv4
//! name server. On a machine with only IPv6 ones nothing answers: each lookup took 5.0 s
//! in the container and in its guest, and a name that does not exist 25 s.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// How long the first answer may take. A launch waits this long when no server answers.
const FIRST_ANSWER: Duration = Duration::from_millis(300);
/// How long the others have after an answer. A launch waits this long when one is silent,
/// and one round trip when all answer.
const THE_OTHERS: Duration = Duration::from_millis(100);
const DNS_PORT: u16 = 53;

/// Who serves the root zone: a question that names nothing of this host's.
fn root_question(id: u8) -> [u8; 17] {
    // Header: id, recursion desired, one question. Question: the root, NS, IN.
    [0, id, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 2, 0, 1]
}

/// Whether `server` answers within `wait`. Any reply counts, a refusal too: a
/// resolver goes on to the next server at once after one.
fn answers(server: SocketAddr, wait: Duration) -> std::io::Result<bool> {
    let any: IpAddr = match server {
        SocketAddr::V4(_) => Ipv4Addr::UNSPECIFIED.into(),
        SocketAddr::V6(_) => Ipv6Addr::UNSPECIFIED.into(),
    };
    let socket = UdpSocket::bind((any, 0))?;
    socket.connect(server)?;
    // Twice, because a datagram can be lost.
    socket.send(&root_question(1))?;
    socket.send(&root_question(2))?;
    socket.set_read_timeout(Some(wait))?;
    let mut reply = [0; 512];
    let length = socket.recv(&mut reply)?;
    // The third byte's top bit says that this is a reply.
    Ok(length >= 12 && reply[2] & 0x80 != 0)
}

/// The servers among `servers` that do not answer, all asked at the same time.
///
/// Empty when none answers: the guest then gets the whole list, because the host may
/// answer over TCP alone or not yet. A single server is not asked, since leaving it out
/// would leave none.
pub fn silent_nameservers(servers: &[String]) -> Vec<String> {
    silent_within(servers, DNS_PORT, FIRST_ANSWER, THE_OTHERS)
}

fn silent_within(
    servers: &[String],
    port: u16,
    first_answer: Duration,
    the_others: Duration,
) -> Vec<String> {
    if servers.len() < 2 {
        return Vec::new();
    }
    let (say, said) = mpsc::channel();
    for (index, server) in servers.iter().enumerate() {
        let Ok(address) = server.parse::<IpAddr>() else {
            continue;
        };
        let say = say.clone();
        std::thread::spawn(move || {
            if answers(SocketAddr::new(address, port), first_answer).unwrap_or(false) {
                // Nobody listens any more when the answer came too late.
                let _ = say.send(index);
            }
        });
    }
    drop(say);
    let mut answered = vec![false; servers.len()];
    let mut end = Instant::now() + first_answer;
    while let Ok(index) = said.recv_timeout(end.saturating_duration_since(Instant::now())) {
        answered[index] = true;
        end = end.min(Instant::now() + the_others);
    }
    if !answered.contains(&true) {
        tracing::warn!(
            ?servers,
            "none of the host's name servers answered, so the guest is given all of them"
        );
        return Vec::new();
    }
    let silent: Vec<String> = servers
        .iter()
        .zip(answered)
        .filter(|(_, answered)| !answered)
        .map(|(server, _)| server.clone())
        .collect();
    if !silent.is_empty() {
        tracing::warn!(
            ?silent,
            "the guest is not given the host's name servers that do not answer"
        );
    }
    silent
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A server on each of `addresses`, all on one port, that sends every question back
    /// with `flag` added to its third byte, or says nothing.
    fn serve(servers: &[(&str, Option<u8>)]) -> u16 {
        let first = UdpSocket::bind((servers[0].0, 0)).unwrap();
        let port = first.local_addr().unwrap().port();
        let others = servers[1..]
            .iter()
            .map(|(address, _)| UdpSocket::bind((*address, port)).unwrap());
        for (socket, (_, flag)) in std::iter::once(first).chain(others).zip(servers) {
            let flag = *flag;
            std::thread::spawn(move || {
                let mut question = [0; 512];
                while let Ok((length, from)) = socket.recv_from(&mut question) {
                    if let Some(flag) = flag {
                        question[2] |= flag;
                        socket.send_to(&question[..length], from).unwrap();
                    }
                }
            });
        }
        port
    }

    fn silent(servers: &[(&str, Option<u8>)]) -> Vec<String> {
        let list: Vec<String> = servers.iter().map(|(a, _)| a.to_string()).collect();
        // Longer than a launch waits, for a busy test machine.
        let (first_answer, the_others) = (Duration::from_secs(3), Duration::from_secs(1));
        silent_within(&list, serve(servers), first_answer, the_others)
    }

    const REPLY: Option<u8> = Some(0x80);

    #[test]
    fn a_name_server_that_does_not_answer_is_found() {
        assert_eq!(
            silent(&[
                ("127.0.10.1", None),
                ("127.0.10.2", REPLY),
                ("127.0.10.3", REPLY)
            ]),
            ["127.0.10.1"]
        );
        // Its own question sent back is not an answer.
        assert_eq!(
            silent(&[("127.0.10.4", Some(0)), ("127.0.10.5", REPLY)]),
            ["127.0.10.4"]
        );
    }

    #[test]
    fn no_name_server_is_left_out_when_all_or_none_answers() {
        assert!(silent(&[("127.0.10.6", REPLY), ("127.0.10.7", REPLY)]).is_empty());
        assert!(silent(&[("127.0.10.8", None), ("127.0.10.9", None)]).is_empty());
        assert!(silent(&[("127.0.10.10", None)]).is_empty());
    }
}
