//! The VM's host: carries the guest's packets between its namespace and the VM's proxies.
//!
//! The host has a tunnel to each proxy and sends through one of them, for as long as that one
//! lives. It tells a proxy when it turns to it, so the way back is the way there.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Context, Result};
use futures_util::{FutureExt as _, StreamExt as _};
use tokio::io::{AsyncWriteExt as _, BufReader, ReadHalf, WriteHalf};
use tokio::net::TcpStream;
use tokio::time::Instant;
use tokio_rustls::client::TlsStream;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use super::document::Document;
use super::packet::{too_long, Questions};
use super::wire::{self, Answer, Ask, Batch, Kind, Terms};
use super::{listen_for_life, packet_was_refused, Place, ALIVE_EVERY};
use crate::network::tun_forward::PacketIo;
use crate::network::PortMapping;

/// How long one attempt to reach a proxy may take, and one answer.
const ATTEMPT: Duration = Duration::from_secs(5);
/// How long the proxies are asked for a VM until the host gives up.
const PATIENCE: Duration = Duration::from_secs(30);
/// How long the proxies are told of a VM's end.
const FAREWELL: Duration = Duration::from_secs(5);
/// The wait between two attempts, which doubles up to the second value.
const RETRY: (Duration, Duration) = (Duration::from_millis(100), Duration::from_secs(1));

/// The proxies of a VM, which share their documents, and the directory with the certificates to
/// reach them with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proxies {
    pub addresses: Vec<String>,
    pub tls: PathBuf,
}

/// The proxies will not have this VM, now or later.
#[derive(Debug)]
pub struct Refused(String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the proxy refused: {}", self.0)
    }
}

impl std::error::Error for Refused {}

/// A connection to a proxy.
struct Link {
    input: BufReader<ReadHalf<TlsStream<TcpStream>>>,
    output: WriteHalf<TlsStream<TcpStream>>,
    /// The name server of a proxy that has agreed to carry.
    resolver: Option<std::net::Ipv4Addr>,
}

impl Link {
    async fn open(address: &str, tls: &std::path::Path) -> Result<Self> {
        let opening = async {
            let (connector, name) = super::tls::client(tls)?;
            let tcp = TcpStream::connect(address).await.context("connecting")?;
            super::watch_tunnel(&tcp).context("setting the tunnel's options")?;
            let mut stream = connector
                .connect(name, tcp)
                .await
                .context("the TLS handshake")?;
            wire::write_json(&mut stream, Kind::Hello, &wire::VERSION).await?;
            let (input, output) = tokio::io::split(stream);
            anyhow::Ok(Self {
                input: BufReader::with_capacity(1 << 17, input),
                output,
                resolver: None,
            })
        };
        tokio::time::timeout(ATTEMPT, opening)
            .await
            .map_err(|_| anyhow::anyhow!("no answer within {ATTEMPT:?}"))
            .and_then(|opened| opened)
            .with_context(|| format!("reaching the proxy at {address}"))
    }

    async fn ask(&mut self, ask: &Ask) -> Result<Answer> {
        let asking = async {
            wire::write_json(&mut self.output, Kind::Ask, ask).await?;
            wire::read_json(&mut self.input, Kind::Answer).await
        };
        let answer = tokio::time::timeout(ATTEMPT, asking).await;
        let answer = answer.map_err(|_| anyhow::anyhow!("no answer within {ATTEMPT:?}"))??;
        if let Answer::Carrying(terms) = &answer {
            self.resolver = terms.resolver;
        }
        Ok(answer)
    }
}

/// A VM's place at its proxies, for one VMM process on this host.
pub struct Session {
    proxies: Proxies,
    place: Place,
    /// Names the VMM process. It is in nobody's memory but this process's, so that no later one
    /// can pass for it.
    nonce: String,
    /// Connections that wait for a question or, with [`Self::terms`], the one that carries.
    links: Vec<Option<Link>>,
    /// What the proxies agreed to. From then on this host has the VM.
    terms: Option<Terms>,
    /// A claim was made that no proxy has refused.
    unanswered: bool,
}

impl Proxies {
    /// Get a new VM an address.
    pub async fn open(&self, published: Vec<PortMapping>) -> Result<Session> {
        let mut session = self.session(Place {
            address: std::net::Ipv4Addr::UNSPECIFIED,
            id: uuid::Uuid::new_v4().to_string(),
            epoch: Document::FIRST,
        });
        let ask = Ask::Open {
            id: session.place.id.clone(),
            nonce: session.nonce.clone(),
            published,
        };
        let terms = session.obtain(&ask).await.context("a new VM's address")?;
        session.place.address = terms.address;
        Ok(session)
    }

