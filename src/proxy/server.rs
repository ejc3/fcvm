//! The proxy: gives each VM's packets the VM's own address, and brings what comes back for that
//! address to whichever host has the VM.
//!
//! What it knows of a VM it reads from the VM's document each time it is asked ([`Store`]), and
//! learns of a tunnel from the tunnel. It keeps no connection and no port, so one that is
//! restarted goes on as soon as the hosts are back, and peers notice a pause.

use std::collections::{BTreeMap, HashMap};
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};
use std::time::Duration;

use anyhow::{Context, Result};
use futures_util::FutureExt as _;
use sha2::Digest as _;
use tokio::io::{AsyncRead, AsyncWrite, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use super::document::{Document, Refusal, Store};
use super::kernel::{self, Kernel};
use super::packet::Packet;
use super::wire::{self, Answer, Ask, Batch, Kind, Terms};
use super::{listen_for_life, packet_was_refused, ALIVE_EVERY, GUEST, RESOLVER};
use crate::network::tun_forward::{PacketIo, TunIo};
use crate::network::PortMapping;

/// Packets that wait for one tunnel, as many as wait for a network card. More are dropped.
const QUEUE: usize = 1000;
/// How long a host may take for its TLS handshake and its first frame. After that it may wait
/// with its question for as long as its VM takes to load.
const HELLO_LIMIT: Duration = Duration::from_secs(10);
/// Connections that have not said who they are yet.
const STRANGERS: usize = 256;
/// How often the documents are looked through for VMs that are away, or are no more.
const LOOK_EVERY: Duration = Duration::from_secs(5);
/// Addresses tried for a new VM.
const TRIES: u32 = 64;

#[derive(Debug, Clone)]
pub struct Config {
    /// The directory with the proxy's certificate ([`super::tls`]).
    pub tls: PathBuf,
    /// The directory of the documents. Proxies of the same VMs share it.
    pub store: PathBuf,
    pub kernel: kernel::Config,
}

/// A host's connection that carries a VM's packets.
struct Tunnel {
    address: Ipv4Addr,
    /// The `id` of its document: an epoch is one of this session.
    session: String,
    epoch: u64,
    /// The host's count of its turns when it last turned to this proxy.
    turn: AtomicU32,
    published: Vec<PortMapping>,
    to_guest: mpsc::Sender<Vec<u8>>,
    /// Ends the connection.
    over: CancellationToken,
}

/// A VM that has not ended.
struct Open {
    /// The `id` of its document.
    session: String,
    published: Vec<PortMapping>,
}

impl From<Document> for Open {
    fn from(document: Document) -> Self {
        Self {
            session: document.id,
            published: document.published,
        }
    }
}

/// What the kernel was last told.
struct Ways {
    kernel: Kernel,
    open: BTreeMap<Ipv4Addr, Open>,
    announced: HashMap<Ipv4Addr, u32>,
}

struct Proxy {
    config: kernel::Config,
    store: Store,
    tun: TunIo,
    tunnels: RwLock<HashMap<Ipv4Addr, Arc<Tunnel>>>,
    ways: Mutex<Ways>,
    /// One new VM at a time, where their ports could collide.
    opening: tokio::sync::Mutex<()>,
}

/// Serve hosts until `cancel` fires. Afterwards the VMs' packets are dropped without a word, and
/// another proxy, here or elsewhere, can go on.
/// `ready` is called once hosts are served.
pub async fn serve(
    listener: TcpListener,
    config: Config,
    cancel: CancellationToken,
    ready: impl FnOnce(),
) -> Result<()> {
    let acceptor = super::tls::server(&config.tls)?;
    let place = config.store.clone();
    let store = on_disk(move || Store::open(&place)).await?;
    let settings = config.kernel.clone();
    let (kernel, tun) = tokio::task::spawn_blocking(move || Kernel::take(settings)).await??;
    let proxy = Arc::new(Proxy {
        config: config.kernel,
        store,
        tun: TunIo::new(tun).context("registering the TUN with the runtime")?,
        tunnels: Default::default(),
        ways: Mutex::new(Ways {
            kernel,
            open: BTreeMap::new(),
            announced: HashMap::new(),
        }),
        opening: Default::default(),
    });
    // VMs that are away answer nothing from the start, rather than being unreachable.
    proxy.look().await.context("reading the VMs' documents")?;
    let _stop_all = cancel.clone().drop_guard();
    let mut tasks = tokio::task::JoinSet::new();
    tasks.spawn(proxy.clone().serve_network());
    tasks.spawn(proxy.clone().keep_looking());
    tasks.spawn(tell_systemd());
    info!(network = %proxy.config.network, "the proxy serves");
    ready();
    let strangers = Arc::new(tokio::sync::Semaphore::new(STRANGERS));
    loop {
        let stranger = strangers.clone().acquire_owned().await;
        let accepted = tokio::select! {
            _ = cancel.cancelled() => return Ok(()),
            ended = tasks.join_next() => {
                let ended = ended.expect("these tasks run until they fail");
                return ended.context("a task of the proxy")?.context("carrying packets");
            }
            accepted = listener.accept() => accepted,
        };
        let (stream, from) = match accepted {
            Ok(accepted) => accepted,
            Err(error) => {
                // Out of descriptors, say, which a moment may cure.
                warn!(%error, "could not accept a host");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let (proxy, acceptor, cancel) = (proxy.clone(), acceptor.clone(), cancel.clone());
        tokio::spawn(async move {
            tokio::select! {
                _ = cancel.cancelled() => {}
                served = proxy.host(stream, acceptor, stranger) => if let Err(error) = served {
                    warn!(%from, error = %format!("{error:#}"), "a host's connection ended");
                }
            }
        });
    }
}

/// Tell systemd that the proxy serves, and as often as it wants to hear it (`WatchdogSec=`) that
/// it still does: one that hangs is then killed, and another VM's route is not left to it.
async fn tell_systemd() -> Result<()> {
    use std::os::linux::net::SocketAddrExt as _;
    let Some(path) = std::env::var_os("NOTIFY_SOCKET") else {
        return std::future::pending().await;
    };
    let name = std::os::unix::ffi::OsStrExt::as_bytes(path.as_os_str());
    let to = match name.strip_prefix(b"@") {
        Some(name) => std::os::unix::net::SocketAddr::from_abstract_name(name)?,
        None => std::os::unix::net::SocketAddr::from_pathname(&path)?,
    };
    let socket = std::os::unix::net::UnixDatagram::unbound()?;
    let tell = |what: &str| {
        if let Err(error) = socket.send_to_addr(what.as_bytes(), &to) {
            warn!(%error, "could not tell systemd {what}");
        }
    };
    tell("READY=1");
    let every = std::env::var("WATCHDOG_USEC").ok();
    let Some(every) = every.and_then(|every| every.parse::<u64>().ok()) else {
        return std::future::pending().await;
    };
    loop {
        tokio::time::sleep(Duration::from_micros(every / 3)).await;
        tell("WATCHDOG=1");
    }
}

/// Why a host gets no tunnel.
enum No {
    /// It never will.
    Refused(String),
    Unsure(anyhow::Error),
}

impl From<Refusal> for No {
    fn from(refusal: Refusal) -> Self {
        Self::Refused(refusal.to_string())
    }
}

impl From<anyhow::Error> for No {
    fn from(error: anyhow::Error) -> Self {
        Self::Unsure(error)
    }
}

/// Run what waits for a disk.
async fn on_disk<T: Send + 'static>(
    what: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(what).await?
}

impl Proxy {
    fn ways(&self) -> MutexGuard<'_, Ways> {
        self.ways.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn tunnel(&self, address: Ipv4Addr) -> Option<Arc<Tunnel>> {
        let tunnels = self.tunnels.read().unwrap_or_else(PoisonError::into_inner);
        tunnels.get(&address).cloned()
    }

    async fn host(
        self: Arc<Self>,
        stream: TcpStream,
        acceptor: tokio_rustls::TlsAcceptor,
        stranger: Result<tokio::sync::OwnedSemaphorePermit, tokio::sync::AcquireError>,
    ) -> Result<()> {
        super::watch_tunnel(&stream).context("setting the tunnel's options")?;
        let hello = async {
            let mut stream = acceptor.accept(stream).await.context("the TLS handshake")?;
            let version: u32 = wire::read_json(&mut stream, Kind::Hello).await?;
            anyhow::Ok((stream, version))
        };
        let (stream, version) = tokio::time::timeout(HELLO_LIMIT, hello)
            .await
            .context("the host did not say who it is")??;
        drop(stranger);
        let (input, mut output) = tokio::io::split(stream);
        let mut input = BufReader::with_capacity(1 << 17, input);
        let mut body = Vec::new();
        loop {
            let ask = match wire::read(&mut input, &mut body).await? {
                None => return Ok(()),
                Some(Kind::Alive) => continue,
                Some(Kind::Ask) => serde_json::from_slice::<Ask>(&body),
                Some(kind) => anyhow::bail!("a {kind:?} frame before there is a tunnel"),
            };
            let answer = match understood(version, ask) {
                Ok(ask) => self.decide(ask).await,
                Err(no) => Err(no),
            };
            let answer = match answer {
                Ok(Some((address, document))) => {
                    return self.carry(address, document, input, output).await;
                }
                Ok(None) => Answer::Ended,
                Err(No::Refused(why)) => Answer::Refused(why),
                Err(No::Unsure(error)) => {
                    warn!(error = %format!("{error:#}"), "could not answer a host");
                    Answer::Unsure(format!("{error:#}"))
                }
            };
            wire::write_json(&mut output, Kind::Answer, &answer).await?;
        }
    }

    /// The VM whose packets the host may carry, or `None` when it has ended one.
    async fn decide(&self, ask: Ask) -> Result<Option<(Ipv4Addr, Document)>, No> {
        let store = self.store.clone();
        let (place, document) = match ask {
            Ask::Open {
                id,
                nonce,
                published,
            } => return self.open(id, nonce, published).await.map(Some),
            Ask::Claim { place, nonce } => {
                let asked = place.clone();
                let claim =
                    move |document: &Document| document.claim(&asked.id, asked.epoch, &nonce);
                let document = on_disk(move || store.change(place.address, claim)).await??;
                info!(address = %place.address, epoch = place.epoch, "the VM has a new host");
                (place, document)
            }
            Ask::Carry { place, nonce } => {
                let address = place.address;
                let found = on_disk(move || store.read(address)).await?;
                let (document, _) = found.ok_or(Refusal::Unknown)?;
                // The one that has it is let alone to ask twice.
                if document.claim(&place.id, place.epoch, &nonce)? != document {
                    return Err(Refusal::Unknown.into());
                }
                (place, document)
            }
            Ask::End { place, nonce } => {
                let asked = place.clone();
                let finish =
                    move |document: &Document| document.finish(&asked.id, asked.epoch, &nonce);
                on_disk(move || store.change(place.address, finish)).await??;
                info!(address = %place.address, "the VM has ended");
                self.close(place.address, &place.id);
                self.publish().await?;
                return Ok(None);
            }
        };
        Ok(Some((place.address, document)))
    }

    /// Give the new VM `id` an address, or the one it has: the host may ask again when it did not
    /// hear the answer.
    async fn open(
        &self,
        id: String,
        nonce: String,
        published: Vec<PortMapping>,
    ) -> Result<(Ipv4Addr, Document), No> {
        servable(&published, self.config.nat).map_err(No::Refused)?;
        let _one = self.opening.lock().await;
        let document = Document {
            id,
            epoch: Document::FIRST,
            holder: nonce,
            ended: false,
            published,
        };
        for number in 0..TRIES {
            let hash = sha2::Sha256::digest(format!("{}/{number}", document.id));
            let number = u64::from_be_bytes(hash[..8].try_into().expect("eight bytes"));
            let address = self.config.network.pick(number);
            let taken = port_taken(&self.ways().open, address, &document.published);
            if let Some(why) = taken.filter(|_| self.config.nat) {
                return Err(No::Refused(why));
            }
            let (store, new) = (self.store.clone(), document.clone());
            let made = on_disk(move || {
                Ok(match store.read(address)? {
                    None => store.write(address, None, &new)?,
                    // Written by the host's first question, and maybe not yet there to stay.
                    Some((found, _)) if found == new => store.sync().map(|()| true)?,
                    Some(_) => false,
                })
            });
            if made.await? {
                info!(%address, "a new VM");
                self.ways().open.insert(address, document.clone().into());
                self.publish().await?;
                return Ok((address, document));
            }
        }
        Err(No::Refused(format!(
            "no address is free in {} (see `fcvm proxy forget`)",
            self.config.network
        )))
    }

    /// Have the open VMs' published ports in the kernel's rules.
    async fn publish(&self) -> Result<()> {
        if !self.config.nat {
            return Ok(());
        }
        // The rules are loaded by another program, for which this thread waits.
        tokio::task::block_in_place(|| {
            let mut ways = self.ways();
            let vms: Vec<_> = ways
                .open
                .iter()
                .map(|(address, open)| (*address, open.published.clone()))
                .collect();
            ways.kernel.publish(&vms)
        })
    }

    /// Have the kernel know the way to a VM as it is now.
    fn announce(&self, address: Ipv4Addr) {
        let mut ways = self.ways();
        let tunnel = self.tunnel(address);
        let known = tunnel.is_some() || ways.open.contains_key(&address);
        let tunnel = tunnel.map(|tunnel| (tunnel.epoch, tunnel.turn.load(Ordering::Relaxed)));
        let now = known.then(|| kernel::metric(tunnel));
        let was = ways.announced.get(&address).copied();
        if let Err(error) = ways.kernel.announce(address, was, now) {
            warn!(%address, %error, "could not change the route to the VM");
            return;
        }
        match now {
            Some(metric) => ways.announced.insert(address, metric),
            None => ways.announced.remove(&address),
        };
    }

    /// A VM has ended, or its session is forgotten.
    fn close(&self, address: Ipv4Addr, session: &str) {
        // In the order of `announce`, which reads the tunnels with the ways held.
        let mut ways = self.ways();
        let mut tunnels = self.tunnels.write().unwrap_or_else(PoisonError::into_inner);
        let tunnel = take_session(&mut ways.open, &mut tunnels, address, session);
        drop((tunnels, ways));
        if let Some(tunnel) = tunnel {
            tunnel.over.cancel();
        }
        self.announce(address);
    }

    async fn keep_looking(self: Arc<Self>) -> Result<()> {
        loop {
            tokio::time::sleep(LOOK_EVERY).await;
            if let Err(error) = self.look().await {
                warn!(error = %format!("{error:#}"), "could not read the VMs' documents");
            }
        }
    }

    /// Learn from the documents which VMs there are.
    async fn look(&self) -> Result<()> {
        let mut before: Before = self
            .ways()
            .open
            .iter()
            .map(|(at, open)| (*at, open.session.clone()))
            .collect();
        {
            let tunnels = self.tunnels.read().unwrap_or_else(PoisonError::into_inner);
            before.extend(
                tunnels
                    .iter()
                    .map(|(at, tunnel)| (*at, tunnel.session.clone())),
            );
        }
        let store = self.store.clone();
        let mut found = on_disk(move || store.survey()).await?;
        // One that was opened meanwhile was not there before, and is left alone.
        for (address, session) in gone(before, &found) {
            self.close(address, &session);
        }
        found.retain(|_, document| !matches!(document, Ok(document) if document.ended));
        for (address, document) in found {
            match document {
                Ok(document) => {
                    self.ways().open.insert(address, document.into());
                    self.announce(address);
                }
                // One bad document must not hide the others.
                Err(error) => warn!(error = %format!("{error:#}"), "a VM's document"),
            }
        }
        self.publish().await
    }

    /// Bring what the network has for the VMs to their hosts.
    async fn serve_network(self: Arc<Self>) -> Result<()> {
        let mut buffer = vec![0; wire::MAX_BODY];
        loop {
            let length = self.tun.recv(&mut buffer).await?;
            self.to_guest(&mut buffer[..length]);
        }
    }

    /// Whether the packet was for a VM with a tunnel here.
    fn to_guest(&self, bytes: &mut [u8]) -> bool {
        let Some(mut packet) = Packet::parse(bytes) else {
            return false;
        };
        let address = packet.destination();
        let Some(tunnel) = self.tunnel(address) else {
            return false;
        };
        if packet.may_enter(&tunnel.published) {
            packet.enter(address, GUEST);
            packet.answer(self.config.resolver, RESOLVER);
            // A full queue drops it, as any router's does.
            let _ = tunnel.to_guest.try_send(bytes.to_vec());
        }
        true
    }

    async fn carry(
        self: Arc<Self>,
        address: Ipv4Addr,
        document: Document,
        input: impl AsyncRead + Unpin,
        mut output: impl AsyncWrite + Unpin,
    ) -> Result<()> {
        let (to_guest, packets) = mpsc::channel(QUEUE);
        let tunnel = Arc::new(Tunnel {
            address,
            session: document.id.clone(),
            epoch: document.epoch,
            turn: AtomicU32::new(0),
            published: document.published.clone(),
            to_guest,
            over: CancellationToken::new(),
        });
        self.ways().open.insert(address, document.into());
        {
            let mut tunnels = self.tunnels.write().unwrap_or_else(PoisonError::into_inner);
            let old = tunnels.get(&address);
            anyhow::ensure!(
                old.is_none_or(|old| replaces(
                    (&old.session, old.epoch),
                    (&tunnel.session, tunnel.epoch)
                )),
                "the VM has moved on to another host"
            );
            if let Some(old) = tunnels.insert(address, tunnel.clone()) {
                old.over.cancel();
            }
        }
        self.announce(address);
        let terms = Terms {
            address,
            store: self.store.identity().to_string(),
            mtu: self.config.mtu,
            resolver: Some(self.config.resolver),
        };
        let heard = AtomicBool::new(true);
        let carried = async {
            wire::write_json(&mut output, Kind::Answer, &Answer::Carrying(terms)).await?;
            info!(%address, epoch = tunnel.epoch, "carrying the VM's packets");
            tokio::select! {
                ended = self.take_from_guest(&tunnel, input, &heard) => ended,
                ended = send_to_host(packets, output) => ended,
                _ = tunnel.over.cancelled() => Ok(()),
                _ = listen_for_life(&heard, &tunnel.over) => {
                    Err(anyhow::anyhow!("the host is silent"))
                }
            }
        }
        .await;
        {
            let mut tunnels = self.tunnels.write().unwrap_or_else(PoisonError::into_inner);
            if tunnels
                .get(&address)
                .is_some_and(|now| Arc::ptr_eq(now, &tunnel))
            {
                tunnels.remove(&address);
            }
        }
        self.announce(address);
        carried.with_context(|| format!("carrying the packets of {address}"))
    }

    async fn take_from_guest(
        &self,
        tunnel: &Tunnel,
        mut input: impl AsyncRead + Unpin,
        heard: &AtomicBool,
    ) -> Result<()> {
        let mut body = Vec::with_capacity(wire::MAX_BODY);
        loop {
            let kind = wire::read(&mut input, &mut body).await?;
            heard.store(true, Ordering::Relaxed);
            match kind {
                None => return Ok(()),
                Some(Kind::Alive) => {}
                Some(Kind::Turn) => {
                    let turn = body
                        .as_slice()
                        .try_into()
                        .context("a turn has four bytes")?;
                    tunnel
                        .turn
                        .store(u32::from_be_bytes(turn), Ordering::Relaxed);
                    self.announce(tunnel.address);
                }
                Some(Kind::Packet) => {
                    let Some(mut packet) = Packet::parse(&mut body) else {
                        continue;
                    };
                    if packet.source() != GUEST {
                        continue;
                    }
                    packet.leave(GUEST, tunnel.address);
                    packet.ask(RESOLVER, self.config.resolver);
                    // Another VM's is as near as the network.
                    if self.to_guest(&mut body) {
                        continue;
                    }
                    match self.tun.send(&body).await {
                        Err(error) if !packet_was_refused(&error) => {
                            return Err(error).context("the TUN device");
                        }
                        _ => {}
                    }
                }
                Some(kind) => anyhow::bail!("a {kind:?} frame in a tunnel"),
            }
        }
    }
}

/// Take what is at `address` of the session `session`, and return its tunnel. What another session,
/// which has the address now, has there stays.
fn take_session(
    open: &mut BTreeMap<Ipv4Addr, Open>,
    tunnels: &mut HashMap<Ipv4Addr, Arc<Tunnel>>,
    address: Ipv4Addr,
    session: &str,
) -> Option<Arc<Tunnel>> {
    if open
        .get(&address)
        .is_some_and(|open| open.session == session)
    {
        open.remove(&address);
    }
    let its = tunnels.get(&address)?.session == session;
    its.then(|| tunnels.remove(&address)).flatten()
}

/// Why a VM at `address` cannot publish `published` beside the others, if it cannot.
fn port_taken(
    open: &BTreeMap<Ipv4Addr, Open>,
    address: Ipv4Addr,
    published: &[PortMapping],
) -> Option<String> {
    let mut others = open.iter().filter(|(other, _)| **other != address);
    let (at, port) =
        others.find_map(|(at, theirs)| Some((at, both(published, &theirs.published)?)))?;
    // The address gives a host no hold on that VM: whatever is asked of a session takes its id.
    Some(format!(
        "another VM, at {at}, has port {port} of the proxy's. One that has ended has given up its \
         ports. If it is lost and its proxy was never told, `fcvm proxy forget --store STORE \
         --force {at}` on the proxy frees them"
    ))
}

/// The first port that two VMs want of the same address.
fn both(ours: &[PortMapping], theirs: &[PortMapping]) -> Option<u16> {
    let on = |mapping: &PortMapping| {
        let ip = mapping.host_ip.clone();
        ip.unwrap_or_else(|| "127.0.0.1".to_string())
    };
    let any = |ip: &str| ip == "0.0.0.0";
    ours.iter().find_map(|our| {
        let collides = |their: &PortMapping| {
            let (a, b) = (on(our), on(their));
            our.proto == their.proto
                && our.host_port == their.host_port
                && (a == b || any(&a) || any(&b))
        };
        theirs.iter().any(collides).then_some(our.host_port)
    })
}

async fn send_to_host(
    mut packets: mpsc::Receiver<Vec<u8>>,
    mut output: impl AsyncWrite + Unpin,
) -> Result<()> {
    let mut batch = Batch::new();
    let mut alive = tokio::time::interval(ALIVE_EVERY);
    alive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            packet = packets.recv() => match packet {
                Some(packet) => batch.push(Kind::Packet, &packet),
                None => return Ok(()),
            },
            _ = alive.tick() => batch.push(Kind::Alive, &[]),
        }
        while !batch.is_full() {
            match packets.recv().now_or_never().flatten() {
                Some(packet) => batch.push(Kind::Packet, &packet),
                None => break,
            }
        }
        batch.send(&mut output).await?;
    }
}

