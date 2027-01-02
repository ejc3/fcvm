//! A guest's packets on their way through the proxy.
//!
//! Every guest believes that it is 10.0.2.100. Outside, each has an address of its own, and the
//! proxy puts the one in the place of the other. It changes nothing else, so it has nothing to
//! remember: any proxy does the same to any packet, and one that was just started does too.

use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::sync::{Mutex, MutexGuard, PoisonError};

use super::RESOLVER;
use crate::network::{PortMapping, Protocol};

const TCP: u8 = libc::IPPROTO_TCP as u8;
const UDP: u8 = libc::IPPROTO_UDP as u8;
const ICMP: u8 = libc::IPPROTO_ICMP as u8;

const SOURCE: usize = 12;
const DESTINATION: usize = 16;

/// Guests take the ports of their own connections from here up (`ip_local_port_range`).
const EPHEMERAL: u16 = 32768;

/// A whole IPv4 packet of a protocol that is carried.
pub struct Packet<'a> {
    bytes: &'a mut [u8],
    /// Where its payload begins.
    payload: usize,
}

impl<'a> Packet<'a> {
    /// `None` for anything that is not carried: IPv6, other protocols, and what is malformed.
    pub fn parse(bytes: &'a mut [u8]) -> Option<Self> {
        if bytes.len() < 20 || bytes[0] >> 4 != 4 {
            return None;
        }
        let payload = usize::from(bytes[0] & 15) * 4;
        let total = usize::from(u16::from_be_bytes([bytes[2], bytes[3]]));
        let packet = (20..=total).contains(&payload) && total == bytes.len();
        let packet =
            (packet && [TCP, UDP, ICMP].contains(&bytes[9])).then_some(Self { bytes, payload })?;
        // As much as is read or changed below. A later fragment begins anywhere in a payload.
        let header = match packet.bytes[9] {
            _ if !packet.begins() => 0,
            TCP => 20,
            _ => 8,
        };
        (packet.bytes.len() >= payload + header).then_some(packet)
    }

    fn word(&self, at: usize) -> u16 {
        u16::from_be_bytes([self.bytes[at], self.bytes[at + 1]])
    }

    fn address(&self, at: usize) -> Ipv4Addr {
        let bytes: [u8; 4] = self.bytes[at..at + 4].try_into().expect("four bytes");
        bytes.into()
    }

    /// Whether the payload's own header is in this packet, and not in an earlier fragment.
    fn begins(&self) -> bool {
        self.word(6) & 0x1fff == 0
    }

    pub fn source(&self) -> Ipv4Addr {
        self.address(SOURCE)
    }

    pub fn destination(&self) -> Ipv4Addr {
        self.address(DESTINATION)
    }

    /// The guest sends this: from now on it comes from `own`.
    pub fn leave(&mut self, guest: Ipv4Addr, own: Ipv4Addr) {
        self.translate(SOURCE, guest, own);
    }

    /// This is for the guest whose address is `own`: from now on it is for `guest`.
    pub fn enter(&mut self, own: Ipv4Addr, guest: Ipv4Addr) {
        self.translate(DESTINATION, own, guest);
    }

    /// Whether the payload comes from, or is for, the port `port` of its other end. A later
    /// fragment does not say, and goes with the rest of its datagram.
    fn is_dns(&self, at: usize) -> bool {
        self.bytes[9] != ICMP && (!self.begins() || self.word(self.payload + at) == 53)
    }

    /// Have a question to the name server every guest knows go to the one there is.
    pub fn ask(&mut self, known: Ipv4Addr, real: Ipv4Addr) {
        if self.destination() == known && self.is_dns(2) {
            self.translate(DESTINATION, known, real);
        }
    }

    /// Have an answer of the name server come from the one the guest asked.
    pub fn answer(&mut self, real: Ipv4Addr, known: Ipv4Addr) {
        if self.source() == real && self.is_dns(0) {
            self.translate(SOURCE, real, known);
        }
    }

    fn translate(&mut self, at: usize, from: Ipv4Addr, to: Ipv4Addr) {
        self.bytes[at..at + 4].copy_from_slice(&to.octets());
        self.fix(10, from, to);
        if !self.begins() {
            return;
        }
        match self.bytes[9] {
            TCP => self.fix(self.payload + 16, from, to),
            // Zero says that there is none.
            UDP if self.word(self.payload + 6) != 0 => {
                self.fix(self.payload + 6, from, to);
                if self.word(self.payload + 6) == 0 {
                    self.bytes[self.payload + 6..self.payload + 8].fill(0xff);
                }
            }
            ICMP => self.translate_quoted(at, from, to),
            _ => {}
        }
    }