    /// Connect, to take over the VM that was saved at `place` with [`Session::claim`].
    pub async fn reach(&self, place: &Place) -> Result<Session> {
        let epoch = place.epoch.checked_add(1).context("no epoch is left")?;
        let mut session = self.session(Place {
            epoch,
            ..place.clone()
        });
        let (deadline, mut wait) = (Instant::now() + PATIENCE, RETRY.0);
        loop {
            let opening = self
                .addresses
                .iter()
                .map(|address| Link::open(address, &self.tls));
            let opened = futures_util::future::join_all(opening).await;
            let mut failed = None;
            session.links = opened
                .into_iter()
                .map(|opened| opened.map_err(|error| failed = Some(error)).ok())
                .collect();
            match failed {
                // One proxy is enough, and the others are tried again while it carries.
                Some(error) if session.links.iter().all(Option::is_none) => {
                    if Instant::now() + wait > deadline {
                        return Err(error);
                    }
                }
                _ => return Ok(session),
            }
            tokio::time::sleep(wait).await;
            wait = (wait * 2).min(RETRY.1);
        }
    }

    fn session(&self, place: Place) -> Session {
        Session {
            proxies: self.clone(),
            place,
            nonce: uuid::Uuid::new_v4().to_string(),
            links: self.addresses.iter().map(|_| None).collect(),
            terms: None,
            unanswered: false,
        }
    }
}

impl Session {
    pub fn place(&self) -> &Place {
        &self.place
    }

    pub fn terms(&self) -> Option<&Terms> {
        self.terms.as_ref()
    }

    /// Whether the proxies may have this host down as the VM's. They may have agreed to a claim whose
    /// answer was lost.
    pub fn may_be_ours(&self) -> bool {
        self.terms.is_some() || self.unanswered
    }

    /// Become the one host that may run the VM. What follows is the guest's first instruction:
    /// if the host dies after this, no other can have the VM.
    pub async fn claim(&mut self) -> Result<()> {
        let ask = Ask::Claim {
            place: self.place.clone(),
            nonce: self.nonce.clone(),
        };
        self.unanswered = true;
        let claimed = self.obtain(&ask).await.map(drop);
        if matches!(&claimed, Err(error) if error.is::<Refused>()) {
            self.unanswered = false;
        }
        claimed.context("taking the VM's connections over")
    }

    /// Ask one proxy after the other until one agrees. Each may be asked again: a question says
    /// whose it is, and a proxy that has agreed agrees again.
    async fn obtain(&mut self, ask: &Ask) -> Result<&Terms> {
        let (deadline, mut wait) = (Instant::now() + PATIENCE, RETRY.0);
        loop {
            let mut failed = anyhow::anyhow!("no proxy is given");
            for (index, address) in self.proxies.addresses.iter().enumerate() {
                let asked = async {
                    let mut link = match self.links[index].take() {
                        Some(link) => link,
                        None => Link::open(address, &self.proxies.tls).await?,
                    };
                    anyhow::Ok((link.ask(ask).await?, link))
                };
                match asked.await {
                    Ok((Answer::Carrying(terms), link)) => {
                        self.links[index] = Some(link);
                        return Ok(self.terms.insert(terms));
                    }
                    Ok((Answer::Refused(why), _)) => return Err(Refused(why).into()),
                    Ok((Answer::Unsure(why), _)) => {
                        failed = anyhow::anyhow!("the proxy at {address} could not say: {why}");
                    }
                    Ok((Answer::Ended, _)) => anyhow::bail!("an answer to another question"),
                    Err(error) => failed = error.context(format!("asking the proxy at {address}")),
                }
            }
            if Instant::now() + wait > deadline {
                return Err(failed);
            }
            tokio::time::sleep(wait).await;
            wait = (wait * 2).min(RETRY.1);
        }
    }

