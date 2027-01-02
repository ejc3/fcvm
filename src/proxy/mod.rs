//! `fcvm proxy`: a VM keeps its connections while it moves from host to host.
//!
//! A VM's half of every connection is in its memory, so a snapshot has it. What it needs besides
//! is an address that does not change with its host. With `--proxy` the guest's packets go, in
//! mutual TLS, to a proxy, which gives them the VM's own address in the place of the 10.0.2.100
//! that every guest believes in ([`packet`]) and lets its machine's kernel route them
//! ([`kernel`]). What comes back for that address goes to whichever host has the VM. To its peers
//! the VM is a machine that does not answer for a moment, and TCP sends again what was lost.
//!
//! A proxy keeps nothing of a connection, and of a VM only the document that says which host may
//! run it ([`document`]). It can be restarted at any time, and there can be several: the VM's
//! host has a tunnel to each, and routers find one that reaches the VM.
//!
//! [`wire`] is what a host ([`client`]) and a proxy ([`server`]) say to each other, [`tls`] who may
//! say it. `docs/proxy.md` is the operator's view, and `verify/MoveVerify` the proof.

use std::net::Ipv4Addr;
use std::path::Path;
use std::time::Duration;

use anyhow::Context;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

mod bucket;
pub mod client;
pub mod document;
pub mod kernel;
pub mod packet;
pub mod server;
pub mod tls;
pub mod wire;

/// The address every guest believes it has.
pub const GUEST: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 100);

/// The name server every guest with a proxy has. Its proxy knows a real one.
pub const RESOLVER: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 3);

/// The place of a VM among its proxies, in the VM's state. Of the snapshots only one of
/// `snapshot create --move` has it: its guest kept its connections, and a restore goes on with
/// them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Place {
    /// The VM's own address.
    pub address: Ipv4Addr,
    /// Tells its session from another that has or had the address.
    pub id: String,
    /// What the VM runs at, or the snapshot was made at ([`document::Document::epoch`]).
    pub epoch: u64,
}

/// A prefix of IPv4 addresses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Network {
    base: Ipv4Addr,
    bits: u8,
}

impl Network {
    pub fn parts(self) -> (Ipv4Addr, u8) {
        (self.base, self.bits)
    }

    /// One of its addresses, but the first and the last, for a number of any size.
    pub fn pick(self, number: u64) -> Ipv4Addr {
        let size = 1u64 << (32 - self.bits);
        Ipv4Addr::from_bits(self.base.to_bits() + (1 + number % (size - 2)) as u32)
    }
}

impl std::str::FromStr for Network {
    type Err = anyhow::Error;

    fn from_str(text: &str) -> anyhow::Result<Self> {
        let (base, bits) = text.split_once('/').context("expected ADDRESS/BITS")?;
        let (base, bits): (Ipv4Addr, u8) = (base.parse()?, bits.parse()?);
        anyhow::ensure!((8..=30).contains(&bits), "the prefix has 8 to 30 bits");
        anyhow::ensure!(
            base.to_bits().trailing_zeros() >= 32 - u32::from(bits),
            "{base} is not the first address of a /{bits}"
        );
        Ok(Self { base, bits })
    }
}

impl std::fmt::Display for Network {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.base, self.bits)
    }
}

/// What has become of a VM that has stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Word {
    /// It goes on elsewhere, from a snapshot.
    Moves,
    Over,
}

/// Settle what has become of a VM, unless it is settled: whoever is first has the last word, and
/// the other is told. `snapshot create --move` and the VM's own fcvm may both come to it at any
/// time, and either acts on the answer only, so that no session ends whose VM goes on.
pub fn last_word(file: &Path, word: Word) -> std::io::Result<Word> {
    // A symbolic link is made with what it says, in one step that fails if there is one.
    let text = |word| match word {
        Word::Moves => "moves",
        Word::Over => "over",
    };
    match std::os::unix::fs::symlink(text(word), file) {
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        made => return made.map(|()| word),
    }
    let said = std::fs::read_link(file)?;
    [Word::Moves, Word::Over]
        .into_iter()
        .find(|word| said == Path::new(text(*word)))
        .ok_or_else(|| std::io::Error::other(format!("{} says {said:?}", file.display())))
}

/// Whether nothing is settled for the VM yet: it has not ended, and no `--move` has ended it.
pub fn is_unsettled(vm_id: &str) -> bool {
    matches!(std::fs::read_link(word_file(vm_id)), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
}

/// The file with [`last_word`] on a VM.
pub fn word_file(vm_id: &str) -> std::path::PathBuf {
    crate::paths::vm_runtime_dir(vm_id).join("proxy-word")
}

/// A VM that is about to stop here and go on elsewhere (`snapshot create --move`).
pub struct Departure<'a> {
    vm: &'a crate::commands::interrupt::Interrupt,
    word: std::path::PathBuf,
    fcvm: crate::utils::ProcessWatch,
    vmm: crate::utils::ProcessWatch,
}

