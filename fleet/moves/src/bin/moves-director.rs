//! The moves demo's director (docs/fleet/moves.md): it moves the VM, upgrades and kills the
//! proxies, and tells every page what it sees. It runs on the router, whose routes say which
//! proxy has the way to the VM.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use anyhow::{bail, ensure, Context, Result};
use fleet_moves::plan::{decide, Decision, Found, Kind, Plan};
use fleet_moves::tls::Certs;
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::{sleep, timeout, Instant};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::Message;

#[derive(Deserialize)]
struct Config {
    listen: SocketAddr,
    /// The director's own certificate. Without one it speaks plain HTTP, for the tests.
    tls: Option<PathBuf>,
    /// The VM's certificate, which every new VM is given.
    vm_tls: Option<PathBuf>,
    /// What starts `moves-host` on each host and on each proxy's machine.
    hosts: [Vec<String>; 2],
    proxies: [Vec<String>; 2],
    /// The devices that lead to the proxies.
    devices: [String; 2],
    /// The address and the port of this machine that are the VM's.
    public: SocketAddr,
    /// The server the VM's connection goes to, the only thing it may reach.
    echo: SocketAddr,
    /// A file whose time says when a page was last connected.
    seen: Option<PathBuf>,
}

/// Where the VM's program listens. A user without privileges can publish it.
const VM_PORT: u16 = 8443;
/// The pages that may watch at once, and those of one address.
const PAGES: usize = 500;
const PAGES_OF_ONE: usize = 4;
/// How long a proxy may take to be back before the build before it is.
const BACK: Duration = Duration::from_secs(30);

fn now() -> u64 {
    let since = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
    since.map_or(0, |since| since.as_millis() as u64)
}

/// Have a machine do something. An answer is one line of JSON.
async fn ask(machine: &[String], words: &[&str], input: Option<&str>) -> Result<Value> {
    let mut command = Command::new(&machine[0]);
    command.args(&machine[1..]).args(words).kill_on_drop(true);
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn()?;
    let mut stdin = child.stdin.take().context("stdin")?;
    let (_, done) = timeout(Duration::from_secs(90), async {
        // One that does not read its input says why on its own.
        let written = stdin.write_all(input.unwrap_or_default().as_bytes()).await;
        drop(stdin);
        (written, child.wait_with_output().await)
    })
    .await
    .with_context(|| format!("{words:?} took too long"))?;
    let done = done?;
    let said = String::from_utf8_lossy(&done.stderr);
    ensure!(done.status.success(), "{words:?}: {}", said.trim());
    Ok(serde_json::from_slice(&done.stdout)?)
}

#[derive(Clone, Default)]
struct Proxy {
    /// None while its machine does not answer.
    build: Option<String>,
    /// What an upgrade starts.
    other: Option<String>,
    tunnel: bool,
}

/// What the director knows, and what it tells the pages.
#[derive(Default)]
struct World {
    at: usize,
    address: Option<Ipv4Addr>,
    /// When this VM was started, or the director first saw it.
    since: u64,
    moving: bool,
    answers: [bool; 2],
    able: [bool; 2],
    proxies: [Proxy; 2],
    /// The proxy that the router sends to.
    carries: Option<usize>,
    step: Option<Value>,
    last: Option<Value>,
    /// How long the last move that worked took.
    moved_ms: Option<u64>,
    /// Why there is no VM, or what the director waits for.
    waits: Option<String>,
    /// An upgrade failed, and both proxies have not been well since.
    no_upgrades: bool,
    viewers: usize,
}

impl World {
    /// The VM with this address runs. `lost` was the last one's, if none was known to run. Returns the
    /// address of a VM that is gone for good.
    fn found(&mut self, address: Ipv4Addr, lost: Option<Ipv4Addr>) -> Option<Ipv4Addr> {
        let before = self.address.replace(address).or(lost);
        if before == Some(address) {
            // It ran all the time, and its host did not answer.
            return None;
        }
        self.since = now();
        before
    }

