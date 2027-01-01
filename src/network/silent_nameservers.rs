//! Finds the host's name servers that do not answer, and asks all of them at once for the
//! addresses of a name ([`lookup_everywhere`]).
//!
//! A guest asks the first server of its list first and waits (5 s by default) before it
//! asks the next, for every lookup. podman's pasta puts 169.254.1.1 first in a
//! container's resolv.conf and forwards what is sent there to the machine's first IPv4
//! name server. On a machine with only IPv6 ones nothing answers: each lookup took 5.0 s
//! in the container and in its guest, and a name that does not exist 25 s.
//!
//! # The memory
//!
//! A silent server makes a launch wait [`THE_OTHERS`] for it, so the servers found silent
//! beside another's answer are written to [`MEMORY_FILE`] in the store's runtime
//! directory: the `CLOCK_BOOTTIME` in nanoseconds on the first line, then one address a
//! line. For [`REMEMBER`] after that stamp a launch still asks every server, but waits only
//! for those not named, and leaves out a named one that has not answered by then. Trusting
//! the file does not renew its stamp: the first launch after it waits for all again, so a
//! server that comes back is used within a minute. A file that names every server asked
//! about, that cannot be read or that does not parse is ignored. The file is written under
//! a name of the writer's own and renamed into place, and root hands it to the runtime
//! directory's owner.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// How long the first answer may take. A launch waits this long when no server answers.
const FIRST_ANSWER: Duration = Duration::from_millis(300);
/// How long the others have after an answer. A launch waits this long when one is silent
/// and not remembered as that, and one round trip when all answer. A rootless restore asks beside its own work and
/// waits for what is left of it.
const THE_OTHERS: Duration = Duration::from_millis(100);
/// How long a launch goes on not waiting for a server another launch found silent.
const REMEMBER: Duration = Duration::from_secs(60);
/// The file in the store's runtime directory that holds what was found silent.
const MEMORY_FILE: &str = "silent-nameservers";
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
/// would leave none. A server another launch found silent less than [`REMEMBER`] ago is
/// asked but not waited for (the module documentation).
pub fn silent_nameservers(servers: &[String]) -> Vec<String> {
    silent_within(
        servers,
        DNS_PORT,
        FIRST_ANSWER,
        THE_OTHERS,
        memory_file,
        crate::sweep::boottime_ns(),
    )
}

/// Where the memory is kept: the runtime directory the store is bound to in this boot.
/// `None` before the first command of a boot has bound it.
fn memory_file() -> Option<PathBuf> {
    let bound = crate::runtime_dir::bound_to(&crate::paths::data_dir());
    Some(bound.ok().flatten()?.join(MEMORY_FILE))
}

/// The servers found silent, and when.
#[derive(Default)]
struct Memory {
    stamp: u64,
    silent: Vec<String>,
}

/// What `file` remembers that is still to be trusted at `now`.
fn recall(file: &Path, now: u64) -> Option<Memory> {
    let text = std::fs::read_to_string(file).ok()?;
    let mut lines = text.lines();
    let stamp: u64 = lines.next()?.parse().ok()?;
    let silent: Vec<String> = lines.map(str::to_string).collect();
    let fresh = now.checked_sub(stamp)? < REMEMBER.as_nanos() as u64;
    let whole = silent.iter().all(|server| server.parse::<IpAddr>().is_ok());
    (fresh && whole).then_some(Memory { stamp, silent })
}

