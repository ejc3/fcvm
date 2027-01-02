//! Who may run a VM whose connections a proxy carries: one small document per VM.
//!
//! Exactly one copy of the VM's memory may run, for its connections are in it. The document
//! names that copy, by the epoch it was restored at and by the nonce of the one VMM process it
//! is in. Proxies keep nothing of it between requests: each reads the document, decides with
//! [`Document::claim`] or [`Document::finish`], and writes only over what it has read. Any
//! number of them, restarted at any time, then decide alike.
//!
//! `verify/MoveVerify` proves what follows from that.

use std::io::{ErrorKind, Write as _};
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use nix::fcntl::{Flock, FlockArg};
use serde::{Deserialize, Serialize};

use crate::network::PortMapping;

/// The session of a VM, which has an address of its own for as long as the document exists.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Document {
    /// Tells this session from another that had the address before.
    pub id: String,
    /// One more with each move.
    pub epoch: u64,
    /// The nonce of the VMM process that may run the VM.
    pub holder: String,
    /// The VM is gone for good, and nobody may run a copy of it any more.
    pub ended: bool,
    /// What may be reached from outside without the guest having asked for it.
    pub published: Vec<PortMapping>,
}

/// Why the document lets a request change nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    Ended,
    /// Another copy of the VM runs, or has run.
    Taken,
    /// No such session, or a snapshot of one that the proxies never gave the epoch of.
    Unknown,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Ended => "this VM has ended, and its connections with it",
            Self::Taken => {
                "a VM restored from this snapshot has run already, so its connections have moved \
                 on from what the snapshot holds"
            }
            Self::Unknown => "the proxy holds no such connections",
        })
    }
}

impl Document {
    /// The epoch of a VM that has not moved yet.
    pub const FIRST: u64 = 1;

    /// The VMM process `nonce`, which holds VM `id` restored from a snapshot made at `epoch - 1`,
    /// asks to run it. The one that has it already is told so again, for an answer can be lost.
    pub fn claim(&self, id: &str, epoch: u64, nonce: &str) -> Result<Self, Refusal> {
        if self.id != id {
            return Err(Refusal::Unknown);
        }
        if self.ended {
            return Err(Refusal::Ended);
        }
        if self.epoch.checked_add(1) == Some(epoch) {
            return Ok(Self {
                epoch,
                holder: nonce.to_string(),
                ..self.clone()
            });
        }
        if self.epoch == epoch && self.holder == nonce {
            return Ok(self.clone());
        }
        Err(if epoch <= self.epoch {
            Refusal::Taken
        } else {
            Refusal::Unknown
        })
    }

    /// The host of the VMM process `nonce` says that its VM has ended, and was not stopped to
    /// go on elsewhere.
    pub fn finish(&self, id: &str, epoch: u64, nonce: &str) -> Result<Self, Refusal> {
        if self.id != id {
            return Err(Refusal::Unknown);
        }
        if self.epoch != epoch || self.holder != nonce {
            return Err(Refusal::Taken);
        }
        Ok(Self {
            ended: true,
            ..self.clone()
        })
    }
}

/// What was read, which a write has to find unchanged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Version(Vec<u8>);

/// The documents of one proxy, a file each.
///
/// Every change happens under the lock of a file that is never removed. The kernel lets go of it
/// with the process that holds it, and a document is replaced whole or not at all.
#[derive(Debug, Clone)]
pub struct Store {
    directory: PathBuf,
    identity: String,
}

const LOCK: &str = ".lock";
const IDENTITY: &str = ".identity";