    /// Tell the proxies that the VM is gone, which this process knows for certain.
    pub async fn end(&self) {
        let ask = Ask::End {
            place: self.place.clone(),
            nonce: self.nonce.clone(),
        };
        let tell = async |address: &String| loop {
            let told = async {
                let mut link = Link::open(address, &self.proxies.tls).await?;
                link.ask(&ask).await
            };
            match told.await {
                Ok(Answer::Ended) => return true,
                Ok(Answer::Refused(why)) => {
                    warn!(why, address, "the proxy does not end this VM's session");
                    return false;
                }
                Ok(_) | Err(_) => tokio::time::sleep(RETRY.0).await,
            }
        };
        // All at once: one that does not answer must not use up the time of one that does, and one
        // that refuses may be of another store.
        let telling = self.proxies.addresses.iter().map(tell);
        let mut telling: futures_util::stream::FuturesUnordered<_> = telling.collect();
        let told = async { while telling.next().await == Some(false) {} };
        if tokio::time::timeout(FAREWELL, told).await.is_err() {
            warn!(
                address = %self.place.address,
                "no proxy could be told that this VM has ended; its address stays taken until \
                 `fcvm proxy forget`"
            );
        }
    }

    /// Carry the guest's packets between `io` and the proxies, until `cancel` fires.
    pub fn carry<I: PacketIo + 'static>(
        &mut self,
        io: I,
        cancel: CancellationToken,
    ) -> Result<impl std::future::Future<Output = Result<()>> + Send + 'static> {
        let terms = self.terms.clone().context("no proxy has this VM yet")?;
        let host = Arc::new(Host {
            io,
            ask: Ask::Carry {
                place: self.place.clone(),
                nonce: self.nonce.clone(),
            },
            terms,
            proxies: self.proxies.clone(),
            live: Mutex::default(),
            changed: tokio::sync::Notify::new(),
            questions: Questions::default(),
        });
        let links = std::mem::take(&mut self.links);
        Ok(async move {
            let mut tasks = tokio::task::JoinSet::new();
            let mut first = true;
            for (index, link) in links.into_iter().enumerate() {
                // Those after the one that agreed have not been asked.
                let carries = link.is_some() && std::mem::take(&mut first);
                let (carrying, waiting) = match carries {
                    true => (link, None),
                    false => (None, link),
                };
                tasks.spawn(host.clone().keep(index, carrying, waiting));
            }
            tasks.spawn(host.to_proxies());
            tokio::select! {
                _ = cancel.cancelled() => Ok(()),
                failed = async {
                    loop {
                        match tasks.join_next().await {
                            Some(Ok(Ok(()))) => {}
                            Some(Ok(Err(error))) => return Err(error),
                            Some(Err(error)) => return Err(error.into()),
                            None => return Ok(()),
                        }
                    }
                } => failed,
            }
        })
    }
}

/// A tunnel that works, as far as anybody knows.
struct Live {
    index: usize,
    output: tokio::sync::Mutex<WriteHalf<TlsStream<TcpStream>>>,
    dead: CancellationToken,
}

struct Host<I> {
    io: I,
    ask: Ask,
    terms: Terms,
    proxies: Proxies,
    live: Mutex<Vec<Arc<Live>>>,
    changed: tokio::sync::Notify,
    questions: Questions,
}

