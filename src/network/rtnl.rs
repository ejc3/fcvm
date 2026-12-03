//! The few rtnetlink requests the namespace agent makes, spoken directly: a bridge, link
//! attributes, an address, and dumps to read back what a namespace holds.
//!
//! Every request is acknowledged (`NLM_F_ACK`) and its error returned, so a refused step
//! is the caller's error at that step, as a failed `ip` command was. The socket subscribes
//! to no multicast group: the kernel walks every NETLINK_ROUTE multicast subscriber on the
//! host for each link notification it sends, in any namespace, so a listener per namespace
//! lengthens every `rtnl_mutex` hold on the host.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

const NLMSG_HDRLEN: usize = 16;
const NLMSG_ERROR: u16 = 2;
const NLMSG_DONE: u16 = 3;

const NLM_F_REQUEST: u16 = 0x1;
const NLM_F_ACK: u16 = 0x4;
const NLM_F_DUMP: u16 = 0x300;
const NLM_F_EXCL: u16 = 0x200;
const NLM_F_CREATE: u16 = 0x400;

pub const RTM_NEWLINK: u16 = 16;
pub const RTM_GETLINK: u16 = 18;
pub const RTM_NEWADDR: u16 = 20;
pub const RTM_DELADDR: u16 = 21;
pub const RTM_GETADDR: u16 = 22;
pub const RTM_GETROUTE: u16 = 26;
pub const RTM_NEWNEIGH: u16 = 28;
pub const RTM_DELNEIGH: u16 = 29;
pub const RTM_GETNEIGH: u16 = 30;
pub const RTM_GETRULE: u16 = 34;
pub const RTM_GETQDISC: u16 = 38;
pub const RTM_GETNETCONF: u16 = 82;

const IFLA_ADDRESS: u16 = 1;
const IFLA_IFNAME: u16 = 3;
const IFLA_MTU: u16 = 4;
const IFLA_MASTER: u16 = 10;
const IFLA_LINKINFO: u16 = 18;
const IFLA_INFO_KIND: u16 = 1;
const IFLA_AF_SPEC: u16 = 26;
const IFLA_INET6_ADDR_GEN_MODE: u16 = 8;
const IN6_ADDR_GEN_MODE_NONE: u8 = 1;

const IFA_ADDRESS: u16 = 1;
const IFA_LOCAL: u16 = 2;

/// One attribute: `rtattr` header, the value, padding to four bytes.
fn attr(out: &mut Vec<u8>, kind: u16, value: &[u8]) {
    let len = 4 + value.len();
    out.extend_from_slice(&(len as u16).to_ne_bytes());
    out.extend_from_slice(&kind.to_ne_bytes());
    out.extend_from_slice(value);
    out.resize(out.len().next_multiple_of(4), 0);
}

/// `struct ifinfomsg` for the link `index`, setting the `flags` named in `change`.
fn ifinfomsg(index: u32, flags: u32, change: u32) -> Vec<u8> {
    let mut out = vec![libc::AF_UNSPEC as u8, 0, 0, 0];
    out.extend_from_slice(&(index as i32).to_ne_bytes());
    out.extend_from_slice(&flags.to_ne_bytes());
    out.extend_from_slice(&change.to_ne_bytes());
    out
}

/// What [`Rtnl::set_link`] changes about one link.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LinkChange {
    pub mtu: Option<u32>,
    /// The bridge the link becomes a port of.
    pub master: Option<u32>,
    pub up: bool,
    /// No automatic IPv6 link-local address (`addrgenmode none`): nothing in a VM's
    /// namespace speaks IPv6 from the namespace's own stack, and the address, its
    /// duplicate detection and its multicast memberships are work on every carrier change.
    pub no_ipv6_link_local: bool,
}

/// A message the kernel sent back: its type and its payload after the netlink header.
pub struct Message {
    pub kind: u16,
    pub payload: Vec<u8>,
}

impl Message {
    /// The attributes that follow a fixed header of `skip` bytes, as `(type, value)`.
    pub fn attrs(&self, skip: usize) -> Vec<(u16, &[u8])> {
        let mut found = Vec::new();
        let mut rest = self.payload.get(skip.next_multiple_of(4)..).unwrap_or(&[]);
        while rest.len() >= 4 {
            let len = u16::from_ne_bytes([rest[0], rest[1]]) as usize;
            let kind = u16::from_ne_bytes([rest[2], rest[3]]) & 0x3fff;
            if len < 4 || len > rest.len() {
                break;
            }
            found.push((kind, &rest[4..len]));
            rest = rest.get(len.next_multiple_of(4)..).unwrap_or(&[]);
        }
        found
    }
}

/// How many times [`Rtnl::dump`] asks for a dump the kernel keeps interrupting.
const DUMP_ATTEMPTS: usize = 4;
/// `NLM_F_DUMP_INTR`: set on a dump's messages when the table changed under it.
const NLM_F_DUMP_INTR: u16 = 0x10;
const INTERRUPTED_DUMP: &str =
    "the kernel interrupted the dump: the table changed while it was read";

