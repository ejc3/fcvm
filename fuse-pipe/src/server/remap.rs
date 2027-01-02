//! Inode-remapping filesystem wrapper for portable snapshots.
//!
//! `RemapFs` wraps any `FilesystemHandler` and translates between stable
//! path-hash-based inodes (deterministic, portable across machines) and the
//! inner handler's host-specific inodes.
//!
//! When `--portable-volumes` is set, the volume server wraps `PassthroughFs`
//! in `RemapFs` so that snapshot/clone operations produce consistent inode
//! numbers regardless of which host they run on.

use dashmap::DashMap;
use tracing::{debug, error, info, warn};

use crate::protocol::{VolumeRequest, VolumeResponse};

use super::handler::FilesystemHandler;

/// Filesystem wrapper that remaps inodes for portable snapshots.
///
/// Translates between stable (path-hash) inodes visible to FUSE clients
/// and inner (host-specific) inodes used by the underlying filesystem.
pub struct RemapFs<T: FilesystemHandler> {
    inner: T,
    /// inner_ino → stable_ino (set on first encounter, never changes)
    inner_to_stable: DashMap<u64, u64>,
    /// stable_ino → inner_ino (reverse mapping for request remapping)
    stable_to_inner: DashMap<u64, u64>,
    /// stable_ino → relative path from mount root (for serialization)
    paths: DashMap<u64, Vec<u8>>,
    /// old_fh → new_fh (stale handles lazily reopened after snapshot restore)
    handle_remap: DashMap<u64, u64>,
    /// Held for writing across a rename, from the host rename through the path updates of the
    /// renamed entry and its descendants, and for reading by `serialize_table`, so a snapshot
    /// never records a rename half applied.
    rename_lock: std::sync::RwLock<()>,
    /// Handles this server gives the guest are the inner handle plus this base. It is the highest
    /// handle the snapshot's source ever gave its guest, so every handle the guest held before the
    /// restore is at or below it and is reopened by inode, and no handle issued here shares its
    /// number. 0 for a server that was not restored, whose handles are the inner ones.
    handle_base: u64,
    /// Highest handle given to the guest, recorded in the table for the next restore.
    max_guest_handle: std::sync::atomic::AtomicU64,
    /// Stable inodes of the restored table whose paths no longer resolved: the host
    /// renamed or removed them while no server ran. A request on one is refused like
    /// an unknown inode, but logged as what it is.
    gone: DashMap<u64, Vec<u8>>,
}