    /// Why this cannot be done now.
    fn refuses(&self, kind: Kind) -> Option<String> {
        if self.address.is_none() {
            return Some(
                self.waits
                    .clone()
                    .unwrap_or_else(|| "The VM is starting".into()),
            );
        }
        if kind == Kind::Move {
            let other = 1 - self.at;
            return (!self.answers[other] || !self.able[other])
                .then(|| format!("Host {} is not ready", ["A", "B"][other]));
        }
        let Some(carries) = self.carries else {
            return Some("No proxy has the way to the VM".into());
        };
        let ready = |n: usize| {
            let Proxy {
                build,
                other,
                tunnel,
            } = &self.proxies[n];
            let known = build.is_some() && (kind == Kind::Kill || other.is_some());
            if n == carries {
                known
            } else {
                *tunnel
            }
        };
        if let Some(n) = (0..2).find(|n| !ready(*n)) {
            return Some(format!("Proxy {} is not ready", n + 1));
        }
        (kind == Kind::Upgrade && self.no_upgrades)
            .then(|| "The last upgrade did not work".to_string())
    }

    fn tell(&self, plan: &Plan) -> String {
        let next = match self.viewers {
            0 => None,
            _ => plan.next(|kind| kind != Kind::Kill && self.refuses(kind).is_none()),
        };
        let proxies: Vec<_> = (0..2)
            .map(|n| {
                let proxy = &self.proxies[n];
                let state = match (&proxy.build, self.carries == Some(n), proxy.tunnel) {
                    (None, ..) => "gone",
                    (_, true, true) => "carries",
                    (_, false, true) => "ready",
                    _ => "starting",
                };
                json!({"state": state, "build": proxy.build})
            })
            .collect();
        let mut refused = serde_json::Map::new();
        for kind in [Kind::Move, Kind::Upgrade, Kind::Kill] {
            if let Some(why) = self.refuses(kind) {
                let kind = serde_json::to_value(kind).unwrap_or_default();
                refused.insert(kind.as_str().unwrap_or_default().into(), why.into());
            }
        }
        let state = match (self.address, self.moving) {
            (None, _) => "starting",
            (_, true) => "moving",
            (_, false) => "running",
        };
        json!({
            "v": 1, "now": now(), "viewers": self.viewers,
            "vm": {"at": HOSTS[self.at], "state": state, "since": self.since},
            "hosts": {"a": {"up": self.answers[0]}, "b": {"up": self.answers[1]}},
            "proxies": proxies, "step": self.step,
            "next": next.map(|(kind, at)| json!({"kind": kind, "at": at})),
            "last": self.last, "moved_ms": self.moved_ms, "refused": refused,
        })
        .to_string()
    }
}

const HOSTS: [&str; 2] = ["a", "b"];

/// A visitor's command, and where its refusal goes.
struct Asked {
    who: IpAddr,
    kind: Kind,
    answer: oneshot::Sender<String>,
}

/// What a look came to.
#[derive(PartialEq, Eq)]
enum Settled {
    Runs,
    /// A host was asked to start the VM.
    Started,
    Waits,
}

struct Director {
    config: Config,
    world: World,
    plan: Plan,
    told: watch::Sender<String>,
    viewers: Arc<AtomicUsize>,
    /// The number of the last look. Each is a time, so that no director uses one again.
    looks: u64,
    /// The snapshots that were tried, each with its host.
    spent: Vec<(u64, usize)>,
    /// The address of a VM that is gone.
    lost: Option<Ipv4Addr>,
    /// What the VM has of [`Self::pair`].
    certified: Option<String>,
}

impl Director {
    fn new(config: Config, told: watch::Sender<String>, viewers: Arc<AtomicUsize>) -> Self {
        Self {
            config,
            world: World::default(),
            plan: Plan::default(),
            told,
            viewers,
            looks: 0,
            spent: Vec::new(),
            certified: None,
            lost: None,
        }
    }