fn is_interrupted_dump(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::Interrupted && error.to_string().contains(INTERRUPTED_DUMP)
}

/// Take the messages of request `sequence` out of one datagram into `messages`, and say
/// whether the request is finished (its acknowledgement or the end of its dump was in the
/// datagram).
///
/// Errors: a kernel error, in an `NLMSG_ERROR` or in the code an `NLMSG_DONE` carries (a
/// dump that failed part-way ends with one), and a dump any of whose messages has
/// `NLM_F_DUMP_INTR`. The last is reported at the dump's end, so the socket is left with
/// nothing of this request unread.
fn take_replies(
    datagram: &[u8],
    sequence: u32,
    messages: &mut Vec<Message>,
    interrupted: &mut bool,
) -> io::Result<bool> {
    let mut rest = datagram;
    while rest.len() >= NLMSG_HDRLEN {
        let len = u32::from_ne_bytes(rest[0..4].try_into().unwrap()) as usize;
        let kind = u16::from_ne_bytes(rest[4..6].try_into().unwrap());
        let flags = u16::from_ne_bytes(rest[6..8].try_into().unwrap());
        let seq = u32::from_ne_bytes(rest[8..12].try_into().unwrap());
        if len < NLMSG_HDRLEN || len > rest.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "truncated netlink message",
            ));
        }
        let payload = &rest[NLMSG_HDRLEN..len];
        rest = rest.get(len.next_multiple_of(4)..).unwrap_or(&[]);
        if seq != sequence {
            continue;
        }
        if flags & NLM_F_DUMP_INTR != 0 {
            *interrupted = true;
        }
        let code = || {
            payload
                .get(0..4)
                .map(|b| i32::from_ne_bytes(b.try_into().unwrap()))
        };
        match kind {
            NLMSG_ERROR => {
                let code = code().unwrap_or(-libc::EIO);
                if code != 0 {
                    return Err(io::Error::from_raw_os_error(-code));
                }
                return Ok(true);
            }
            NLMSG_DONE => {
                // The end of a dump carries the dump's own result; an old kernel sends
                // none, which is success.
                if let Some(code) = code().filter(|code| *code < 0) {
                    return Err(io::Error::from_raw_os_error(-code));
                }
                if *interrupted {
                    return Err(io::Error::new(io::ErrorKind::Interrupted, INTERRUPTED_DUMP));
                }
                return Ok(true);
            }
            _ => messages.push(Message {
                kind,
                payload: payload.to_vec(),
            }),
        }
    }
    Ok(false)
}

/// A NETLINK_ROUTE socket in the calling process's network namespace.
pub struct Rtnl {
    socket: OwnedFd,
    sequence: u32,
}

impl Rtnl {
    pub fn open() -> io::Result<Self> {
        Self::open_protocol(libc::NETLINK_ROUTE)
    }

    /// A netlink socket of another protocol (`NETLINK_NETFILTER`, `NETLINK_SOCK_DIAG`),
    /// with the same request, acknowledgement and dump framing.
    pub fn open_protocol(protocol: libc::c_int) -> io::Result<Self> {
        // SAFETY: socket takes no pointers.
        let fd = unsafe {
            libc::socket(
                libc::AF_NETLINK,
                libc::SOCK_RAW | libc::SOCK_CLOEXEC,
                protocol,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: socket returned a new descriptor nothing else owns.
        let socket = unsafe { OwnedFd::from_raw_fd(fd) };
        // Strict checking makes the kernel refuse a dump request it would otherwise answer
        // with every object, filter ignored. A socket without it is not used: a dump that
        // silently ignored its filter would read as a namespace's whole state.
        let on: libc::c_int = 1;
        // SAFETY: the option value is one int that outlives the call.
        let set = unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                libc::SOL_NETLINK,
                libc::NETLINK_GET_STRICT_CHK,
                (&on as *const libc::c_int).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        if set != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            socket,
            sequence: 0,
        })
    }

    fn send(&mut self, kind: u16, flags: u16, payload: &[u8]) -> io::Result<u32> {
        self.sequence += 1;
        let mut message = Vec::with_capacity(NLMSG_HDRLEN + payload.len());
        message.extend_from_slice(&((NLMSG_HDRLEN + payload.len()) as u32).to_ne_bytes());
        message.extend_from_slice(&kind.to_ne_bytes());
        message.extend_from_slice(&(NLM_F_REQUEST | flags).to_ne_bytes());
        message.extend_from_slice(&self.sequence.to_ne_bytes());
        message.extend_from_slice(&0u32.to_ne_bytes());
        message.extend_from_slice(payload);
        // SAFETY: the buffer outlives the call.
        let sent = unsafe {
            libc::send(
                self.socket.as_raw_fd(),
                message.as_ptr().cast(),
                message.len(),
                0,
            )
        };
        if sent < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(self.sequence)
    }