std::thread_local! {
    /// The stable inode the last failed `to_inner` on this thread asked for.
    static LAST_UNKNOWN: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Handle base for a table written before tables recorded one. A server numbers its handles from 1,
/// so every handle such a guest holds is far below this.
const LEGACY_HANDLE_BASE: u64 = 1 << 32;

/// Largest handle base a table may carry. A server's own handles count up from 1, so a real base is
/// far below this; a larger one can only come from a corrupt table, and would leave too little room
/// above it for the handles this server gives out.
const MAX_HANDLE_BASE: u64 = 1 << 62;

/// An inode table as [`RemapFs::restore_from_table`] reads it: the highest handle the guest was
/// given, the path of each inode the guest may hold, and the inodes whose files were gone.
///
/// Paths are bytes, as Linux names are. A path that is valid UTF-8 is a JSON string under
/// `paths` (or `gone`); any other goes, as an array of its bytes, under `raw_paths` (or
/// `raw_gone`), so a name that is not UTF-8 survives the table unchanged (#1789).
pub(crate) fn table_json(
    handle_base: u64,
    paths: &std::collections::BTreeMap<u64, Vec<u8>>,
    gone: &std::collections::BTreeMap<u64, Vec<u8>>,
) -> String {
    fn split(
        all: &std::collections::BTreeMap<u64, Vec<u8>>,
    ) -> (
        std::collections::BTreeMap<u64, &str>,
        std::collections::BTreeMap<u64, &[u8]>,
    ) {
        let mut text = std::collections::BTreeMap::new();
        let mut raw = std::collections::BTreeMap::new();
        for (ino, path) in all {
            match std::str::from_utf8(path) {
                Ok(path) => {
                    text.insert(*ino, path);
                }
                Err(_) => {
                    raw.insert(*ino, path.as_slice());
                }
            }
        }
        (text, raw)
    }
    let (paths, raw_paths) = split(paths);
    let (gone, raw_gone) = split(gone);
    let mut table = serde_json::json!({ "handle_base": handle_base, "paths": paths, "gone": gone });
    if !raw_paths.is_empty() {
        table["raw_paths"] = serde_json::json!(raw_paths);
    }
    if !raw_gone.is_empty() {
        table["raw_gone"] = serde_json::json!(raw_gone);
    }
    serde_json::to_string(&table).unwrap_or_default()
}

/// The paths of a table's `text` map (JSON strings) and `raw` map (byte arrays) together.
fn table_paths(
    value: &serde_json::Value,
    text: &str,
    raw: &str,
) -> Result<std::collections::BTreeMap<u64, Vec<u8>>, serde_json::Error> {
    let mut paths: std::collections::BTreeMap<u64, Vec<u8>> = match value.get(text) {
        Some(text) => {
            serde_json::from_value::<std::collections::BTreeMap<u64, String>>(text.clone())?
                .into_iter()
                .map(|(ino, path)| (ino, path.into_bytes()))
                .collect()
        }
        None => std::collections::BTreeMap::new(),
    };
    if let Some(raw) = value.get(raw) {
        paths.extend(serde_json::from_value::<
            std::collections::BTreeMap<u64, Vec<u8>>,
        >(raw.clone())?);
    }
    Ok(paths)
}

/// The paths a serialized inode table names below the mount's root, as
/// [`RemapFs::restore_from_table`] would look them up in the directory a restore serves. Paths
/// a table records as gone are not among them: a restore never looks those up.
pub fn inode_table_paths(json: &str) -> Vec<Vec<u8>> {
    RemapFs::<super::PassthroughFs>::parse_table(json)
        .1
        .into_values()
        .filter(|path| !path.is_empty())
        .collect()
}

impl<T: FilesystemHandler> RemapFs<T> {
    /// Create a new RemapFs wrapping the given handler.
    ///
    /// Initializes the root inode mapping (stable:1 ↔ inner:1, path:"").
    pub fn new(inner: T) -> Self {
        let inner_to_stable = DashMap::new();
        let stable_to_inner = DashMap::new();
        let paths = DashMap::new();

        // Root inode is always 1 in FUSE
        inner_to_stable.insert(1, 1);
        stable_to_inner.insert(1, 1);
        paths.insert(1, Vec::new());

        Self {
            inner,
            inner_to_stable,
            stable_to_inner,
            paths,
            handle_remap: DashMap::new(),
            rename_lock: std::sync::RwLock::new(()),
            handle_base: 0,
            max_guest_handle: std::sync::atomic::AtomicU64::new(0),
            gone: DashMap::new(),
        }
    }

    /// FNV-1a hash of a path, used to compute stable inodes.
    ///
    /// Returns a value >= 2 (0 is invalid, 1 is reserved for root).
    pub fn path_hash(path: impl AsRef<[u8]>) -> u64 {
        let mut hash: u64 = 0xcbf29ce484222325; // FNV-1a offset basis
        for byte in path.as_ref() {
            hash ^= *byte as u64;
            hash = hash.wrapping_mul(0x100000001b3); // FNV-1a prime
        }
        // Avoid reserved values: 0 (invalid) and 1 (root)
        if hash < 2 {
            hash + 2
        } else {
            hash
        }
    }

    /// Build a relative path from parent path and child name.
    fn format_path(parent_path: &[u8], name: &[u8]) -> Vec<u8> {
        if parent_path.is_empty() {
            name.to_vec()
        } else {
            [parent_path, b"/", name].concat()
        }
    }

    /// Look up the inner inode for a stable inode.
    fn to_inner(&self, stable: u64) -> Option<u64> {
        let inner = self.stable_to_inner.get(&stable).map(|r| *r);
        if inner.is_none() {
            LAST_UNKNOWN.with(|c| c.set(stable));
        }
        inner
    }

    /// The path a restored table recorded for `stable` when that path no longer
    /// resolved at the restore.
    pub fn gone_path(&self, stable: u64) -> Option<String> {
        self.gone
            .get(&stable)
            .map(|p| String::from_utf8_lossy(p.value()).into_owned())
    }

    /// Look up the stable inode for an inner inode.
    fn to_stable(&self, inner: u64) -> Option<u64> {
        self.inner_to_stable.get(&inner).map(|r| *r)
    }

    /// Register a new inode mapping from an entry-returning operation.
    ///
    /// If `inner_ino` is already mapped (hard link case), returns the
    /// existing stable_ino without modifying paths.
    ///
    /// Returns `Err(())` if a hash collision is detected and no alternative
    /// stable_ino can be found.
    fn register_entry(&self, parent_stable: u64, name: &[u8], inner_ino: u64) -> Result<u64, ()> {
        // Atomic check-and-insert via DashMap::entry() — holds a shard write lock
        // so concurrent threads discovering the same inner_ino don't race.
        use dashmap::mapref::entry::Entry;
        match self.inner_to_stable.entry(inner_ino) {
            Entry::Occupied(e) => {
                // Hard link or concurrent duplicate — return existing mapping
                Ok(*e.get())
            }
            Entry::Vacant(e) => {
                // Compute path and hash while holding the shard lock
                let parent_path = self
                    .paths
                    .get(&parent_stable)
                    .map(|p| p.value().clone())
                    .unwrap_or_default();
                let path = Self::format_path(&parent_path, name);
                let mut stable_ino = Self::path_hash(&path);

                // Handle conflicts (true hash collision or rename-then-recreate). An inode
                // gone at a restore stays reserved: the guest may still hold it, and a
                // new file at its old path is another file.
                let taken = |ino: &u64| {
                    self.stable_to_inner.contains_key(ino) || self.gone.contains_key(ino)
                };
                if taken(&stable_ino) {
                    debug!(
                        stable_ino,
                        path = %String::from_utf8_lossy(&path),
                        "stable_ino taken, finding alternative"
                    );
                    let mut found = false;
                    for i in 1u64..10000 {
                        let alt = stable_ino.wrapping_add(i);
                        if alt >= 2 && !taken(&alt) {
                            stable_ino = alt;
                            found = true;
                            break;
                        }
                    }
                    if !found {
                        error!(path = %String::from_utf8_lossy(&path), "failed to find free stable_ino");
                        return Err(());
                    }
                }

                // Register bidirectional mapping
                e.insert(stable_ino);
                self.stable_to_inner.insert(stable_ino, inner_ino);
                self.paths.insert(stable_ino, path);

                Ok(stable_ino)
            }
        }
    }

    /// Remap inode fields in a request from stable to inner.
    ///
    /// Returns `None` if a required inode mapping is missing.
    fn remap_request_inodes(&self, req: &mut VolumeRequest) -> Option<()> {
        match req {
            // Single `ino` field
            VolumeRequest::Getattr { ino }
            | VolumeRequest::Readlink { ino }
            | VolumeRequest::Statfs { ino } => {
                *ino = self.to_inner(*ino)?;
            }

            VolumeRequest::Setattr { ino, .. }
            | VolumeRequest::Open { ino, .. }
            | VolumeRequest::Read { ino, .. }
            | VolumeRequest::Write { ino, .. }
            | VolumeRequest::Access { ino, .. }
            | VolumeRequest::Opendir { ino, .. }
            | VolumeRequest::Setxattr { ino, .. }
            | VolumeRequest::Getxattr { ino, .. }
            | VolumeRequest::Listxattr { ino, .. }
            | VolumeRequest::Removexattr { ino, .. }
            | VolumeRequest::Readdir { ino, .. }
            | VolumeRequest::Readdirplus { ino, .. } => {
                *ino = self.to_inner(*ino)?;
            }

            VolumeRequest::Release { ino, .. }
            | VolumeRequest::Flush { ino, .. }
            | VolumeRequest::Fsync { ino, .. }
            | VolumeRequest::Releasedir { ino, .. }
            | VolumeRequest::Fsyncdir { ino, .. }
            | VolumeRequest::Fallocate { ino, .. }
            | VolumeRequest::Lseek { ino, .. }
            | VolumeRequest::Getlk { ino, .. }
            | VolumeRequest::Setlk { ino, .. } => {
                *ino = self.to_inner(*ino)?;
            }

            // Single `parent` field
            VolumeRequest::Lookup { parent, .. }
            | VolumeRequest::Mkdir { parent, .. }
            | VolumeRequest::Create { parent, .. }
            | VolumeRequest::Mknod { parent, .. }
            | VolumeRequest::Rmdir { parent, .. }
            | VolumeRequest::Unlink { parent, .. }
            | VolumeRequest::Symlink { parent, .. } => {
                *parent = self.to_inner(*parent)?;
            }

            // `ino` + `newparent`
            VolumeRequest::Link { ino, newparent, .. } => {
                *ino = self.to_inner(*ino)?;
                *newparent = self.to_inner(*newparent)?;
            }

            // `parent` + `newparent`
            VolumeRequest::Rename {
                parent, newparent, ..
            } => {
                *parent = self.to_inner(*parent)?;
                *newparent = self.to_inner(*newparent)?;
            }

            // `ino_in` + `ino_out`
            VolumeRequest::CopyFileRange {
                ino_in, ino_out, ..
            }
            | VolumeRequest::RemapFileRange {
                ino_in, ino_out, ..
            } => {
                *ino_in = self.to_inner(*ino_in)?;
                *ino_out = self.to_inner(*ino_out)?;
            }

            // Forget: best-effort (don't fail if mapping missing)
            VolumeRequest::Forget { ino, .. } => {
                if let Some(inner) = self.to_inner(*ino) {
                    *ino = inner;
                }
            }

            VolumeRequest::BatchForget { inodes } => {
                for (ino, _nlookup) in inodes.iter_mut() {
                    if let Some(inner) = self.to_inner(*ino) {
                        *ino = inner;
                    }
                }
            }
        }
        Some(())
    }

    /// Remap inodes in a response from inner to stable, registering new mappings.
    ///
    /// `original_req` is the request with STABLE inodes (before remapping),
    /// needed to compute paths for newly discovered entries.
    fn remap_response(
        &self,
        original_req: &VolumeRequest,
        response: VolumeResponse,
    ) -> VolumeResponse {
        if response.is_error() {
            return response;
        }

        match original_req {
            // Entry-returning ops: register mapping, remap attr.ino
            VolumeRequest::Lookup { parent, name, .. }
            | VolumeRequest::Mkdir { parent, name, .. }
            | VolumeRequest::Create { parent, name, .. }
            | VolumeRequest::Mknod { parent, name, .. }
            | VolumeRequest::Symlink { parent, name, .. } => {
                self.remap_entry_response(*parent, name, response)
            }

            // Link: use newparent/newname for path, inner_ino already mapped
            VolumeRequest::Link {
                newparent, newname, ..
            } => self.remap_entry_response(*newparent, newname, response),

            // Attr-returning ops: just remap ino
            VolumeRequest::Getattr { .. } | VolumeRequest::Setattr { .. } => {
                self.remap_attr_response(response)
            }

            // Readdir: remap entries, detect stale paths
            VolumeRequest::Readdir { ino, .. } => self.remap_readdir_response(*ino, response),

            // Readdirplus: remap + register entries, detect stale paths
            VolumeRequest::Readdirplus { ino, .. } => {
                self.remap_readdirplus_response(*ino, response)
            }

            // Rename: update paths on success
            VolumeRequest::Rename {
                parent,
                name,
                newparent,
                newname,
                flags,
                ..
            } => {
                self.handle_rename_paths(*parent, name, *newparent, newname, *flags);
                response
            }

            // Everything else: pass through unchanged
            _ => response,
        }
    }

    /// Remap an Entry or Created response, registering the new inode mapping.
    fn remap_entry_response(
        &self,
        parent_stable: u64,
        name: &[u8],
        mut response: VolumeResponse,
    ) -> VolumeResponse {
        match &mut response {
            VolumeResponse::Entry { attr, .. } | VolumeResponse::Created { attr, .. } => {
                let inner_ino = attr.ino;
                match self.register_entry(parent_stable, name, inner_ino) {
                    Ok(stable_ino) => {
                        attr.ino = stable_ino;
                        response
                    }
                    Err(()) => VolumeResponse::io_error(),
                }
            }
            _ => response,
        }
    }

    /// Remap an Attr response's inode from inner to stable.
    fn remap_attr_response(&self, mut response: VolumeResponse) -> VolumeResponse {
        if let VolumeResponse::Attr { attr, .. } = &mut response {
            if let Some(stable) = self.to_stable(attr.ino) {
                attr.ino = stable;
            }
        }
        response
    }

    /// Remap readdir entries from inner to stable inodes.
    ///
    /// Readdir entries are advisory (don't bump nlookup), so we don't
    /// register new mappings. We do detect and fix stale paths.
    fn remap_readdir_response(
        &self,
        dir_stable: u64,
        mut response: VolumeResponse,
    ) -> VolumeResponse {
        if let VolumeResponse::DirEntries { entries } = &mut response {
            let dir_path = self
                .paths
                .get(&dir_stable)
                .map(|p| p.value().clone())
                .unwrap_or_default();

            for entry in entries.iter_mut() {
                if entry.name == b"." {
                    entry.ino = dir_stable;
                    continue;
                }
                if entry.name == b".." {
                    if let Some(stable) = self.to_stable(entry.ino) {
                        entry.ino = stable;
                    }
                    continue;
                }

                let inner_ino = entry.ino;
                let expected_path = Self::format_path(&dir_path, &entry.name);

                if let Some(existing_stable) = self.inner_to_stable.get(&inner_ino) {
                    let stable = *existing_stable;
                    entry.ino = stable;

                    // Path staleness detection
                    if let Some(mut stored_path) = self.paths.get_mut(&stable) {
                        if *stored_path != expected_path {
                            debug!(
                                old_path = %String::from_utf8_lossy(&stored_path),
                                new_path = %String::from_utf8_lossy(&expected_path),
                                "readdir: fixing stale path"
                            );
                            *stored_path = expected_path;
                        }
                    }
                } else {
                    // Unknown inner_ino: compute hash on-the-fly (no registration)
                    entry.ino = Self::path_hash(&expected_path);
                }
            }
        }
        response
    }

    /// Remap readdirplus entries, registering mappings (implicit lookup).
    ///
    /// Readdirplus is an implicit lookup for each entry, so we register
    /// new mappings and detect stale paths.
    fn remap_readdirplus_response(
        &self,
        dir_stable: u64,
        mut response: VolumeResponse,
    ) -> VolumeResponse {
        if let VolumeResponse::DirEntriesPlus { entries } = &mut response {
            let dir_path = self
                .paths
                .get(&dir_stable)
                .map(|p| p.value().clone())
                .unwrap_or_default();

            for entry in entries.iter_mut() {
                if entry.name == b"." {
                    entry.ino = dir_stable;
                    entry.attr.ino = dir_stable;
                    continue;
                }
                if entry.name == b".." {
                    if let Some(stable) = self.to_stable(entry.ino) {
                        entry.ino = stable;
                        entry.attr.ino = stable;
                    }
                    continue;
                }

                let inner_ino = entry.attr.ino;
                match self.register_entry(dir_stable, &entry.name, inner_ino) {
                    Ok(stable_ino) => {
                        entry.ino = stable_ino;
                        entry.attr.ino = stable_ino;

                        // Path staleness detection
                        let expected_path = Self::format_path(&dir_path, &entry.name);
                        if let Some(mut stored_path) = self.paths.get_mut(&stable_ino) {
                            if *stored_path != expected_path {
                                debug!(
                                    old_path = %String::from_utf8_lossy(&stored_path),
                                    new_path = %String::from_utf8_lossy(&expected_path),
                                    "readdirplus: fixing stale path"
                                );
                                *stored_path = expected_path;
                            }
                        }
                    }
                    Err(()) => {
                        // Collision - leave entry with inner ino (rare, logged above)
                    }
                }
            }
        }
        response
    }

    /// Update stored paths after a successful rename.
    fn handle_rename_paths(
        &self,
        parent_stable: u64,
        name: &[u8],
        newparent_stable: u64,
        newname: &[u8],
        flags: u32,
    ) {
        let parent_path = self
            .paths
            .get(&parent_stable)
            .map(|p| p.value().clone())
            .unwrap_or_default();
        let newparent_path = self
            .paths
            .get(&newparent_stable)
            .map(|p| p.value().clone())
            .unwrap_or_default();
        let old_path = Self::format_path(&parent_path, name);
        let new_path = Self::format_path(&newparent_path, newname);

        // An exchange gives each the other's path. What is in a directory goes with it.
        let mut moves = vec![(&old_path, &new_path)];
        if flags & libc::RENAME_EXCHANGE != 0 {
            moves.push((&new_path, &old_path));
        }
        let moved = |path: &[u8]| {
            moves.iter().find_map(|(from, to)| {
                let rest = path.strip_prefix(from.as_slice())?;
                (rest.is_empty() || rest[0] == b'/').then(|| [to.as_slice(), rest].concat())
            })
        };
        let updates: Vec<(u64, Vec<u8>)> = self
            .paths
            .iter()
            .filter_map(|e| Some((*e.key(), moved(e.value())?)))
            .collect();
        for (ino, path) in updates {
            self.paths.insert(ino, path);
        }
    }

    /// Serialize the inode mapping table as JSON.
    ///
    /// `{"handle_base": N, "paths": {stable_ino: path}}`, where N is the highest handle this server
    /// or its source gave the guest, which a server restored from the table numbers above.
    /// Used for portable snapshot restore.
    pub fn serialize_table(&self) -> String {
        let _no_rename_in_flight = self.rename_lock.read().unwrap_or_else(|e| e.into_inner());
        let paths: std::collections::BTreeMap<u64, Vec<u8>> = self
            .paths
            .iter()
            .map(|e| (*e.key(), e.value().clone()))
            .collect();
        // Paths that were gone at this server's restore stay in the table, apart from
        // the live ones, so a restore of a snapshot of this clone knows those inodes too
        // (the guest still holds them) and never resolves them again: a file the host
        // later creates at the same path is another file.
        let gone: std::collections::BTreeMap<u64, Vec<u8>> = self
            .gone
            .iter()
            .map(|e| (*e.key(), e.value().clone()))
            .collect();
        let handle_base = self
            .max_guest_handle
            .load(std::sync::atomic::Ordering::SeqCst)
            .max(self.handle_base);
        table_json(handle_base, &paths, &gone)
    }

    /// Parse a serialized table into its handle base and paths. A table from before the handle base
    /// was recorded is a bare map of paths, and gets LEGACY_HANDLE_BASE.
    fn parse_table(json: &str) -> (u64, std::collections::BTreeMap<u64, Vec<u8>>) {
        let value: serde_json::Value = match serde_json::from_str(json) {
            Ok(value) => value,
            Err(e) => {
                error!(
                    "failed to parse inode table JSON, starting with empty table: {}",
                    e
                );
                return (LEGACY_HANDLE_BASE, std::collections::BTreeMap::new());
            }
        };
        let (handle_base, paths) = match value.get("paths") {
            Some(_) => (
                value
                    .get("handle_base")
                    .and_then(|b| b.as_u64())
                    .unwrap_or(LEGACY_HANDLE_BASE),
                table_paths(&value, "paths", "raw_paths"),
            ),
            None => (
                LEGACY_HANDLE_BASE,
                table_paths(&serde_json::json!({ "paths": value }), "paths", "raw_paths"),
            ),
        };
        if handle_base > MAX_HANDLE_BASE {
            error!(
                handle_base,
                "inode table carries an impossible handle base, starting with empty table"
            );
            return (LEGACY_HANDLE_BASE, std::collections::BTreeMap::new());
        }
        match paths {
            Ok(paths) => (handle_base, paths),
            Err(e) => {
                error!(
                    "failed to parse inode table paths, starting with empty table: {}",
                    e
                );
                (handle_base, std::collections::BTreeMap::new())
            }
        }
    }

    /// The inodes a serialized table records as gone at an earlier restore. None in a
    /// table that has no `gone` field.
    fn parse_gone(json: &str) -> std::collections::BTreeMap<u64, Vec<u8>> {
        serde_json::from_str::<serde_json::Value>(json)
            .ok()
            .and_then(|value| table_paths(&value, "gone", "raw_gone").ok())
            .unwrap_or_default()
    }

    /// Restore a RemapFs from a serialized inode table.
    ///
    /// Walks each path in the table through the inner handler's lookup
    /// to rebuild the stable_ino ↔ inner_ino mappings.
    ///
    /// Paths that no longer exist on the host are skipped (logged as warnings).
    pub fn restore_from_table(inner: T, json: &str) -> Self {
        let (handle_base, table) = Self::parse_table(json);

        let inner_to_stable = DashMap::new();
        let stable_to_inner = DashMap::new();
        let paths = DashMap::new();
        let gone = DashMap::new();
        // Inodes already gone at an earlier restore stay gone, unresolved.
        for (stable_ino, path) in Self::parse_gone(json) {
            gone.insert(stable_ino, path);
        }

        // Root is always mapped
        inner_to_stable.insert(1, 1);
        stable_to_inner.insert(1, 1);
        paths.insert(1, Vec::new());

        // Walk each path to discover inner inodes
        for (stable_ino, path) in &table {
            if path.is_empty() {
                continue; // Root already handled
            }

            // Walk each component through lookup
            let components: Vec<&[u8]> = path.split(|byte| *byte == b'/').collect();
            let mut current_inner = 1u64; // Start from root
            let mut resolved = true;

            for component in &components {
                let req = VolumeRequest::Lookup {
                    parent: current_inner,
                    name: component.to_vec(),
                    uid: 0,
                    gid: 0,
                    pid: 0,
                };
                let resp = inner.handle_request(&req);
                match resp.attr() {
                    Some(attr) => {
                        current_inner = attr.ino;
                    }
                    None => {
                        info!(
                            stable_ino,
                            path = %String::from_utf8_lossy(path),
                            component = %String::from_utf8_lossy(component),
                            "restore: path no longer exists, skipping"
                        );
                        resolved = false;
                        break;
                    }
                }
            }

            if resolved {
                inner_to_stable.insert(current_inner, *stable_ino);
                stable_to_inner.insert(*stable_ino, current_inner);
                paths.insert(*stable_ino, path.clone());
            } else {
                gone.insert(*stable_ino, path.clone());
            }
        }

        info!(
            restored = paths.len(),
            total = table.len(),
            handle_base,
            "RemapFs restored from table"
        );

        Self {
            inner,
            inner_to_stable,
            stable_to_inner,
            paths,
            handle_remap: DashMap::new(),
            rename_lock: std::sync::RwLock::new(()),
            // At least 1, so a restored server always treats the guest's earlier handles as stale.
            handle_base: handle_base.max(1),
            max_guest_handle: std::sync::atomic::AtomicU64::new(0),
            gone,
        }
    }

    /// Get a reference to the inner handler.
    pub fn inner(&self) -> &T {
        &self.inner
    }

    /// Whether `guest_fh` was given to the guest before the restore this server was built from.
    ///
    /// Handle 0 never was: it is the handle of a file the guest opened without asking (the inner
    /// server of a read-only volume answers OPEN with ENOSYS), and this server's own handles start at
    /// `handle_base + 1`.
    fn is_stale_handle(&self, guest_fh: u64) -> bool {
        guest_fh != 0 && self.handle_base > 0 && guest_fh <= self.handle_base
    }

    /// The inner handle for guest handle `guest_fh` on stable inode `stable_ino`.
    ///
    /// A handle issued before the restore is reopened by inode (once, then remembered) rather than
    /// passed on: the inner handle table numbers from 1 again, so the stale number could name another
    /// open file.
    fn inner_handle(&self, guest_fh: u64, stable_ino: Option<u64>, is_dir: bool) -> Option<u64> {
        // Handle 0 is no handle (is_stale_handle) and the inner server serves it by inode. It is
        // passed on as it is: the subtraction below is for handles this server gave out.
        if guest_fh == 0 {
            return Some(0);
        }
        if !self.is_stale_handle(guest_fh) {
            return Some(guest_fh - self.handle_base);
        }
        if let Some(inner_fh) = self.handle_remap.get(&guest_fh) {
            return Some(*inner_fh);
        }
        self.try_reopen_handle(stable_ino?, guest_fh, is_dir)
    }

    /// Give the guest `inner_fh + handle_base` for a handle an open or create returned.
    fn guest_handle_response(&self, mut response: VolumeResponse) -> VolumeResponse {
        let fh = match &mut response {
            VolumeResponse::Opened { fh, .. }
            | VolumeResponse::Openeddir { fh }
            | VolumeResponse::Created { fh, .. } => fh,
            _ => return response,
        };
        // An inner server that opened nothing answers handle 0, which stays 0 (is_stale_handle).
        if *fh == 0 {
            return response;
        }
        // A base above MAX_HANDLE_BASE is refused when the table is read, so this cannot fail for a
        // handle the inner server gives out; if it does, the open fails rather than handing the guest
        // a wrapped number the server would take for a stale handle.
        *fh = match fh.checked_add(self.handle_base) {
            Some(guest_fh) => guest_fh,
            None => {
                error!(
                    fh = *fh,
                    handle_base = self.handle_base,
                    "guest handle would overflow"
                );
                return VolumeResponse::io_error();
            }
        };
        self.max_guest_handle
            .fetch_max(*fh, std::sync::atomic::Ordering::SeqCst);
        response
    }

    /// Lazily reopen a stale file handle after snapshot restore.
    ///
    /// When a clone restores from snapshot, old file handles reference the previous
    /// VolumeServer's handle table (now gone). This method opens the file by inode
    /// on the new server and caches the mapping so subsequent operations on the same
    /// stale handle work without re-opening.
    fn try_reopen_handle(&self, stable_ino: u64, old_fh: u64, is_dir: bool) -> Option<u64> {
        // Check if already remapped (concurrent threads may race here)
        if let Some(new_fh) = self.handle_remap.get(&old_fh) {
            return Some(*new_fh);
        }

        let inner_ino = self.to_inner(stable_ino)?;

        let resp = if is_dir {
            self.inner.handle_request(&VolumeRequest::Opendir {
                ino: inner_ino,
                flags: 0,
                uid: 0,
                gid: 0,
                pid: 0,
            })
        } else {
            // The original open's access mode is not known here, so take the widest the server is
            // allowed: a file it may only read, or only write, still reopens.
            let open = |flags: i32| {
                self.inner.handle_request(&VolumeRequest::Open {
                    ino: inner_ino,
                    flags: flags as u32,
                    uid: 0,
                    gid: 0,
                    pid: 0,
                })
            };
            [libc::O_RDWR, libc::O_RDONLY, libc::O_WRONLY]
                .into_iter()
                .map(open)
                .find(|resp| !resp.is_error())
                .unwrap_or_else(|| open(libc::O_RDONLY))
        };

        let new_fh = match &resp {
            VolumeResponse::Opened { fh, .. } => *fh,
            VolumeResponse::Openeddir { fh } => *fh,
            VolumeResponse::Created { fh, .. } => *fh,
            // An inner server that opens nothing (a read-only volume's) reads by inode with handle
            // 0, so the guest's handle maps to 0. It came from a server that did open files, in a
            // snapshot taken before read-only volumes stopped opening them.
            _ if resp.errno() == Some(libc::ENOSYS) => 0,
            _ => return None,
        };

        // Atomic insert — handles concurrent reopen races.
        // If another thread won the race, release our fd to avoid leaking it.
        use dashmap::mapref::entry::Entry;
        match self.handle_remap.entry(old_fh) {
            Entry::Occupied(e) => {
                // Another thread already reopened this handle — release ours
                let release_req = if is_dir {
                    VolumeRequest::Releasedir {
                        ino: inner_ino,
                        fh: new_fh,
                    }
                } else {
                    VolumeRequest::Release {
                        ino: inner_ino,
                        fh: new_fh,
                    }
                };
                self.inner.handle_request(&release_req);
                Some(*e.get())
            }
            Entry::Vacant(e) => {
                debug!(
                    old_fh,
                    new_fh, stable_ino, inner_ino, is_dir, "reopened stale handle after restore"
                );
                e.insert(new_fh);
                Some(new_fh)
            }
        }
    }
}

impl<T: FilesystemHandler> FilesystemHandler for RemapFs<T> {
    fn handle_request_with_groups(
        &self,
        request: &VolumeRequest,
        supplementary_groups: &[u32],
    ) -> VolumeResponse {
        // Clone and remap request inodes (stable → inner)
        let mut remapped = request.clone();
        if self.remap_request_inodes(&mut remapped).is_none() {
            let stable = LAST_UNKNOWN.with(|c| c.get());
            match self.gone_path(stable) {
                Some(path) => warn!(
                    op = request.op_name(),
                    stable_ino = stable,
                    path = %path,
                    "request on an inode whose path was gone at the restore"
                ),
                None => error!(
                    op = request.op_name(),
                    stable_ino = stable,
                    "unknown inode in request"
                ),
            }
            return VolumeResponse::io_error();
        }

        // A handle from before the restore that is being released: release what it was reopened as.
        if let VolumeRequest::Release { fh, .. } | VolumeRequest::Releasedir { fh, .. } = request {
            if self.is_stale_handle(*fh) {
                if let Some((_, inner_fh)) = self.handle_remap.remove(fh) {
                    let _ = self.inner.handle_request_with_groups(
                        &remapped.with_fh(inner_fh),
                        supplementary_groups,
                    );
                }
                return VolumeResponse::Ok;
            }
        }

        // Guest handles → inner handles, reopening the guest's handles from before the restore.
        if let Some(guest_fh) = request.fh() {
            match self.inner_handle(guest_fh, request.ino(), request.is_dir_handle_op()) {
                Some(inner_fh) => remapped = remapped.with_fh(inner_fh),
                None => return VolumeResponse::error(libc::EBADF),
            }
        }
        if let Some((ino_out, guest_fh)) = request.fh_out() {
            match self.inner_handle(guest_fh, Some(ino_out), false) {
                Some(inner_fh) => remapped = remapped.with_fh_out(inner_fh),
                None => return VolumeResponse::error(libc::EBADF),
            }
        }

        // A rename's host rename and path updates must look like one step to `serialize_table`.
        let _rename_guard = matches!(request, VolumeRequest::Rename { .. })
            .then(|| self.rename_lock.write().unwrap_or_else(|e| e.into_inner()));

        // Delegate to inner handler
        let response = self
            .inner
            .handle_request_with_groups(&remapped, supplementary_groups);
        let response = self.guest_handle_response(response);

        // Remap response inodes (inner → stable) and register new mappings
        // Use ORIGINAL request (stable inodes) for path computation
        self.remap_response(request, response)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A RemapFs over a real PassthroughFs, driven through the volume server's entry point.
    struct Real {
        fs: RemapFs<crate::server::PassthroughFs>,
        uid: u32,
        gid: u32,
    }

    impl Real {
        fn call(&self, req: VolumeRequest) -> VolumeResponse {
            self.fs.handle_request_with_groups(&req, &[])
        }
        fn lookup(&self, name: &str) -> u64 {
            match self.call(VolumeRequest::Lookup {
                parent: 1,
                name: name.as_bytes().to_vec(),
                uid: self.uid,
                gid: self.gid,
                pid: 0,
            }) {
                VolumeResponse::Entry { attr, .. } => attr.ino,
                other => panic!("lookup {name}: {other:?}"),
            }
        }
        fn open(&self, ino: u64) -> u64 {
            match self.call(VolumeRequest::Open {
                ino,
                flags: libc::O_RDONLY as u32,
                uid: self.uid,
                gid: self.gid,
                pid: 0,
            }) {
                VolumeResponse::Opened { fh, .. } => fh,
                other => panic!("open {ino}: {other:?}"),
            }
        }
        fn first_byte(&self, ino: u64, fh: u64) -> Result<u8, VolumeResponse> {
            match self.call(VolumeRequest::Read {
                ino,
                fh,
                offset: 0,
                size: 1,
                uid: self.uid,
                gid: self.gid,
                pid: 0,
            }) {
                VolumeResponse::Data { data } if data.len() == 1 => Ok(data[0]),
                other => Err(other),
            }
        }
    }

    /// A server restored from the table of a plain volume (one served without RemapFs) serves the
    /// inodes and handles the guest got from the source: a directory it holds, a name below it,
    /// and a file it holds open. A file deleted on the host is refused, not served (#1684).
    ///
    /// RED BEFORE THE FIX: a plain volume recorded no table, and a fresh server answered EBADF for
    /// every inode and handle from the source.
    #[test]
    fn a_plain_volume_table_restores_the_guests_inodes_and_handles() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join("sub/held"), b"H").unwrap();
        std::fs::write(dir.path().join("sub/other"), b"O").unwrap();
        std::fs::write(dir.path().join("deleted"), b"D").unwrap();
        let uid = nix::unistd::Uid::effective().as_raw();
        let gid = nix::unistd::Gid::effective().as_raw();
        let lookup = |fs: &dyn FilesystemHandler, parent: u64, name: &str| {
            fs.handle_request_with_groups(
                &VolumeRequest::Lookup {
                    parent,
                    name: name.as_bytes().to_vec(),
                    uid,
                    gid,
                    pid: 0,
                },
                &[],
            )
        };
        let read = |fs: &dyn FilesystemHandler, ino: u64, fh: u64| {
            fs.handle_request_with_groups(
                &VolumeRequest::Read {
                    ino,
                    fh,
                    offset: 0,
                    size: 1,
                    uid,
                    gid,
                    pid: 0,
                },
                &[],
            )
        };

        let source = crate::server::PassthroughFs::for_volume(dir.path(), false);
        let sub = lookup(&source, 1, "sub").attr().unwrap().ino;
        let held = lookup(&source, sub, "held").attr().unwrap().ino;
        let deleted = lookup(&source, 1, "deleted").attr().unwrap().ino;
        let held_fh = match source.handle_request_with_groups(
            &VolumeRequest::Open {
                ino: held,
                flags: libc::O_RDONLY as u32,
                uid,
                gid,
                pid: 0,
            },
            &[],
        ) {
            VolumeResponse::Opened { fh, .. } => fh,
            other => panic!("open: {other:?}"),
        };
        std::fs::remove_file(dir.path().join("deleted")).unwrap();
        let table = source.inode_table(source.capture_inodes());

        let clone = RemapFs::restore_from_table(
            crate::server::PassthroughFs::for_volume(dir.path(), false),
            &table,
        );
        let below = lookup(&clone, sub, "other");
        assert!(
            below.attr().is_some(),
            "lookup below a held directory: {below:?}"
        );
        assert_eq!(
            read(&clone, held, held_fh),
            VolumeResponse::Data {
                data: b"H".to_vec()
            },
            "a read through the held handle {held_fh}"
        );
        let refused =
            clone.handle_request_with_groups(&VolumeRequest::Getattr { ino: deleted }, &[]);
        assert!(
            refused.errno().is_some(),
            "a file deleted before the restore is refused, got {refused:?}"
        );
    }

    /// A plain volume's table names an inode the guest forgot after the capture: the capture is
    /// what the paused guest held, and a resumed guest forgets files at once (#1684).
    ///
    /// RED BEFORE THE FIX: the table listed the inodes held when it was read, after the resume,
    /// and the clone's server answered "unknown inode" for the forgotten one.
    #[test]
    fn a_plain_volume_table_keeps_an_inode_forgotten_after_the_capture() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("held"), b"H").unwrap();
        let uid = nix::unistd::Uid::effective().as_raw();
        let gid = nix::unistd::Gid::effective().as_raw();
        let source = crate::server::PassthroughFs::for_volume(dir.path(), false);
        let held = source
            .handle_request_with_groups(
                &VolumeRequest::Lookup {
                    parent: 1,
                    name: b"held".to_vec(),
                    uid,
                    gid,
                    pid: 0,
                },
                &[],
            )
            .attr()
            .unwrap()
            .ino;
        let captured = source.capture_inodes();
        source.handle_request_with_groups(
            &VolumeRequest::Forget {
                ino: held,
                nlookup: 1,
            },
            &[],
        );
        let table = source.inode_table(captured);

        let clone = RemapFs::restore_from_table(
            crate::server::PassthroughFs::for_volume(dir.path(), false),
            &table,
        );
        let attr = clone.handle_request_with_groups(&VolumeRequest::Getattr { ino: held }, &[]);
        assert!(
            attr.attr().is_some(),
            "getattr of the forgotten inode: {attr:?}, table {table}"
        );
    }

    /// A held file whose directory the host covers with a mount keeps reporting its old path,
    /// without " (deleted)", and that path now leads to the covering file. The table must record
    /// the inode as gone, so a restore refuses it instead of serving the other file. Mounting
    /// needs a mount namespace, so the test runs itself again under `unshare`, as root of a new
    /// user namespace.
    ///
    /// RED BEFORE THE FIX: a table that checked only paths ending in " (deleted)" named the held
    /// inode by "sub/file", and the clone answered it with the covering file's attributes.
    #[test]
    fn a_held_file_under_a_covering_mount_is_not_restored_as_the_covering_file() {
        const INNER: &str = "FUSE_PIPE_TEST_IN_MOUNT_NAMESPACE";
        const NAME: &str =
            "server::remap::tests::a_held_file_under_a_covering_mount_is_not_restored_as_the_covering_file";
        if std::env::var_os(INNER).is_none() {
            let status = std::process::Command::new("unshare")
                .args([
                    "--user",
                    "--map-root-user",
                    "--mount",
                    "--propagation",
                    "private",
                    "--",
                ])
                .arg(std::env::current_exe().unwrap())
                .args(["--exact", NAME, "--nocapture", "--test-threads", "1"])
                .env(INNER, "1")
                .status()
                .expect("BLOCKED: could not run unshare");
            assert!(
                status.success(),
                "the test failed in its mount namespace: {status}"
            );
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let cover = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join("sub/file"), b"held").unwrap();
        std::fs::write(cover.path().join("file"), b"the covering file").unwrap();
        let uid = nix::unistd::Uid::effective().as_raw();
        let gid = nix::unistd::Gid::effective().as_raw();
        let source = crate::server::PassthroughFs::for_volume(dir.path(), false);
        let lookup = |parent: u64, name: &str| {
            source
                .handle_request_with_groups(
                    &VolumeRequest::Lookup {
                        parent,
                        name: name.as_bytes().to_vec(),
                        uid,
                        gid,
                        pid: 0,
                    },
                    &[],
                )
                .attr()
                .unwrap()
                .ino
        };
        let sub = lookup(1, "sub");
        let held = lookup(sub, "file");

        let target =
            std::ffi::CString::new(dir.path().join("sub").as_os_str().as_encoded_bytes()).unwrap();
        let from = std::ffi::CString::new(cover.path().as_os_str().as_encoded_bytes()).unwrap();
        // Safe: both are NUL-terminated paths; the other arguments are null or flags.
        let mounted = unsafe {
            libc::mount(
                from.as_ptr(),
                target.as_ptr(),
                std::ptr::null(),
                libc::MS_BIND,
                std::ptr::null(),
            )
        };
        assert_eq!(
            mounted,
            0,
            "bind mount: {}",
            std::io::Error::last_os_error()
        );

        let table = source.inode_table(source.capture_inodes());
        let clone = RemapFs::restore_from_table(
            crate::server::PassthroughFs::for_volume(dir.path(), false),
            &table,
        );
        let attr = clone.handle_request_with_groups(&VolumeRequest::Getattr { ino: held }, &[]);
        assert!(
            attr.attr().is_none(),
            "the held inode is served from the file that covers its path: {attr:?}; table {table}"
        );
    }

    /// The path the kernel reports for a held file whose name was removed, while another link
    /// keeps it, is "<name> (deleted)", which another file may have. The table must not send
    /// the guest's inode to that file (#1684).
    ///
    /// RED BEFORE THE FIX: the table recorded "held (deleted)" as the held inode's path, and the
    /// clone answered the guest's inode with the other file's attributes.
    #[test]
    fn a_removed_link_is_not_restored_as_the_file_that_took_its_reported_name() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("held"), b"H").unwrap();
        let uid = nix::unistd::Uid::effective().as_raw();
        let gid = nix::unistd::Gid::effective().as_raw();
        let source = crate::server::PassthroughFs::for_volume(dir.path(), false);
        let held = source
            .handle_request_with_groups(
                &VolumeRequest::Lookup {
                    parent: 1,
                    name: b"held".to_vec(),
                    uid,
                    gid,
                    pid: 0,
                },
                &[],
            )
            .attr()
            .unwrap()
            .ino;
        std::fs::hard_link(dir.path().join("held"), dir.path().join("alias")).unwrap();
        std::fs::remove_file(dir.path().join("held")).unwrap();
        std::fs::write(dir.path().join("held (deleted)"), b"O").unwrap();
        let table = source.inode_table(source.capture_inodes());

        let clone = RemapFs::restore_from_table(
            crate::server::PassthroughFs::for_volume(dir.path(), false),
            &table,
        );
        let attr = clone.handle_request_with_groups(&VolumeRequest::Getattr { ino: held }, &[]);
        assert!(
            attr.errno().is_some(),
            "the held inode is served from another file: {attr:?}; table {table}"
        );
    }

    /// A held file whose name is not UTF-8 resolves in a restored server, from a plain volume's
    /// table and from a portable one's (#1789). Linux names are bytes.
    ///
    /// RED BEFORE THE FIX: the plain table recorded the inode as gone (its path had no UTF-8
    /// form), and the portable one stored the name with U+FFFD in place of the byte, which named
    /// nothing at the restore; either way the clone refused the guest's inode.
    #[test]
    fn a_held_name_that_is_not_utf8_survives_the_table() {
        use std::os::unix::ffi::OsStrExt;
        let name: &[u8] = b"caf\xe9";
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(std::ffi::OsStr::from_bytes(name)), b"N").unwrap();
        let uid = nix::unistd::Uid::effective().as_raw();
        let gid = nix::unistd::Gid::effective().as_raw();
        let lookup = |fs: &dyn FilesystemHandler| {
            fs.handle_request_with_groups(
                &VolumeRequest::Lookup {
                    parent: 1,
                    name: name.to_vec(),
                    uid,
                    gid,
                    pid: 0,
                },
                &[],
            )
            .attr()
            .unwrap()
            .ino
        };

        let plain = crate::server::PassthroughFs::for_volume(dir.path(), false);
        let plain_ino = lookup(&plain);
        let portable = RemapFs::new(crate::server::PassthroughFs::for_volume(dir.path(), false));
        let portable_ino = lookup(&portable);
        for (kind, table, ino) in [
            (
                "plain",
                plain.inode_table(plain.capture_inodes()),
                plain_ino,
            ),
            ("portable", portable.serialize_table(), portable_ino),
        ] {
            let clone = RemapFs::restore_from_table(
                crate::server::PassthroughFs::for_volume(dir.path(), false),
                &table,
            );
            let attr = clone.handle_request_with_groups(&VolumeRequest::Getattr { ino }, &[]);
            assert!(
                attr.attr().is_some(),
                "{kind}: the held inode is refused after the restore: {attr:?}; table {table}"
            );
        }
    }

    /// A plain volume's table read on several threads names every held inode, as on one.
    #[test]
    fn a_plain_volume_table_read_on_threads_names_every_held_inode() {
        let dir = tempfile::tempdir().unwrap();
        let uid = nix::unistd::Uid::effective().as_raw();
        let gid = nix::unistd::Gid::effective().as_raw();
        let source = crate::server::PassthroughFs::for_volume(dir.path(), false);
        let mut held = Vec::new();
        for i in 0..40 {
            let name = format!("f{i}");
            std::fs::write(dir.path().join(&name), b"x").unwrap();
            let entry = source.handle_request_with_groups(
                &VolumeRequest::Lookup {
                    parent: 1,
                    name: name.into_bytes(),
                    uid,
                    gid,
                    pid: 0,
                },
                &[],
            );
            held.push(entry.attr().unwrap().ino);
        }
        let on_threads = source.inode_table_in_chunks(source.capture_inodes(), 2);
        let on_one = source.inode_table_in_chunks(source.capture_inodes(), usize::MAX);
        assert_eq!(on_threads, on_one);
        let clone = RemapFs::restore_from_table(
            crate::server::PassthroughFs::for_volume(dir.path(), false),
            &on_threads,
        );
        for ino in held {
            let attr = clone.handle_request_with_groups(&VolumeRequest::Getattr { ino }, &[]);
            assert!(
                attr.attr().is_some(),
                "inode {ino} is missing: {on_threads}"
            );
        }
    }

    /// A table read whose worker threads cannot start reads their chunks on the calling thread.
    /// The address-space limit is set just above what the process maps, so a thread's stack
    /// cannot be mapped, as root too.
    ///
    /// RED BEFORE THE FIX: `scope.spawn` panicked, so the table server dropped its connection and
    /// the snapshot failed although one thread could read the table (review of #1792).
    #[test]
    fn a_table_read_whose_threads_cannot_start_names_every_held_inode() {
        let dir = tempfile::tempdir().unwrap();
        let uid = nix::unistd::Uid::effective().as_raw();
        let gid = nix::unistd::Gid::effective().as_raw();
        let source = crate::server::PassthroughFs::for_volume(dir.path(), false);
        for i in 0..40 {
            let name = format!("f{i}");
            std::fs::write(dir.path().join(&name), b"x").unwrap();
            let entry = source.handle_request_with_groups(
                &VolumeRequest::Lookup {
                    parent: 1,
                    name: name.into_bytes(),
                    uid,
                    gid,
                    pid: 0,
                },
                &[],
            );
            assert!(entry.attr().is_some());
        }
        let on_one = source.inode_table_in_chunks(source.capture_inodes(), usize::MAX);
        let captured = source.capture_inodes();
        let mapped: u64 = std::fs::read_to_string("/proc/self/status")
            .unwrap()
            .lines()
            .find_map(|line| line.strip_prefix("VmSize:"))
            .and_then(|kb| kb.trim().trim_end_matches("kB").trim().parse().ok())
            .unwrap();
        let mut before = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: getrlimit and setrlimit only touch the struct given.
        assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_AS, &mut before) }, 0);
        let tight = libc::rlimit {
            rlim_cur: (mapped + 512) * 1024,
            rlim_max: before.rlim_max,
        };
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_AS, &tight) }, 0);
        let spawned = std::thread::Builder::new().spawn(|| ()).map(|t| t.join());
        let on_threads = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            source.inode_table_in_chunks(captured, 2)
        }));
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_AS, &before) }, 0);
        assert!(spawned.is_err(), "the limit did not stop a thread starting");
        assert_eq!(on_threads.expect("the table read panicked"), on_one);
    }

    /// A restored server of a read-only volume reads with file handle 0. Its inner server answers
    /// OPEN with ENOSYS (zero-message open), so the guest kernel opens nothing and reads with handle
    /// 0; that is no handle at all, not one from before the snapshot to reopen. FLUSH with handle 0
    /// gets the inner server's ENOSYS, the reply that makes the kernel stop sending it.
    ///
    /// RED BEFORE THE FIX: a restored RemapFs took handle 0 for a stale handle, tried to reopen it,
    /// got ENOSYS and answered EBADF, so every read in a restored clone failed.
    #[test]
    fn a_restored_read_only_volume_reads_with_handle_zero() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("held"), b"A").unwrap();
        let uid = nix::unistd::Uid::effective().as_raw();
        let gid = nix::unistd::Gid::effective().as_raw();
        let source = Real {
            fs: RemapFs::new(crate::server::PassthroughFs::for_volume(dir.path(), true)),
            uid,
            gid,
        };
        let held = source.lookup("held");
        assert_eq!(source.first_byte(held, 0), Ok(b'A'), "the source server");
        let table = source.fs.serialize_table();

        let clone = Real {
            fs: RemapFs::restore_from_table(
                crate::server::PassthroughFs::for_volume(dir.path(), true),
                &table,
            ),
            uid,
            gid,
        };
        assert_eq!(clone.first_byte(held, 0), Ok(b'A'), "the restored server");
        let flushed = clone.call(VolumeRequest::Flush { ino: held, fh: 0 });
        assert_eq!(
            flushed.errno(),
            Some(libc::ENOSYS),
            "flush on the restored server: {flushed:?}"
        );
    }

    /// A handle the guest got from a server that opened files, restored onto a read-only volume's
    /// server that opens nothing, still reads. fcvm reuses a cached startup snapshot whenever its
    /// key matches, so a snapshot taken before read-only volumes stopped opening files can be
    /// restored onto the new server without anyone asking for it.
    ///
    /// RED BEFORE THE FIX: the reopen of the guest's handle got ENOSYS from every OPEN, so the read
    /// got EBADF.
    #[test]
    fn a_handle_from_a_server_that_opened_files_still_reads_after_a_read_only_restore() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("held"), b"A").unwrap();
        let uid = nix::unistd::Uid::effective().as_raw();
        let gid = nix::unistd::Gid::effective().as_raw();
        let source = Real {
            fs: RemapFs::new(crate::server::PassthroughFs::for_volume(dir.path(), false)),
            uid,
            gid,
        };
        let held = source.lookup("held");
        let held_fh = source.open(held);
        assert_ne!(held_fh, 0, "the source server opens files");
        let table = source.fs.serialize_table();

        let clone = Real {
            fs: RemapFs::restore_from_table(
                crate::server::PassthroughFs::for_volume(dir.path(), true),
                &table,
            ),
            uid,
            gid,
        };
        assert_eq!(
            clone.first_byte(held, held_fh),
            Ok(b'A'),
            "a read through handle {held_fh} on the restored read-only server"
        );
    }

    /// On a restored server of a read-only volume, handle 0 (what its inner server hands out, as it
    /// opens nothing) still passes the handle remapping as "no handle", not as a handle from before
    /// the restore: a WRITE through it reaches the inner server and is refused there with EROFS,
    /// like the CREATE before it, and the host directory is unchanged (#1042). A guest that remounts
    /// the volume read-write can no longer create or write files.
    ///
    /// RED BEFORE THE FIX: the restored server added its handle base to the 0, so the guest held a
    /// number the server took for a handle from before the restore, and the WRITE got EBADF from
    /// the remapping instead of reaching the server.
    #[test]
    fn a_restored_read_only_volume_passes_handle_zero_to_its_server() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("kept.txt"), b"A").unwrap();
        let uid = nix::unistd::Uid::effective().as_raw();
        let gid = nix::unistd::Gid::effective().as_raw();
        let source = Real {
            fs: RemapFs::new(crate::server::PassthroughFs::for_volume(dir.path(), true)),
            uid,
            gid,
        };
        let table = source.fs.serialize_table();
        let clone = Real {
            fs: RemapFs::restore_from_table(
                crate::server::PassthroughFs::for_volume(dir.path(), true),
                &table,
            ),
            uid,
            gid,
        };
        let created = clone.call(VolumeRequest::Create {
            parent: 1,
            name: b"made".to_vec(),
            mode: 0o644,
            flags: (libc::O_RDWR | libc::O_CREAT) as u32,
            uid,
            gid,
            pid: 0,
        });
        assert_eq!(
            created.errno(),
            Some(libc::EROFS),
            "create on the restored read-only server: {created:?}"
        );
        let ino = clone.lookup("kept.txt");
        let written = clone.call(VolumeRequest::Write {
            ino,
            fh: 0,
            offset: 0,
            data: b"Z".to_vec(),
            uid,
            gid,
            pid: 0,
        });
        assert_eq!(
            written.errno(),
            Some(libc::EROFS),
            "write through handle 0 on the restored read-only server: {written:?}"
        );
        assert!(!dir.path().join("made").exists());
        assert_eq!(std::fs::read(dir.path().join("kept.txt")).unwrap(), b"A");
    }

    /// A restored server whose inner server answers a CREATE with handle 0 (it opened nothing)
    /// gives the guest handle 0, and passes 0 back to the inner server for a WRITE through it.
    /// A handle base added to the 0 would have the guest hold a number the server takes for a
    /// handle from before the restore. The inner server here is a stand-in, because a read-only
    /// volume's real one now refuses the CREATE.
    #[test]
    fn a_restored_server_keeps_handle_zero_both_ways() {
        struct Recorder {
            write_fh: Mutex<Option<u64>>,
        }
        impl FilesystemHandler for Recorder {
            fn handle_request_with_groups(
                &self,
                request: &VolumeRequest,
                _groups: &[u32],
            ) -> VolumeResponse {
                match request {
                    VolumeRequest::Create { .. } => VolumeResponse::Created {
                        attr: make_attr(77),
                        generation: 0,
                        ttl_secs: 1,
                        fh: 0,
                        flags: 0,
                    },
                    VolumeRequest::Write { fh, data, .. } => {
                        *self.write_fh.lock().unwrap() = Some(*fh);
                        VolumeResponse::Written {
                            size: data.len() as u64,
                        }
                    }
                    _ => VolumeResponse::Ok,
                }
            }
        }
        let fs = RemapFs::restore_from_table(
            Recorder {
                write_fh: Mutex::new(None),
            },
            r#"{"handle_base":1000,"paths":{"1":""}}"#,
        );
        let created = fs.handle_request_with_groups(
            &VolumeRequest::Create {
                parent: 1,
                name: b"made".to_vec(),
                mode: 0o644,
                flags: (libc::O_RDWR | libc::O_CREAT) as u32,
                uid: 0,
                gid: 0,
                pid: 0,
            },
            &[],
        );
        let (ino, fh) = match created {
            VolumeResponse::Created { attr, fh, .. } => (attr.ino, fh),
            other => panic!("create: {other:?}"),
        };
        assert_eq!(
            fh, 0,
            "the handle the guest got for a file the inner server did not open"
        );
        let written = fs.handle_request_with_groups(
            &VolumeRequest::Write {
                ino,
                fh,
                offset: 0,
                data: b"Z".to_vec(),
                uid: 0,
                gid: 0,
                pid: 0,
            },
            &[],
        );
        assert!(
            matches!(written, VolumeResponse::Written { size: 1 }),
            "write: {written:?}"
        );
        assert_eq!(
            *fs.inner.write_fh.lock().unwrap(),
            Some(0),
            "the handle the inner server got"
        );
    }

    /// A table written before the handle base was recorded, a bare map of paths, still restores its
    /// paths, and its handles are treated as stale up to LEGACY_HANDLE_BASE.
    #[test]
    fn a_table_without_a_handle_base_still_restores() {
        let (base, paths) = RemapFs::<MockFs>::parse_table(r#"{"1":"","42":"data.txt"}"#);
        assert_eq!(base, LEGACY_HANDLE_BASE);
        assert_eq!(
            paths.get(&42).map(Vec::as_slice),
            Some(b"data.txt".as_slice())
        );
        let (base, paths) =
            RemapFs::<MockFs>::parse_table(r#"{"handle_base":7,"paths":{"42":"data.txt"}}"#);
        assert_eq!(base, 7);
        assert_eq!(
            paths.get(&42).map(Vec::as_slice),
            Some(b"data.txt".as_slice())
        );
    }

    /// A handle base comes from a table on disk, so a corrupt one can hold any number. Adding a base
    /// near u64::MAX to a new handle would wrap it to a number at or below the base, and the server
    /// would then treat the guest's new handle as stale. Such a table is refused like any malformed
    /// one, and a handle that would still wrap fails the open instead.
    #[test]
    fn a_handle_base_that_could_wrap_a_handle_is_refused() {
        let (base, paths) = RemapFs::<MockFs>::parse_table(&format!(
            r#"{{"handle_base":{},"paths":{{"42":"data.txt"}}}}"#,
            u64::MAX - 1
        ));
        assert_eq!(base, LEGACY_HANDLE_BASE);
        assert!(
            paths.is_empty(),
            "a table with an impossible base kept its paths: {paths:?}"
        );

        let mut remap = RemapFs::new(MockFs::new());
        remap.handle_base = u64::MAX - 1;
        remap
            .inner
            .set_response(VolumeResponse::Opened { fh: 5, flags: 0 });
        let response = remap.handle_request_with_groups(
            &VolumeRequest::Open {
                ino: 1,
                flags: 0,
                uid: 0,
                gid: 0,
                pid: 0,
            },
            &[],
        );
        assert!(
            !matches!(response, VolumeResponse::Opened { .. }),
            "an open whose handle wrapped succeeded: {response:?}"
        );
    }

    /// A handle from before the restore on a file the server may only read still reads: the reopen
    /// does not insist on read-write access.
    #[test]
    fn a_restored_handle_on_a_read_only_file_reopens() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ro");
        std::fs::write(&path, b"R").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
        let uid = nix::unistd::Uid::effective().as_raw();
        let gid = nix::unistd::Gid::effective().as_raw();
        if uid == 0 {
            eprintln!("root ignores file modes, so this case cannot be exercised as root");
            return;
        }
        let source = Real {
            fs: RemapFs::new(crate::server::PassthroughFs::for_volume(dir.path(), false)),
            uid,
            gid,
        };
        let ino = source.lookup("ro");
        let fh = source.open(ino);
        let table = source.fs.serialize_table();
        let clone = Real {
            fs: RemapFs::restore_from_table(
                crate::server::PassthroughFs::for_volume(dir.path(), false),
                &table,
            ),
            uid,
            gid,
        };
        assert_eq!(clone.first_byte(ino, fh), Ok(b'R'));
    }

    /// A path the host renamed or removed while no server ran is recorded as gone at the
    /// restore, and a request on its inode is refused (#1009: the fuzz gym needs to tell
    /// these from inodes the table never had, which are bug 1's signature).
    #[test]
    fn a_path_gone_at_the_restore_is_recorded_and_refused() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("moved"), b"M").unwrap();
        std::fs::write(dir.path().join("kept"), b"K").unwrap();
        let uid = nix::unistd::Uid::effective().as_raw();
        let gid = nix::unistd::Gid::effective().as_raw();
        let source = Real {
            fs: RemapFs::new(crate::server::PassthroughFs::for_volume(dir.path(), false)),
            uid,
            gid,
        };
        let moved = source.lookup("moved");
        let kept = source.lookup("kept");
        let table = source.fs.serialize_table();
        std::fs::rename(dir.path().join("moved"), dir.path().join("elsewhere")).unwrap();
        let clone = Real {
            fs: RemapFs::restore_from_table(
                crate::server::PassthroughFs::for_volume(dir.path(), false),
                &table,
            ),
            uid,
            gid,
        };
        assert_eq!(clone.fs.gone_path(moved).as_deref(), Some("moved"));
        assert_eq!(clone.fs.gone_path(kept), None);
        let open = |ino| {
            clone.call(VolumeRequest::Open {
                ino,
                flags: libc::O_RDONLY as u32,
                uid,
                gid,
                pid: 0,
            })
        };
        assert!(open(moved).is_error());
        let fh = match open(kept) {
            VolumeResponse::Opened { fh, .. } => fh,
            other => panic!("open kept: {other:?}"),
        };
        assert_eq!(clone.first_byte(kept, fh), Ok(b'K'));
        // A snapshot of the clone still knows the gone inode (the gym's clone of a clone
        // logged `unknown inode in request` for it).
        let again = RemapFs::restore_from_table(
            crate::server::PassthroughFs::for_volume(dir.path(), false),
            &clone.fs.serialize_table(),
        );
        assert_eq!(again.gone_path(moved).as_deref(), Some("moved"));
    }

    /// A path gone at one restore and recreated by the host before the next stays gone
    /// for its old inode: the new file is another file, and a handle the guest held on
    /// the old one must not read or write it.
    #[test]
    fn a_recreated_path_does_not_revive_an_inode_gone_at_an_earlier_restore() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("moved"), b"M").unwrap();
        let uid = nix::unistd::Uid::effective().as_raw();
        let gid = nix::unistd::Gid::effective().as_raw();
        let source = Real {
            fs: RemapFs::new(crate::server::PassthroughFs::for_volume(dir.path(), false)),
            uid,
            gid,
        };
        let moved = source.lookup("moved");
        let table = source.fs.serialize_table();
        std::fs::remove_file(dir.path().join("moved")).unwrap();
        let clone = RemapFs::restore_from_table(
            crate::server::PassthroughFs::for_volume(dir.path(), false),
            &table,
        );
        let table = clone.serialize_table();
        std::fs::write(dir.path().join("moved"), b"N").unwrap();
        let again = Real {
            fs: RemapFs::restore_from_table(
                crate::server::PassthroughFs::for_volume(dir.path(), false),
                &table,
            ),
            uid,
            gid,
        };
        assert_eq!(again.fs.gone_path(moved).as_deref(), Some("moved"));
        // The guest looks the new file up: it gets an inode of its own.
        assert_ne!(
            again.lookup("moved"),
            moved,
            "the new file took the gone inode"
        );
        let opened = again.call(VolumeRequest::Open {
            ino: moved,
            flags: libc::O_RDONLY as u32,
            uid,
            gid,
            pid: 0,
        });
        assert!(
            opened.is_error(),
            "the old inode reached the new file: {opened:?}"
        );
    }

    /// Handles the guest held before a restore and handles the clone opens after it never share a
    /// number, so each keeps reading its own file.
    #[test]
    fn restored_handles_do_not_collide_with_new_ones() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("held"), b"A").unwrap();
        std::fs::write(dir.path().join("other"), b"B").unwrap();
        let uid = nix::unistd::Uid::effective().as_raw();
        let gid = nix::unistd::Gid::effective().as_raw();

        let source = Real {
            fs: RemapFs::new(crate::server::PassthroughFs::for_volume(dir.path(), false)),
            uid,
            gid,
        };
        let held = source.lookup("held");
        let other = source.lookup("other");
        // Burn handle numbers, so the held handle's number is one the clone will hand out again.
        for _ in 0..5 {
            let fh = source.open(other);
            source.call(VolumeRequest::Release { ino: other, fh });
        }
        let held_fh = source.open(held);
        assert_eq!(source.first_byte(held, held_fh), Ok(b'A'));
        let table = source.fs.serialize_table();

        let clone = Real {
            fs: RemapFs::restore_from_table(
                crate::server::PassthroughFs::for_volume(dir.path(), false),
                &table,
            ),
            uid,
            gid,
        };
        // The guest reads through its pre-snapshot handle first, as a running reader does.
        assert_eq!(clone.first_byte(held, held_fh), Ok(b'A'));
        let new_fhs: Vec<u64> = (0..8).map(|_| clone.open(other)).collect();
        for fh in &new_fhs {
            assert_ne!(
                *fh, held_fh,
                "a new handle reused the number the guest holds from before the snapshot"
            );
            assert_eq!(
                clone.first_byte(other, *fh),
                Ok(b'B'),
                "new handle {fh} (held handle {held_fh})"
            );
        }
        assert_eq!(clone.first_byte(held, held_fh), Ok(b'A'));
    }
    use crate::protocol::{DirEntry, DirEntryPlus, FileAttr};
    use std::sync::Mutex;

    /// Mock handler that records requests and returns configurable responses.
    struct MockFs {
        next_response: Mutex<Option<VolumeResponse>>,
    }

    impl MockFs {
        fn new() -> Self {
            Self {
                next_response: Mutex::new(None),
            }
        }

        fn set_response(&self, resp: VolumeResponse) {
            *self.next_response.lock().unwrap() = Some(resp);
        }
    }

    impl FilesystemHandler for MockFs {
        fn handle_request_with_groups(
            &self,
            _request: &VolumeRequest,
            _groups: &[u32],
        ) -> VolumeResponse {
            self.next_response
                .lock()
                .unwrap()
                .take()
                .unwrap_or(VolumeResponse::Ok)
        }
    }

    fn make_attr(ino: u64) -> FileAttr {
        FileAttr {
            ino,
            size: 100,
            blocks: 1,
            atime_secs: 0,
            atime_nsecs: 0,
            mtime_secs: 0,
            mtime_nsecs: 0,
            ctime_secs: 0,
            ctime_nsecs: 0,
            mode: libc::S_IFREG | 0o644,
            nlink: 1,
            uid: 1000,
            gid: 1000,
            rdev: 0,
            blksize: 4096,
        }
    }

    #[test]
    fn test_path_hash_deterministic() {
        assert_eq!(
            RemapFs::<MockFs>::path_hash("foo"),
            RemapFs::<MockFs>::path_hash("foo")
        );
        assert_ne!(
            RemapFs::<MockFs>::path_hash("foo"),
            RemapFs::<MockFs>::path_hash("bar")
        );
    }

    #[test]
    fn test_path_hash_avoids_reserved() {
        // Empty string and all inputs should return >= 2
        let h = RemapFs::<MockFs>::path_hash("");
        assert!(h >= 2);
    }

    #[test]
    fn test_basic_lookup_remapping() {
        let mock = MockFs::new();
        let remap = RemapFs::new(mock);

        // Inner handler returns entry with inner_ino=500
        remap.inner.set_response(VolumeResponse::Entry {
            attr: make_attr(500),
            generation: 0,
            ttl_secs: 1,
        });

        let req = VolumeRequest::Lookup {
            parent: 1, // root (stable)
            name: b"hello.txt".to_vec(),
            uid: 1000,
            gid: 1000,
            pid: 1,
        };

        let resp = remap.handle_request_with_groups(&req, &[]);

        // Response should have stable inode (hash of "hello.txt"), not 500
        match resp {
            VolumeResponse::Entry { attr, .. } => {
                assert_ne!(attr.ino, 500, "should not expose inner inode");
                assert_eq!(attr.ino, RemapFs::<MockFs>::path_hash("hello.txt"));
            }
            other => panic!("unexpected response: {:?}", other),
        }
    }

    #[test]
    fn test_consistent_inode_across_lookups() {
        let mock = MockFs::new();
        let remap = RemapFs::new(mock);

        // First lookup
        remap.inner.set_response(VolumeResponse::Entry {
            attr: make_attr(500),
            generation: 0,
            ttl_secs: 1,
        });
        let req = VolumeRequest::Lookup {
            parent: 1,
            name: b"file.txt".to_vec(),
            uid: 0,
            gid: 0,
            pid: 0,
        };
        let resp1 = remap.handle_request_with_groups(&req, &[]);
        let ino1 = resp1.attr().unwrap().ino;

        // Second lookup (same inner_ino)
        remap.inner.set_response(VolumeResponse::Entry {
            attr: make_attr(500),
            generation: 0,
            ttl_secs: 1,
        });
        let resp2 = remap.handle_request_with_groups(&req, &[]);
        let ino2 = resp2.attr().unwrap().ino;

        assert_eq!(ino1, ino2, "same file should always get same stable inode");
    }

    #[test]
    fn test_hard_link_same_inode() {
        let mock = MockFs::new();
        let remap = RemapFs::new(mock);

        // Lookup "file_a" → inner_ino 42
        remap.inner.set_response(VolumeResponse::Entry {
            attr: make_attr(42),
            generation: 0,
            ttl_secs: 1,
        });
        let req_a = VolumeRequest::Lookup {
            parent: 1,
            name: b"file_a".to_vec(),
            uid: 0,
            gid: 0,
            pid: 0,
        };
        let resp_a = remap.handle_request_with_groups(&req_a, &[]);
        let stable_a = resp_a.attr().unwrap().ino;

        // Lookup "file_b" → same inner_ino 42 (hard link)
        remap.inner.set_response(VolumeResponse::Entry {
            attr: make_attr(42),
            generation: 0,
            ttl_secs: 1,
        });
        let req_b = VolumeRequest::Lookup {
            parent: 1,
            name: b"file_b".to_vec(),
            uid: 0,
            gid: 0,
            pid: 0,
        };
        let resp_b = remap.handle_request_with_groups(&req_b, &[]);
        let stable_b = resp_b.attr().unwrap().ino;

        assert_eq!(
            stable_a, stable_b,
            "hard links must share the same stable inode"
        );
    }

    #[test]
    fn test_getattr_remaps_response() {
        let mock = MockFs::new();
        let remap = RemapFs::new(mock);

        // First, register the inode via lookup
        remap.inner.set_response(VolumeResponse::Entry {
            attr: make_attr(200),
            generation: 0,
            ttl_secs: 1,
        });
        let lookup = VolumeRequest::Lookup {
            parent: 1,
            name: b"test".to_vec(),
            uid: 0,
            gid: 0,
            pid: 0,
        };
        let resp = remap.handle_request_with_groups(&lookup, &[]);
        let stable_ino = resp.attr().unwrap().ino;

        // Now getattr with stable inode
        remap.inner.set_response(VolumeResponse::Attr {
            attr: make_attr(200), // inner handler returns inner ino
            ttl_secs: 1,
        });
        let getattr = VolumeRequest::Getattr { ino: stable_ino };
        let resp = remap.handle_request_with_groups(&getattr, &[]);

        match resp {
            VolumeResponse::Attr { attr, .. } => {
                assert_eq!(attr.ino, stable_ino, "getattr should return stable inode");
            }
            other => panic!("unexpected: {:?}", other),
        }
    }

    #[test]
    fn test_readdir_remaps_known_entries() {
        let mock = MockFs::new();
        let remap = RemapFs::new(mock);

        // Register "file1" via lookup (inner_ino=10)
        remap.inner.set_response(VolumeResponse::Entry {
            attr: make_attr(10),
            generation: 0,
            ttl_secs: 1,
        });
        let lookup = VolumeRequest::Lookup {
            parent: 1,
            name: b"file1".to_vec(),
            uid: 0,
            gid: 0,
            pid: 0,
        };
        let resp = remap.handle_request_with_groups(&lookup, &[]);
        let stable_file1 = resp.attr().unwrap().ino;

        // Readdir on root
        remap.inner.set_response(VolumeResponse::DirEntries {
            entries: vec![
                DirEntry::dot(1),                           // inner root ino
                DirEntry::dotdot(1),                        // inner root parent
                DirEntry::new(10, 3, b"file1".to_vec(), 8), // inner_ino=10
                DirEntry::new(20, 4, b"file2".to_vec(), 8), // inner_ino=20, unknown
            ],
        });
        let readdir = VolumeRequest::Readdir {
            ino: 1, // root (stable = 1 = inner)
            fh: 0,
            offset: 0,
            uid: 0,
            gid: 0,
            pid: 0,
        };
        let resp = remap.handle_request_with_groups(&readdir, &[]);

        match resp {
            VolumeResponse::DirEntries { entries } => {
                assert_eq!(entries[0].ino, 1, ". should be root stable ino");
                assert_eq!(entries[1].ino, 1, ".. should be parent stable ino");
                assert_eq!(
                    entries[2].ino, stable_file1,
                    "file1 should use registered stable ino"
                );
                // file2 unknown: should get on-the-fly hash
                assert_eq!(
                    entries[3].ino,
                    RemapFs::<MockFs>::path_hash("file2"),
                    "unknown entry should get path hash"
                );
            }
            other => panic!("unexpected: {:?}", other),
        }
    }

    #[test]
    fn test_readdir_detects_stale_path() {
        let mock = MockFs::new();
        let remap = RemapFs::new(mock);

        // Register "old_name" via lookup (inner_ino=50)
        remap.inner.set_response(VolumeResponse::Entry {
            attr: make_attr(50),
            generation: 0,
            ttl_secs: 1,
        });
        let lookup = VolumeRequest::Lookup {
            parent: 1,
            name: b"old_name".to_vec(),
            uid: 0,
            gid: 0,
            pid: 0,
        };
        remap.handle_request_with_groups(&lookup, &[]);

        // Verify path is "old_name"
        let stable_50 = remap.to_stable(50).unwrap();
        assert_eq!(remap.paths.get(&stable_50).unwrap().value(), b"old_name");

        // Host renames file. Readdir now shows inner_ino=50 as "new_name"
        remap.inner.set_response(VolumeResponse::DirEntries {
            entries: vec![DirEntry::new(50, 3, b"new_name".to_vec(), 8)],
        });
        let readdir = VolumeRequest::Readdir {
            ino: 1,
            fh: 0,
            offset: 0,
            uid: 0,
            gid: 0,
            pid: 0,
        };
        remap.handle_request_with_groups(&readdir, &[]);

        // Path should be updated to "new_name"
        assert_eq!(
            remap.paths.get(&stable_50).unwrap().value(),
            b"new_name",
            "stale path should be corrected by readdir"
        );
    }

    #[test]
    fn test_rename_updates_paths() {
        let mock = MockFs::new();
        let remap = RemapFs::new(mock);

        // Register "src" via lookup (inner_ino=100)
        remap.inner.set_response(VolumeResponse::Entry {
            attr: make_attr(100),
            generation: 0,
            ttl_secs: 1,
        });
        let lookup = VolumeRequest::Lookup {
            parent: 1,
            name: b"src".to_vec(),
            uid: 0,
            gid: 0,
            pid: 0,
        };
        remap.handle_request_with_groups(&lookup, &[]);

        let stable_100 = remap.to_stable(100).unwrap();
        assert_eq!(remap.paths.get(&stable_100).unwrap().value(), b"src");

        // Guest renames "src" → "dst"
        remap.inner.set_response(VolumeResponse::Ok);
        let rename = VolumeRequest::Rename {
            parent: 1,
            name: b"src".to_vec(),
            newparent: 1,
            newname: b"dst".to_vec(),
            flags: 0,
            uid: 0,
            gid: 0,
            pid: 0,
        };
        remap.handle_request_with_groups(&rename, &[]);

        // Path should now be "dst"
        assert_eq!(
            remap.paths.get(&stable_100).unwrap().value(),
            b"dst",
            "rename should update stored path"
        );
    }

    #[test]
    fn test_serialize_table() {
        let mock = MockFs::new();
        let remap = RemapFs::new(mock);

        // Register a file
        remap.inner.set_response(VolumeResponse::Entry {
            attr: make_attr(300),
            generation: 0,
            ttl_secs: 1,
        });
        let lookup = VolumeRequest::Lookup {
            parent: 1,
            name: b"data.txt".to_vec(),
            uid: 0,
            gid: 0,
            pid: 0,
        };
        remap.handle_request_with_groups(&lookup, &[]);

        let json = remap.serialize_table();
        let parsed = RemapFs::<MockFs>::parse_table(&json).1;

        // Should contain root ("") and "data.txt"
        assert_eq!(parsed.len(), 2);
        assert!(parsed.values().any(|v| v.is_empty()));
        assert!(parsed.values().any(|v| v == b"data.txt"));
    }

    #[test]
    fn test_created_response_remapped() {
        let mock = MockFs::new();
        let remap = RemapFs::new(mock);

        // Create returns Created with inner_ino=77
        remap.inner.set_response(VolumeResponse::Created {
            attr: make_attr(77),
            generation: 0,
            ttl_secs: 1,
            fh: 99,
            flags: 0,
        });
        let create = VolumeRequest::Create {
            parent: 1,
            name: b"new_file".to_vec(),
            mode: 0o644,
            flags: 0,
            uid: 0,
            gid: 0,
            pid: 0,
        };
        let resp = remap.handle_request_with_groups(&create, &[]);

        match resp {
            VolumeResponse::Created { attr, fh, .. } => {
                assert_ne!(attr.ino, 77, "should not expose inner inode");
                assert_eq!(
                    attr.ino,
                    RemapFs::<MockFs>::path_hash("new_file"),
                    "should use path hash"
                );
                assert_eq!(fh, 99, "fh should pass through unchanged");
            }
            other => panic!("unexpected: {:?}", other),
        }
    }

    #[test]
    fn test_readdirplus_registers_mappings() {
        let mock = MockFs::new();
        let remap = RemapFs::new(mock);

        // Readdirplus returns entries
        remap.inner.set_response(VolumeResponse::DirEntriesPlus {
            entries: vec![DirEntryPlus {
                ino: 60,
                offset: 3,
                name: b"auto_reg".to_vec(),
                attr: make_attr(60),
                generation: 0,
                attr_ttl_secs: 1,
                entry_ttl_secs: 1,
            }],
        });

        let readdirplus = VolumeRequest::Readdirplus {
            ino: 1,
            fh: 0,
            offset: 0,
            uid: 0,
            gid: 0,
            pid: 0,
        };
        let resp = remap.handle_request_with_groups(&readdirplus, &[]);

        // Entry should be registered
        let stable = remap.to_stable(60);
        assert!(stable.is_some(), "readdirplus should register mapping");

        match resp {
            VolumeResponse::DirEntriesPlus { entries } => {
                assert_eq!(entries[0].ino, stable.unwrap());
                assert_eq!(entries[0].attr.ino, stable.unwrap());
            }
            other => panic!("unexpected: {:?}", other),
        }
    }

    #[test]
    fn test_error_response_passed_through() {
        let mock = MockFs::new();
        let remap = RemapFs::new(mock);

        remap
            .inner
            .set_response(VolumeResponse::error(libc::ENOENT));
        let req = VolumeRequest::Lookup {
            parent: 1,
            name: b"nonexistent".to_vec(),
            uid: 0,
            gid: 0,
            pid: 0,
        };
        let resp = remap.handle_request_with_groups(&req, &[]);
        assert_eq!(resp.errno(), Some(libc::ENOENT));
    }

    #[test]
    fn test_unknown_stable_ino_returns_eio() {
        let mock = MockFs::new();
        let remap = RemapFs::new(mock);

        // Getattr with unknown stable inode (never registered)
        let req = VolumeRequest::Getattr { ino: 999999 };
        let resp = remap.handle_request_with_groups(&req, &[]);
        assert_eq!(resp.errno(), Some(libc::EIO));
    }

    /// Mock handler that supports lookup chains for restore testing.
    /// Maps (parent_ino, name) → child_ino.
    struct LookupFs {
        entries: std::collections::HashMap<(u64, Vec<u8>), u64>,
    }

    impl LookupFs {
        fn new() -> Self {
            Self {
                entries: std::collections::HashMap::new(),
            }
        }

        fn add_entry(&mut self, parent: u64, name: &[u8], ino: u64) {
            self.entries.insert((parent, name.to_vec()), ino);
        }
    }

    impl FilesystemHandler for LookupFs {
        fn handle_request(&self, request: &VolumeRequest) -> VolumeResponse {
            match request {
                VolumeRequest::Lookup { parent, name, .. } => {
                    if let Some(&ino) = self.entries.get(&(*parent, name.clone())) {
                        VolumeResponse::Entry {
                            attr: make_attr(ino),
                            generation: 0,
                            ttl_secs: 1,
                        }
                    } else {
                        VolumeResponse::not_found()
                    }
                }
                _ => VolumeResponse::Ok,
            }
        }
    }

    #[test]
    fn test_serialize_restore_roundtrip() {
        let mock = MockFs::new();
        let remap = RemapFs::new(mock);

        // Register entries: root/dir/file.txt
        // First: lookup "dir" (inner_ino=10)
        remap.inner.set_response(VolumeResponse::Entry {
            attr: {
                let mut a = make_attr(10);
                a.mode = libc::S_IFDIR | 0o755;
                a
            },
            generation: 0,
            ttl_secs: 1,
        });
        let lookup_dir = VolumeRequest::Lookup {
            parent: 1,
            name: b"dir".to_vec(),
            uid: 0,
            gid: 0,
            pid: 0,
        };
        let resp = remap.handle_request_with_groups(&lookup_dir, &[]);
        let dir_stable = resp.attr().unwrap().ino;

        // Then: lookup "file.txt" under dir (inner_ino=20)
        remap.inner.set_response(VolumeResponse::Entry {
            attr: make_attr(20),
            generation: 0,
            ttl_secs: 1,
        });
        let lookup_file = VolumeRequest::Lookup {
            parent: dir_stable,
            name: b"file.txt".to_vec(),
            uid: 0,
            gid: 0,
            pid: 0,
        };
        let resp = remap.handle_request_with_groups(&lookup_file, &[]);
        let file_stable = resp.attr().unwrap().ino;

        // Serialize
        let json = remap.serialize_table();

        // Restore with a LookupFs that maps the same paths to different inner inodes
        let mut restore_fs = LookupFs::new();
        restore_fs.add_entry(1, b"dir", 500); // different inner ino
        restore_fs.add_entry(500, b"file.txt", 600); // different inner ino

        let restored = RemapFs::restore_from_table(restore_fs, &json);

        // The stable inodes should be the same
        assert_eq!(
            restored.to_inner(dir_stable),
            Some(500),
            "restored dir should map to new inner ino"
        );
        assert_eq!(
            restored.to_inner(file_stable),
            Some(600),
            "restored file should map to new inner ino"
        );

        // Reverse mappings should also work
        assert_eq!(restored.to_stable(500), Some(dir_stable));
        assert_eq!(restored.to_stable(600), Some(file_stable));

        // Paths should be preserved
        assert_eq!(restored.paths.get(&dir_stable).unwrap().value(), b"dir");
        assert_eq!(
            restored.paths.get(&file_stable).unwrap().value(),
            b"dir/file.txt"
        );
    }

    #[test]
    fn test_restore_missing_path_skipped() {
        // Serialize a table with a file that won't exist on restore
        let mock = MockFs::new();
        let remap = RemapFs::new(mock);

        remap.inner.set_response(VolumeResponse::Entry {
            attr: make_attr(42),
            generation: 0,
            ttl_secs: 1,
        });
        let lookup = VolumeRequest::Lookup {
            parent: 1,
            name: b"gone.txt".to_vec(),
            uid: 0,
            gid: 0,
            pid: 0,
        };
        remap.handle_request_with_groups(&lookup, &[]);
        let json = remap.serialize_table();

        // Restore with empty filesystem (no files)
        let restore_fs = LookupFs::new();
        let restored = RemapFs::restore_from_table(restore_fs, &json);

        // Root should exist, but gone.txt should be skipped
        assert!(restored.to_inner(1).is_some(), "root should exist");
        assert_eq!(
            restored.paths.len(),
            1,
            "only root should be in paths (gone.txt skipped)"
        );
    }

    /// Two directories trade names (`renameat2(RENAME_EXCHANGE)`), and what is in each goes with it.
    #[test]
    fn an_exchange_of_directories_moves_what_is_in_them() {
        let remap = RemapFs::new(MockFs::new());
        let look_up = |parent: u64, name: &[u8], ino: u64| {
            remap.inner.set_response(VolumeResponse::Entry {
                attr: make_attr(ino),
                generation: 0,
                ttl_secs: 1,
            });
            let request = VolumeRequest::Lookup {
                parent,
                name: name.to_vec(),
                uid: 0,
                gid: 0,
                pid: 0,
            };
            remap.handle_request_with_groups(&request, &[]);
            remap.to_stable(ino).unwrap()
        };
        let (a, b) = (look_up(1, b"a", 10), look_up(1, b"ab", 20));
        let (in_a, in_b) = (look_up(a, b"x", 11), look_up(b, b"y", 21));
        remap.inner.set_response(VolumeResponse::Ok);
        let exchange = VolumeRequest::Rename {
            parent: 1,
            name: b"a".to_vec(),
            newparent: 1,
            newname: b"ab".to_vec(),
            flags: libc::RENAME_EXCHANGE,
            uid: 0,
            gid: 0,
            pid: 0,
        };
        remap.handle_request_with_groups(&exchange, &[]);
        let path = |ino| String::from_utf8(remap.paths.get(&ino).unwrap().value().clone()).unwrap();
        assert_eq!([a, in_a, b, in_b].map(path), ["ab", "ab/x", "a", "a/y"]);
    }

    #[test]
    fn test_rename_updates_descendant_paths() {
        let mock = MockFs::new();
        let remap = RemapFs::new(mock);

        // Register dir/child
        remap.inner.set_response(VolumeResponse::Entry {
            attr: {
                let mut a = make_attr(10);
                a.mode = libc::S_IFDIR | 0o755;
                a
            },
            generation: 0,
            ttl_secs: 1,
        });
        remap.handle_request_with_groups(
            &VolumeRequest::Lookup {
                parent: 1,
                name: b"dir".to_vec(),
                uid: 0,
                gid: 0,
                pid: 0,
            },
            &[],
        );
        let dir_stable = remap.to_stable(10).unwrap();

        remap.inner.set_response(VolumeResponse::Entry {
            attr: make_attr(20),
            generation: 0,
            ttl_secs: 1,
        });
        remap.handle_request_with_groups(
            &VolumeRequest::Lookup {
                parent: dir_stable,
                name: b"child.txt".to_vec(),
                uid: 0,
                gid: 0,
                pid: 0,
            },
            &[],
        );
        let child_stable = remap.to_stable(20).unwrap();

        assert_eq!(
            remap.paths.get(&child_stable).unwrap().value(),
            b"dir/child.txt"
        );

        // Rename "dir" → "newdir"
        remap.inner.set_response(VolumeResponse::Ok);
        remap.handle_request_with_groups(
            &VolumeRequest::Rename {
                parent: 1,
                name: b"dir".to_vec(),
                newparent: 1,
                newname: b"newdir".to_vec(),
                flags: 0,
                uid: 0,
                gid: 0,
                pid: 0,
            },
            &[],
        );

        // Both parent and child paths should be updated
        assert_eq!(remap.paths.get(&dir_stable).unwrap().value(), b"newdir");
        assert_eq!(
            remap.paths.get(&child_stable).unwrap().value(),
            b"newdir/child.txt",
            "descendant path should be updated after directory rename"
        );
    }

    /// A snapshot may serialize the table while the guest renames a directory. The host rename and
    /// the path updates for the directory and each descendant are separate steps, so a table read
    /// between them names paths that no longer exist on the host, and a clone restored from it
    /// answers EIO for those inodes. The mock parks the rename inside the host rename.
    #[test]
    fn serialize_table_never_sees_a_rename_half_applied() {
        use std::sync::mpsc;
        use std::time::Duration;

        struct GatedRenameFs {
            next_response: Mutex<Option<VolumeResponse>>,
            entered: Mutex<mpsc::Sender<()>>,
            release: Mutex<mpsc::Receiver<()>>,
        }
        impl FilesystemHandler for GatedRenameFs {
            fn handle_request_with_groups(
                &self,
                request: &VolumeRequest,
                _groups: &[u32],
            ) -> VolumeResponse {
                if matches!(request, VolumeRequest::Rename { .. }) {
                    self.entered.lock().unwrap().send(()).unwrap();
                    self.release.lock().unwrap().recv().unwrap();
                    return VolumeResponse::Ok;
                }
                self.next_response
                    .lock()
                    .unwrap()
                    .take()
                    .unwrap_or(VolumeResponse::Ok)
            }
        }

        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let remap = std::sync::Arc::new(RemapFs::new(GatedRenameFs {
            next_response: Mutex::new(None),
            entered: Mutex::new(entered_tx),
            release: Mutex::new(release_rx),
        }));
        let lookup = |parent: u64, name: &[u8], attr: FileAttr| {
            *remap.inner.next_response.lock().unwrap() = Some(VolumeResponse::Entry {
                attr,
                generation: 0,
                ttl_secs: 1,
            });
            remap.handle_request_with_groups(
                &VolumeRequest::Lookup {
                    parent,
                    name: name.to_vec(),
                    uid: 0,
                    gid: 0,
                    pid: 0,
                },
                &[],
            );
        };
        let mut dir_attr = make_attr(10);
        dir_attr.mode = libc::S_IFDIR | 0o755;
        lookup(1, b"dir", dir_attr);
        let dir_stable = remap.to_stable(10).unwrap();
        lookup(dir_stable, b"child.txt", make_attr(20));

        let renamer = {
            let remap = std::sync::Arc::clone(&remap);
            std::thread::spawn(move || {
                remap.handle_request_with_groups(
                    &VolumeRequest::Rename {
                        parent: 1,
                        name: b"dir".to_vec(),
                        newparent: 1,
                        newname: b"newdir".to_vec(),
                        flags: 0,
                        uid: 0,
                        gid: 0,
                        pid: 0,
                    },
                    &[],
                )
            })
        };
        entered_rx.recv().unwrap();

        let (table_tx, table_rx) = mpsc::channel();
        let serializer = {
            let remap = std::sync::Arc::clone(&remap);
            std::thread::spawn(move || table_tx.send(remap.serialize_table()).unwrap())
        };
        // A serialization that does not wait for the rename returns at once.
        let early = table_rx.recv_timeout(Duration::from_millis(500)).ok();
        release_tx.send(()).unwrap();
        renamer.join().unwrap();
        let table = early.unwrap_or_else(|| table_rx.recv().unwrap());
        serializer.join().unwrap();

        let table: serde_json::Value = serde_json::from_str(&table).unwrap();
        let paths: std::collections::BTreeMap<u64, String> =
            serde_json::from_value(table["paths"].clone()).unwrap();
        let mut names: Vec<&str> = paths.values().map(String::as_str).collect();
        names.sort();
        assert_eq!(
            names,
            ["", "newdir", "newdir/child.txt"],
            "the table was read while the rename was half applied"
        );
    }

    #[test]
    fn test_host_rename_then_serialize_accurate() {
        let mock = MockFs::new();
        let remap = RemapFs::new(mock);

        // Register "original" (inner_ino=50)
        remap.inner.set_response(VolumeResponse::Entry {
            attr: make_attr(50),
            generation: 0,
            ttl_secs: 1,
        });
        remap.handle_request_with_groups(
            &VolumeRequest::Lookup {
                parent: 1,
                name: b"original".to_vec(),
                uid: 0,
                gid: 0,
                pid: 0,
            },
            &[],
        );
        let stable_50 = remap.to_stable(50).unwrap();
        assert_eq!(remap.paths.get(&stable_50).unwrap().value(), b"original");

        // Host renames file. Readdir now shows inner_ino=50 as "renamed"
        remap.inner.set_response(VolumeResponse::DirEntries {
            entries: vec![DirEntry::new(50, 3, b"renamed".to_vec(), 8)],
        });
        remap.handle_request_with_groups(
            &VolumeRequest::Readdir {
                ino: 1,
                fh: 0,
                offset: 0,
                uid: 0,
                gid: 0,
                pid: 0,
            },
            &[],
        );

        // Path should be updated
        assert_eq!(remap.paths.get(&stable_50).unwrap().value(), b"renamed");

        // Serialize should reflect the corrected path
        let json = remap.serialize_table();
        let parsed = RemapFs::<MockFs>::parse_table(&json).1;
        assert!(
            parsed.values().any(|v| v == b"renamed"),
            "serialized table should have corrected path"
        );
        assert!(
            !parsed.values().any(|v| v == b"original"),
            "serialized table should NOT have stale path"
        );
    }

    #[test]
    fn test_forget_remaps_inode() {
        let mock = MockFs::new();
        let remap = RemapFs::new(mock);

        // Register a file
        remap.inner.set_response(VolumeResponse::Entry {
            attr: make_attr(42),
            generation: 0,
            ttl_secs: 1,
        });
        remap.handle_request_with_groups(
            &VolumeRequest::Lookup {
                parent: 1,
                name: b"f".to_vec(),
                uid: 0,
                gid: 0,
                pid: 0,
            },
            &[],
        );
        let stable = remap.to_stable(42).unwrap();

        // Forget should not error (best-effort)
        remap.inner.set_response(VolumeResponse::Ok);
        let resp = remap.handle_request_with_groups(
            &VolumeRequest::Forget {
                ino: stable,
                nlookup: 1,
            },
            &[],
        );
        assert!(resp.is_ok());
    }
}