impl<I: PacketIo + 'static> Host<I> {
    /// Have a tunnel to one proxy, over and over. Returns when that proxy refuses, and with an
    /// error when the namespace's own device fails.
    async fn keep(
        self: Arc<Self>,
        index: usize,
        mut carrying: Option<Link>,
        mut waiting: Option<Link>,
    ) -> Result<()> {
        let address = self.proxies.addresses[index].clone();
        let mut wait = RETRY.0;
        loop {
            let attached = match carrying.take() {
                Some(link) => Ok(link),
                None => self.attach(&address, waiting.take()).await,
            };
            match attached {
                Ok(link) => {
                    wait = RETRY.0;
                    info!(proxy = %address, "the proxy carries this VM's packets");
                    let lost = self.live(index, link).await?;
                    warn!(proxy = %address, error = %lost, "lost the tunnel to the proxy");
                }
                Err(error) if error.is::<Refused>() => {
                    warn!(proxy = %address, %error, "this proxy does not carry this VM's packets");
                    return Ok(());
                }
                Err(error) => {
                    warn!(error = %format!("{error:#}"), "the proxy is out of reach; trying again");
                }
            }
            tokio::time::sleep(wait).await;
            wait = (wait * 2).min(RETRY.1);
        }
    }

    async fn attach(&self, address: &str, waiting: Option<Link>) -> Result<Link> {
        let mut link = match waiting {
            Some(link) => link,
            None => Link::open(address, &self.proxies.tls).await?,
        };
        match link.ask(&self.ask).await? {
            Answer::Carrying(terms) if terms.store == self.terms.store => Ok(link),
            Answer::Carrying(_) => Err(Refused(
                "it does not share its documents (--store) with the VM's other proxies".into(),
            )
            .into()),
            Answer::Refused(why) => Err(Refused(why).into()),
            answer => anyhow::bail!("the proxy at {address} answered {answer:?}"),
        }
    }

    /// Use a tunnel until it is lost, and say how that was.
    async fn live(&self, index: usize, link: Link) -> Result<std::io::Error> {
        let Link {
            input,
            output,
            resolver,
        } = link;
        let live = Arc::new(Live {
            index,
            output: tokio::sync::Mutex::new(output),
            dead: CancellationToken::new(),
        });
        let all = || self.live.lock().unwrap_or_else(PoisonError::into_inner);
        all().push(live.clone());
        self.changed.notify_one();
        let heard = AtomicBool::new(true);
        let lost = tokio::select! {
            lost = self.to_guest(input, resolver, &heard) => lost,
            error = say_alive(&live) => Ok(error),
            _ = listen_for_life(&heard, &live.dead) => Ok(std::io::ErrorKind::TimedOut.into()),
        };
        live.dead.cancel();
        all().retain(|other| !Arc::ptr_eq(other, &live));
        lost
    }

    async fn to_guest(
        &self,
        mut input: BufReader<ReadHalf<TlsStream<TcpStream>>>,
        resolver: Option<std::net::Ipv4Addr>,
        heard: &AtomicBool,
    ) -> Result<std::io::Error> {
        let mut body = Vec::with_capacity(wire::MAX_BODY);
        loop {
            match wire::read(&mut input, &mut body).await {
                Ok(Some(Kind::Packet)) => {
                    if let Some(resolver) = resolver {
                        self.questions.received(&mut body, resolver);
                    }
                    match self.io.send(&body).await {
                        Err(error) if !packet_was_refused(&error) => {
                            return Err(error).context("the namespace's TUN failed");
                        }
                        _ => {}
                    }
                }
                Ok(Some(Kind::Alive)) => {}
                Ok(Some(kind)) => {
                    return Ok(std::io::Error::other(format!("a {kind:?} frame")));
                }
                Ok(None) => return Ok(std::io::ErrorKind::UnexpectedEof.into()),
                Err(error) => return Ok(error),
            }
            heard.store(true, Ordering::Relaxed);
        }
    }

    async fn to_proxies(self: Arc<Self>) -> Result<()> {
        let mut batch = Batch::new();
        let mut turn = 0u32;
        loop {
            let live = self.choose().await;
            turn = turn.saturating_add(1);
            info!(proxy = %self.proxies.addresses[live.index], turn, "sending through this proxy");
            batch.push(Kind::Turn, &turn.to_be_bytes());
            loop {
                let sent = async { batch.send(&mut *live.output.lock().await).await };
                let sent = tokio::select! {
                    sent = sent => sent.is_ok(),
                    _ = live.dead.cancelled() => false,
                };
                if !sent {
                    live.dead.cancel();
                    batch.clear();
                    break;
                }
                // The packet that waits is read only once there is a tunnel for it.
                let read = tokio::select! {
                    read = self.io.recv(batch.room()) => read,
                    _ = live.dead.cancelled() => break,
                };
                self.take(read, &mut batch).await?;
                while !batch.is_full() {
                    let Some(read) = self.io.recv(batch.room()).now_or_never() else {
                        break;
                    };
                    self.take(read, &mut batch).await?;
                }
            }
        }
    }

    /// Put the packet that was read into the batch, or tell the guest why not.
    async fn take(&self, read: std::io::Result<usize>, batch: &mut Batch) -> Result<()> {
        let length = read.context("the namespace's TUN failed")?;
        if length <= self.terms.mtu as usize {
            self.questions.sent(&mut batch.room()[..length]);
            batch.keep(Kind::Packet, length);
        } else if let Some(error) = too_long(&batch.room()[..length], self.terms.mtu) {
            let _ = self.io.send(&error).await;
        }
        Ok(())
    }

    /// A tunnel that lives, as soon as there is one.
    async fn choose(&self) -> Arc<Live> {
        loop {
            let found = {
                let live = self.live.lock().unwrap_or_else(PoisonError::into_inner);
                live.iter().find(|live| !live.dead.is_cancelled()).cloned()
            };
            match found {
                Some(live) => return live,
                None => self.changed.notified().await,
            }
        }
    }
}