    /// Read replies to request `sequence` until its acknowledgement or the end of its dump,
    /// collecting everything else it was sent. A kernel error becomes this call's error,
    /// and so does a dump the kernel says was interrupted ([`take_replies`]).
    fn replies(&mut self, sequence: u32) -> io::Result<Vec<Message>> {
        let mut messages = Vec::new();
        let mut interrupted = false;
        let mut buffer = vec![0u8; 64 * 1024];
        loop {
            // SAFETY: the buffer is writable for its whole length.
            let got = unsafe {
                libc::recv(
                    self.socket.as_raw_fd(),
                    buffer.as_mut_ptr().cast(),
                    buffer.len(),
                    0,
                )
            };
            if got < 0 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(error);
            }
            if take_replies(
                &buffer[..got as usize],
                sequence,
                &mut messages,
                &mut interrupted,
            )? {
                return Ok(messages);
            }
        }
    }

    /// A change request: sent with `NLM_F_ACK`, done when the kernel acknowledges it.
    pub fn change(&mut self, kind: u16, flags: u16, payload: &[u8]) -> io::Result<()> {
        let sequence = self.send(kind, NLM_F_ACK | flags, payload)?;
        self.replies(sequence).map(drop)
    }

    /// Every object of one kind in this namespace (`RTM_GET*` with `NLM_F_DUMP`).
    /// `header` is the request's fixed header, zeroed but for the address family.
    ///
    /// A dump the kernel marks interrupted (the table changed while it was read, so the
    /// listing may miss or repeat objects) is asked for again, a few times, and is an error
    /// after that: a listing known to be inconsistent is never returned.
    pub fn dump(&mut self, kind: u16, header: &[u8]) -> io::Result<Vec<Message>> {
        let mut last = None;
        for _ in 0..DUMP_ATTEMPTS {
            let sequence = self.send(kind, NLM_F_DUMP, header)?;
            match self.replies(sequence) {
                Err(error) if is_interrupted_dump(&error) => last = Some(error),
                other => return other,
            }
        }
        Err(last.expect("at least one attempt was made"))
    }

    /// `ip link add NAME address MAC type bridge`.
    pub fn add_bridge(&mut self, name: &str, mac: [u8; 6]) -> io::Result<()> {
        let mut payload = ifinfomsg(0, 0, 0);
        let mut ifname = name.as_bytes().to_vec();
        ifname.push(0);
        attr(&mut payload, IFLA_IFNAME, &ifname);
        attr(&mut payload, IFLA_ADDRESS, &mac);
        let mut info = Vec::new();
        attr(&mut info, IFLA_INFO_KIND, b"bridge");
        attr(&mut payload, IFLA_LINKINFO, &info);
        self.change(RTM_NEWLINK, NLM_F_CREATE | NLM_F_EXCL, &payload)
    }

    /// `ip link set dev INDEX ...`: every change of `change` in one request, so in one
    /// `rtnl_mutex` hold. The kernel applies the MTU, then the master, then the flags, then
    /// the address generation mode: a link that can have a carrier when it comes up must
    /// get `no_ipv6_link_local` in an earlier request than `up`, or it generates an address
    /// in between (`netns_agent::build` does that for the bridge).
    pub fn set_link(&mut self, index: u32, change: &LinkChange) -> io::Result<()> {
        let up = if change.up { libc::IFF_UP as u32 } else { 0 };
        let mut payload = ifinfomsg(index, up, up);
        if let Some(mtu) = change.mtu {
            attr(&mut payload, IFLA_MTU, &mtu.to_ne_bytes());
        }
        if let Some(master) = change.master {
            attr(&mut payload, IFLA_MASTER, &master.to_ne_bytes());
        }
        if change.no_ipv6_link_local {
            let mut mode = Vec::new();
            attr(
                &mut mode,
                IFLA_INET6_ADDR_GEN_MODE,
                &[IN6_ADDR_GEN_MODE_NONE],
            );
            let mut inet6 = Vec::new();
            attr(&mut inet6, libc::AF_INET6 as u16, &mode);
            attr(&mut payload, IFLA_AF_SPEC, &inet6);
        }
        self.change(RTM_NEWLINK, 0, &payload)
    }

    /// `ip addr add ADDRESS/PREFIX dev INDEX`.
    pub fn add_address(
        &mut self,
        index: u32,
        address: std::net::Ipv4Addr,
        prefix: u8,
    ) -> io::Result<()> {
        // struct ifaddrmsg: family, prefix length, flags, scope, index.
        let mut payload = vec![libc::AF_INET as u8, prefix, 0, 0];
        payload.extend_from_slice(&index.to_ne_bytes());
        attr(&mut payload, IFA_LOCAL, &address.octets());
        attr(&mut payload, IFA_ADDRESS, &address.octets());
        self.change(RTM_NEWADDR, NLM_F_CREATE | NLM_F_EXCL, &payload)
    }
}

pub const RTM_NEWROUTE: u16 = 24;
const RTA_DST: u16 = 1;
const RTA_OIF: u16 = 4;
const RTA_GATEWAY: u16 = 5;
/// `rtm_flags`: answer with the FIB entry the lookup matched (its prefix, type and
/// nexthop), not with the route the lookup resolved to (`ip route get fibmatch`).
const RTM_F_FIB_MATCH: u32 = 0x2000;
/// `rtm_type` of an ordinary route.
pub const RTN_UNICAST: u8 = 1;
/// `rtm_type` of an address of this host.
pub const RTN_LOCAL: u8 = 2;
/// `RT_SCOPE_LINK`: a route's destinations are on the link itself.
pub const RT_SCOPE_LINK: u8 = 253;
/// `rtm_protocol` of a route the kernel made itself, such as an address's network.
pub const RTPROT_KERNEL: u8 = 2;
const NLM_F_REPLACE: u16 = 0x100;