    async fn run(mut self, mut asked: mpsc::Receiver<Asked>) {
        // A VM that starts before it has an address here must not be let through as it is. One that was
        // here before this director keeps its way.
        let list = ["list", "table", "ip", "moves"];
        let there = Command::new("nft").args(list).output().await;
        if !there.is_ok_and(|there| there.status.success()) {
            if let Err(error) = self.point(None).await {
                eprintln!("{error:#}");
            }
        }
        let mut looked = None;
        loop {
            let viewers = self.viewers.load(Ordering::Relaxed);
            if self.world.viewers == 0 && viewers > 0 {
                self.plan.watched(now());
            }
            self.world.viewers = viewers;
            if let Some(seen) = self.config.seen.as_deref().filter(|_| viewers > 0) {
                touch(seen);
            }
            let often = Duration::from_secs(if viewers > 0 || self.world.waits.is_some() {
                2
            } else {
                20
            });
            if looked.is_none_or(|at: Instant| at.elapsed() >= often) {
                self.look().await;
                looked = Some(Instant::now());
            }
            self.tell();
            let refuses = |kind| self.world.refuses(kind);
            let next = match viewers {
                0 => None,
                _ => self.plan.next(|kind| refuses(kind).is_none()),
            };
            let until = next.map_or(1_000, |(_, at)| at.saturating_sub(now()).min(1_000));
            tokio::select! {
                Some(Asked { who, kind, answer }) = asked.recv() => {
                    let no = match refuses(kind) {
                        Some(why) => Some(why),
                        None => self.plan.admit(who, now()).err().map(str::to_string),
                    };
                    match no {
                        Some(why) => drop(answer.send(why)),
                        None => { self.step(kind, "visitor", &mut asked).await; looked = None; }
                    }
                }
                () = sleep(Duration::from_millis(until)) => {
                    if let Some((kind, _)) = next.filter(|(_, at)| now() >= *at) {
                        self.step(kind, "itself", &mut asked).await;
                        looked = None;
                    }
                }
            }
        }
    }

    fn tell(&self) {
        self.told.send_replace(self.world.tell(&self.plan));
    }

    /// One step from its beginning to its end. Whoever asks meanwhile is refused.
    async fn step(&mut self, kind: Kind, by: &str, asked: &mut mpsc::Receiver<Asked>) {
        self.plan.begin();
        let mut step = json!({"kind": kind, "by": by, "since": now()});
        if kind == Kind::Move {
            step["from"] = HOSTS[self.world.at].into();
            step["to"] = HOSTS[1 - self.world.at].into();
        } else if let Some(carries) = self.world.carries {
            step["proxy"] = (carries + 1).into();
            let proxy = &self.world.proxies[carries];
            step["from"] = proxy.build.clone().into();
            let to = if kind == Kind::Upgrade {
                &proxy.other
            } else {
                &proxy.build
            };
            step["to"] = to.clone().into();
        }
        self.world.step = Some(step.clone());
        self.tell();
        let began = Instant::now();
        let refuse = async {
            while let Some(Asked { answer, .. }) = asked.recv().await {
                let _ = answer.send("Something else is running".into());
            }
            std::future::pending::<()>().await
        };
        let done = tokio::select! {
            done = async { match kind { Kind::Move => self.move_vm().await.map(Some), _ => self.change_proxy(kind).await.map(|()| None) } } => done,
            () = refuse => unreachable!("it never ends"),
        };
        if let Err(error) = &done {
            eprintln!("{kind:?} failed: {error:#}");
        }
        step["ok"] = done.is_ok().into();
        let took = match &done {
            Ok(Some((_, took))) => *took,
            _ => began.elapsed(),
        };
        let took = took.as_millis() as u64;
        step["took_ms"] = took.into();
        if let Ok(Some(_)) = done {
            self.world.moved_ms = Some(took);
        }
        self.world.step = None;
        self.world.last = Some(step);
        self.plan.end(kind, now());
        self.tell();
        // The VM runs, so nobody waits for this.
        if let Ok(Some((tag, _))) = done {
            for host in &self.config.hosts {
                if let Err(error) = ask(host, &["drop-before", &tag], None).await {
                    eprintln!("old snapshots stay: {error:#}");
                }
            }
        }
    }

