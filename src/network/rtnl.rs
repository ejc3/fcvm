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
pub const RTM_DELLINK: u16 = 17;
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
pub const RTM_GETNEIGHTBL: u16 = 66;
const RTM_SETNEIGHTBL: u16 = 67;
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
const IFLA_INET_CONF: u16 = 1;

/// In a neighbour table's message, one link's parameters, and in those the link's index.
pub const NDTA_PARMS: u16 = 6;
pub const NDTPA_IFINDEX: u16 = 1;

/// Per-link IPv4 settings (`IPV4_DEVCONF_*`), for [`Rtnl::set_ipv4_conf`].
pub const IPV4_FORWARDING: u16 = 1;
pub const IPV4_PROXY_ARP: u16 = 3;
pub const IPV4_ACCEPT_REDIRECTS: u16 = 4;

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

    /// `ip link add NAME [address MAC] type bridge`.
    pub fn add_bridge(&mut self, name: &str, mac: Option<[u8; 6]>) -> io::Result<()> {
        let mut payload = ifinfomsg(0, 0, 0);
        let mut ifname = name.as_bytes().to_vec();
        ifname.push(0);
        attr(&mut payload, IFLA_IFNAME, &ifname);
        if let Some(mac) = mac {
            attr(&mut payload, IFLA_ADDRESS, &mac);
        }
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

    /// Set the link's own `net.ipv4.conf.LINK.*` values, each named by its `IPV4_*` number.
    pub fn set_ipv4_conf(&mut self, index: u32, settings: &[(u16, u32)]) -> io::Result<()> {
        let mut conf = Vec::new();
        for (setting, value) in settings {
            attr(&mut conf, *setting, &value.to_ne_bytes());
        }
        let mut inet = Vec::new();
        attr(&mut inet, IFLA_INET_CONF, &conf);
        let mut families = Vec::new();
        attr(&mut families, libc::AF_INET as u16, &inet);
        let mut payload = ifinfomsg(index, 0, 0);
        attr(&mut payload, IFLA_AF_SPEC, &families);
        self.change(RTM_NEWLINK, 0, &payload)
    }

    /// Have the link answer at once for the addresses it proxies, in both families:
    /// `net.{ipv4,ipv6}.neigh.LINK.proxy_delay = 0`.
    pub fn clear_proxy_delay(&mut self, index: u32) -> io::Result<()> {
        const NDTA_NAME: u16 = 1;
        const NDTPA_PROXY_DELAY: u16 = 13;
        for (family, table) in [
            (libc::AF_INET, &b"arp_cache\0"[..]),
            (libc::AF_INET6, b"ndisc_cache\0"),
        ] {
            let mut parameters = Vec::new();
            attr(&mut parameters, NDTPA_IFINDEX, &index.to_ne_bytes());
            attr(&mut parameters, NDTPA_PROXY_DELAY, &0u64.to_ne_bytes());
            // struct ndtmsg: family and three pad bytes.
            let mut payload = vec![family as u8, 0, 0, 0];
            attr(&mut payload, NDTA_NAME, table);
            attr(&mut payload, NDTA_PARMS, &parameters);
            self.change(RTM_SETNEIGHTBL, 0, &payload)?;
        }
        Ok(())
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
pub const RTM_DELROUTE: u16 = 25;
const RTA_DST: u16 = 1;
const RTA_OIF: u16 = 4;
const RTA_GATEWAY: u16 = 5;
const RTA_PRIORITY: u16 = 6;
/// `rtm_type` of an ordinary route.
pub const RTN_UNICAST: u8 = 1;
pub const RTN_LOCAL: u8 = 2;
const NLM_F_REPLACE: u16 = 0x100;

/// One IPv4 route the kernel answered a lookup with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Route {
    /// `rtm_type`: [`RTN_UNICAST`] or another kind.
    pub kind: u8,
    /// The prefix length of the matched entry (32 for a resolved lookup).
    pub prefix_len: u8,
    /// `rtm_protocol`: who made the route.
    pub protocol: u8,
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

const RTA_PREFSRC: u16 = 7;
const RTA_MULTIPATH: u16 = 9;
const RTA_TABLE: u16 = 15;

/// The name in an `RTM_NEWLINK` message, None for a message of another kind. A link
/// message without a name is an error: a caller looking for a link by name would read it
/// as absent.
fn link_name_in(message: &Message) -> io::Result<Option<String>> {
    if message.kind != RTM_NEWLINK {
        return Ok(None);
    }
    let Some((_, name)) = message
        .attrs(16)
        .into_iter()
        .find(|(kind, _)| *kind == IFLA_IFNAME)
    else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "a link in the dump carries no name",
        ));
    };
    let name = name.split(|b| *b == 0).next().unwrap_or_default();
    Ok(Some(String::from_utf8_lossy(name).into_owned()))
}