/// One IPv4 route the kernel answered a lookup with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Route {
    /// `rtm_type`: [`RTN_UNICAST`], [`RTN_LOCAL`], or another kind.
    pub kind: u8,
    /// The prefix length of the matched entry (32 for a resolved lookup).
    pub prefix_len: u8,
    /// `rtm_protocol`: [`RTPROT_KERNEL`] for the route the kernel made for an address.
    pub protocol: u8,
    /// `rtm_scope`: [`RT_SCOPE_LINK`] for a network reached straight on a link, universe
    /// (0) for one reached through a gateway, a multipath route's included.
    pub scope: u8,
    pub gateway: Option<std::net::Ipv4Addr>,
    /// The output link, absent for a multipath route.
    pub oif: Option<u32>,
}

/// `struct rtmsg` for an IPv4 route: family, destination prefix, source prefix, tos,
/// table, protocol, scope, type, flags.
fn rtmsg(dst_len: u8, table: u8, protocol: u8, scope: u8, kind: u8, flags: u32) -> Vec<u8> {
    let mut out = vec![
        libc::AF_INET as u8,
        dst_len,
        0,
        0,
        table,
        protocol,
        scope,
        kind,
    ];
    out.extend_from_slice(&flags.to_ne_bytes());
    out
}

/// The route in an `RTM_NEWROUTE` message.
fn parse_route(message: &Message) -> io::Result<Route> {
    let header = message
        .payload
        .get(..12)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "short rtmsg"))?;
    let mut route = Route {
        kind: header[7],
        prefix_len: header[1],
        protocol: header[5],
        scope: header[6],
        gateway: None,
        oif: None,
    };
    for (kind, value) in message.attrs(12) {
        match kind {
            RTA_OIF if value.len() == 4 => {
                route.oif = Some(u32::from_ne_bytes(value.try_into().unwrap()))
            }
            RTA_GATEWAY if value.len() == 4 => {
                route.gateway = Some(<[u8; 4]>::try_from(value).unwrap().into())
            }
            _ => {}
        }
    }
    Ok(route)
}

/// Whether a [`Rtnl::route_get`] error says that no usable route covers the address: none
/// at all (`ENETUNREACH`), or an `unreachable` (`EHOSTUNREACH`), `prohibit` (`EACCES`) or
/// `blackhole` (`EINVAL`) entry. Such an address is on no network of the host's.
pub fn is_no_route(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::ENETUNREACH | libc::EHOSTUNREACH | libc::EACCES | libc::EINVAL)
    )
}

impl Rtnl {
    /// A request answered with messages and then an acknowledgement (`RTM_GET*` for one
    /// object): the messages.
    fn request(&mut self, kind: u16, payload: &[u8]) -> io::Result<Vec<Message>> {
        let sequence = self.send(kind, NLM_F_ACK, payload)?;
        self.replies(sequence)
    }

    /// `ip route get ADDRESS`, or with `fib_match` `ip route get fibmatch ADDRESS`: one
    /// lookup in this namespace's routing tables, whatever their size.
    ///
    /// With `fib_match` an address of this host is answered with its `local` entry, which
    /// names the link holding the address, and any other address with the entry it falls
    /// in (a connected network, a gateway route, the default route). Without it the answer
    /// is the route a packet to the address takes. An address with no route is the error
    /// `ENETUNREACH`.
    pub fn route_get(&mut self, address: std::net::Ipv4Addr, fib_match: bool) -> io::Result<Route> {
        let flags = if fib_match { RTM_F_FIB_MATCH } else { 0 };
        let mut payload = rtmsg(32, 0, 0, 0, 0, flags);
        attr(&mut payload, RTA_DST, &address.octets());
        let replies = self.request(RTM_GETROUTE, &payload)?;
        let reply = replies
            .iter()
            .find(|m| m.kind == RTM_NEWROUTE)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "no route in the reply"))?;
        parse_route(reply)
    }

    /// `ip route replace DESTINATION/PREFIX via GATEWAY dev INDEX` in the main table.
    pub fn replace_route(
        &mut self,
        destination: std::net::Ipv4Addr,
        prefix: u8,
        gateway: std::net::Ipv4Addr,
        index: u32,
    ) -> io::Result<()> {
        const RT_TABLE_MAIN: u8 = 254;
        const RTPROT_BOOT: u8 = 3;
        const RT_SCOPE_UNIVERSE: u8 = 0;
        let mut payload = rtmsg(
            prefix,
            RT_TABLE_MAIN,
            RTPROT_BOOT,
            RT_SCOPE_UNIVERSE,
            RTN_UNICAST,
            0,
        );
        attr(&mut payload, RTA_DST, &destination.octets());
        attr(&mut payload, RTA_GATEWAY, &gateway.octets());
        attr(&mut payload, RTA_OIF, &index.to_ne_bytes());
        self.change(RTM_NEWROUTE, NLM_F_CREATE | NLM_F_REPLACE, &payload)
    }

    /// `ip addr del ADDRESS/PREFIX dev INDEX`.
    pub fn del_address(
        &mut self,
        index: u32,
        address: std::net::Ipv4Addr,
        prefix: u8,
    ) -> io::Result<()> {
        let mut payload = vec![libc::AF_INET as u8, prefix, 0, 0];
        payload.extend_from_slice(&index.to_ne_bytes());
        attr(&mut payload, IFA_LOCAL, &address.octets());
        attr(&mut payload, IFA_ADDRESS, &address.octets());
        self.change(RTM_DELADDR, 0, &payload)
    }
}