/// Whether this proxy can publish `published`, before anything says that it does.
fn servable(published: &[PortMapping], nat: bool) -> Result<(), String> {
    for mapping in published {
        let port = mapping.guest_port;
        let address = mapping.host_ip.as_deref().unwrap_or("0.0.0.0");
        let Ok(address) = address.parse::<Ipv4Addr>() else {
            return Err(format!(
                "--publish takes an IPv4 address, and not {address:?}"
            ));
        };
        if !nat && (!address.is_unspecified() || mapping.host_port != port) {
            return Err(format!(
                "the VM's ports are on an address of its own here, so --publish takes {port}:{port} \
                 and no address"
            ));
        }
    }
    Ok(())
}

/// Whether a tunnel takes the place of one that is there, each given by its session and epoch. The
/// epochs of two sessions say nothing about each other.
fn replaces(old: (&str, u64), new: (&str, u64)) -> bool {
    old.0 != new.0 || old.1 <= new.1
}

/// The VMs that a proxy knew of before it read the documents, with their sessions.
type Before = BTreeMap<Ipv4Addr, String>;

/// The VMs of `before` that have ended or are forgotten, or whose address is another's. Whether one
/// has a tunnel does not count: its host may be connecting again just now.
fn gone(before: Before, found: &BTreeMap<Ipv4Addr, Result<Document>>) -> Vec<(Ipv4Addr, String)> {
    let is_gone = |(address, session): &(Ipv4Addr, String)| match found.get(address) {
        Some(Ok(document)) => document.ended || *session != document.id,
        None => true,
        Some(Err(_)) => false,
    };
    before.into_iter().filter(is_gone).collect()
}