/// The host's IPv4 default route: what `ip -4 route show default` prints as `dev` and
/// `src`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DefaultRoute {
    /// The output link's index (the first next hop's for a multipath route), absent when
    /// the route names none (a route through a nexthop object, without the kernel's
    /// compatibility attributes).
    pub oif: Option<u32>,
    /// The route's preferred source address, when it names one.
    pub source: Option<std::net::Ipv4Addr>,
}

/// The `family` default route in an `RTM_NEWROUTE` message of the main table, or None when
/// the message is another route. `source` is an IPv4 route's only.
fn parse_default_route(message: &Message, family: libc::c_int) -> Option<DefaultRoute> {
    const RT_TABLE_MAIN: u32 = 254;
    let header = message.payload.get(..12)?;
    // family, destination prefix length, table, type.
    if header[0] != family as u8 || header[1] != 0 || header[7] != RTN_UNICAST {
        return None;
    }
    let mut table = u32::from(header[4]);
    let mut oif = None;
    let mut source = None;
    for (kind, value) in message.attrs(12) {
        match kind {
            RTA_TABLE if value.len() == 4 => table = u32::from_ne_bytes(value.try_into().unwrap()),
            RTA_OIF if value.len() == 4 => {
                oif = Some(u32::from_ne_bytes(value.try_into().unwrap()))
            }
            RTA_PREFSRC if value.len() == 4 => {
                source = Some(<[u8; 4]>::try_from(value).unwrap().into())
            }
            // `struct rtnexthop`: length (2), flags, hops, ifindex (4).
            RTA_MULTIPATH if oif.is_none() && value.len() >= 8 => {
                oif = Some(u32::from_ne_bytes(value[4..8].try_into().unwrap()))
            }
            _ => {}
        }
    }
    if table != RT_TABLE_MAIN {
        return None;
    }
    Some(DefaultRoute { oif, source })
}

/// One IPv4 address of a link, as `ip -o -4 addr show` lists it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Address {
    /// The index of the link that holds it.
    pub index: u32,
    /// The address itself (`IFA_LOCAL`; `IFA_ADDRESS` when there is no local address).
    pub address: std::net::Ipv4Addr,
    pub prefix_len: u8,
}

/// The address in an `RTM_NEWADDR` message, or None when it carries no IPv4 address.
fn parse_address(message: &Message) -> Option<Address> {
    let header = message.payload.get(..8)?;
    if header[0] != libc::AF_INET as u8 {
        return None;
    }
    let index = u32::from_ne_bytes(header[4..8].try_into().unwrap());
    let ipv4 = |value: &[u8]| {
        <[u8; 4]>::try_from(value)
            .ok()
            .map(std::net::Ipv4Addr::from)
    };
    let attrs = message.attrs(8);
    let find = |wanted| {
        attrs
            .iter()
            .find(|(kind, _)| *kind == wanted)
            .and_then(|(_, v)| ipv4(v))
    };
    let address = find(IFA_LOCAL).or_else(|| find(IFA_ADDRESS))?;
    Some(Address {
        index,
        address,
        prefix_len: header[1],
    })
}

impl Rtnl {
    /// A request answered with messages and then an acknowledgement (`RTM_GET*` for one
    /// object): the messages.
    fn request(&mut self, kind: u16, payload: &[u8]) -> io::Result<Vec<Message>> {
        let sequence = self.send(kind, NLM_F_ACK, payload)?;
        self.replies(sequence)
    }