const NDA_DST: u16 = 1;
impl Rtnl {
    /// Delete the neighbour entry for `address` (4 or 16 bytes) on link `index`, whatever
    /// its state: `ip neigh del ADDRESS dev INDEX`.
    pub fn del_neighbour(&mut self, index: u32, family: u8, address: &[u8]) -> io::Result<()> {
        // struct ndmsg: family, two pad bytes, a pad short, index, state, flags, type.
        let mut payload = vec![family, 0, 0, 0];
        payload.extend_from_slice(&(index as i32).to_ne_bytes());
        payload.extend_from_slice(&[0, 0, 0, 0]);
        attr(&mut payload, NDA_DST, address);
        self.change(RTM_DELNEIGH, 0, &payload)
    }

    /// Have the bridge `index` forget every address it learned:
    /// `ip link set dev BRIDGE type bridge fdb_flush`. The kernel removes the entries that
    /// are not static, on every port; a port's own address and an entry added to stay are
    /// static and remain.
    ///
    /// Not one `RTM_DELNEIGH` per entry (`bridge fdb del`): Linux 6.14 refuses that
    /// request with EPERM to the root of an unprivileged user's namespace (seen on the
    /// x86_64 CI runners, 6.14.0-1018-aws; 7.0 and later allow it), which failed every
    /// reset there. That 6.14 refuses it is known from those runs' error, not from reading
    /// its source. A link change needs CAP_NET_ADMIN in the namespace's own user
    /// namespace only, and it is the request this module already makes to build the
    /// bridge.
    pub fn flush_learned_addresses(&mut self, index: u32) -> io::Result<()> {
        const IFLA_INFO_DATA: u16 = 2;
        const IFLA_BR_FDB_FLUSH: u16 = 21;
        let mut data = Vec::new();
        attr(&mut data, IFLA_BR_FDB_FLUSH, &[]);
        let mut info = Vec::new();
        attr(&mut info, IFLA_INFO_KIND, b"bridge\0");
        attr(&mut info, IFLA_INFO_DATA, &data);
        let mut payload = ifinfomsg(index, 0, 0);
        attr(&mut payload, IFLA_LINKINFO, &info);
        self.change(RTM_NEWLINK, 0, &payload)
    }

    /// Remove every IPv4 address of this namespace that is not loopback's and add it
    /// again, and return how many there were.
    ///
    /// The kernel keeps what it learned about a destination from ICMP (a path MTU from
    /// "fragmentation needed", a gateway from a redirect) on the route that leads there, for
    /// ten minutes, and no netlink request deletes such an entry. Removing an address
    /// removes its connected and local routes and everything kept on them; adding it again
    /// makes the routes anew. `ip route flush cache` does the same through a file under
    /// /proc/sys, which a namespace of an unprivileged user does not have and whose lookup
    /// takes a lock every other namespace's lookups take.
    pub fn renew_addresses(&mut self) -> io::Result<usize> {
        const IFA_BROADCAST: u16 = 4;
        const RT_SCOPE_HOST: u8 = 254;
        let addresses = self.dump(RTM_GETADDR, &[libc::AF_INET as u8, 0, 0, 0, 0, 0, 0, 0])?;
        let mut renewed = 0;
        for address in addresses {
            let Some(header) = address.payload.get(..8) else {
                continue;
            };
            if header[3] == RT_SCOPE_HOST {
                continue;
            }
            // struct ifaddrmsg as dumped, without the flags the kernel set on its own
            // (permanent), and the attributes that say what the address is.
            let mut payload = vec![header[0], header[1], 0, header[3]];
            payload.extend_from_slice(&header[4..8]);
            for (kind, value) in address.attrs(8) {
                if [IFA_ADDRESS, IFA_LOCAL, IFA_BROADCAST].contains(&kind) {
                    attr(&mut payload, kind, value);
                }
            }
            self.change(RTM_DELADDR, 0, &payload)?;
            self.change(RTM_NEWADDR, NLM_F_CREATE | NLM_F_EXCL, &payload)?;
            renewed += 1;
        }
        Ok(renewed)
    }
}

