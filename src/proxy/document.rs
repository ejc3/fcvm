//! Who may run a VM whose connections a proxy carries: one small document per VM.
//!
//! Exactly one copy of the VM's memory may run, for its connections are in it. The document
//! names that copy, by the epoch it was restored at and by the nonce of the one VMM process it
//! is in. Proxies keep nothing of it between requests: each reads the document, decides with
//! [`Document::claim`] or [`Document::finish`], and writes only over what it has read. Any
//! number of them, restarted at any time, then decide alike.
//!
//! `verify/MoveVerify` proves what follows from that.

use std::collections::BTreeMap;
use std::io::{ErrorKind, Write as _};
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::{ensure, Context, Result};
use nix::fcntl::{Flock, FlockArg};
use serde::{Deserialize, Serialize};

use super::bucket::Bucket;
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

/// What was read, which a write has to find unchanged: the bytes of a file, the ETag of an object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Version(Vec<u8>);

impl Version {
    fn of(etag: String) -> Self {
        Self(etag.into_bytes())
    }

    fn etag(&self) -> &str {
        std::str::from_utf8(&self.0).expect("made of a string")
    }
}

/// The documents of one proxy, each of them a file or an object.
#[derive(Debug, Clone)]
pub struct Store {
    place: Place,
    identity: String,
}

#[derive(Debug, Clone)]
enum Place {
    Directory(Directory),
    /// With the documents that [`Store::survey`] has seen, for it to read the changed ones only.
    Bucket(Arc<Bucket>, Arc<Mutex<Seen>>),
}

type Seen = BTreeMap<Ipv4Addr, (Version, Document)>;

/// Every change happens under the lock of a file that is never removed. The kernel lets go of it
/// with the process that holds it, and a file is replaced whole or not at all.
#[derive(Debug, Clone)]
struct Directory(PathBuf);

const LOCK: &str = ".lock";
const IDENTITY: &str = ".identity";
/// How many objects are read at once.
const READERS: usize = 32;

impl Directory {
    fn lock(&self) -> Result<Flock<std::fs::File>> {
        let path = self.0.join(LOCK);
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

    fn read(&self, name: &str) -> Result<Option<Vec<u8>>> {
        let path = self.0.join(name);
        match std::fs::read(&path) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
        }
    }

    /// Have the file hold `bytes`, or be gone, if it is still what was read at `over`.
    fn change(&self, name: &str, over: Option<&Version>, bytes: Option<&[u8]>) -> Result<bool> {
        let _lock = self.lock()?;
        if self.read(name)?.as_ref() != over.map(|version| &version.0) {
            return Ok(false);
        }
        let path = self.0.join(name);
        let changed = || -> Result<()> {
            match bytes {
                Some(bytes) => {
                    let mut file = tempfile::NamedTempFile::new_in(&self.0)?;
                    file.write_all(bytes)?;
                    file.as_file().sync_all()?;
                    file.persist(&path).map_err(|error| error.error)?;
                }
                None => std::fs::remove_file(&path)?,
            }
            self.sync()
        };
        changed().with_context(|| format!("changing {}", path.display()))?;
        Ok(true)
    }

    /// Have what was renamed in the directory survive a power cut: a grant that is forgotten is
    /// given again, to another host.
    fn sync(&self) -> Result<()> {
        std::fs::File::open(&self.0)
            .and_then(|directory| directory.sync_all())
            .with_context(|| format!("syncing {}", self.0.display()))
    }

    fn names(&self) -> Result<Vec<String>> {
        let entries = std::fs::read_dir(&self.0)?;
        let names = entries.map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()));
        names.collect()
    }
}

fn name_of(address: Ipv4Addr) -> String {
    format!("{address}.json")
}

fn address_of(name: &str) -> Option<Ipv4Addr> {
    name.strip_suffix(".json")?.parse().ok()
}

impl Store {
    /// A directory, or `s3://BUCKET/PREFIX`. Waits for S3, as everything here does, so it must not
    /// be called on a thread that runs the runtime's tasks.
    pub fn open(place: &Path) -> Result<Self> {
        if let Some(bucket) = place.to_str().and_then(|place| place.strip_prefix("s3://")) {
            return Self::in_bucket(Bucket::open(bucket)?);
        }
        crate::paths::ensure_dir(place).with_context(|| format!("creating {}", place.display()))?;
        Self::identified(Place::Directory(Directory(place.to_path_buf())))
    }