impl<'a> Departure<'a> {
    /// Before the VM is paused: its fcvm process, and its VMM.
    pub fn prepare(
        vm: &'a crate::commands::interrupt::Interrupt,
        vm_id: &str,
        fcvm: u32,
        vmm: u32,
    ) -> anyhow::Result<Self> {
        let watch = |pid| {
            crate::utils::ProcessWatch::open(pid)?
                .with_context(|| format!("the VM's process {pid} has exited"))
        };
        Ok(Self {
            vm,
            word: word_file(vm_id),
            fcvm: watch(fcvm)?,
            vmm: watch(vmm)?,
        })
    }

    /// Once the VM is saved, and before anybody can restore what was saved: have it never run
    /// here again. An error before it is stopped leaves its snapshot worthless, for its session
    /// ends.
    ///
    /// `verify/MoveVerify/Depart.lean` has these steps, with what each can come to.
    pub async fn leave(mut self) -> anyhow::Result<()> {
        keep_going().context("not to be interrupted while the VM is nowhere")?;
        let word = last_word(&self.word, Word::Moves)
            .with_context(|| format!("marking in {} that the VM moves", self.word.display()))?;
        anyhow::ensure!(
            word == Word::Moves,
            "the VM ended while it was being saved, and its connections with it"
        );
        let _ended = self.vm.end();
        // Its fcvm stops it, as it does on any SIGTERM.
        let _ = self.fcvm.signal(libc::SIGTERM);
        if tokio::time::timeout(LEAVES_WITHIN, self.vmm.exited())
            .await
            .is_err()
        {
            tracing::warn!("the VM's fcvm did not stop it; killing it");
            kill(&self.vmm).context("killing the VM, which may have run on")?;
            self.vmm.exited().await;
        }
        Ok(())
    }
}

/// Have no signal but SIGKILL end this process any more: between the VM's end and its snapshot's
/// publication that would lose the VM.
fn keep_going() -> std::io::Result<()> {
    use tokio::signal::unix::{signal, SignalKind};
    // The handler stays when what it is heard with is dropped.
    for kind in [
        SignalKind::interrupt(),
        SignalKind::terminate(),
        SignalKind::hangup(),
    ] {
        drop(signal(kind)?);
    }
    Ok(())
}

/// One that has ended meanwhile is as good as killed.
fn kill(process: &crate::utils::ProcessWatch) -> std::io::Result<()> {
    match process.signal(libc::SIGKILL) {
        Err(error) if error.raw_os_error() == Some(libc::ESRCH) => Ok(()),
        sent => sent,
    }
}

/// How long the fcvm of a VM that moves has to stop it.
const LEAVES_WITHIN: Duration = Duration::from_secs(5);

/// How often each end of a tunnel says that it is there, if it says nothing else.
const ALIVE_EVERY: Duration = Duration::from_millis(250);
/// An end that has heard nothing in this many such times takes the tunnel for dead. To be wrong
/// costs little: the host turns to another proxy, or connects again.
const SILENT: u32 = 4;

/// Fires `dead` when nothing sets `heard` any more. Returns when `dead` has fired.
async fn listen_for_life(heard: &std::sync::atomic::AtomicBool, dead: &CancellationToken) {
    let mut silent = 0;
    while silent < SILENT {
        tokio::select! {
            _ = dead.cancelled() => return,
            _ = tokio::time::sleep(ALIVE_EVERY) => {}
        }
        silent = match heard.swap(false, std::sync::atomic::Ordering::Relaxed) {
            true => 0,
            false => silent + 1,
        };
    }
    dead.cancel();
}

/// Have the kernel notice within seconds that the other end of a connection is gone.
fn watch_tunnel(stream: &tokio::net::TcpStream) -> std::io::Result<()> {
    use nix::sys::socket::{setsockopt, sockopt};
    stream.set_nodelay(true)?;
    setsockopt(stream, sockopt::KeepAlive, &true)?;
    setsockopt(stream, sockopt::TcpKeepIdle, &3)?;
    setsockopt(stream, sockopt::TcpKeepInterval, &3)?;
    setsockopt(stream, sockopt::TcpKeepCount, &3)?;
    setsockopt(stream, sockopt::TcpUserTimeout, &12_000)?;
    Ok(())
}