/// The index of the link `name` in this namespace.
pub fn link_index(name: &str) -> io::Result<u32> {
    let name = std::ffi::CString::new(name)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "link name holds a NUL"))?;
    // SAFETY: the name is NUL-terminated and outlives the call.
    match unsafe { libc::if_nametoindex(name.as_ptr()) } {
        0 => Err(io::Error::last_os_error()),
        index => Ok(index),
    }
}

/// The name of the link `index` in this namespace, or None when it has none (it was
/// deleted since its index was read).
pub fn link_name(index: u32) -> Option<String> {
    let mut name = [0 as libc::c_char; libc::IF_NAMESIZE];
    // SAFETY: the buffer is IF_NAMESIZE long, as if_indextoname requires.
    let found = unsafe { libc::if_indextoname(index, name.as_mut_ptr()) };
    if found.is_null() {
        return None;
    }
    // SAFETY: if_indextoname wrote a NUL-terminated name into the buffer.
    let name = unsafe { std::ffi::CStr::from_ptr(name.as_ptr()) };
    Some(name.to_string_lossy().into_owned())
}

const TUNSETIFF: libc::c_ulong = 0x4004_54ca;
const TUNSETPERSIST: libc::c_ulong = 0x4004_54cb;
const IFF_TAP: libc::c_short = 0x0002;
const IFF_NO_PI: libc::c_short = 0x1000;

const IFF_VNET_HDR: libc::c_short = 0x4000;