    /// Ask both hosts what they have. One thing at most may be done after it.
    async fn hosts(&mut self) -> [Option<Found>; 2] {
        self.looks = now().max(self.looks + 1);
        let look = self.looks.to_string();
        let [a, b] = &self.config.hosts;
        let words = ["status", &look];
        let (a, b) = tokio::join!(ask(a, &words, None), ask(b, &words, None));
        // A director before this one had a clock that was ahead.
        for answer in [&a, &b].into_iter().flatten() {
            self.looks = self.looks.max(answer["after"].as_u64().unwrap_or(0));
        }
        let found = [a, b].map(|answer| {
            let found = answer.and_then(|answer| Ok(serde_json::from_value::<Found>(answer)?));
            found
                .inspect_err(|error| eprintln!("a host does not answer: {error:#}"))
                .ok()
        });
        self.world.answers = [0, 1].map(|n| found[n].is_some());
        self.world.able = [0, 1].map(|n| {
            found[n]
                .as_ref()
                .is_some_and(|found| found.base && !found.busy)
        });
        found
    }

    async fn proxy(&self, n: usize) -> Proxy {
        let address = self.world.address.map(|address| address.to_string());
        let mut words = vec!["status"];
        words.extend(address.as_deref());
        match ask(&self.config.proxies[n], &words, None).await {
            Ok(answer) => Proxy {
                build: answer["build"].as_str().map(str::to_string),
                other: answer["other"].as_str().map(str::to_string),
                tunnel: answer["tunnel"] == true,
            },
            Err(error) => {
                eprintln!("a proxy's machine does not answer: {error:#}");
                Proxy::default()
            }
        }
    }

    async fn proxies(&mut self) {
        let (a, b) = tokio::join!(self.proxy(0), self.proxy(1));
        self.world.proxies = [a, b];
        if self.world.proxies.iter().all(|proxy| proxy.tunnel) {
            self.world.no_upgrades = false;
        }
        self.route().await;
    }

    /// Which proxy this machine's routes send the VM's packets to.
    async fn route(&mut self) {
        let Some(address) = self.world.address else {
            self.world.carries = None;
            return;
        };
        let mut ip = Command::new("ip");
        let route = ip
            .args(["-j", "route", "get", &address.to_string()])
            .output()
            .await;
        let route: Value = route.map_or(Value::Null, |route| {
            serde_json::from_slice(&route.stdout).unwrap_or_default()
        });
        let devices = &self.config.devices;
        self.world.carries = devices
            .iter()
            .position(|device| route[0]["dev"] == device.as_str());
    }

    /// See where everything is.
    async fn look(&mut self) {
        // What was started needs another look, and what could not be leaves the next thing to try.
        for _ in 0..4 {
            if !matches!(self.settle(self.world.at).await, Settled::Started) {
                break;
            }
        }
        self.proxies().await;
    }

    /// Ask the hosts where the VM is, and if it is nowhere have one of them start it.
    async fn settle(&mut self, prefer: usize) -> Settled {
        let found = self.hosts().await;
        let look = self.looks.to_string();
        let (at, tag, done) = match decide(&found, &self.spent, prefer) {
            Decision::Here(at) => {
                let vm = found[at].as_ref().and_then(|found| found.vm.as_ref());
                let Some(vm) = vm else {
                    return Settled::Waits;
                };
                let here = self.here(at, vm.address).await;
                return match here {
                    Ok(()) => Settled::Runs,
                    Err(error) => {
                        eprintln!("{error:#}");
                        Settled::Waits
                    }
                };
            }
            Decision::Wait => {
                let why = match &found {
                    [Some(a), Some(b)] if a.busy || b.busy => "The VM is starting",
                    [Some(_), Some(_)] => "The hosts are starting",
                    _ => "A host does not answer",
                };
                self.gone(why);
                return Settled::Waits;
            }
            Decision::Restore(tag, at) => {
                self.gone("The VM is being restored");
                let words = ["run", &look, &tag.to_string()];
                (
                    at,
                    Some(tag),
                    ask(&self.config.hosts[at], &words, None).await,
                )
            }
            Decision::Anew(at) => {
                self.gone("A new VM is starting");
                (
                    at,
                    None,
                    ask(&self.config.hosts[at], &["start", &look], None).await,
                )
            }
        };
        let answer = match done {
            Ok(answer) => answer,
            // It may not have begun, so it does not count as tried.
            Err(error) => {
                eprintln!("{tag:?} on {}: {error:#}", HOSTS[at]);
                return Settled::Waits;
            }
        };
        let failed = answer["failed"].as_str();
        if let Some(why) = failed {
            eprintln!("{tag:?} on {}: {why}", HOSTS[at]);
        }
        if tag.is_none() && failed.is_some() {
            // The other may be able to.
            self.world.at = 1 - at;
        }
        if let Some(tag) = tag {
            self.spent.retain(|(old, _)| *old >= tag);
            self.spent.push((tag, at));
            if failed.is_none() {
                // One host has it now, and the proxies refuse the other.
                self.spent.push((tag, 1 - at));
            }
        }
        Settled::Started
    }