/// Whether writing a packet to the TUN failed because of the packet, not the device.
fn packet_was_refused(error: &std::io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::EINVAL | libc::EMSGSIZE | libc::ENOBUFS | libc::ENOMEM)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn of_two_who_settle_what_became_of_a_vm_one_does_and_both_know() {
        for _ in 0..200 {
            let directory = tempfile::tempdir().unwrap();
            let file = directory.path().join("word");
            let (moves, over) = std::thread::scope(|scope| {
                let moves = scope.spawn(|| last_word(&file, Word::Moves).unwrap());
                let over = scope.spawn(|| last_word(&file, Word::Over).unwrap());
                (moves.join().unwrap(), over.join().unwrap())
            });
            assert_eq!(moves, over);
            assert_eq!(last_word(&file, Word::Moves).unwrap(), moves);
        }
    }

    /// In a process of its own, as nextest runs each test.
    #[tokio::test]
    async fn no_signal_but_sigkill_ends_a_create_that_is_moving_a_vm() {
        keep_going().unwrap();
        for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            // SAFETY: a signal to this very process.
            assert_eq!(unsafe { libc::raise(signal) }, 0);
        }
    }

    #[tokio::test]
    async fn a_vmm_that_has_just_ended_needs_no_killing() {
        let mut child = std::process::Command::new("cat")
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let watch = crate::utils::ProcessWatch::open(child.id())
            .unwrap()
            .unwrap();
        drop(child.stdin.take());
        child.wait().unwrap();
        assert!(watch.signal(libc::SIGKILL).is_err());
        kill(&watch).unwrap();
    }

    /// The function in `source` that begins with `start`, without its white space.
    fn body(source: &str, start: &str) -> String {
        let from = source
            .find(start)
            .unwrap_or_else(|| panic!("no {start} in the source"));
        let body = &source[from..];
        let body = &body[..body.find("\n}\n").unwrap()];
        body.split_whitespace().collect()
    }

    /// Where `steps` are in `body`, each of them once, in this order.
    fn in_order(body: &str, steps: &[&str]) {
        let found = steps.iter().map(|step| {
            assert_eq!(body.matches(step).count(), 1, "{step}");
            body.find(step).unwrap()
        });
        assert!(found.is_sorted(), "not in this order: {steps:?}");
    }

    /// `killsFirst` and `claimsFirst` of `verify/MoveVerify`.
    #[test]
    fn a_vm_is_dead_before_its_snapshot_is_there_and_claimed_before_it_runs() {
        let common = include_str!("../commands/common.rs");
        let create = body(common, "pub async fn create_snapshot_core(");
        in_order(&create, &["publish_snapshot_dir(", "departure,)"]);
        // The staged snapshot is all there is of the VM once it has ended, so nothing that can
        // fail comes between that and the rename (`verify/TagVerify`).
        in_order(
            &body(common, "async fn publish_snapshot_dir("),
            &[
                "hand_memory_file_to_publication(",
                "hand_over_staged(",
                "departure.leave().await?",
                "atomic_replace_dir(",
            ],
        );
        let leave = body(include_str!("mod.rs"), "impl<'a> Departure<'a> {");
        in_order(
            &leave,
            &[
                "keep_going()",
                "last_word(&self.word,Word::Moves)",
                "self.vm.end()",
                "self.fcvm.signal(libc::SIGTERM)",
                "timeout(LEAVES_WITHIN,self.vmm.exited())",
                "kill(&self.vmm)",
                "self.vmm.exited().await;",
            ],
        );
        for (restore, resume) in [
            ("pub async fn restore_from_snapshot(", "state:\"Resumed\""),
            (
                "pub async fn restore_from_snapshot_ch(",
                "backend.resume().await",
            ),
        ] {
            in_order(
                &body(common, restore),
                &["network.before_resume().await?;", resume],
            );
        }
    }

    /// What a host is told again rests on a file that its first question wrote, which a power cut
    /// can take back until the directory is synced.
    #[test]
    fn an_answer_that_is_given_again_is_on_the_disk() {
        let open = body(include_str!("server.rs"), "async fn open(");
        in_order(
            &open,
            &["iffound==new", "store.sync()", "Ok((address,document))"],
        );
        let change = body(include_str!("document.rs"), "pub fn change(");
        in_order(
            &change,
            &["*next==document", "self.sync()?;", "returnOk(next);"],
        );
    }

    #[test]
    fn a_network_gives_its_own_addresses_but_the_first_and_the_last() {
        let network: Network = "10.118.0.0/30".parse().unwrap();
        let picked = [0, 1, 2, u64::MAX].map(|number| network.pick(number).to_string());
        assert_eq!(
            picked,
            ["10.118.0.1", "10.118.0.2", "10.118.0.1", "10.118.0.2"]
        );
        for bad in [
            "10.118.0.0",
            "10.118.0.1/24",
            "10.0.0.0/31",
            "0.0.0.0/0",
            "::/16",
        ] {
            bad.parse::<Network>().expect_err(bad);
        }
    }
}
