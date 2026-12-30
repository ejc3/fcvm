//! Finds the host's name servers that do not answer, and asks all of them at once for the
//! addresses of a name ([`lookup_everywhere`]).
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
/// and one round trip when all answer. A rootless restore asks beside its own work and
/// waits for what is left of it.
const THE_OTHERS: Duration = Duration::from_millis(100);
pub const DNS_PORT: u16 = 53;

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

/// A question for the addresses of type `qtype` (1, A; 28, AAAA) of `name`, with id `id`.
fn address_question(id: u16, name: &str, qtype: u16) -> Option<Vec<u8>> {
    let mut question = Vec::with_capacity(17 + name.len());
    // Header: id, recursion desired, one question.
    question.extend_from_slice(&id.to_be_bytes());
    question.extend_from_slice(&[1, 0, 0, 1, 0, 0, 0, 0, 0, 0]);
    for label in name.trim_end_matches('.').split('.') {
        if label.is_empty() || label.len() > 63 {
            return None;
        }
        question.push(label.len() as u8);
        question.extend_from_slice(label.as_bytes());
    }
    question.push(0);
    question.extend_from_slice(&qtype.to_be_bytes());
    question.extend_from_slice(&1u16.to_be_bytes());
    Some(question)
}

/// Where the name that starts at `at` in `message` ends.
fn skip_name(message: &[u8], mut at: usize) -> Option<usize> {
    loop {
        let length = *message.get(at)?;
        if length & 0xc0 == 0xc0 {
            return Some(at + 2);
        }
        if length == 0 {
            return Some(at + 1);
        }
        at += 1 + usize::from(length);
    }
}

/// A reply to one of `ids`: which, its response code, and the addresses in its answer.
fn read_reply(message: &[u8], ids: &[u16]) -> Option<(usize, u8, Vec<IpAddr>)> {
    let word = |at: usize| -> Option<u16> {
        Some(u16::from_be_bytes([
            *message.get(at)?,
            *message.get(at + 1)?,
        ]))
    };
    let which = ids.iter().position(|id| Some(*id) == word(0))?;
    if message.get(2)? & 0x80 == 0 {
        return None;
    }
    let rcode = message.get(3)? & 0x0f;
    let (questions, answers) = (word(4)?, word(6)?);
    let mut at = 12;
    for _ in 0..questions {
        at = skip_name(message, at)? + 4;
    }
    let mut addresses = Vec::new();
    for _ in 0..answers {
        at = skip_name(message, at)?;
        let (rtype, length) = (word(at)?, usize::from(word(at + 8)?));
        let data = message.get(at + 10..at + 10 + length)?;
        match (rtype, length) {
            (1, 4) => addresses.push(IpAddr::from(<[u8; 4]>::try_from(data).ok()?)),
            (28, 16) => addresses.push(IpAddr::from(<[u8; 16]>::try_from(data).ok()?)),
            _ => {}
        }
        at += 10 + length;
    }
    Some((which, rcode, addresses))
}

/// The addresses of `name`, IPv4 and IPv6, asked of every one of `servers` on `port` at the
/// same time. The system resolver asks the first server and waits 5 s before it asks the
/// next, so a silent first server costs it every lookup; here a silent server costs
/// nothing. The first reply to each question that says what the name holds (no error, or
/// no such name) settles that question; a failure or a refusal leaves it to the other
/// servers. Gives up after `limit` with what was settled by then, and [`THE_OTHERS`] after
/// the first addresses.
pub fn lookup_everywhere(
    name: &str,
    servers: &[String],
    port: u16,
    limit: Duration,
) -> std::io::Result<Vec<IpAddr>> {
    let deadline = Instant::now() + limit;
    let servers: Vec<SocketAddr> = servers
        .iter()
        .filter_map(|server| server.parse::<IpAddr>().ok())
        .map(|address| SocketAddr::new(address, port))
        .collect();
    // Ids that tell this lookup's replies from stray ones.
    let first = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.subsec_nanos() as u16);
    let ids = [first, first.wrapping_add(1)];
    let questions = [(ids[0], 1), (ids[1], 28)]
        .map(|(id, qtype)| address_question(id, name, qtype))
        .into_iter()
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("{name:?} is not a name that can be asked"),
            )
        })?;
    let (say, said) = mpsc::channel();
    for v6 in [false, true] {
        let family: Vec<SocketAddr> = servers
            .iter()
            .filter(|server| server.is_ipv6() == v6)
            .copied()
            .collect();
        if family.is_empty() {
            continue;
        }
        let any: IpAddr = if v6 {
            Ipv6Addr::UNSPECIFIED.into()
        } else {
            Ipv4Addr::UNSPECIFIED.into()
        };
        // A host without the family has no use for its servers.
        let Ok(socket) = UdpSocket::bind((any, 0)) else {
            continue;
        };
        for server in &family {
            for question in &questions {
                // Twice, because a datagram can be lost.
                for _ in 0..2 {
                    let _ = socket.send_to(question, server);
                }
            }
        }
        let say = say.clone();
        std::thread::spawn(move || {
            let mut reply = [0; 1500];
            loop {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() || socket.set_read_timeout(Some(left)).is_err() {
                    return;
                }
                let Ok((length, from)) = socket.recv_from(&mut reply) else {
                    return;
                };
                if !family.contains(&from) {
                    continue;
                }
                if let Some(read) = read_reply(&reply[..length], &ids) {
                    // Nobody listens any more once both questions are settled.
                    if say.send(read).is_err() {
                        return;
                    }
                }
            }
        });
    }
    drop(say);
    let mut settled = [false; 2];
    let mut addresses = Vec::new();
    // Once one question has addresses, the other has THE_OTHERS more: a server that answers
    // one family and not the other must not hold back the addresses it gave.
    let mut end = deadline;
    while !settled.iter().all(|settled| *settled) {
        let left = end.saturating_duration_since(Instant::now());
        let Ok((which, rcode, found)) = said.recv_timeout(left) else {
            break;
        };
        // 0 is no error and 3 no such name: both say what the name holds.
        if (rcode == 0 || rcode == 3) && !std::mem::replace(&mut settled[which], true) {
            if !found.is_empty() {
                end = end.min(Instant::now() + THE_OTHERS);
            }
            addresses.extend(found);
        }
    }
    if !addresses.is_empty() {
        return Ok(addresses);
    }
    Err(if settled.iter().all(|settled| *settled) {
        std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("the name servers have no address for {name}"),
        )
    } else {
        std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!("no name server answered for {name} within {limit:?}"),
        )
    })
}

/// The servers among `servers` that do not answer, all asked at the same time.
///
/// Empty when none answers: the guest then gets the whole list, because the host may
/// answer over TCP alone or not yet. A single server is not asked, since leaving it out
/// would leave none.
pub fn silent_nameservers(servers: &[String]) -> Vec<String> {
    silent_within(servers, DNS_PORT, FIRST_ANSWER, THE_OTHERS)
}

/// Whether one of `servers` answers. They are asked at the same time, and with none to ask
/// this is false at once.
pub(super) fn one_answers(servers: impl Iterator<Item = IpAddr>) -> bool {
    let (say, said) = mpsc::channel();
    for server in servers {
        let say = say.clone();
        std::thread::spawn(move || {
            if answers(SocketAddr::new(server, DNS_PORT), FIRST_ANSWER).unwrap_or(false) {
                let _ = say.send(());
            }
        });
    }
    // Every thread ends within the wait, and the last one's end closes the channel.
    drop(say);
    said.recv().is_ok()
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