    /// An ICMP error quotes the packet it is about, which went the other way. The ICMP checksum
    /// stays right: what the address adds to it the quoted header's own checksum takes away.
    fn translate_quoted(&mut self, at: usize, from: Ipv4Addr, to: Ipv4Addr) {
        let quoted = self.payload + 8;
        if !self.is_error() || self.bytes.len() < quoted + 20 || self.bytes[quoted] >> 4 != 4 {
            return;
        }
        let other = quoted + if at == SOURCE { DESTINATION } else { SOURCE };
        if self.address(other) == from {
            self.bytes[other..other + 4].copy_from_slice(&to.octets());
            self.fix(quoted + 10, from, to);
        }
    }

    /// Destination unreachable, time exceeded or a parameter problem.
    fn is_error(&self) -> bool {
        matches!(self.bytes[self.payload], 3 | 11 | 12)
    }

    /// Have the checksum at `at` follow a change of `from` to `to` in what it covers (RFC 1624).
    fn fix(&mut self, at: usize, from: Ipv4Addr, to: Ipv4Addr) {
        let words = |address: Ipv4Addr| {
            let [a, b, c, d] = address.octets();
            [u16::from_be_bytes([a, b]), u16::from_be_bytes([c, d])]
        };
        let mut sum = u32::from(!self.word(at));
        for word in words(from) {
            sum += u32::from(!word);
        }
        for word in words(to) {
            sum += u32::from(word);
        }
        while sum > 0xffff {
            sum = (sum & 0xffff) + (sum >> 16);
        }
        self.bytes[at..at + 2].copy_from_slice(&(!(sum as u16)).to_be_bytes());
    }

    /// Whether a packet from outside may go in: what the guest may have asked for, and what is
    /// `published`. Other packets would reach listeners that nobody meant to publish.
    ///
    /// Nothing is remembered of what the guest asked for, so this goes by what packets say. A TCP
    /// connection begins with a segment that says so, and one that is answered has a SYN and an
    /// ACK. A datagram says nothing, and is taken for an answer when it is for a port that guests
    /// send from.
    pub fn may_enter(&self, published: &[PortMapping]) -> bool {
        if !self.begins() {
            // Useless without the first fragment, which was judged by its ports.
            return true;
        }
        let is_published = |proto| {
            let port = self.word(self.payload + 2);
            let mut mappings = published.iter();
            mappings.any(|mapping| mapping.proto == proto && mapping.guest_port == port)
        };
        match self.bytes[9] {
            TCP => self.bytes[self.payload + 13] & 0x12 != 0x02 || is_published(Protocol::Tcp),
            UDP => self.word(self.payload + 2) >= EPHEMERAL || is_published(Protocol::Udp),
            // An echo's answer, or an error.
            _ => self.bytes[self.payload] == 0 || self.is_error(),
        }
    }
}

/// Whom the guest asked last at port 53, from each of its ports, which only the VM's host knows.
///
/// A proxy has every answer of its name server come from [`RESOLVER`], also one to a guest that
/// asked that server by its own address, which would not take it. The host sees the questions and
/// puts the address back. None of this moves with the VM: a guest that asks again is known again.
/// It has at most one entry for each port of TCP and of UDP.
#[derive(Default)]
pub struct Questions(Mutex<HashMap<(u8, u16), Ipv4Addr>>);

impl Questions {
    fn asked(&self) -> MutexGuard<'_, HashMap<(u8, u16), Ipv4Addr>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The guest sends this.
    pub fn sent(&self, bytes: &mut [u8]) {
        let Some(packet) = Packet::parse(bytes) else {
            return;
        };
        let protocol = packet.bytes[9];
        if protocol != ICMP && packet.begins() && packet.word(packet.payload + 2) == 53 {
            let port = packet.word(packet.payload);
            self.asked().insert((protocol, port), packet.destination());
        }
    }

    /// This is for the guest, from a proxy whose name server is `server`. Only the part of a
    /// datagram that has the ports is changed, so a fragmented answer stays as it was.
    pub fn received(&self, bytes: &mut [u8], server: Ipv4Addr) {
        let Some(mut packet) = Packet::parse(bytes) else {
            return;
        };
        let protocol = packet.bytes[9];
        if packet.source() != RESOLVER || protocol == ICMP || !packet.begins() {
            return;
        }
        let port = packet.word(packet.payload + 2);
        if self.asked().get(&(protocol, port)) == Some(&server) {
            packet.answer(RESOLVER, server);
        }
    }
}