    /// `ip route get ADDRESS`: the route a packet to the address takes, one lookup in this
    /// namespace's routing tables whatever their size. An address with no route is the
    /// error `ENETUNREACH`.
    pub fn route_get(&mut self, address: std::net::Ipv4Addr) -> io::Result<Route> {
        let mut payload = rtmsg(32, 0, 0, 0, 0, 0);
        attr(&mut payload, RTA_DST, &address.octets());
        let replies = self.request(RTM_GETROUTE, &payload)?;
        let reply = replies
            .iter()
            .find(|m| m.kind == RTM_NEWROUTE)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "no route in the reply"))?;
        parse_route(reply)
    }

    /// The type (`RTN_*`) of the route a packet to `address` takes: [`RTN_LOCAL`] when this
    /// namespace is where it is delivered, whatever put the address there.
    pub fn route_kind(&mut self, address: std::net::IpAddr) -> io::Result<u8> {
        let address = match address {
            std::net::IpAddr::V4(address) => return Ok(self.route_get(address)?.kind),
            std::net::IpAddr::V6(address) => address,
        };
        let mut payload = rtmsg(128, 0, 0, 0, 0, 0);
        payload[0] = libc::AF_INET6 as u8;
        attr(&mut payload, RTA_DST, &address.octets());
        self.request(RTM_GETROUTE, &payload)?
            .iter()
            .find(|m| m.kind == RTM_NEWROUTE)
            .and_then(|m| m.payload.get(7).copied())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "no route in the reply"))
    }

    /// `ip -4 route show default`, first line: the first unicast default route of the main
    /// table, as its output link and its preferred source (`src`), or None when the table
    /// has none. One dump of the main table, filtered by the kernel to its unicast routes
    /// (strict checking is on); an IPv4 route dump is never marked interrupted. A multipath
    /// route gives its first next hop's link.
    pub fn default_route(&mut self) -> io::Result<Option<DefaultRoute>> {
        self.default_route_of(libc::AF_INET)
    }

    /// `ip -6 route show default`, first line: the index of the link the first unicast IPv6
    /// default route of the main table leaves by.
    pub fn default_link6(&mut self) -> io::Result<Option<u32>> {
        let route = self.default_route_of(libc::AF_INET6)?;
        Ok(route.and_then(|route| route.oif))
    }

    fn default_route_of(&mut self, family: libc::c_int) -> io::Result<Option<DefaultRoute>> {
        const RT_TABLE_MAIN: u8 = 254;
        let mut header = rtmsg(0, RT_TABLE_MAIN, 0, 0, RTN_UNICAST, 0);
        header[0] = family as u8;
        let messages = self.dump(RTM_GETROUTE, &header)?;
        for message in messages.iter().filter(|m| m.kind == RTM_NEWROUTE) {
            if let Some(route) = parse_default_route(message, family) {
                return Ok(Some(route));
            }
        }
        Ok(None)
    }

    /// `ip -o link show`: the name of every link in this namespace, in one dump.
    pub fn link_names(&mut self) -> io::Result<Vec<String>> {
        let links = self.dump(RTM_GETLINK, &[0u8; 16])?;
        let mut names = Vec::with_capacity(links.len());
        for link in &links {
            names.extend(link_name_in(link)?);
        }
        Ok(names)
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

    /// `ip -o -4 addr show`: every IPv4 address in this namespace, on links that are up or
    /// down, in one dump.
    pub fn ipv4_addresses(&mut self) -> io::Result<Vec<Address>> {
        let messages = self.dump(RTM_GETADDR, &[libc::AF_INET as u8, 0, 0, 0, 0, 0, 0, 0])?;
        Ok(messages.iter().filter_map(parse_address).collect())
    }

    /// `ip route add DESTINATION/PREFIX via GATEWAY dev INDEX` in the main table; an
    /// existing route to the destination is an `EEXIST` error.
    pub fn add_route(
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
        if prefix > 0 {
            attr(&mut payload, RTA_DST, &destination.octets());
        }
        attr(&mut payload, RTA_GATEWAY, &gateway.octets());
        attr(&mut payload, RTA_OIF, &index.to_ne_bytes());
        self.change(RTM_NEWROUTE, NLM_F_CREATE | NLM_F_EXCL, &payload)
    }

    /// `ip route add DESTINATION/PREFIX dev INDEX` in the main table, IPv4 or IPv6, with no
    /// gateway: the destination is on the link (an IPv4 route has link scope). A prefix of
    /// 0 is the default route.
    pub fn add_device_route(
        &mut self,
        destination: std::net::IpAddr,
        prefix: u8,
        index: u32,
    ) -> io::Result<()> {
        const RT_TABLE_MAIN: u8 = 254;
        const RTPROT_BOOT: u8 = 3;
        const RT_SCOPE_UNIVERSE: u8 = 0;
        const RT_SCOPE_LINK: u8 = 253;
        let (family, scope, octets) = match destination {
            std::net::IpAddr::V4(v4) => (libc::AF_INET, RT_SCOPE_LINK, v4.octets().to_vec()),
            std::net::IpAddr::V6(v6) => (libc::AF_INET6, RT_SCOPE_UNIVERSE, v6.octets().to_vec()),
        };
        let mut payload = rtmsg(prefix, RT_TABLE_MAIN, RTPROT_BOOT, scope, RTN_UNICAST, 0);
        payload[0] = family as u8;
        if prefix > 0 {
            attr(&mut payload, RTA_DST, &octets);
        }
        attr(&mut payload, RTA_OIF, &index.to_ne_bytes());
        self.change(RTM_NEWROUTE, NLM_F_CREATE | NLM_F_EXCL, &payload)
    }

    /// `ip rule add fwmark MARK lookup TABLE`, for `family` (`AF_INET` or `AF_INET6`).
    pub fn add_fwmark_rule(&mut self, family: u8, mark: u32, table: u8) -> io::Result<()> {
        const RTM_NEWRULE: u16 = 32;
        const FRA_FWMARK: u16 = 10;
        const FR_ACT_TO_TBL: u8 = 1;
        // struct fib_rule_hdr has the layout of rtmsg, with the action where the type is.
        let mut payload = rtmsg(0, table, 0, 0, FR_ACT_TO_TBL, 0);
        payload[0] = family;
        attr(&mut payload, FRA_FWMARK, &mark.to_ne_bytes());
        self.change(RTM_NEWRULE, NLM_F_CREATE | NLM_F_EXCL, &payload)
    }

    /// `ip route add local default dev INDEX table TABLE`: every destination a lookup in
    /// `table` asks for is delivered to this host.
    pub fn add_local_default_route(&mut self, family: u8, index: u32, table: u8) -> io::Result<()> {
        const RTPROT_BOOT: u8 = 3;
        const RT_SCOPE_HOST: u8 = 254;
        let mut payload = rtmsg(0, table, RTPROT_BOOT, RT_SCOPE_HOST, RTN_LOCAL, 0);
        payload[0] = family;
        attr(&mut payload, RTA_OIF, &index.to_ne_bytes());
        self.change(RTM_NEWROUTE, NLM_F_CREATE | NLM_F_EXCL, &payload)
    }

    /// `ip route add|del DESTINATION/PREFIX dev INDEX metric METRIC table TABLE`, or without an
    /// index a `blackhole` route, whose packets end without an error.
    pub fn change_table_route(
        &mut self,
        add: bool,
        (destination, prefix): (std::net::Ipv4Addr, u8),
        index: Option<u32>,
        metric: u32,
        table: u8,
    ) -> io::Result<()> {
        const RTPROT_BOOT: u8 = 3;
        const RT_SCOPE_UNIVERSE: u8 = 0;
        const RT_SCOPE_LINK: u8 = 253;
        const RTN_BLACKHOLE: u8 = 6;
        let (scope, route) = match index {
            Some(_) => (RT_SCOPE_LINK, RTN_UNICAST),
            None => (RT_SCOPE_UNIVERSE, RTN_BLACKHOLE),
        };
        let mut payload = rtmsg(prefix, table, RTPROT_BOOT, scope, route, 0);
        attr(&mut payload, RTA_DST, &destination.octets());
        attr(&mut payload, RTA_PRIORITY, &metric.to_ne_bytes());
        if let Some(index) = index {
            attr(&mut payload, RTA_OIF, &index.to_ne_bytes());
        }
        match add {
            true => self.change(RTM_NEWROUTE, NLM_F_CREATE | NLM_F_EXCL, &payload),
            false => self.change(RTM_DELROUTE, 0, &payload),
        }
    }

    /// `ip rule add not iif NAME lookup TABLE priority PRIORITY`, IPv4: every packet but those
    /// that come in on NAME is looked up in TABLE. NAME need not exist.
    pub fn add_not_from_rule(&mut self, name: &str, table: u8, priority: u32) -> io::Result<()> {
        const RTM_NEWRULE: u16 = 32;
        const FRA_IIFNAME: u16 = 3;
        const FRA_PRIORITY: u16 = 6;
        const FR_ACT_TO_TBL: u8 = 1;
        const FIB_RULE_INVERT: u32 = 2;
        let mut payload = rtmsg(0, table, 0, 0, FR_ACT_TO_TBL, FIB_RULE_INVERT);
        let name = std::ffi::CString::new(name)?;
        attr(&mut payload, FRA_IIFNAME, name.as_bytes_with_nul());
        attr(&mut payload, FRA_PRIORITY, &priority.to_ne_bytes());
        self.change(RTM_NEWRULE, NLM_F_CREATE | NLM_F_EXCL, &payload)
    }

    /// `ip -6 route replace ADDRESS/128 dev INDEX` in the main table.
    pub fn replace_device_route6(
        &mut self,
        address: std::net::Ipv6Addr,
        index: u32,
    ) -> io::Result<()> {
        self.route6(Some(address), None, index, NLM_F_REPLACE)
    }

    /// `ip -6 route add default via GATEWAY dev INDEX` in the main table.
    pub fn add_default_route6(
        &mut self,
        gateway: std::net::Ipv6Addr,
        index: u32,
    ) -> io::Result<()> {
        self.route6(None, Some(gateway), index, NLM_F_EXCL)
    }

    /// Make a unicast route of the main table: to one address, or the default route.
    fn route6(
        &mut self,
        address: Option<std::net::Ipv6Addr>,
        gateway: Option<std::net::Ipv6Addr>,
        index: u32,
        flags: u16,
    ) -> io::Result<()> {
        const RT_TABLE_MAIN: u8 = 254;
        const RTPROT_BOOT: u8 = 3;
        let prefix = if address.is_some() { 128 } else { 0 };
        let mut payload = rtmsg(prefix, RT_TABLE_MAIN, RTPROT_BOOT, 0, RTN_UNICAST, 0);
        payload[0] = libc::AF_INET6 as u8;
        if let Some(address) = address {
            attr(&mut payload, RTA_DST, &address.octets());
        }
        if let Some(gateway) = gateway {
            attr(&mut payload, RTA_GATEWAY, &gateway.octets());
        }
        attr(&mut payload, RTA_OIF, &index.to_ne_bytes());
        self.change(RTM_NEWROUTE, NLM_F_CREATE | flags, &payload)
    }

    /// `ip -6 route del ADDRESS/128 dev INDEX` in the main table. ESRCH when there is none.
    pub fn del_device_route6(&mut self, address: std::net::Ipv6Addr, index: u32) -> io::Result<()> {
        const RT_TABLE_MAIN: u8 = 254;
        const RT_SCOPE_NOWHERE: u8 = 255;
        // protocol and type 0: whichever the route has
        let mut payload = rtmsg(128, RT_TABLE_MAIN, 0, RT_SCOPE_NOWHERE, 0, 0);
        payload[0] = libc::AF_INET6 as u8;
        attr(&mut payload, RTA_DST, &address.octets());
        attr(&mut payload, RTA_OIF, &index.to_ne_bytes());
        self.change(RTM_DELROUTE, 0, &payload)
    }

    /// `ip -6 addr add ADDRESS/PREFIX dev INDEX nodad`: usable at once, with no duplicate
    /// detection run out of the link first.
    pub fn add_address6(
        &mut self,
        index: u32,
        address: std::net::Ipv6Addr,
        prefix: u8,
    ) -> io::Result<()> {
        const IFA_F_NODAD: u8 = 0x02;
        let mut payload = vec![libc::AF_INET6 as u8, prefix, IFA_F_NODAD, 0];
        payload.extend_from_slice(&index.to_ne_bytes());
        attr(&mut payload, IFA_LOCAL, &address.octets());
        attr(&mut payload, IFA_ADDRESS, &address.octets());
        self.change(RTM_NEWADDR, NLM_F_CREATE | NLM_F_EXCL, &payload)
    }

    /// `ip -6 neigh add proxy ADDRESS dev INDEX`: the link answers neighbour solicitations
    /// for `address` with its own MAC (when `proxy_ndp` is on for it).
    pub fn add_proxy_neighbour6(
        &mut self,
        index: u32,
        address: std::net::Ipv6Addr,
    ) -> io::Result<()> {
        const NUD_PERMANENT: u16 = 0x80;
        const NTF_PROXY: u8 = 0x08;
        // struct ndmsg: family, two pad bytes, ifindex, state, flags, type.
        let mut payload = vec![libc::AF_INET6 as u8, 0, 0, 0];
        payload.extend_from_slice(&(index as i32).to_ne_bytes());
        payload.extend_from_slice(&NUD_PERMANENT.to_ne_bytes());
        payload.push(NTF_PROXY);
        payload.push(0);
        attr(&mut payload, NDA_DST, &address.octets());
        self.change(RTM_NEWNEIGH, NLM_F_CREATE | NLM_F_EXCL, &payload)
    }

    /// `ip -6 neigh del proxy ADDRESS dev INDEX`. ENOENT when there is no such entry.
    pub fn del_proxy_neighbour6(
        &mut self,
        index: u32,
        address: std::net::Ipv6Addr,
    ) -> io::Result<()> {
        const NTF_PROXY: u8 = 0x08;
        // struct ndmsg: family, two pad bytes, a pad short, index, state, flags, type.
        let mut payload = vec![libc::AF_INET6 as u8, 0, 0, 0];
        payload.extend_from_slice(&(index as i32).to_ne_bytes());
        payload.extend_from_slice(&[0, 0, NTF_PROXY, 0]);
        attr(&mut payload, NDA_DST, &address.octets());
        self.change(RTM_DELNEIGH, 0, &payload)
    }

    /// `ip link del NAME`, and of a veth its peer. ENODEV when there is no such link.
    ///
    /// Its addresses and routes go with it. The kernel answers only after two
    /// `rcu_barrier`s in `netdev_run_todo`, 25 to 40 ms on Linux 7.0 in which the caller
    /// sleeps: do not call it on a runtime worker.
    pub fn del_link(&mut self, name: &str) -> io::Result<()> {
        // struct ifinfomsg: family, pad, type, index, flags, change; the name says which.
        let mut payload = vec![0u8; 16];
        let mut ifname = name.as_bytes().to_vec();
        ifname.push(0);
        attr(&mut payload, IFLA_IFNAME, &ifname);
        self.change(RTM_DELLINK, 0, &payload)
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
const IFF_TUN: libc::c_short = 0x0001;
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

/// `ip tuntap add NAME mode tun`, attached: an L3 device that carries bare IP packets (no
/// packet-information header) and exists for as long as the returned descriptor, or a
/// copy of it, is open. Non-blocking, so whoever reads it can poll it.
pub fn add_tun(name: &str) -> io::Result<OwnedFd> {
    attach_tap(
        name,
        IFF_TUN | IFF_NO_PI,
        libc::O_CLOEXEC | libc::O_NONBLOCK,
    )
}

/// Read and discard every frame waiting in the TAP or TUN queue `queue`, or in a packet
/// socket, and say how many there were. A TAP's queue holds frames the namespace sent towards
/// the VMM that the VMM had not read, and a TUN's or a packet socket's the packets for the
/// host that no forwarder read; with the queue kept open across lessees the kernel never
/// purges them (it does at the close of a queue), so they would be the next lessee's first
/// frames.
///
/// This never waits. Non-blocking mode is a flag of the open file description, which
/// every VMM that inherited the queue shares with the holder: one that cleared it would
/// leave a plain read here waiting on an empty queue for ever, with the holder's one
/// thread in it. So the flag is set again first, and each read follows a poll that says a
/// frame is there.
pub fn drain_queue(queue: &OwnedFd) -> io::Result<usize> {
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
                "the queue polls as {:#x}",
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
            // A packet socket took the frame off its queue and could not describe its offload
            // (`packet6::Port::try_read`).
            io::ErrorKind::InvalidInput => drained += 1,
            _ => return Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        std::thread::spawn(move || done.send(drain_queue(&drained)));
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
        assert_eq!(drain_queue(&queue).unwrap(), 0);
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

    /// A link's name is read from its message, and a link message without one is an
    /// error, never a link that is absent.
    #[test]
    fn a_link_name_is_read_and_a_nameless_link_is_an_error() {
        let link = |kind: u16, name: Option<&[u8]>| {
            let mut payload = vec![0u8; 16];
            if let Some(name) = name {
                attr(&mut payload, IFLA_IFNAME, name);
            }
            Message { kind, payload }
        };
        assert_eq!(
            link_name_in(&link(RTM_NEWLINK, Some(b"veth0-abc\0"))).unwrap(),
            Some("veth0-abc".to_string())
        );
        assert_eq!(link_name_in(&link(RTM_NEWROUTE, None)).unwrap(), None);
        assert!(link_name_in(&link(RTM_NEWLINK, None)).is_err());
    }

    /// The default route is the main table's unicast route of prefix length 0: its link
    /// and its `src`; any other route is not it, and a multipath route gives its first
    /// next hop's link.
    #[test]
    fn the_default_route_is_read_from_a_route_message() {
        let route = |dst_len: u8, table: u32, kind: u8, attrs: &[(u16, Vec<u8>)]| {
            let mut payload = rtmsg(dst_len, table.min(255) as u8, 3, 0, kind, 0);
            attr(&mut payload, RTA_TABLE, &table.to_ne_bytes());
            for (k, v) in attrs {
                attr(&mut payload, *k, v);
            }
            Message {
                kind: RTM_NEWROUTE,
                payload,
            }
        };
        let oif = [(RTA_OIF, 2u32.to_ne_bytes().to_vec())];
        let src = (RTA_PREFSRC, vec![10, 20, 30, 40]);
        assert_eq!(
            parse_default_route(
                &route(0, 254, RTN_UNICAST, &[oif[0].clone(), src.clone()]),
                libc::AF_INET
            ),
            Some(DefaultRoute {
                oif: Some(2),
                source: Some(std::net::Ipv4Addr::new(10, 20, 30, 40))
            })
        );
        assert_eq!(
            parse_default_route(&route(0, 254, RTN_UNICAST, &oif), libc::AF_INET),
            Some(DefaultRoute {
                oif: Some(2),
                source: None
            })
        );
        assert_eq!(
            parse_default_route(&route(30, 254, RTN_UNICAST, &oif), libc::AF_INET),
            None
        );
        assert_eq!(
            parse_default_route(&route(0, 1000, RTN_UNICAST, &oif), libc::AF_INET),
            None
        );
        assert_eq!(
            parse_default_route(&route(0, 254, 7, &oif), libc::AF_INET),
            None
        );
        // A default route with no link (a nexthop object) is still the default route.
        assert_eq!(
            parse_default_route(&route(0, 254, RTN_UNICAST, &[]), libc::AF_INET),
            Some(DefaultRoute {
                oif: None,
                source: None
            })
        );
        // Two next hops: length 8, flags, hops, ifindex 5; then ifindex 6.
        let mut hops = Vec::new();
        for index in [5u32, 6] {
            hops.extend_from_slice(&8u16.to_ne_bytes());
            hops.extend_from_slice(&[0, 0]);
            hops.extend_from_slice(&index.to_ne_bytes());
        }
        assert_eq!(
            parse_default_route(
                &route(0, 254, RTN_UNICAST, &[(RTA_MULTIPATH, hops)]),
                libc::AF_INET
            ),
            Some(DefaultRoute {
                oif: Some(5),
                source: None
            })
        );
    }
}