/// The question of a host that speaks `version`.
fn understood(version: u32, ask: serde_json::Result<Ask>) -> Result<Ask, No> {
    if version != wire::VERSION {
        // Not for good: the next proxy here may be that version, and the host has to go on trying.
        return Err(No::Unsure(anyhow::anyhow!(
            "the host speaks version {version} and the proxy {}",
            wire::VERSION
        )));
    }
    ask.map_err(|error| No::Refused(format!("the host's question: {error}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_host_of_another_version_is_not_refused_for_good() {
        let question = || serde_json::from_str::<Ask>("{}");
        let other = understood(wire::VERSION + 1, question());
        assert!(matches!(other, Err(No::Unsure(_))));
        assert!(matches!(
            understood(wire::VERSION, question()),
            Err(No::Refused(_))
        ));
    }

    /// One in a document would fail the rules of all VMs, at the next start too.
    #[test]
    fn a_port_that_the_rules_cannot_have_is_refused() {
        let asked = |spec: &str, nat| servable(&[PortMapping::parse(spec).unwrap()], nat);
        for spec in ["8080:80", "0.0.0.0:8080:80", "192.0.2.1:8080:80/udp"] {
            asked(spec, true).unwrap();
            asked(spec, false).unwrap_err();
        }
        asked("80:80", false).unwrap();
        for spec in ["[::1]:80:80", "[::]:80:80"] {
            asked(spec, true).unwrap_err();
            asked(spec, false).unwrap_err();
        }
    }

    /// The tunnel of a VM can end while its document is read, and come back a moment later.
    #[test]
    fn a_vm_is_gone_by_its_document_and_not_for_want_of_a_tunnel() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path()).unwrap();
        let address = |n| Ipv4Addr::new(100, 64, 0, n);
        for (n, ended) in [(1, false), (2, true)] {
            let document = Document {
                id: n.to_string(),
                epoch: Document::FIRST,
                holder: "a".to_string(),
                ended,
                published: Vec::new(),
            };
            store.write(address(n), None, &document).unwrap();
        }
        std::fs::write(directory.path().join("100.64.0.3.json"), "{").unwrap();
        let found = store.survey().unwrap();
        let before: Before = (1..=4).map(|n| (address(n), n.to_string())).collect();
        let gone_of = |before| gone(before, &found).into_iter().map(|(at, _)| at);
        assert!(gone_of(before).eq([address(2), address(4)]));
        // The address of the first has gone to another VM.
        let id = found[&address(1)].as_ref().unwrap().id.clone();
        for (session, is_gone) in [(id, false), ("another".to_string(), true)] {
            let before = Before::from([(address(1), session)]);
            assert_eq!(gone_of(before).count(), usize::from(is_gone));
        }
    }

    /// An ended VM that is forgotten while the documents are read has no tunnel, and its address
    /// may be a new VM's by the time it is closed.
    #[test]
    fn closing_a_vm_leaves_the_next_one_at_its_address_alone() {
        let address = Ipv4Addr::new(100, 64, 0, 9);
        let open_as = |session: &str| {
            let session = session.to_string();
            let published = Vec::new();
            BTreeMap::from([(address, Open { session, published })])
        };
        let tunnel_of = |session: &str| {
            let tunnel = Tunnel {
                address,
                session: session.to_string(),
                epoch: Document::FIRST,
                turn: AtomicU32::new(0),
                published: Vec::new(),
                to_guest: mpsc::channel(1).0,
                over: CancellationToken::new(),
            };
            HashMap::from([(address, Arc::new(tunnel))])
        };
        // The old one was known without a tunnel, and its document is gone.
        let before = Before::from([(address, "old".to_string())]);
        let closed = gone(before, &BTreeMap::new());
        assert_eq!(closed, [(address, "old".to_string())]);
        let (mut open, mut tunnels) = (open_as("new"), tunnel_of("new"));
        for (address, session) in closed {
            assert!(take_session(&mut open, &mut tunnels, address, &session).is_none());
        }
        assert!(open.contains_key(&address) && tunnels.contains_key(&address));
        assert!(take_session(&mut open, &mut tunnels, address, "new").is_some());
        assert!(open.is_empty() && tunnels.is_empty());
    }

    /// The one who reads it has to find that VM, and may have to free its address.
    #[test]
    fn a_port_that_is_taken_is_refused_with_who_has_it_and_how_to_free_it() {
        let published = vec![PortMapping::parse("8080:80").unwrap()];
        let (theirs, ours) = (Ipv4Addr::new(100, 64, 0, 7), Ipv4Addr::new(100, 64, 0, 9));
        let open = Open {
            session: "theirs".to_string(),
            published: published.clone(),
        };
        let open = BTreeMap::from([(theirs, open)]);
        let why = port_taken(&open, ours, &published).unwrap();
        assert!(why.contains("port 8080"), "{why}");
        assert!(why.contains("at 100.64.0.7"), "{why}");
        assert!(
            why.contains("`fcvm proxy forget --store STORE --force 100.64.0.7`"),
            "{why}"
        );
        // Its own, which it asks for again when it did not hear the answer.
        assert_eq!(port_taken(&open, theirs, &published), None);
    }

    #[test]
    fn a_new_session_replaces_an_old_one_whatever_their_epochs() {
        assert!(replaces(("old", 7), ("new", 1)));
        assert!(replaces(("one", 1), ("one", 2)));
        assert!(replaces(("one", 2), ("one", 2)));
        assert!(!replaces(("one", 2), ("one", 1)));
    }
}