/// What the sender of `packet`, which is longer than the way out can carry, has to hear: an error
/// that names `mtu`. A guest that was saved elsewhere may know of a wider way.
pub fn too_long(packet: &[u8], mtu: u32) -> Option<Vec<u8>> {
    let header = packet.get(..20)?;
    if header[0] >> 4 != 4 || packet.len() < 28 {
        return None;
    }
    let quoted = &packet[..(usize::from(header[0] & 15) * 4 + 8).min(packet.len())];
    let length = 28 + quoted.len();
    let mut error = vec![0x45, 0, 0, length as u8, 0, 0, 0, 0, 64, ICMP, 0, 0];
    // From where the packet was going, as from a router on the way.
    error.extend(&header[16..20]);
    error.extend(&header[12..16]);
    error.extend([3, 4, 0, 0, 0, 0]);
    error.extend(u16::try_from(mtu).unwrap_or(u16::MAX).to_be_bytes());
    error.extend(quoted);
    for (at, covered) in [(10, 0..20), (22, 20..length)] {
        let sum = checksum(&error[covered]);
        error[at..at + 2].copy_from_slice(&sum.to_be_bytes());
    }
    Some(error)
}

fn checksum(bytes: &[u8]) -> u16 {
    let pairs = bytes.chunks(2);
    let mut sum: u32 = pairs
        .map(|pair| u32::from(u16::from_be_bytes([pair[0], *pair.get(1).unwrap_or(&0)])))
        .sum();
    while sum > 0xffff {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

#[cfg(test)]
mod tests {
    use super::*;

    const GUEST: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 100);
    const OWN: Ipv4Addr = Ipv4Addr::new(100, 64, 3, 7);
    const PEER: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 9);

    fn sum(parts: &[&[u8]]) -> u16 {
        // All but the last are of even length.
        checksum(&parts.concat())
    }

    /// A packet with every checksum right.
    fn packet(protocol: u8, from: Ipv4Addr, to: Ipv4Addr, payload: &[u8]) -> Vec<u8> {
        let mut ip = vec![0x45, 0, 0, 0, 1, 2, 0x40, 0, 64, protocol, 0, 0];
        ip.extend(from.octets());
        ip.extend(to.octets());
        let length = (20 + payload.len()) as u16;
        ip[2..4].copy_from_slice(&length.to_be_bytes());
        let header = sum(&[&ip]);
        ip[10..12].copy_from_slice(&header.to_be_bytes());
        ip.extend(payload);
        let at = match protocol {
            TCP => 16,
            UDP => 6,
            _ => 2,
        };
        ip[20 + at..22 + at].fill(0);
        let check = covered(&ip).to_be_bytes();
        ip[20 + at..22 + at].copy_from_slice(&check);
        ip
    }

    /// What the payload's checksum covers, summed: 0 when that checksum is in it and right.
    fn covered(ip: &[u8]) -> u16 {
        let length = (ip.len() as u16 - 20).to_be_bytes();
        match ip[9] {
            ICMP => sum(&[&ip[20..]]),
            protocol => sum(&[&ip[12..20], &[0, protocol], &length, &ip[20..]]),
        }
    }

    fn tcp(from: u16, to: u16, flags: u8) -> Vec<u8> {
        let mut segment = vec![0; 20];
        segment[..2].copy_from_slice(&from.to_be_bytes());
        segment[2..4].copy_from_slice(&to.to_be_bytes());
        segment[12] = 0x50;
        segment[13] = flags;
        segment.extend(b"odd");
        segment
    }

    fn udp(from: u16, to: u16, data: &[u8]) -> Vec<u8> {
        let mut datagram = Vec::new();
        for word in [from, to, 8 + data.len() as u16, 0] {
            datagram.extend(word.to_be_bytes());
        }
        datagram.extend(data);
        datagram
    }

    #[test]
    fn a_packet_leaves_from_the_vms_address_and_its_answer_enters_with_every_checksum_right() {
        for (protocol, payload) in [
            (TCP, tcp(40000, 443, 0x18)),
            (UDP, udp(40000, 53, b"query")),
            (ICMP, vec![8, 0, 0, 0, 0, 1, 0, 2, 9]),
        ] {
            let mut out = packet(protocol, GUEST, PEER, &payload);
            Packet::parse(&mut out).unwrap().leave(GUEST, OWN);
            assert_eq!(out, packet(protocol, OWN, PEER, &payload));
            let mut back = packet(protocol, PEER, OWN, &payload);
            Packet::parse(&mut back).unwrap().enter(OWN, GUEST);
            assert_eq!(back, packet(protocol, PEER, GUEST, &payload));
        }
    }

    #[test]
    fn only_an_answer_to_a_question_put_to_the_server_itself_comes_from_the_server() {
        const SERVER: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 53);
        const OTHER: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 54);
        let questions = Questions::default();
        let question = |port, to| packet(UDP, GUEST, to, &udp(port, 53, b"q"));
        let answer = |port, from| packet(UDP, from, GUEST, &udp(53, port, b"a"));
        let received = |port| {
            let mut received = answer(port, RESOLVER);
            questions.received(&mut received, SERVER);
            received
        };
        // The last question from a port says how its answer is addressed.
        for (to, from) in [(SERVER, SERVER), (RESOLVER, RESOLVER), (OTHER, RESOLVER)] {
            questions.sent(&mut question(40000, to));
            assert_eq!(received(40000), answer(40000, from), "asked {to}");
        }
        // Nothing is known of a port that did not ask, as after a move.
        assert_eq!(received(40001), answer(40001, RESOLVER));
        // TCP has ports of its own.
        questions.sent(&mut packet(TCP, GUEST, SERVER, &tcp(40001, 53, 0x02)));
        assert_eq!(received(40001), answer(40001, RESOLVER));
        let mut syn_ack = packet(TCP, RESOLVER, GUEST, &tcp(53, 40001, 0x12));
        questions.received(&mut syn_ack, SERVER);
        assert_eq!(syn_ack, packet(TCP, SERVER, GUEST, &tcp(53, 40001, 0x12)));
    }

    #[test]
    fn a_datagram_without_a_checksum_stays_without_and_one_with_keeps_one() {
        let mut out = packet(UDP, GUEST, PEER, &udp(40000, 53, b""));
        out[26..28].fill(0);
        Packet::parse(&mut out).unwrap().leave(GUEST, OWN);
        assert_eq!(out[26..28], [0, 0]);
        // Over all data there is, a sum that comes out as zero is sent as its other form.
        for data in 0..=u16::MAX {
            let datagram = udp(40000, 53, &data.to_be_bytes());
            let mut out = packet(UDP, GUEST, PEER, &datagram);
            if out[26..28] == [0, 0] {
                out[26..28].fill(0xff);
            }
            Packet::parse(&mut out).unwrap().leave(GUEST, OWN);
            assert_ne!(out[26..28], [0, 0], "{data}");
            assert_eq!(covered(&out), 0, "{data}");
        }
    }

    /// Without this the guest's kernel does not know which connection an error is about, and
    /// path MTU discovery fails.
    #[test]
    fn an_error_quotes_the_packet_as_its_sender_knows_it() {
        let quoting = |inner: &[u8]| {
            let mut error = vec![3, 4, 0, 0, 0, 0, 5, 0];
            error.extend(&inner[..28]);
            error
        };
        let sent = |from| packet(TCP, from, PEER, &tcp(40000, 443, 0x10));
        let router = Ipv4Addr::new(198, 51, 100, 1);
        let mut error = packet(ICMP, router, OWN, &quoting(&sent(OWN)));
        Packet::parse(&mut error).unwrap().enter(OWN, GUEST);
        assert_eq!(error[20 + 8..][..20], sent(GUEST)[..20]);
        assert_eq!((sum(&[&error[..20]]), covered(&error)), (0, 0));

        // And the guest's own error about what it was sent.
        let got = |to| packet(UDP, PEER, to, &udp(5000, 7, b""));
        let mut error = packet(ICMP, GUEST, PEER, &quoting(&got(GUEST)));
        Packet::parse(&mut error).unwrap().leave(GUEST, OWN);
        assert_eq!(error[20 + 8..][..20], got(OWN)[..20]);
        assert_eq!((sum(&[&error[..20]]), covered(&error)), (0, 0));
    }

    #[test]
    fn a_question_goes_to_the_name_server_there_is_and_its_answer_comes_from_the_one_asked() {
        let (known, real) = (Ipv4Addr::new(10, 0, 2, 3), Ipv4Addr::new(192, 0, 2, 53));
        let question = udp(40000, 53, b"name?");
        let mut out = packet(UDP, GUEST, known, &question);
        Packet::parse(&mut out).unwrap().ask(known, real);
        assert_eq!(out, packet(UDP, GUEST, real, &question));
        let answer = udp(53, 40000, b"name!");
        let mut back = packet(UDP, real, GUEST, &answer);
        Packet::parse(&mut back).unwrap().answer(real, known);
        assert_eq!(back, packet(UDP, known, GUEST, &answer));
        // Another service of that machine is not the name server.
        let mut other = packet(TCP, real, GUEST, &tcp(443, 40000, 0x10));
        let same = other.clone();
        Packet::parse(&mut other).unwrap().answer(real, known);
        assert_eq!(other, same);
    }

    #[test]
    fn a_packet_that_is_too_long_is_answered_with_what_would_fit() {
        let long = packet(TCP, GUEST, PEER, &tcp(40000, 443, 0x10));
        let error = too_long(&long, 1400).unwrap();
        assert_eq!((sum(&[&error[..20]]), covered(&error)), (0, 0));
        assert_eq!(
            error[12..20],
            [&PEER.octets()[..], &GUEST.octets()].concat()
        );
        assert_eq!(error[20..28], [3, 4, error[22], error[23], 0, 0, 5, 120]);
        assert_eq!(error[28..], long[..28]);
        for length in 0..28 {
            assert!(too_long(&long[..length], 1400).is_none());
        }
    }

    #[test]
    fn a_later_fragment_has_only_its_header_changed() {
        let mut late = packet(TCP, GUEST, PEER, &tcp(40000, 443, 0x10));
        late[6..8].copy_from_slice(&[0, 9]);
        late[10..12].fill(0);
        let header = sum(&[&late[..20]]).to_be_bytes();
        late[10..12].copy_from_slice(&header);
        let data = late[20..].to_vec();
        let mut packet = Packet::parse(&mut late).unwrap();
        packet.leave(GUEST, OWN);
        assert!(packet.may_enter(&[]));
        assert_eq!(packet.source(), OWN);
        assert_eq!((sum(&[&late[..20]]), &late[20..]), (0, &data[..]));
    }

    #[test]
    fn only_what_is_published_or_answers_the_guest_enters() {
        let published =
            [(8080, Protocol::Tcp), (5353, Protocol::Udp)].map(|(port, proto)| PortMapping {
                host_ip: None,
                host_port: 1,
                guest_port: port,
                proto,
                loopback_client: false,
            });
        let (syn, answer, reset) = (0x02, 0x12, 0x14);
        for (protocol, payload, enters) in [
            (TCP, tcp(443, 8080, syn), true),
            (TCP, tcp(443, 5353, syn), false),
            (TCP, tcp(443, 22, syn), false),
            (TCP, tcp(443, 40000, syn), false),
            (TCP, tcp(443, 40000, syn | 0xc0), false),
            (TCP, tcp(443, 40000, answer), true),
            (TCP, tcp(443, 40000, reset), true),
            (TCP, tcp(443, 40000, 0x10), true),
            (UDP, udp(53, 40000, b""), true),
            (UDP, udp(53, 5353, b""), true),
            (UDP, udp(53, 8080, b""), false),
            (ICMP, vec![0; 8], true),
            (ICMP, vec![8, 0, 0, 0, 0, 0, 0, 0], false),
            (ICMP, vec![3, 1, 0, 0, 0, 0, 0, 0], true),
            (ICMP, vec![5, 1, 0, 0, 0, 0, 0, 0], false),
        ] {
            let mut bytes = packet(protocol, PEER, OWN, &payload);
            let entered = Packet::parse(&mut bytes).unwrap().may_enter(&published);
            assert_eq!(entered, enters, "{protocol} {payload:?}");
        }
    }

    #[test]
    fn what_is_cut_short_or_not_carried_is_no_packet() {
        let whole = packet(TCP, GUEST, PEER, &tcp(1, 2, 0x10));
        for length in 0..whole.len() {
            assert!(Packet::parse(&mut whole[..length].to_vec()).is_none());
        }
        for (at, byte) in [(0, 0x65), (0, 0x44), (0, 0x4f), (9, 47), (3, 30)] {
            let mut bad = whole.clone();
            bad[at] = byte;
            assert!(Packet::parse(&mut bad).is_none(), "{at} {byte}");
        }
        for (protocol, shortest) in [(TCP, 20), (UDP, 8), (ICMP, 8)] {
            let mut short = packet(TCP, GUEST, PEER, &[0; 19]);
            short[9] = protocol;
            short.truncate(20 + shortest - 1);
            short[3] = short.len() as u8;
            assert!(Packet::parse(&mut short).is_none(), "{protocol}");
        }
    }
}