async fn say_alive(live: &Live) -> std::io::Error {
    loop {
        tokio::time::sleep(ALIVE_EVERY).await;
        let mut output = live.output.lock().await;
        let said = async {
            wire::write(&mut *output, Kind::Alive, &[]).await?;
            output.flush().await
        };
        if let Err(error) = said.await {
            return error;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A proxy that gives its answers in turn, and then hangs up.
    async fn proxy(
        directory: &std::path::Path,
        answers: Vec<Option<Answer>>,
    ) -> (String, tokio::task::JoinHandle<Vec<Ask>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let acceptor = super::super::tls::server(&directory.join("proxy")).unwrap();
        let heard = tokio::spawn(async move {
            let mut heard = Vec::new();
            for answer in answers {
                let (stream, _) = listener.accept().await.unwrap();
                let mut stream = acceptor.accept(stream).await.unwrap();
                let _: u32 = wire::read_json(&mut stream, Kind::Hello).await.unwrap();
                heard.push(wire::read_json(&mut stream, Kind::Ask).await.unwrap());
                if let Some(answer) = answer {
                    wire::write_json(&mut stream, Kind::Answer, &answer)
                        .await
                        .unwrap();
                }
            }
            heard
        });
        (address, heard)
    }

    fn session(directory: &std::path::Path, addresses: Vec<String>) -> Session {
        let tls = directory.join("a");
        Proxies { addresses, tls }.session(Place {
            address: std::net::Ipv4Addr::new(100, 64, 0, 9),
            id: "vm".to_string(),
            epoch: 1,
        })
    }

    /// One that takes connections and says nothing, as a hung proxy does, is asked first.
    #[tokio::test]
    async fn a_silent_proxy_does_not_keep_the_others_from_hearing_of_a_vms_end() {
        let directory = tempfile::tempdir().unwrap();
        super::super::tls::make(directory.path(), &["a".to_string()]).unwrap();
        let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (other, hears) = proxy(directory.path(), vec![Some(Answer::Ended)]).await;
        let silent = silent.local_addr().unwrap().to_string();
        session(directory.path(), vec![silent, other]).end().await;
        assert!(hears.is_finished(), "the second proxy was not told");
        assert!(matches!(hears.await.unwrap()[..], [Ask::End { .. }]));
    }

    /// The one that refuses is of another store, say, and the right one is not up yet.
    #[tokio::test]
    async fn a_proxy_that_refuses_does_not_keep_the_others_from_hearing_of_a_vms_end() {
        let directory = tempfile::tempdir().unwrap();
        super::super::tls::make(directory.path(), &["a".to_string()]).unwrap();
        let no = Answer::Refused("no such session".to_string());
        let (refuses, refused) = proxy(directory.path(), vec![Some(no)]).await;
        let (other, hears) = proxy(directory.path(), vec![None, Some(Answer::Ended)]).await;
        session(directory.path(), vec![refuses, other]).end().await;
        assert!(refused.is_finished());
        assert!(hears.is_finished(), "the second proxy was not told");
    }

    #[tokio::test]
    async fn a_claim_whose_answer_is_lost_may_have_been_granted() {
        let directory = tempfile::tempdir().unwrap();
        super::super::tls::make(directory.path(), &["a".to_string()]).unwrap();
        let (address, hears) = proxy(directory.path(), vec![None]).await;
        let mut claims = session(directory.path(), vec![address]);
        assert!(!claims.may_be_ours());
        // The host gives up before anybody answers.
        tokio::select! {
            heard = hears => assert!(matches!(heard.unwrap()[..], [Ask::Claim { .. }])),
            claimed = claims.claim() => panic!("{claimed:?}"),
        }
        assert!(claims.may_be_ours());

        let no = Answer::Refused("taken".to_string());
        let (address, _hears) = proxy(directory.path(), vec![Some(no)]).await;
        let mut refused = session(directory.path(), vec![address]);
        refused.claim().await.unwrap_err();
        assert!(!refused.may_be_ours());
    }

    /// The namespace's TUN: what the guest sends, and what it is given.
    struct Guest {
        sends: tokio::sync::Mutex<tokio::sync::mpsc::Receiver<Vec<u8>>>,
        given: tokio::sync::mpsc::Sender<Vec<u8>>,
    }

    #[async_trait::async_trait]
    impl PacketIo for Guest {
        async fn recv(&self, buf: &mut [u8]) -> std::io::Result<usize> {
            match self.sends.lock().await.recv().await {
                Some(packet) => {
                    buf[..packet.len()].copy_from_slice(&packet);
                    Ok(packet.len())
                }
                None => std::future::pending().await,
            }
        }

        async fn send(&self, packet: &[u8]) -> std::io::Result<()> {
            let _ = self.given.send(packet.to_vec()).await;
            Ok(())
        }
    }

    /// A datagram of four bytes, without a UDP checksum.
    fn datagram(from: ([u8; 4], u16), to: ([u8; 4], u16)) -> Vec<u8> {
        let mut packet = vec![0x45, 0, 0, 32, 0, 0, 0, 0, 64, 17, 0, 0];
        packet.extend(from.0);
        packet.extend(to.0);
        for word in [from.1, to.1, 12, 0, 0, 0] {
            packet.extend(word.to_be_bytes());
        }
        packet
    }

    /// The proxy has every answer of its name server come from 10.0.2.3, also one to a guest that
    /// asked the server by its own address.
    #[tokio::test]
    async fn an_answer_comes_from_the_address_the_guest_asked() {
        const GUEST: [u8; 4] = [10, 0, 2, 100];
        const KNOWN: [u8; 4] = [10, 0, 2, 3];
        const SERVER: [u8; 4] = [192, 0, 2, 53];
        let directory = tempfile::tempdir().unwrap();
        super::super::tls::make(directory.path(), &["a".to_string()]).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let acceptor = super::super::tls::server(&directory.path().join("proxy")).unwrap();
        // Answers each question from 10.0.2.3, as a proxy does with those of its name server.
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let stream = acceptor.accept(stream).await.unwrap();
            let (mut input, mut output) = tokio::io::split(stream);
            let _: u32 = wire::read_json(&mut input, Kind::Hello).await.unwrap();
            let _: Ask = wire::read_json(&mut input, Kind::Ask).await.unwrap();
            let terms = serde_json::json!({"carrying": {
                "address": "100.64.0.9", "store": "one", "mtu": 1500, "resolver": "192.0.2.53",
            }});
            wire::write_json(&mut output, Kind::Answer, &terms)
                .await
                .unwrap();
            let (questions, mut asked) = tokio::sync::mpsc::channel(8);
            tokio::spawn(async move {
                let mut body = Vec::new();
                while let Ok(Some(kind)) = wire::read(&mut input, &mut body).await {
                    if kind == Kind::Packet {
                        let port = u16::from_be_bytes([body[20], body[21]]);
                        let _ = questions.send(port).await;
                    }
                }
            });
            let mut alive = tokio::time::interval(ALIVE_EVERY);
            loop {
                let (kind, body) = tokio::select! {
                    port = asked.recv() => match port {
                        Some(port) => (Kind::Packet, datagram((KNOWN, 53), (GUEST, port))),
                        None => return,
                    },
                    _ = alive.tick() => (Kind::Alive, Vec::new()),
                };
                wire::write(&mut output, kind, &body).await.unwrap();
                output.flush().await.unwrap();
            }
        });
        let tls = directory.path().join("a");
        let proxies = Proxies {
            addresses: vec![address],
            tls,
        };
        let mut session = proxies.open(Vec::new()).await.unwrap();
        let (sends, outgoing) = tokio::sync::mpsc::channel(8);
        let (given, mut answers) = tokio::sync::mpsc::channel(8);
        let guest = Guest {
            sends: tokio::sync::Mutex::new(outgoing),
            given,
        };
        let cancel = CancellationToken::new();
        let carried = tokio::spawn(session.carry(guest, cancel.clone()).unwrap());
        for (port, asked) in [(40000, SERVER), (40001, KNOWN), (40000, KNOWN)] {
            sends
                .send(datagram((GUEST, port), (asked, 53)))
                .await
                .unwrap();
            let answer = tokio::time::timeout(Duration::from_secs(120), answers.recv())
                .await
                .expect("an answer for the guest")
                .unwrap();
            assert_eq!(answer[12..16], asked, "the answer for port {port}");
        }
        cancel.cancel();
        carried.await.unwrap().unwrap();
    }
}