/// Make `file` say `memory`, unless it already names the same servers as of `now`. A
/// memory that cannot be written costs the next launch the wait, and nothing else.
fn remember(file: &Path, memory: &Memory, now: u64) {
    let kept = recall(file, now).map(|kept| kept.silent);
    let written = if memory.silent.is_empty() {
        // Looked at first: removing what is not there takes the directory's lock too.
        if std::fs::symlink_metadata(file).is_err() {
            return;
        }
        std::fs::remove_file(file)
    } else if kept.as_ref() == Some(&memory.silent) {
        return;
    } else {
        let mut text = format!("{}\n", memory.stamp);
        for server in &memory.silent {
            text.push_str(server);
            text.push('\n');
        }
        let temporary = file.with_extension(uuid::Uuid::new_v4().simple().to_string());
        crate::storage::handover::write_private(&temporary, text.as_bytes())
            .and_then(|_| std::fs::rename(&temporary, file))
            .inspect_err(|_| {
                let _ = std::fs::remove_file(&temporary);
            })
    };
    match written {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            tracing::debug!(%error, file = %file.display(), "cannot keep the silent name servers")
        }
        _ => {}
    }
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
    memory_file: impl Fn() -> Option<PathBuf>,
    now: u64,
) -> Vec<String> {
    if servers.len() < 2 {
        return Vec::new();
    }
    // A memory that names every server would leave nobody to wait for.
    let memory = memory_file()
        .and_then(|file| recall(&file, now))
        .filter(|memory| !servers.iter().all(|server| memory.silent.contains(server)));
    let waited_for: Vec<bool> = servers
        .iter()
        .map(|server| {
            !memory
                .as_ref()
                .is_some_and(|memory| memory.silent.contains(server))
        })
        .collect();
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
        if memory.is_some()
            && waited_for
                .iter()
                .zip(&answered)
                .all(|(waited, answered)| *answered || !waited)
        {
            // Only remembered servers are left: take the answers that are already here.
            for index in said.try_iter() {
                answered[index] = true;
            }
            break;
        }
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
    if let Some(file) = memory_file() {
        // What was remembered of servers this launch did not ask about stays, with the
        // stamp of the memory that was trusted.
        let mut kept = Memory {
            stamp: now,
            silent: silent.clone(),
        };
        if let Some(memory) = memory {
            kept.stamp = memory.stamp;
            kept.silent.extend(
                memory
                    .silent
                    .into_iter()
                    .filter(|server| !servers.contains(server)),
            );
        }
        remember(&file, &kept, now);
    }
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
        silent_within(&list, serve(servers), first_answer, the_others, || None, 0)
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

    /// Longer than any test waits, so a launch that returns did not wait it out.
    const NEVER: Duration = Duration::from_secs(3600);
    const SECOND: u64 = 1_000_000_000;
    const NOW: u64 = 1000 * SECOND;

    /// Run one launch against `servers` on `port` with the memory in `file` at `now`,
    /// waiting `wait` for answers. Fails, rather than hangs, when it does not return.
    fn launch(servers: &[&str], port: u16, wait: Duration, file: &Path, now: u64) -> Vec<String> {
        let list: Vec<String> = servers.iter().map(|a| a.to_string()).collect();
        let file = file.to_path_buf();
        let (say, said) = mpsc::channel();
        std::thread::spawn(move || {
            let silent = silent_within(&list, port, wait, wait, || Some(file.clone()), now);
            say.send(silent).unwrap();
        });
        said.recv_timeout(Duration::from_secs(120))
            .expect("the launch waited for a server it should not wait for")
    }

    /// Long enough for a server that answers, on a busy test machine.
    const WAIT: Duration = Duration::from_secs(3);

    fn memory(file: &Path) -> Option<String> {
        std::fs::read_to_string(file).ok()
    }

    #[test]
    fn a_remembered_silent_server_is_not_waited_for() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(MEMORY_FILE);
        let port = serve(&[("127.0.11.1", None), ("127.0.11.2", REPLY)]);
        let servers = ["127.0.11.1", "127.0.11.2"];
        assert_eq!(launch(&servers, port, WAIT, &file, NOW), ["127.0.11.1"]);
        let recorded = format!("{NOW}\n127.0.11.1\n");
        assert_eq!(memory(&file), Some(recorded.clone()));

        let later = NOW + 59 * SECOND;
        assert_eq!(launch(&servers, port, NEVER, &file, later), ["127.0.11.1"]);
        // Trusting the memory does not renew it, or it would never expire.
        assert_eq!(memory(&file), Some(recorded));
    }

    #[test]
    fn an_expired_memory_is_measured_again() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(MEMORY_FILE);
        std::fs::write(&file, format!("{NOW}\n127.0.11.3\n")).unwrap();
        let port = serve(&[("127.0.11.3", None), ("127.0.11.4", REPLY)]);
        let later = NOW + 60 * SECOND;
        assert_eq!(
            launch(&["127.0.11.3", "127.0.11.4"], port, WAIT, &file, later),
            ["127.0.11.3"]
        );
        assert_eq!(memory(&file), Some(format!("{later}\n127.0.11.3\n")));
    }

    #[test]
    fn a_recovered_server_is_used_once_the_memory_expires() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(MEMORY_FILE);
        std::fs::write(&file, format!("{NOW}\n127.0.11.5\n")).unwrap();
        let port = serve(&[("127.0.11.5", REPLY), ("127.0.11.6", REPLY)]);
        let later = NOW + 61 * SECOND;
        assert!(launch(&["127.0.11.5", "127.0.11.6"], port, WAIT, &file, later).is_empty());
        assert_eq!(memory(&file), None);
    }

    #[test]
    fn a_garbled_memory_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(MEMORY_FILE);
        let port = serve(&[("127.0.11.7", None), ("127.0.11.8", REPLY)]);
        let servers = ["127.0.11.7", "127.0.11.8"];
        for garbled in ["", "soon\n127.0.11.8\n", "1\nnot an address\n"] {
            std::fs::write(&file, garbled).unwrap();
            assert_eq!(launch(&servers, port, WAIT, &file, NOW), ["127.0.11.7"]);
            assert_eq!(memory(&file), Some(format!("{NOW}\n127.0.11.7\n")));
        }
    }

    #[test]
    fn a_memory_that_would_leave_no_server_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(MEMORY_FILE);
        std::fs::write(&file, format!("{NOW}\n127.0.11.9\n127.0.11.10\n")).unwrap();
        let port = serve(&[("127.0.11.9", None), ("127.0.11.10", REPLY)]);
        assert_eq!(
            launch(&["127.0.11.9", "127.0.11.10"], port, WAIT, &file, NOW),
            ["127.0.11.9"]
        );
        assert_eq!(memory(&file), Some(format!("{NOW}\n127.0.11.9\n")));
    }

    #[test]
    fn silence_with_no_answer_beside_it_is_not_recorded() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(MEMORY_FILE);
        let port = serve(&[("127.0.11.11", None), ("127.0.11.12", None)]);
        let wait = Duration::from_millis(50);
        assert!(launch(&["127.0.11.11", "127.0.11.12"], port, wait, &file, NOW).is_empty());
        assert_eq!(memory(&file), None);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }
}