    /// There is no VM that runs. While it moves, the page is told that it moves.
    fn gone(&mut self, why: &str) {
        self.world.waits = Some(why.into());
        if !self.world.moving {
            self.lost = self.world.address.take().or(self.lost);
            self.tell();
        }
    }

    async fn here(&mut self, at: usize, address: Ipv4Addr) -> Result<()> {
        self.world.at = at;
        self.world.waits = None;
        let pair = self.pair()?;
        if self.world.address != Some(address) {
            self.point(Some(address)).await?;
            self.certified = None;
        }
        // To a new VM, and again when it is renewed.
        if let Some(pair) = pair.filter(|pair| self.certified.as_ref() != Some(pair)) {
            ask(&self.config.hosts[at], &["certificate"], Some(&pair)).await?;
            self.certified = Some(pair);
        }
        if self.world.address != Some(address) {
            self.lost = self.world.found(address, self.lost);
        }
        // A new VM has an address of its own. What is left of the one before is of no more use.
        if let Some(lost) = self.lost.filter(|lost| *lost != address) {
            let words = ["forget", &lost.to_string()];
            for proxy in &self.config.proxies {
                match ask(proxy, &words, None).await {
                    Ok(_) => {
                        self.lost = None;
                        break;
                    }
                    Err(error) => eprintln!("{lost} is not forgotten: {error:#}"),
                }
            }
        }
        Ok(())
    }

    /// The VM's certificate and key, as its host passes them on.
    fn pair(&self) -> Result<Option<String>> {
        let Some(tls) = &self.config.vm_tls else {
            return Ok(None);
        };
        let read = |name| std::fs::read_to_string(tls.join(name));
        let pair = json!({"cert": read("cert.pem")?, "key": read("key.pem")?});
        Ok(Some(pair.to_string()))
    }

    /// Give the VM this machine's public address, and let it reach the echo server and nothing else.
    /// Without a VM nothing passes.
    async fn point(&self, vm: Option<Ipv4Addr>) -> Result<()> {
        let Config { public, echo, .. } = &self.config;
        let (ip, port) = (public.ip(), public.port());
        let (server, at) = (echo.ip(), echo.port());
        let [mut to, mut from, mut through] = [const { String::new() }; 3];
        if let Some(vm) = vm {
            to = format!("ip daddr {ip} tcp dport {port} dnat to {vm}:{VM_PORT}");
            from = format!("ip saddr {vm} snat to {ip}");
            let visitor = format!("ip daddr {vm} tcp dport {VM_PORT}");
            through = format!(
                "ct state new {visitor} add @busy {{ ip saddr ct count over 8 }} drop
    {visitor} accept
    ip saddr {vm} ip daddr {server} tcp dport {at} accept"
            );
        }
        let rules = format!(
            "add table ip moves
delete table ip moves
table ip moves {{
  set busy {{ type ipv4_addr; flags dynamic; size 65536; }}
  chain in {{
    type nat hook prerouting priority dstnat;
    {to}
  }}
  chain out {{
    type nat hook postrouting priority srcnat;
    {from}
  }}
  chain through {{
    type filter hook forward priority filter; policy drop;
    ct state established,related accept
    {through}
  }}
}}
"
        );
        let mut nft = Command::new("nft")
            .args(["-f", "-"])
            .stdin(Stdio::piped())
            .spawn()?;
        nft.stdin
            .take()
            .context("stdin")?
            .write_all(rules.as_bytes())
            .await?;
        ensure!(nft.wait().await?.success(), "nft refused the rules");
        Ok(())
    }