/// Open `/dev/net/tun` and attach the descriptor to the TAP device `name` with `flags`,
/// making the device if it does not exist.
fn attach_tap(name: &str, flags: libc::c_short, open_flags: libc::c_int) -> io::Result<OwnedFd> {
    #[repr(C)]
    struct IfReq {
        name: [u8; libc::IFNAMSIZ],
        flags: libc::c_short,
        pad: [u8; 22],
    }
    if name.len() >= libc::IFNAMSIZ {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("TAP name {name} is too long"),
        ));
    }
    let mut request = IfReq {
        name: [0; libc::IFNAMSIZ],
        flags,
        pad: [0; 22],
    };
    request.name[..name.len()].copy_from_slice(name.as_bytes());
    // SAFETY: the path is a NUL-terminated literal.
    let fd = unsafe { libc::open(c"/dev/net/tun".as_ptr(), libc::O_RDWR | open_flags) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: open returned a new descriptor nothing else owns.
    let tun = unsafe { OwnedFd::from_raw_fd(fd) };
    // The request's type is the libc's choice (c_ulong on glibc, c_int on musl).
    // SAFETY: `request` is a `struct ifreq` that outlives the call.
    if unsafe { libc::ioctl(tun.as_raw_fd(), TUNSETIFF as _, &request) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(tun)
}

/// `ip tuntap add NAME mode tap`: a TAP device that stays when the descriptor that made it
/// closes. Whoever opens it later attaches to this device instead of making one.
pub fn add_tap(name: &str) -> io::Result<()> {
    let tun = attach_tap(name, IFF_TAP | IFF_NO_PI, libc::O_CLOEXEC)?;
    // SAFETY: TUNSETPERSIST takes its argument by value.
    if unsafe { libc::ioctl(tun.as_raw_fd(), TUNSETPERSIST as _, 1 as libc::c_ulong) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// A TAP device made attached, and the queue it is attached by: the device has a carrier
/// from here on and keeps it for as long as the descriptor, or a copy of it, is open.
///
/// A VMM uses the device through a copy of this descriptor. It attaches nothing and, when
/// it exits, detaches nothing, so neither its start nor its stop takes `rtnl_mutex` for the
/// TAP or flips its carrier: on a host with 2000 namespaces an attach and detach by name
/// hold that mutex 1.5 ms or more (`bench/start-rate/pieces/RESULTS.md`, tap-attach). The
/// queue has the flags Firecracker opens a TAP with, virtio-net header included, and is
/// non-blocking, which is a property of the open file and so of every copy.
pub fn add_attached_tap(name: &str) -> io::Result<OwnedFd> {
    attach_tap(
        name,
        IFF_TAP | IFF_NO_PI | IFF_VNET_HDR,
        libc::O_CLOEXEC | libc::O_NONBLOCK,
    )
}

/// Read and discard every frame waiting in the TAP queue `queue`, and say how many there
/// were. The queue holds frames the namespace sent towards the VMM that the VMM had not
/// read; with the queue kept open across VMMs the kernel never purges them (it does at the
/// close of a queue), so they would be the next VMM's first frames.
///
/// This never waits. Non-blocking mode is a flag of the open file description, which
/// every VMM that inherited the queue shares with the holder: one that cleared it would
/// leave a plain read here waiting on an empty queue for ever, with the holder's one
/// thread in it. So the flag is set again first, and each read follows a poll that says a
/// frame is there.
pub fn drain_tap(queue: &OwnedFd) -> io::Result<usize> {
    let mut on: libc::c_int = 1;
    // SAFETY: FIONBIO reads one int through the pointer, which outlives the call.
    if unsafe { libc::ioctl(queue.as_raw_fd(), libc::FIONBIO as _, &mut on) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let mut frame = [0u8; 65536 + 64];
    let mut drained = 0;
    loop {
        let mut ready = libc::pollfd {
            fd: queue.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one pollfd, and a timeout of zero: the call returns at once.
        match unsafe { libc::poll(&mut ready, 1, 0) } {
            0 => return Ok(drained),
            n if n < 0 => {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(error);
            }
            _ => {}
        }
        if ready.revents & libc::POLLIN == 0 {
            return Err(io::Error::other(format!(
                "the TAP queue polls as {:#x}",
                ready.revents
            )));
        }
        // SAFETY: `frame` is writable for its whole length.
        let got = unsafe { libc::read(queue.as_raw_fd(), frame.as_mut_ptr().cast(), frame.len()) };
        if got >= 0 {
            drained += 1;
            continue;
        }
        let error = io::Error::last_os_error();
        match error.kind() {
            io::ErrorKind::WouldBlock => return Ok(drained),
            io::ErrorKind::Interrupted => continue,
            _ => return Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The kernel answers a route lookup that a `blackhole`, `unreachable` or `prohibit` entry
    /// covers with that entry's error, and an address under one is on no network of the host's
    /// (a /30 assigned there is more specific and routes); any other error is not an answer.
    #[test]
    fn only_the_errors_of_a_lookup_with_no_usable_route_mean_no_route() {
        for errno in [
            libc::ENETUNREACH,
            libc::EHOSTUNREACH,
            libc::EACCES,
            libc::EINVAL,
        ] {
            assert!(is_no_route(&io::Error::from_raw_os_error(errno)), "{errno}");
        }
        for errno in [libc::EPERM, libc::ENOBUFS, libc::EBADMSG, libc::EAGAIN] {
            assert!(
                !is_no_route(&io::Error::from_raw_os_error(errno)),
                "{errno}"
            );
        }
        assert!(!is_no_route(&io::Error::other("not a system error")));
    }

    /// The queue is emptied without waiting even when a tenant cleared non-blocking mode
    /// on it, and is left non-blocking for the next one. A socket pair stands in for the
    /// queue: the drain makes no TAP call. Before, the read after the last frame waited
    /// for ever, and so did the holder, which makes this call on its one thread.
    #[test]
    fn a_queue_a_tenant_made_blocking_is_emptied_without_waiting() {
        use std::os::fd::FromRawFd;
        let mut fds = [0; 2];
        // SAFETY: `fds` is two descriptors long, which is what socketpair writes.
        assert_eq!(
            unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_DGRAM, 0, fds.as_mut_ptr()) },
            0
        );
        // SAFETY: socketpair returned two new descriptors nothing else owns.
        let (queue, sender) =
            unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        for frame in [&b"one"[..], b"two", b"three"] {
            // SAFETY: `frame` is readable for its length.
            let sent =
                unsafe { libc::write(sender.as_raw_fd(), frame.as_ptr().cast(), frame.len()) };
            assert_eq!(sent, frame.len() as isize);
        }
        let flags = |fd: &OwnedFd| {
            // SAFETY: F_GETFL takes no pointer.
            let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) };
            assert!(flags >= 0);
            flags
        };
        assert_eq!(
            flags(&queue) & libc::O_NONBLOCK,
            0,
            "the stand-in starts blocking"
        );

        let (done, result) = std::sync::mpsc::channel();
        let drained = queue.try_clone().unwrap();
        std::thread::spawn(move || done.send(drain_tap(&drained)));
        let count = result
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the drain waited on an empty queue")
            .expect("draining");
        assert_eq!(count, 3);
        assert_ne!(
            flags(&queue) & libc::O_NONBLOCK,
            0,
            "the queue is left non-blocking"
        );
        assert_eq!(drain_tap(&queue).unwrap(), 0);
    }

    /// One netlink message: header and payload, padded.
    fn message(kind: u16, flags: u16, sequence: u32, payload: &[u8]) -> Vec<u8> {
        let mut bytes = ((NLMSG_HDRLEN + payload.len()) as u32)
            .to_ne_bytes()
            .to_vec();
        bytes.extend_from_slice(&kind.to_ne_bytes());
        bytes.extend_from_slice(&flags.to_ne_bytes());
        bytes.extend_from_slice(&sequence.to_ne_bytes());
        bytes.extend_from_slice(&0u32.to_ne_bytes());
        bytes.extend_from_slice(payload);
        bytes.resize(bytes.len().next_multiple_of(4), 0);
        bytes
    }

    fn taken(datagrams: &[Vec<u8>]) -> io::Result<(bool, usize)> {
        let (mut messages, mut interrupted, mut done) = (Vec::new(), false, false);
        for datagram in datagrams {
            done = take_replies(datagram, 7, &mut messages, &mut interrupted)?;
        }
        Ok((done, messages.len()))
    }

    /// A dump is whole only when the kernel says so: its end carries no error and none of
    /// its messages was marked interrupted. Anything else is an error, never a shorter
    /// listing: the pool's check of a namespace is made of these listings.
    #[test]
    fn a_dump_that_failed_or_was_interrupted_is_an_error() {
        const NLM_F_MULTI: u16 = 0x2;
        let object = |flags| message(RTM_NEWLINK, NLM_F_MULTI | flags, 7, &[1u8; 16]);
        let done = |code: i32| message(NLMSG_DONE, NLM_F_MULTI, 7, &code.to_ne_bytes());

        let whole = [[object(0), object(0)].concat(), done(0)];
        assert_eq!(taken(&whole).unwrap(), (true, 2));
        // Not finished until the end arrives; another request's messages are not counted.
        assert_eq!(taken(&whole[..1]).unwrap(), (false, 2));
        let other = message(RTM_NEWLINK, NLM_F_MULTI, 8, &[1u8; 16]);
        assert_eq!(
            taken(&[[other, object(0)].concat(), done(0)]).unwrap(),
            (true, 1)
        );
        // A kernel before the code existed ends a dump with an empty payload.
        let bare = message(NLMSG_DONE, NLM_F_MULTI, 7, &[]);
        assert_eq!(taken(&[object(0), bare]).unwrap(), (true, 1));

        let failed = taken(&[object(0), done(-libc::ENOMEM)]).unwrap_err();
        assert_eq!(failed.raw_os_error(), Some(libc::ENOMEM));

        // Interrupted on an object in an earlier datagram, reported at the end.
        let marked = [object(0), object(NLM_F_DUMP_INTR), object(0)];
        assert_eq!(taken(&marked).unwrap(), (false, 3));
        let interrupted = taken(&[marked.concat(), done(0)]).unwrap_err();
        assert!(is_interrupted_dump(&interrupted), "{interrupted}");
        // Or on the end itself.
        let end = message(
            NLMSG_DONE,
            NLM_F_MULTI | NLM_F_DUMP_INTR,
            7,
            &0i32.to_ne_bytes(),
        );
        assert!(is_interrupted_dump(&taken(&[object(0), end]).unwrap_err()));
        // EINTR from recv is another thing.
        assert!(!is_interrupted_dump(&io::Error::from_raw_os_error(
            libc::EINTR
        )));

        let refused = message(NLMSG_ERROR, 0, 7, &(-libc::EPERM).to_ne_bytes());
        assert_eq!(
            taken(&[refused]).unwrap_err().raw_os_error(),
            Some(libc::EPERM)
        );
        let acknowledged = message(NLMSG_ERROR, 0, 7, &0i32.to_ne_bytes());
        assert_eq!(taken(&[acknowledged]).unwrap(), (true, 0));
    }

    /// Every socket has strict checking on, or is not handed out.
    #[test]
    fn a_socket_has_strict_checking_on() {
        let rtnl = Rtnl::open().unwrap();
        let mut on: libc::c_int = 0;
        let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        // SAFETY: both pointers are to locals that outlive the call.
        let rc = unsafe {
            libc::getsockopt(
                rtnl.socket.as_raw_fd(),
                libc::SOL_NETLINK,
                libc::NETLINK_GET_STRICT_CHK,
                (&mut on as *mut libc::c_int).cast(),
                &mut len,
            )
        };
        assert_eq!((rc, on), (0, 1));
    }

    /// An attribute is its four-byte header, its value, and zeros up to a multiple of four;
    /// the length in the header does not count the padding.
    #[test]
    fn attributes_are_padded_to_four_bytes_and_parsed_back() {
        let mut payload = ifinfomsg(7, libc::IFF_UP as u32, libc::IFF_UP as u32);
        assert_eq!(payload.len(), 16);
        attr(&mut payload, IFLA_IFNAME, b"br0\0");
        attr(&mut payload, IFLA_ADDRESS, &[2, 0xfc, 0, 0, 2, 1]);
        attr(&mut payload, IFLA_MTU, &65520u32.to_ne_bytes());
        assert_eq!(payload.len(), 16 + 8 + 12 + 8);
        assert_eq!(&payload[16..20], &[8, 0, IFLA_IFNAME as u8, 0]);
        assert_eq!(&payload[24..28], &[10, 0, IFLA_ADDRESS as u8, 0]);
        assert_eq!(&payload[34..36], &[0, 0], "padding after a six-byte value");
        let message = Message {
            kind: RTM_NEWLINK,
            payload,
        };
        let attrs = message.attrs(16);
        assert_eq!(
            attrs,
            vec![
                (IFLA_IFNAME, &b"br0\0"[..]),
                (IFLA_ADDRESS, &[2, 0xfc, 0, 0, 2, 1][..]),
                (IFLA_MTU, &65520u32.to_ne_bytes()[..]),
            ]
        );
    }

    /// A nested attribute's type carries flag bits (`NLA_F_NESTED`) that are not part of
    /// the type, and a truncated attribute ends the list instead of reading past it.
    #[test]
    fn attribute_parsing_masks_flags_and_stops_at_a_short_attribute() {
        let mut payload = vec![0u8; 4];
        payload.extend_from_slice(&[8, 0, 18, 0x80, 1, 2, 3, 4]);
        payload.extend_from_slice(&[40, 0, 1, 0, 9, 9]);
        let message = Message { kind: 0, payload };
        assert_eq!(message.attrs(4), vec![(IFLA_LINKINFO, &[1u8, 2, 3, 4][..])]);
    }
}