impl Store {
    pub fn open(directory: &Path) -> Result<Self> {
        crate::paths::ensure_dir(directory)
            .with_context(|| format!("creating {}", directory.display()))?;
        let mut store = Self {
            directory: directory.to_path_buf(),
            identity: String::new(),
        };
        let lock = store.lock()?;
        let path = directory.join(IDENTITY);
        store.identity = match std::fs::read_to_string(&path) {
            Ok(identity) if !identity.is_empty() => identity,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                let identity = uuid::Uuid::new_v4().to_string();
                store
                    .replace(&path, identity.as_bytes())
                    .with_context(|| format!("writing {}", path.display()))?;
                identity
            }
            Ok(_) => anyhow::bail!("{} is empty", path.display()),
            Err(error) => {
                return Err(error).with_context(|| format!("reading {}", path.display()));
            }
        };
        drop(lock);
        Ok(store)
    }

    /// Tells these documents from any others.
    pub fn identity(&self) -> &str {
        &self.identity
    }

    /// Have a file hold `bytes`, whole and to stay, or what it held before.
    fn replace(&self, path: &Path, bytes: &[u8]) -> Result<()> {
        let mut file = tempfile::NamedTempFile::new_in(&self.directory)?;
        file.write_all(bytes)?;
        file.as_file().sync_all()?;
        file.persist(path).map_err(|error| error.error)?;
        self.sync()
    }

    fn path(&self, address: Ipv4Addr) -> PathBuf {
        self.directory.join(format!("{address}.json"))
    }

    fn lock(&self) -> Result<Flock<std::fs::File>> {
        let path = self.directory.join(LOCK);
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .with_context(|| format!("opening {}", path.display()))?;
        Flock::lock(file, FlockArg::LockExclusive)
            .map_err(|(_, error)| error)
            .with_context(|| format!("locking {}", path.display()))
    }

    fn bytes(&self, address: Ipv4Addr) -> Result<Option<Vec<u8>>> {
        let path = self.path(address);
        match std::fs::read(&path) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
        }
    }

    /// Have what was renamed in the directory survive a power cut: a grant that is forgotten is
    /// given again, to another host.
    pub fn sync(&self) -> Result<()> {
        std::fs::File::open(&self.directory)
            .and_then(|directory| directory.sync_all())
            .with_context(|| format!("syncing {}", self.directory.display()))
    }

    /// An unreadable document is an error and not an absent one: nobody may run a VM on the
    /// strength of it.
    pub fn read(&self, address: Ipv4Addr) -> Result<Option<(Document, Version)>> {
        let Some(bytes) = self.bytes(address)? else {
            return Ok(None);
        };
        let document = serde_json::from_slice(&bytes)
            .with_context(|| format!("parsing {}", self.path(address).display()))?;
        Ok(Some((document, Version(bytes))))
    }

    /// Put `document` in the place of what was read at `over`, or of nothing. False if something
    /// else is there by now. After an error either may be there.
    pub fn write(
        &self,
        address: Ipv4Addr,
        over: Option<&Version>,
        document: &Document,
    ) -> Result<bool> {
        let _lock = self.lock()?;
        if self.bytes(address)?.as_ref() != over.map(|version| &version.0) {
            return Ok(false);
        }
        let path = self.path(address);
        self.replace(&path, &serde_json::to_vec(document)?)
            .with_context(|| format!("writing {}", path.display()))?;
        Ok(true)
    }

    /// Forget the session that was read at `over`, and with it that its address was taken. False
    /// if something else is there by now.
    pub fn forget(&self, address: Ipv4Addr, over: &Version) -> Result<bool> {
        let _lock = self.lock()?;
        if self.bytes(address)?.as_ref() != Some(&over.0) {
            return Ok(false);
        }
        let path = self.path(address);
        std::fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
        self.sync().map(|()| true)
    }

    /// The address of every session.
    pub fn addresses(&self) -> Result<Vec<Ipv4Addr>> {
        let mut addresses = Vec::new();
        for entry in std::fs::read_dir(&self.directory)? {
            let name = entry?.file_name();
            let address = name.to_str().and_then(|name| name.strip_suffix(".json"));
            addresses.extend(address.and_then(|address| address.parse::<Ipv4Addr>().ok()));
        }
        addresses.sort();
        Ok(addresses)
    }

    /// Change the document as `decide` says, which is asked again each time
    /// another writer was faster. The inner error is the document's own answer, never this
    /// process's memory of it or its failure to read it.
    pub fn change(
        &self,
        address: Ipv4Addr,
        decide: impl Fn(&Document) -> Result<Document, Refusal>,
    ) -> Result<Result<Document, Refusal>> {
        loop {
            let Some((document, version)) = self.read(address)? else {
                return Ok(Err(Refusal::Unknown));
            };
            let next = decide(&document);
            if next.as_ref().map_or(true, |next| *next == document) {
                // An answer that rests on what is there: whoever wrote that may have died before
                // it was on the disk to stay.
                self.sync()?;
                return Ok(next);
            }
            let next = next.expect("a refusal was returned above");
            if self.write(address, Some(&version), &next)? {
                return Ok(Ok(next));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ADDRESS: Ipv4Addr = Ipv4Addr::new(100, 64, 3, 7);

    fn document() -> Document {
        Document {
            id: "0".to_string(),
            epoch: Document::FIRST,
            holder: "0".to_string(),
            ended: false,
            published: Vec::new(),
        }
    }

    fn store() -> (tempfile::TempDir, Store) {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path()).unwrap();
        (directory, store)
    }

    /// Conformance with `verify/MoveVerify`, whose theorems are about its own document: every
    /// answer of every small document.
    #[test]
    fn the_document_does_what_the_model_does() {
        use std::fmt::Write as _;
        let answer = |answer: Result<Document, Refusal>| match answer {
            Ok(to) => format!("{}/{}/{}", to.epoch, to.holder, to.ended),
            Err(_) => "-".to_string(),
        };
        let mut text = String::new();
        for epoch in 1..=4 {
            for holder in 0..3 {
                for ended in [false, true] {
                    let document = Document {
                        epoch,
                        holder: holder.to_string(),
                        ended,
                        ..document()
                    };
                    for asked in 0..epoch + 3 {
                        for attempt in 0..3 {
                            let nonce = attempt.to_string();
                            for id in ["0", "1"] {
                                writeln!(
                                    text,
                                    "{epoch} {holder} {ended}; {id} {asked} {attempt}: {} {}",
                                    answer(document.claim(id, asked, &nonce)),
                                    answer(document.finish(id, asked, &nonce)),
                                )
                                .unwrap();
                            }
                        }
                    }
                }
            }
        }
        let hash = text.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3)
        });
        assert_eq!(
            format!("{} {hash}\n", text.lines().count()),
            include_str!("../../verify/MoveVerify/table.fnv"),
            "proxy::document and verify/MoveVerify differ. The model's lines: in verify/, \
             `lake env lean --run MoveVerify/Table.lean`. These are:\n{text}"
        );
    }

    #[test]
    fn a_claim_says_why_it_is_refused() {
        let moved = document().claim("0", 2, "a").unwrap();
        assert_eq!(moved.claim("0", 2, "b"), Err(Refusal::Taken));
        assert_eq!(moved.claim("0", 4, "b"), Err(Refusal::Unknown));
        let ended = moved.finish("0", 2, "a").unwrap();
        assert_eq!(ended.claim("0", 2, "a"), Err(Refusal::Ended));
        assert_eq!(ended.claim("0", 3, "b"), Err(Refusal::Ended));
        let last = Document {
            epoch: u64::MAX,
            ..document()
        };
        assert_eq!(last.claim("0", 0, "b"), Err(Refusal::Taken));
    }

    #[test]
    fn of_many_hosts_with_one_snapshot_one_gets_the_vm() {
        let (_directory, store) = store();
        assert!(store.write(ADDRESS, None, &document()).unwrap());
        let won: Vec<String> = std::thread::scope(|scope| {
            let claims: Vec<_> = (0..16)
                .map(|n| {
                    let store = &store;
                    scope.spawn(move || {
                        let nonce = format!("host-{n}");
                        let claimed = store.change(ADDRESS, |seen| seen.claim("0", 2, &nonce));
                        claimed.unwrap().ok().map(|_| nonce)
                    })
                })
                .collect();
            claims
                .into_iter()
                .filter_map(|claim| claim.join().unwrap())
                .collect()
        });
        let (now, _) = store.read(ADDRESS).unwrap().unwrap();
        assert_eq!(won, [now.holder]);
        assert_eq!(now.epoch, 2);
    }

    #[test]
    fn a_write_over_what_is_no_longer_there_changes_nothing() {
        let (_directory, store) = store();
        assert!(store.write(ADDRESS, None, &document()).unwrap());
        assert!(!store.write(ADDRESS, None, &document()).unwrap());
        let (first, read) = store.read(ADDRESS).unwrap().unwrap();
        let moved = first.claim("0", 2, "a").unwrap();
        assert!(store.write(ADDRESS, Some(&read), &moved).unwrap());
        let late = first.claim("0", 2, "b").unwrap();
        assert!(!store.write(ADDRESS, Some(&read), &late).unwrap());
        assert_eq!(store.read(ADDRESS).unwrap().unwrap().0, moved);
        assert_eq!(store.addresses().unwrap(), [ADDRESS]);
        assert!(!store.forget(ADDRESS, &read).unwrap());
        let (_, now) = store.read(ADDRESS).unwrap().unwrap();
        assert!(store.forget(ADDRESS, &now).unwrap());
        assert!(!store.write(ADDRESS, Some(&now), &moved).unwrap());
        assert!(!store.forget(ADDRESS, &now).unwrap());
    }

    /// The host did not hear the answer, and the proxy it asks next has never heard of it.
    #[test]
    fn a_claim_whose_answer_was_lost_is_granted_again_by_any_proxy() {
        let (directory, store) = store();
        store.write(ADDRESS, None, &document()).unwrap();
        let claim = |store: &Store, nonce: &str| {
            let claimed = store.change(ADDRESS, |seen| seen.claim("0", 2, nonce));
            claimed.unwrap()
        };
        let first = claim(&store, "a").unwrap();
        let other = Store::open(directory.path()).unwrap();
        assert_eq!(other.identity(), store.identity());
        assert_eq!(claim(&other, "a"), Ok(first));
        assert_eq!(claim(&other, "b"), Err(Refusal::Taken));
        let elsewhere = tempfile::tempdir().unwrap();
        let elsewhere = Store::open(elsewhere.path()).unwrap();
        assert_ne!(elsewhere.identity(), store.identity());
    }

    /// A refusal ends a VM. Not knowing must not.
    #[test]
    fn a_document_that_cannot_be_read_is_an_error_and_not_a_refusal() {
        let (directory, store) = store();
        let claim = |id: &str| store.change(ADDRESS, |seen| seen.claim(id, 2, "a"));
        assert_eq!(claim("0").unwrap(), Err(Refusal::Unknown));
        store.write(ADDRESS, None, &document()).unwrap();
        assert_eq!(claim("another").unwrap(), Err(Refusal::Unknown));
        std::fs::write(directory.path().join(format!("{ADDRESS}.json")), "{").unwrap();
        claim("0").unwrap_err();
    }
}
