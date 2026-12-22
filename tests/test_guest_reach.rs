//! What the fleet's routed VMs reach (src/fleet/agent/guest_reach.rs), with the agent's own rules
//! on real packets.
//!
//! Network namespaces stand in for the host, two VMs, two potato players and a machine beyond the
//! host's uplink, linked as routed networking links them. Every connection is made first with no
//! rules, so one that fails afterwards failed for them, and a blocked one has to move the counter
//! of the chain that drops it. A VM that only runs moves neither.

#![cfg(feature = "privileged-tests")]

use anyhow::{Context, Result};
use fcvm::fleet::agent::addr::Prefix;
use fcvm::fleet::agent::guest_reach::GuestReach;
use fcvm::network::routed::HOST_LINK_PREFIX;
use std::net::{SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::process::Command;
use std::time::Duration;

const PREFIX: &str = "2001:db8:1:2:3::/80";
const HOST: &str = "2001:db8:1:2:3::1";
const HOST_IPV4: &str = "192.0.2.1";
const OUTSIDE: &str = "2001:db8:9::2";
/// The host's end of every VM's link, as routed networking's: one link each, so one address.
const GATEWAY: &str = "fe80::1";
const SSH: u16 = 22;
const PLAIN: u16 = 8080;
const BALL: u16 = 7070;
/// A wait longer than this hangs; the runner stops the whole test at 120 s without saying where.
const HANG: Duration = Duration::from_secs(60);

fn run(args: &[&str]) -> Result<String> {
    let output = Command::new(args[0])
        .args(&args[1..])
        .output()
        .with_context(|| format!("running {args:?}"))?;
    anyhow::ensure!(
        output.status.success(),
        "{args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// The namespaces, deleted with the test however it ends.
struct Net {
    id: u32,
    names: Vec<&'static str>,
}

impl Drop for Net {
    fn drop(&mut self) {
        for n in &self.names {
            let _ = Command::new("ip")
                .args(["netns", "del", &self.ns(n)])
                .status();
        }
    }
}

impl Net {
    fn ns(&self, name: &str) -> String {
        format!("fcvm-reach-{name}-{}", self.id)
    }

    fn ip(&self, name: &str, args: &str) -> Result<()> {
        let ns = self.ns(name);
        let mut all = vec!["ip", "-n", &ns];
        all.extend(args.split_whitespace());
        run(&all).map(drop)
    }

    fn sysctl(&self, name: &str, setting: &str) -> Result<()> {
        run(&[
            "ip",
            "netns",
            "exec",
            &self.ns(name),
            "sysctl",
            "-qw",
            setting,
        ])
        .map(drop)
    }

    fn add(&mut self, name: &'static str) -> Result<()> {
        run(&["ip", "netns", "add", &self.ns(name)])?;
        self.names.push(name);
        self.ip(name, "link set lo up")
    }

    /// A VM at `address`: a link whose host end is named as routed networking names it.
    fn add_guest(&mut self, name: &'static str, address: &str) -> Result<()> {
        self.add(name)?;
        let link = format!("{HOST_LINK_PREFIX}{name}");
        self.ip(
            "host",
            &format!(
                "link add {link} type veth peer name eth0 netns {}",
                self.ns(name)
            ),
        )?;
        self.sysctl("host", &format!("net.ipv6.conf.{link}.addr_gen_mode=1"))?;
        self.ip("host", &format!("link set {link} up"))?;
        self.ip("host", &format!("addr add {GATEWAY}/64 dev {link} nodad"))?;
        self.ip("host", &format!("route add {address}/128 dev {link}"))?;
        self.sysctl(name, "net.ipv6.conf.eth0.accept_dad=0")?;
        self.ip(name, "link set eth0 up")?;
        self.ip(name, &format!("addr add {address}/128 dev eth0 nodad"))?;
        self.ip(
            name,
            &format!("-6 route add default via {GATEWAY} dev eth0"),
        )?;
        self.ip(name, "addr add 10.0.2.100/24 dev eth0")?;
        self.ip(name, &format!("route add {HOST_IPV4}/32 dev eth0"))
    }

    fn new() -> Result<Net> {
        let mut net = Net {
            id: std::process::id(),
            names: Vec::new(),
        };
        net.add("host")?;
        net.add("out")?;
        net.sysctl("host", "net.ipv6.conf.all.forwarding=1")?;
        net.ip(
            "host",
            &format!(
                "link add uplink type veth peer name eth0 netns {}",
                net.ns("out")
            ),
        )?;
        for (name, link, address) in [
            ("host", "uplink", "2001:db8:9::1"),
            ("out", "eth0", OUTSIDE),
        ] {
            net.ip(name, &format!("link set {link} up"))?;
            net.ip(name, &format!("addr add {address}/64 dev {link} nodad"))?;
        }
        net.ip("host", &format!("addr add {HOST}/128 dev uplink nodad"))?;
        net.ip("host", &format!("addr add {HOST_IPV4}/24 dev uplink"))?;
        net.ip("out", "-6 route add default via 2001:db8:9::1")?;
        // A host that does not filter IPv4 by its source: with a filter the kernel itself drops what
        // a link with no IPv4 address of its own brings.
        net.sysctl("host", "net.ipv4.conf.all.rp_filter=0")?;
        net.sysctl("host", "net.ipv4.conf.default.rp_filter=0")?;
        for (name, address) in GUESTS {
            net.add_guest(name, address)?;
        }
        for name in net.names.clone() {
            net.serve(name)?;
        }
        Ok(net)
    }

    /// Run `f` on a thread in the namespace `name`.
    fn within<T: Send + 'static>(
        &self,
        name: &str,
        f: impl FnOnce() -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let path = format!("/run/netns/{}", self.ns(name));
        std::thread::spawn(move || {
            let file = std::fs::File::open(&path).with_context(|| format!("opening {path}"))?;
            nix::sched::setns(&file, nix::sched::CloneFlags::CLONE_NEWNET)
                .with_context(|| format!("entering {path}"))?;
            f()
        })
        .join()
        .map_err(|_| anyhow::anyhow!("a thread in {name} panicked"))?
    }

    /// Accept on every port of the test for as long as the test's process runs.
    fn serve(&self, name: &str) -> Result<()> {
        self.within(name, || {
            for port in [SSH, PLAIN, BALL] {
                let l = TcpListener::bind(("::", port))?;
                std::thread::spawn(move || l.incoming().for_each(drop));
            }
            Ok(())
        })
    }

    /// Whether a connection from `from` to `to` opens.
    fn opens(&self, from: &str, to: &str, port: u16) -> Result<bool> {
        let to = to.to_string();
        self.within(from, move || {
            let to: SocketAddr = if to == GATEWAY {
                let link = nix::net::if_::if_nametoindex("eth0")?;
                std::net::SocketAddrV6::new(to.parse()?, port, 0, link).into()
            } else {
                SocketAddr::new(to.parse()?, port)
            };
            Ok(TcpStream::connect_timeout(&to, Duration::from_secs(1)).is_ok())
        })
    }

    /// Run `nft` with `args` in the host's namespace.
    fn nft(&self, args: &str) -> Result<String> {
        let ns = self.ns("host");
        let mut all = vec!["ip", "netns", "exec", &ns, "nft"];
        all.extend(args.split_whitespace());
        run(&all)
    }

    /// Packets `chain` has refused.
    fn dropped(&self, chain: &str) -> Result<u64> {
        let rules = self.nft(&format!("list chain inet fcvm_fleet_guests {chain}"))?;
        rules
            .lines()
            .find_map(|l| l.trim().strip_prefix("counter packets "))
            .and_then(|l| l.split(' ').next()?.parse().ok())
            .with_context(|| format!("no counter in {rules}"))
    }

    /// The loaded table's handle: each load makes a new one.
    fn table(&self) -> Result<String> {
        let rules = self.nft("-a list table inet fcvm_fleet_guests")?;
        let first = rules.lines().next().unwrap_or_default();
        Ok(first.rsplit(' ').next().unwrap_or_default().to_string())
    }

    /// An agent's rules in the host's namespace, loaded and kept as the agent does.
    fn agent(&self, ring: bool) -> Result<Agent> {
        self.within("host", move || {
            // Its worker thread, and so every nft it runs, is in this namespace too.
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()?;
            let load =
                runtime.spawn(async move { GuestReach::load(&Prefix::parse(PREFIX)?, ring).await });
            let reach = runtime.block_on(load)??;
            Ok(Agent { runtime, reach })
        })
    }

    /// Wait until `done`, which something else in the test brings about.
    fn until(&self, what: &str, done: impl Fn(&Net) -> Result<bool>) -> Result<()> {
        let guard = std::time::Instant::now() + HANG;
        while !done(self)? {
            anyhow::ensure!(std::time::Instant::now() < guard, "waited {HANG:?}: {what}");
            std::thread::sleep(Duration::from_millis(20));
        }
        Ok(())
    }
}

/// An agent as far as its rules go. Dropped, it ends as by a signal: its table stays.
struct Agent {
    runtime: tokio::runtime::Runtime,
    reach: GuestReach,
}

impl Agent {
    /// End as with the coordinator's connection.
    fn end(self) -> Result<()> {
        let removed = self.runtime.spawn(self.reach.remove());
        Ok(self.runtime.block_on(removed)?)
    }
}

/// The IPv6 packets a link brings the host, before any rule sees them.
struct Arrivals(UdpSocket);

impl Arrivals {
    /// Listen on `link`, in the calling thread's namespace.
    fn on(link: u32) -> Result<Arrivals> {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        let protocol = (libc::ETH_P_IPV6 as u16).to_be();
        // SAFETY: plain socket calls; the new descriptor has one owner, and `address` is a whole
        // sockaddr_ll of the size passed.
        let socket = unsafe {
            let fd = libc::socket(
                libc::AF_PACKET,
                libc::SOCK_DGRAM | libc::SOCK_CLOEXEC,
                i32::from(protocol),
            );
            nix::errno::Errno::result(fd)?;
            let fd = OwnedFd::from_raw_fd(fd);
            let mut address: libc::sockaddr_ll = std::mem::zeroed();
            address.sll_family = libc::AF_PACKET as u16;
            address.sll_protocol = protocol;
            address.sll_ifindex = link as i32;
            nix::errno::Errno::result(libc::bind(
                fd.as_raw_fd(),
                (&raw const address).cast(),
                size_of_val(&address) as u32,
            ))?;
            UdpSocket::from(fd)
        };
        socket.set_read_timeout(Some(HANG))?;
        Ok(Arrivals(socket))
    }

    /// Wait for a router solicitation and a multicast group report.
    fn solicitation_and_report(&self) -> Result<()> {
        const ICMPV6: u8 = 58;
        let (mut solicitation, mut report) = (false, false);
        while !(solicitation && report) {
            let mut p = [0; 128];
            self.0
                .recv(&mut p)
                .context("a router solicitation and a group report")?;
            // The report follows an 8-byte hop-by-hop header, the solicitation the IPv6 header.
            solicitation |= p[6] == ICMPV6 && p[40] == 133;
            report |= p[6] == 0 && p[40] == ICMPV6 && p[48] == 143;
        }
        Ok(())
    }
}

const A: &str = "2001:db8:1:2:3::2";
const B: &str = "2001:db8:1:2:3::3";
const P0: &str = "2001:db8:1:2:3::1000";
const P1: &str = "2001:db8:1:2:3::1001";
const GUESTS: [(&str, &str); 4] = [("a", A), ("b", B), ("p0", P0), ("p1", P1)];

/// What each needs: the agent and viewers reach a VM, and a VM reaches the internet.
const NEEDED: [(&str, &str, u16); 5] = [
    ("host", A, PLAIN),
    ("host", P0, BALL),
    ("out", A, PLAIN),
    ("a", OUTSIDE, PLAIN),
    ("p0", OUTSIDE, PLAIN),
];
const RING: (&str, &str, u16) = ("p0", P1, BALL);
/// What no mode needs: another VM, a player from outside the ring or on another port, the host at
/// its own address and at the link's.
const UNNEEDED: [(&str, &str, u16); 7] = [
    ("a", B, PLAIN),
    ("a", P0, BALL),
    ("p0", A, BALL),
    ("p0", P1, PLAIN),
    ("a", HOST, SSH),
    ("p0", HOST, PLAIN),
    ("a", GATEWAY, SSH),
];

#[test]
fn a_fleet_vm_reaches_what_its_mode_needs() -> Result<()> {
    let net = Net::new()?;
    let check = |(from, to, port): (&str, &str, u16), open: bool, when: &str| -> Result<()> {
        let chain = if [HOST, GATEWAY].contains(&to) {
            "to_host"
        } else {
            "to_guest"
        };
        let before = if open { 0 } else { net.dropped(chain)? };
        anyhow::ensure!(
            net.opens(from, to, port)? == open,
            "{when}: {from} to [{to}]:{port} should {}open",
            if open { "" } else { "not " }
        );
        anyhow::ensure!(
            open || net.dropped(chain)? > before,
            "{when}: {from} to [{to}]:{port} failed, but {chain} did not refuse it"
        );
        Ok(())
    };
    // Without rules everything connects: the network and each listener work.
    for c in NEEDED.into_iter().chain([RING]).chain(UNNEEDED) {
        check(c, true, "no rules")?;
    }
    let ping = |from: &str| -> Result<String> {
        run(&[
            "ip",
            "netns",
            "exec",
            &net.ns(from),
            "ping",
            "-6",
            "-c1",
            "-W5",
            HOST,
        ])
    };
    ping("a")?;
    // An IPv4 packet for the host's own address reaches a socket there.
    let told = net.within("host", || {
        let s = UdpSocket::bind((HOST_IPV4, 5000))?;
        s.set_read_timeout(Some(HANG))?;
        Ok(s)
    })?;
    let tell = |from: &str, address: &'static str, word: &'static [u8]| {
        net.within(from, move || {
            UdpSocket::bind((address, 0))?.send_to(word, (HOST_IPV4, 5000))?;
            Ok(())
        })
    };
    let heard = || -> Result<Vec<u8>> {
        let mut word = [0; 8];
        let n = told.recv(&mut word).context("the host's socket")?;
        Ok(word[..n].to_vec())
    };
    tell("a", "10.0.2.100", b"guest")?;
    anyhow::ensure!(heard()? == b"guest", "IPv4 with no rules");

    // Twice: an agent that starts after one that was killed finds the table there.
    drop(net.agent(true)?);
    let agent = net.agent(true)?;
    let loaded = net.table()?;
    // What a VM's kernel sends by itself is no refusal: a link that comes up brings neighbour
    // discovery, a router solicitation and group reports.
    let refused = || Ok::<_, anyhow::Error>((net.dropped("to_host")?, net.dropped("to_guest")?));
    let quiet = refused()?;
    let arrivals = net.within("host", || {
        Arrivals::on(nix::net::if_::if_nametoindex(
            format!("{HOST_LINK_PREFIX}b").as_str(),
        )?)
    })?;
    net.ip("b", "link set eth0 down")?;
    net.ip("b", "link set eth0 up")?;
    net.ip("b", &format!("addr add {B}/128 dev eth0 nodad"))?;
    net.ip("b", &format!("-6 route add default via {GATEWAY} dev eth0"))?;
    arrivals.solicitation_and_report()?;
    // They have been through the rules once a later ping on the same link is answered.
    ping("b")?;
    let counted = refused()?;
    anyhow::ensure!(
        counted == quiet,
        "a VM whose link came up was counted as refused: {quiet:?}, then {counted:?}"
    );

    for c in NEEDED.into_iter().chain([RING]) {
        check(c, true, "a ring")?;
    }
    for c in UNNEEDED {
        check(c, false, "a ring")?;
    }
    ping("a")?;
    // The guest's IPv4 packet never reaches the host's socket: the next word it hears is one the
    // host itself sends after the guest's packet and a ping on the same link have come through.
    let before = net.dropped("to_host")?;
    tell("a", "10.0.2.100", b"guest")?;
    ping("a")?;
    tell("host", HOST_IPV4, b"host")?;
    let word = heard()?;
    anyhow::ensure!(
        word == b"host",
        "the guest's IPv4 packet reached the host: {}",
        String::from_utf8_lossy(&word)
    );
    anyhow::ensure!(
        net.dropped("to_host")? > before,
        "the guest's IPv4 packet was not refused"
    );

    // A player's address opens the ball port only on that player's own link.
    net.ip("a", &format!("addr add {P0}/128 dev eth0 nodad"))?;
    net.ip(
        "a",
        &format!("-6 route add {P1}/128 via {GATEWAY} dev eth0 src {P0}"),
    )?;
    check(("a", P1, BALL), false, "with a player's address")?;
    net.ip("a", &format!("-6 route del {P1}/128"))?;
    net.ip("a", &format!("addr del {P0}/128 dev eth0"))?;
    check(RING, true, "the player itself")?;

    // The agent has checked its rules several times by now, and left them alone.
    anyhow::ensure!(net.table()? == loaded, "rules in place were loaded again");
    // Rules that go or change under a running agent come back.
    for change in [
        "flush ruleset",
        "insert rule inet fcvm_fleet_guests to_guest accept",
        "delete table inet fcvm_fleet_guests",
    ] {
        let before = net.table()?;
        net.nft(change)?;
        net.until(&format!("the rules after `{change}`"), |net| {
            Ok(net.table().is_ok_and(|now| now != before))
        })?;
        check(UNNEEDED[0], false, change)?;
        check(RING, true, change)?;
    }

    // An agent that ends removes its own table, and not the one another agent has put in its place.
    let second = net.agent(true)?;
    let kept = net.table()?;
    agent.end()?;
    anyhow::ensure!(
        net.table().is_ok_and(|now| now == kept),
        "an agent's end took another agent's table"
    );
    second.end()?;
    anyhow::ensure!(net.table().is_err(), "an agent's end left its table");

    // What `fcvm fleet guest-rules` prints, which the host image's checks load, is what an agent
    // with a ring loads.
    let printed = tempfile::NamedTempFile::new()?;
    std::fs::write(
        printed.path(),
        run(&[
            env!("CARGO_BIN_EXE_fcvm"),
            "fleet",
            "guest-rules",
            "--ipv6-prefix",
            PREFIX,
        ])?,
    )?;
    net.nft(&format!("-f {}", printed.path().display()))?;
    let rules = "-s list table inet fcvm_fleet_guests";
    let checked = net.nft(rules)?;
    let agent = net.agent(true)?;
    anyhow::ensure!(
        net.nft(rules)? == checked,
        "not the agent's rules: {checked}"
    );
    drop(agent);

    // A host with no ring opens the ball port to nobody.
    let agent = net.agent(false)?;
    check(RING, false, "no ring")?;
    check(NEEDED[1], true, "no ring")?;

    // Removed with the agent: what connected before connects again.
    agent.end()?;
    for c in UNNEEDED {
        check(c, true, "after the agent")?;
    }
    Ok(())
}