    /// Returns the name of the snapshot that it moved by, and the time from stopping the VM to
    /// seeing it run.
    async fn move_vm(&mut self) -> Result<(String, Duration)> {
        let (from, to) = (self.world.at, 1 - self.world.at);
        ensure!(
            self.settle(from).await == Settled::Runs && self.world.at == from,
            "the VM is not where it was"
        );
        // By the same look, for from here on the VM needs the other host.
        ensure!(self.world.able[to], "the other machine is not ready");
        let address = self.world.address;
        let tag = self.looks.to_string();
        self.world.moving = true;
        self.world.at = to;
        self.tell();
        let stopped = Instant::now();
        let host = &self.config.hosts[from];
        let saved = ask(host, &["save", &tag, &tag], None).await;
        let sent = match &saved {
            Ok(_) => ask(host, &["send", &tag], None).await,
            Err(_) => Ok(Value::Null),
        };
        // Wherever it is now, this is the way to find it, and to have it run again.
        let began = Instant::now();
        let mut settled = self.settle(to).await;
        while settled != Settled::Runs && began.elapsed() < BACK {
            sleep(Duration::from_millis(20)).await;
            settled = self.settle(to).await;
        }
        let took = stopped.elapsed();
        self.world.moving = false;
        saved?;
        sent?;
        ensure!(
            settled == Settled::Runs && self.world.at == to && self.world.address == address,
            "the VM did not move"
        );
        Ok((tag, took))
    }

    /// Put the other build in the place of the proxy that carries the traffic, or kill it.
    async fn change_proxy(&mut self, kind: Kind) -> Result<()> {
        let n = self
            .world
            .carries
            .context("no proxy has the way to the VM")?;
        let Proxy { build, other, .. } = self.world.proxies[n].clone();
        let words = match (kind, &other) {
            (Kind::Upgrade, Some(other)) => vec!["swap", other],
            (Kind::Upgrade, None) => bail!("proxy {} has no other build", n + 1),
            _ => vec!["kill"],
        };
        self.world.proxies[n].tunnel = false;
        self.tell();
        let asked = ask(&self.config.proxies[n], &words, None).await;
        if asked.is_ok() && self.back(n).await {
            return Ok(());
        }
        if kind == Kind::Upgrade {
            self.world.no_upgrades = true;
            let build = build.context("its build is not known")?;
            ask(&self.config.proxies[n], &["swap", &build], None).await?;
            self.back(n).await;
        }
        asked?;
        bail!("proxy {} had no tunnel for {BACK:?}", n + 1)
    }

    /// Wait until the VM's host has a tunnel to proxy `n`, and tell what happens meanwhile.
    async fn back(&mut self, n: usize) -> bool {
        let began = Instant::now();
        // Only this one is asked: the other may not answer, and is not waited for.
        while let Ok(proxy) = timeout(BACK.saturating_sub(began.elapsed()), self.proxy(n)).await {
            self.world.proxies[n] = proxy;
            self.route().await;
            self.tell();
            if self.world.proxies[n].tunnel {
                return true;
            }
            sleep(Duration::from_millis(100)).await;
        }
        false
    }
}

/// The pages that are connected, by address.
#[derive(Default)]
struct Pages(Mutex<Vec<IpAddr>>);

struct Seat<'a>(&'a Pages, IpAddr);