    pub(super) fn in_bucket(bucket: Bucket) -> Result<Self> {
        let bucket = Arc::new(bucket);
        let store = Self::identified(Place::Bucket(bucket.clone(), Arc::default()))?;
        // A service that ignores the conditions would let two hosts run one VM.
        let identity = store.identity.as_bytes();
        ensure!(
            !bucket.write(IDENTITY, None, identity)?
                && !bucket.write(IDENTITY, Some("\"another\""), identity)?,
            "{bucket:?} does not keep to If-Match and If-None-Match, so it cannot hold the documents"
        );
        Ok(store)
    }

    fn identified(place: Place) -> Result<Self> {
        let mut store = Self {
            place,
            identity: String::new(),
        };
        let new = uuid::Uuid::new_v4().to_string();
        store.put(IDENTITY, None, new.as_bytes())?;
        let (identity, _) = store
            .get(IDENTITY)?
            .context("the store's identity is gone")?;
        store.identity = String::from_utf8(identity).context("the store's identity")?;
        ensure!(
            !store.identity.is_empty(),
            "the store's {IDENTITY} is empty"
        );
        Ok(store)
    }

    /// Tells these documents from any others.
    pub fn identity(&self) -> &str {
        &self.identity
    }

    fn get(&self, name: &str) -> Result<Option<(Vec<u8>, Version)>> {
        Ok(match &self.place {
            Place::Directory(directory) => {
                let bytes = directory.read(name)?;
                bytes.map(|bytes| (bytes.clone(), Version(bytes)))
            }
            Place::Bucket(bucket, _) => {
                let object = bucket.read(name)?;
                object.map(|(bytes, etag)| (bytes, Version::of(etag)))
            }
        })
    }

    fn put(&self, name: &str, over: Option<&Version>, bytes: &[u8]) -> Result<bool> {
        match &self.place {
            Place::Directory(directory) => directory.change(name, over, Some(bytes)),
            Place::Bucket(bucket, _) => bucket.write(name, over.map(Version::etag), bytes),
        }
    }

    /// An unreadable document is an error and not an absent one: nobody may run a VM on the
    /// strength of it.
    pub fn read(&self, address: Ipv4Addr) -> Result<Option<(Document, Version)>> {
        let name = name_of(address);
        let Some((bytes, version)) = self.get(&name)? else {
            return Ok(None);
        };
        let document = serde_json::from_slice(&bytes).with_context(|| format!("parsing {name}"))?;
        Ok(Some((document, version)))
    }

    /// Put `document` in the place of what was read at `over`, or of nothing. False if something
    /// else is there by now. After an error either may be there.
    pub fn write(
        &self,
        address: Ipv4Addr,
        over: Option<&Version>,
        document: &Document,
    ) -> Result<bool> {
        self.put(&name_of(address), over, &serde_json::to_vec(document)?)
    }

    /// Forget the session that was read at `over`, and with it that its address was taken. False
    /// if something else is there by now.
    pub fn forget(&self, address: Ipv4Addr, over: &Version) -> Result<bool> {
        let name = name_of(address);
        match &self.place {
            Place::Directory(directory) => directory.change(&name, Some(over), None),
            Place::Bucket(bucket, _) => bucket.remove(&name, over.etag()),
        }
    }

    /// Have what was read be there to stay. An object is, once it can be read.
    pub fn sync(&self) -> Result<()> {
        match &self.place {
            Place::Directory(directory) => directory.sync(),
            Place::Bucket(..) => Ok(()),
        }
    }

    /// The address of every session.
    pub fn addresses(&self) -> Result<Vec<Ipv4Addr>> {
        let mut addresses: Vec<_> = match &self.place {
            Place::Directory(directory) => {
                let names = directory.names()?;
                names.iter().filter_map(|name| address_of(name)).collect()
            }
            Place::Bucket(bucket, _) => {
                let objects = bucket.list()?;
                objects
                    .iter()
                    .filter_map(|(name, _)| address_of(name))
                    .collect()
            }
        };
        addresses.sort();
        Ok(addresses)
    }