impl Pages {
    fn sit(&self, who: IpAddr) -> Option<Seat<'_>> {
        let mut pages = self.0.lock().unwrap_or_else(|poison| poison.into_inner());
        let of_one = pages.iter().filter(|page| **page == who).count();
        if pages.len() >= PAGES || of_one >= PAGES_OF_ONE {
            return None;
        }
        pages.push(who);
        Some(Seat(self, who))
    }
}

impl Drop for Seat<'_> {
    fn drop(&mut self) {
        let mut pages = self
            .0
             .0
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if let Some(n) = pages.iter().position(|page| *page == self.1) {
            pages.swap_remove(n);
        }
    }
}

fn touch(seen: &Path) {
    if let Err(error) = std::fs::write(seen, "") {
        eprintln!("{}: {error}", seen.display());
    }
}

async fn page<S: AsyncRead + AsyncWrite + Unpin>(
    stream: S,
    who: IpAddr,
    mut told: watch::Receiver<String>,
    asks: mpsc::Sender<Asked>,
    viewers: &AtomicUsize,
    seen: Option<&Path>,
) -> Result<()> {
    let limits = WebSocketConfig::default()
        .max_message_size(Some(256))
        .max_frame_size(Some(256));
    let socket = tokio_tungstenite::accept_async_with_config(stream, Some(limits));
    let mut socket = timeout(Duration::from_secs(10), socket).await??;
    viewers.fetch_add(1, Ordering::Relaxed);
    if let Some(seen) = seen {
        // One that leaves within the second was here too.
        touch(seen);
    }
    let _gone = scopeguard(|| {
        viewers.fetch_sub(1, Ordering::Relaxed);
    });
    let mut refusal: Option<oneshot::Receiver<String>> = None;
    told.mark_changed();
    loop {
        let send = tokio::select! {
            changed = told.changed() => {
                changed?;
                told.borrow_and_update().clone()
            }
            no = async { refusal.as_mut().expect("guarded").await }, if refusal.is_some() => {
                refusal = None;
                // A command that is done has no answer.
                let Ok(no) = no else { continue };
                json!({"v": 1, "no": no}).to_string()
            }
            message = socket.next() => {
                let message = message.context("closed")??;
                let Message::Text(text) = message else { continue };
                #[derive(Deserialize)]
                struct Do { r#do: Kind }
                let Ok(Do { r#do: kind }) = serde_json::from_str(&text) else { bail!("not a command") };
                let (answer, no) = oneshot::channel();
                refusal = Some(no);
                match asks.try_send(Asked { who, kind, answer }) {
                    Ok(()) => continue,
                    Err(_) => { refusal = None; json!({"v": 1, "no": "Too many ask at once"}).to_string() }
                }
            }
        };
        // A page that does not read for this long is gone.
        timeout(Duration::from_secs(20), socket.send(Message::text(send))).await??;
    }
}

fn scopeguard(end: impl FnMut()) -> impl Drop {
    struct Guard<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Guard<F> {
        fn drop(&mut self) {
            (self.0)()
        }
    }
    Guard(end)
}

#[tokio::main]
async fn main() -> Result<()> {
    let path = std::env::args()
        .nth(1)
        .context("usage: moves-director CONFIG")?;
    let config: Config = serde_json::from_slice(&std::fs::read(Path::new(&path))?)?;
    let listener = TcpListener::bind(config.listen).await?;
    println!("listening on {}", listener.local_addr()?);
    let pairs = config.tls.clone().map(Certs::new);
    let (told, heard) = watch::channel(String::from("{}"));
    let (asks, asked) = mpsc::channel(64);
    let viewers = Arc::new(AtomicUsize::new(0));
    let seen: &'static Option<PathBuf> = Box::leak(Box::new(config.seen.clone()));
    let seen = seen.as_deref();
    let director = Director::new(config, told, viewers.clone());
    let director = tokio::spawn(director.run(asked));
    let pages: &'static Pages = Box::leak(Box::default());
    tokio::spawn(async move {
        loop {
            let (stream, from) = match listener.accept().await {
                Ok(accepted) => accepted,
                Err(error) => {
                    eprintln!("accept: {error}");
                    sleep(Duration::from_millis(100)).await;
                    continue;
                }
            };
            let Some(seat) = pages.sit(from.ip()) else {
                continue;
            };
            let (heard, asks, viewers) = (heard.clone(), asks.clone(), viewers.clone());
            let acceptor = match pairs.as_ref().map(Certs::current) {
                None => None,
                Some(Some(tls)) => Some(tokio_rustls::TlsAcceptor::from(tls)),
                Some(None) => continue,
            };
            tokio::spawn(async move {
                let (_seat, who) = (seat, from.ip());
                let _ = match acceptor {
                    None => page(stream, who, heard, asks, &viewers, seen).await,
                    Some(acceptor) => {
                        match timeout(Duration::from_secs(10), acceptor.accept(stream)).await {
                            Ok(Ok(stream)) => page(stream, who, heard, asks, &viewers, seen).await,
                            _ => Ok(()),
                        }
                    }
                };
            });
        }
    });
    director.await?;
    bail!("the director ended")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_vm_whose_host_did_not_answer_for_a_while_is_no_new_one() {
        let [one, two] = [1, 2].map(|n| Ipv4Addr::new(100, 64, 0, n));
        let mut world = World::default();
        assert_eq!(world.found(one, None), None);
        assert!(world.since > 0);
        world.since = 7;
        // Out of sight, and back.
        let lost = world.address.take();
        assert_eq!(world.found(one, lost), None);
        assert_eq!((world.address, world.since), (Some(one), 7));
        // Replaced, seen to be gone or not.
        let lost = world.address.take();
        assert_eq!(world.found(two, lost), Some(one));
        assert!(world.since > 7);
        assert_eq!(world.found(one, None), Some(two));
    }

    fn answering(build: &str) -> Proxy {
        Proxy {
            build: Some(build.into()),
            other: Some("other".into()),
            tunnel: true,
        }
    }

    #[test]
    fn a_proxy_whose_builds_are_not_known_is_not_changed() {
        let refused = |proxies: [Proxy; 2], kind| {
            let world = World {
                address: Some(Ipv4Addr::new(100, 64, 0, 1)),
                carries: Some(0),
                proxies,
                ..World::default()
            };
            world.refuses(kind)
        };
        let both = || [answering("one"), answering("two")];
        assert_eq!(refused(both(), Kind::Upgrade), None);
        assert_eq!(refused(both(), Kind::Kill), None);
        let [_, two] = both();
        let gone = [Proxy::default(), two];
        let why = Some("Proxy 1 is not ready".to_string());
        assert_eq!(refused(gone.clone(), Kind::Upgrade), why);
        assert_eq!(refused(gone, Kind::Kill), why);
        let mut one_build = both();
        one_build[0].other = None;
        assert_eq!(refused(one_build.clone(), Kind::Upgrade), why);
        assert_eq!(refused(one_build, Kind::Kill), None);
    }

    #[tokio::test(start_paused = true)]
    async fn a_machine_that_does_not_answer_is_waited_for_no_longer_than_it_may_take() {
        let machine = |says: &str| ["sh", "-c", says].map(str::to_string).to_vec();
        let silent = || machine("exec sleep 1000");
        let here = machine(r#"echo '{"build": "one", "other": "two", "tunnel": true}'"#);
        for (proxies, back) in [([silent(), silent()], false), ([here, silent()], true)] {
            let any = SocketAddr::from(([127, 0, 0, 1], 0));
            let config = Config {
                listen: any,
                tls: None,
                vm_tls: None,
                hosts: [silent(), silent()],
                proxies,
                devices: ["one".into(), "two".into()],
                public: any,
                echo: any,
                seen: None,
            };
            let mut director =
                Director::new(config, watch::channel(String::new()).0, Arc::default());
            if back {
                // A program that answers needs time that passes.
                tokio::time::resume();
            }
            let began = Instant::now();
            assert_eq!(director.back(0).await, back);
            assert!(began.elapsed() <= BACK + Duration::from_millis(200));
        }
    }
}