    /// Every document as it is now or was a moment ago: to know which VMs there are, and not to
    /// decide who runs one.
    pub fn survey(&self) -> Result<BTreeMap<Ipv4Addr, Result<Document>>> {
        let (bucket, seen) = match &self.place {
            Place::Directory(_) => {
                let read = |address| match self.read(address) {
                    Ok(found) => found.map(|(document, _)| (address, Ok(document))),
                    Err(error) => Some((address, Err(error))),
                };
                return Ok(self.addresses()?.into_iter().filter_map(read).collect());
            }
            Place::Bucket(bucket, seen) => (bucket, seen),
        };
        let mut seen = seen.lock().unwrap_or_else(PoisonError::into_inner);
        let objects = bucket.list()?.into_iter();
        let objects = objects.filter_map(|(name, etag)| Some((address_of(&name)?, etag)));
        let objects: BTreeMap<_, _> = objects.collect();
        seen.retain(|address, _| objects.contains_key(address));
        let known = |address: &Ipv4Addr, etag: &String| {
            let seen = seen.get(address);
            seen.is_some_and(|(version, _)| version.0 == etag.as_bytes())
        };
        let changed = objects
            .iter()
            .filter(|(address, etag)| !known(address, etag));
        let changed: Vec<Ipv4Addr> = changed.map(|(address, _)| *address).collect();
        let share = changed.len().div_ceil(READERS).max(1);
        let read: Vec<_> = std::thread::scope(|scope| {
            let readers: Vec<_> = changed
                .chunks(share)
                .map(|share| {
                    let read = |address: &Ipv4Addr| (*address, self.read(*address));
                    scope.spawn(move || share.iter().map(read).collect::<Vec<_>>())
                })
                .collect();
            let read = readers
                .into_iter()
                .flat_map(|reader| reader.join().expect("a reader"));
            read.collect()
        });
        let mut all = BTreeMap::new();
        for (address, found) in read {
            seen.remove(&address);
            match found {
                Ok(Some((document, version))) => {
                    seen.insert(address, (version, document));
                }
                Ok(None) => {}
                Err(error) => drop(all.insert(address, Err(error))),
            }
        }
        all.extend(
            seen.iter()
                .map(|(address, (_, document))| (*address, Ok(document.clone()))),
        );
        Ok(all)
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
    use crate::proxy::bucket::tests::FakeS3;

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

    /// What a test needs is the same of a directory and of a bucket.
    fn in_both(test: impl Fn(&Store, &dyn Fn() -> Store)) {
        let directory = tempfile::tempdir().unwrap();
        let open = || Store::open(directory.path()).unwrap();
        test(&open(), &open);
        let s3 = FakeS3::start();
        let open = || Store::in_bucket(s3.bucket()).unwrap();
        test(&open(), &open);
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
        in_both(|store, _| one_gets_the_vm(store));
    }

    pub(super) fn one_gets_the_vm(store: &Store) {
        assert!(store.write(ADDRESS, None, &document()).unwrap());
        let won: Vec<String> = std::thread::scope(|scope| {
            let claims: Vec<_> = (0..16)
                .map(|n| {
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
        in_both(|store, _| nothing_is_written_over_what_changed(store));
    }

    pub(super) fn nothing_is_written_over_what_changed(store: &Store) {
        assert!(store.write(ADDRESS, None, &document()).unwrap());
        assert!(!store.write(ADDRESS, None, &document()).unwrap());
        let (first, read) = store.read(ADDRESS).unwrap().unwrap();
        let moved = first.claim("0", 2, "a").unwrap();
        assert!(store.write(ADDRESS, Some(&read), &moved).unwrap());
        let late = first.claim("0", 2, "b").unwrap();
        assert!(!store.write(ADDRESS, Some(&read), &late).unwrap());
        assert_eq!(store.read(ADDRESS).unwrap().unwrap().0, moved);
        assert_eq!(store.addresses().unwrap(), [ADDRESS]);
        let surveyed = || -> Vec<_> {
            let all = store.survey().unwrap().into_iter();
            all.map(|(address, document)| (address, document.unwrap()))
                .collect()
        };
        assert_eq!(surveyed(), [(ADDRESS, moved.clone())]);
        let (_, now) = store.read(ADDRESS).unwrap().unwrap();
        let ended = moved.finish("0", 2, "a").unwrap();
        assert!(store.write(ADDRESS, Some(&now), &ended).unwrap());
        assert_eq!(surveyed(), [(ADDRESS, ended)]);
        assert!(!store.forget(ADDRESS, &read).unwrap());
        let (_, now) = store.read(ADDRESS).unwrap().unwrap();
        assert!(store.forget(ADDRESS, &now).unwrap());
        assert!(!store.write(ADDRESS, Some(&now), &moved).unwrap());
        assert!(!store.forget(ADDRESS, &now).unwrap());
        assert_eq!(surveyed(), []);
    }

    /// The host did not hear the answer, and the proxy it asks next has never heard of it.
    #[test]
    fn a_claim_whose_answer_was_lost_is_granted_again_by_any_proxy() {
        let claim = |store: &Store, nonce: &str| {
            let claimed = store.change(ADDRESS, |seen| seen.claim("0", 2, nonce));
            claimed.unwrap()
        };
        in_both(|store, open| {
            store.write(ADDRESS, None, &document()).unwrap();
            let first = claim(store, "a").unwrap();
            let other = open();
            assert_eq!(other.identity(), store.identity());
            assert_eq!(claim(&other, "a"), Ok(first));
            assert_eq!(claim(&other, "b"), Err(Refusal::Taken));
        });
        let elsewhere = || {
            let directory = tempfile::tempdir().unwrap();
            Store::open(directory.path())
                .unwrap()
                .identity()
                .to_string()
        };
        assert_ne!(elsewhere(), elsewhere());
    }

    /// S3 made the change, and the proxy did not hear of it.
    #[test]
    fn a_write_whose_answer_was_lost_may_have_happened_and_is_an_error() {
        let s3 = FakeS3::start();
        let store = Store::in_bucket(s3.bucket()).unwrap();
        store.write(ADDRESS, None, &document()).unwrap();
        let claim = |nonce: &str| store.change(ADDRESS, |seen| seen.claim("0", 2, nonce));
        s3.fail_next(500, true);
        claim("a").unwrap_err();
        assert_eq!(claim("b").unwrap(), Err(Refusal::Taken));
        assert_eq!(claim("a").unwrap().unwrap().holder, "a");
    }

    #[test]
    fn a_write_that_s3_would_not_compare_is_tried_again() {
        let s3 = FakeS3::start();
        let store = Store::in_bucket(s3.bucket()).unwrap();
        s3.fail_next(409, false);
        assert!(store.write(ADDRESS, None, &document()).unwrap());
    }

    #[test]
    fn a_service_that_ignores_conditions_is_refused() {
        let s3 = FakeS3::start();
        s3.ignore_conditions();
        let error = Store::in_bucket(s3.bucket()).unwrap_err();
        assert!(
            error.to_string().contains("does not keep to If-Match"),
            "{error}"
        );
    }

    #[test]
    fn a_survey_reads_every_page_and_then_only_what_changed() {
        let s3 = FakeS3::start();
        let store = Store::in_bucket(s3.bucket()).unwrap();
        let addresses: Vec<_> = (0..25).map(|n| Ipv4Addr::new(100, 64, 0, n)).collect();
        for address in &addresses {
            store.write(*address, None, &document()).unwrap();
        }
        assert_eq!(store.addresses().unwrap(), addresses);
        let surveyed = || {
            let before = s3.reads();
            let found = store.survey().unwrap().len();
            (found, s3.reads() - before)
        };
        assert_eq!(surveyed(), (25, 25));
        assert_eq!(surveyed(), (25, 0));
        let changed = store.change(addresses[3], |seen| seen.claim("0", 2, "a"));
        changed.unwrap().unwrap();
        assert_eq!(surveyed(), (25, 1));
    }

    /// A refusal ends a VM. Not knowing must not.
    #[test]
    fn a_document_that_cannot_be_read_is_an_error_and_not_a_refusal() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path()).unwrap();
        let claim = |id: &str| store.change(ADDRESS, |seen| seen.claim(id, 2, "a"));
        assert_eq!(claim("0").unwrap(), Err(Refusal::Unknown));
        store.write(ADDRESS, None, &document()).unwrap();
        assert_eq!(claim("another").unwrap(), Err(Refusal::Unknown));
        std::fs::write(directory.path().join(format!("{ADDRESS}.json")), "{").unwrap();
        claim("0").unwrap_err();
    }
}
