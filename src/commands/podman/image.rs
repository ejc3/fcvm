use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use tracing::{debug, info, warn};

/// An owner for the temporaries of one image-cache operation, so a SIGKILLed one leaves
/// them to the next sweep to reclaim (`crate::reclaim`). The temporaries sit in the
/// shared assets directory, but the record is in this nesting level's data directory,
/// where its flock is authoritative.
pub(super) fn temp_owner() -> Result<crate::reclaim::Owner> {
    crate::reclaim::Owner::begin(&format!("image-temp-{}", uuid::Uuid::new_v4().simple()))
}

/// Remove podman state files from a storage root, keeping only image/layer data.
///
/// `podman load` creates state files (db.sql, storage.lock, libpod/, etc.) that
/// contain hardcoded paths. When the storage root is mounted at a different path
/// in the guest, these stale files cause "database graph driver does not match".
async fn clean_podman_state(dir: &Path, keep: &[&str]) {
    let mut state = Vec::new();
    if let Ok(mut entries) = tokio::fs::read_dir(dir).await {
        while let Ok(Some(entry)) = entries.next_entry().await {
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if keep.iter().any(|&k| k == name_str.as_ref()) {
                continue;
            }
            state.push(entry.path());
        }
    }
    if let Err(e) = remove_store_paths(&state).await {
        warn!("removing podman state from the storage root: {e:#}");
    }
}

/// Who reads and removes a temporary podman store's files.
///
/// Rootless podman writes a store inside its user namespace: a file a container's uid 0
/// owns is the invoking user's on the host, and one that any other container uid owns
/// belongs to a subordinate id. The invoking user can neither read a directory such a
/// file makes private (`/var/cache/apt/archives/partial` in ubuntu:24.04, mode 0700 and
/// owned by `_apt`) nor unlink anything inside a directory a subordinate id owns. Run in
/// that user namespace, through `podman unshare`, the same command sees the container
/// ids as podman wrote them and has every permission over them, so mkfs.ext4 can copy
/// the whole store and records the container ids, as it does for a store built by root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StoreReader {
    /// The calling process, for a directory the caller owns (`--disk-dir`).
    Caller,
    /// The user namespace the store was written in: rootless podman's, or the caller's
    /// own when it is root.
    PodmanUserNamespace,
}

impl StoreReader {
    /// `program`, run as this reader.
    fn command(self, program: &str) -> tokio::process::Command {
        if self == StoreReader::PodmanUserNamespace && !nix::unistd::geteuid().is_root() {
            let mut command = tokio::process::Command::new("podman");
            command.args(["unshare", program]);
            command
        } else {
            tokio::process::Command::new(program)
        }
    }
}

/// Remove `paths`, files or directory trees of a temporary podman store, as the user
/// namespace that wrote them (see [`StoreReader`]).
async fn remove_store_paths(paths: &[PathBuf]) -> Result<()> {
    if paths.is_empty() {
        return Ok(());
    }
    let output = StoreReader::PodmanUserNamespace
        .command("rm")
        .arg("-rf")
        .arg("--")
        .args(paths)
        .output()
        .await
        .with_context(|| format!("running rm -rf {paths:?}"))?;
    if !output.status.success() {
        bail!(
            "rm -rf {paths:?} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

/// Validate that a Docker archive contains manifest.json.
///
/// Docker archive format requires manifest.json to be loadable.
/// If this file is missing, the archive is corrupted and will fail to load.
pub(super) fn validate_docker_archive(archive_path: &Path) -> Result<bool> {
    let tar_file = std::fs::File::open(archive_path)
        .with_context(|| format!("opening archive {} for validation", archive_path.display()))?;

    let mut archive = tar::Archive::new(tar_file);

    for entry in archive.entries().context("reading archive entries")? {
        let entry = entry.context("reading archive entry")?;
        if let Ok(path) = entry.path() {
            if path.to_str() == Some("manifest.json") {
                return Ok(true);
            }
        }
    }

    Ok(false)
}

/// An image's cache key and, for an image taken from the host, its immutable export
/// source.
///
/// `cache_key` is the snapshot/image-cache key: the SHA256 manifest digest for an image
/// taken from the host's podman, or the image reference itself for one the guest pulls.
/// `image_id` is the immutable image ID (`sha256:…`) used to export by content; it is
/// `None` for an image the guest pulls.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct ImageCacheRef {
    pub cache_key: String,
    pub image_id: Option<String>,
    /// The name the exported archive records for the image.
    pub archive_tag: String,
}

/// Runs podman as its child and passes a SIGTERM on to it, then exits as podman did. `$1` is
/// podman and `$2` the image. The kernel sends the SIGTERM when fcvm dies (`PR_SET_PDEATHSIG`).
/// podman cannot be given that signal itself, because entering its user namespace clears it.
const PULL_UNDER_FCVM: &str = r#"p= stop=
trap 'stop=1; [ -z "$p" ] || kill "$p"' TERM
"$1" pull "$2" & p=$!
[ -z "$stop" ] || kill "$p"
wait "$p"; r=$?
[ -z "$stop" ] || wait "$p"
exit "$r""#;

/// Have the host's podman pull `image` when it does not have it, which gives it the
/// host's proxy settings, registry logins and short-name rules. An image the host has is
/// used without asking the registry. `cancel` ends a pull with SIGTERM, and so does the end of
/// fcvm, however it comes ([`PULL_UNDER_FCVM`]).
pub(super) async fn pull_host_image(
    podman: &str,
    image: &str,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<()> {
    let exists = tokio::process::Command::new(podman)
        .args(["image", "exists", image])
        .output()
        .await
        .context("running podman image exists (--pull host)")?;
    match exists.status.code() {
        Some(0) => return Ok(()),
        Some(1) => {}
        _ => bail!(
            "the host's podman could not look for '{}' (--pull host): {}",
            image,
            String::from_utf8_lossy(&exists.stderr).trim()
        ),
    }

    info!(image = %image, "Pulling the image with the host's podman");
    let child = crate::utils::helper_command_signalled("/bin/sh", libc::SIGTERM)
        .args(["-c", PULL_UNDER_FCVM, "sh", podman, image])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .context("running podman pull on the host (--pull host)")?;
    let pid = child.id();
    let finished = child.wait_with_output();
    tokio::pin!(finished);
    let output = tokio::select! {
        output = &mut finished => output.context("waiting for the host's podman pull")?,
        _ = cancel.cancelled() => {
            if let Some(pid) = pid {
                // Not reaped yet: `finished` is what reaps it.
                let _ = nix::sys::signal::kill(
                    nix::unistd::Pid::from_raw(pid as i32),
                    nix::sys::signal::Signal::SIGTERM,
                );
            }
            let _ = finished.await;
            bail!("interrupted while the host pulled '{image}' (--pull host)");
        }
    };
    if !output.status.success() {
        bail!(
            "the host's podman could not pull '{}' (--pull host): {}",
            image,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

/// The name the exported archive of a pulled image records: the tag of the image that
/// `image` names. A digest reference names none, and the guest finds no image in a store
/// without a name, so it gets one of its own.
fn pulled_archive_tag(image: &str, id: &str, tags: &[String]) -> String {
    let latest = format!("{image}:latest");
    tags.iter()
        .find(|tag| {
            [image, &latest]
                .iter()
                .any(|name| *tag == name || tag.ends_with(&format!("/{name}")))
        })
        .cloned()
        .unwrap_or_else(|| format!("localhost/fcvm-pull:{}", id.get(..12).unwrap_or(id)))
}

/// Resolve an image's cache key and immutable export id in a SINGLE `podman image
/// inspect`.
///
/// Capturing both fields from one observation is required for correctness (#598):
/// taking the digest and the id from two separate inspects lets a parallel
/// `podman build` repoint the tag in between, so the cache key would name the old
/// manifest while the export id names the new image — caching the wrong content under
/// the old key. One inspect makes them an atomic view of the same image.
///
/// `from_host` says the run takes its image from the host's podman. A registry image the
/// host does not have is then pulled first; a `localhost/` image has nowhere to be pulled
/// from. Otherwise there is no local id and the reference is used as the key.
pub(super) async fn get_image_cache_ref(
    podman: &str,
    image: &str,
    from_host: bool,
) -> Result<ImageCacheRef> {
    if !from_host {
        // Remote images: the reference is the key; no local id (pulled in the guest).
        return Ok(ImageCacheRef {
            cache_key: image.to_string(),
            image_id: None,
            archive_tag: image.to_string(),
        });
    }
    let pulled = !image.starts_with("localhost/");
    if pulled {
        // A shutdown of this process cancels the gate, so it ends the pull.
        let stop = crate::commands::common::LifecycleReadyGate::new();
        pull_host_image(podman, image, &stop.cancellation_token()).await?;
    }

    inspect_host_image(podman, image).await
}

/// Ask the host's podman, in one `image inspect`, for the image it has under `image`.
async fn inspect_host_image(podman: &str, image: &str) -> Result<ImageCacheRef> {
    let pulled = !image.starts_with("localhost/");
    // `\t` never appears in a digest, an image id or JSON text, so it is a safe field
    // separator. The tags come from the same inspect as the digest and the id.
    let format = if pulled {
        "{{.Digest}}\t{{.Id}}\t{{json .RepoTags}}"
    } else {
        "{{.Digest}}\t{{.Id}}"
    };
    let output = tokio::process::Command::new(podman)
        .args(["image", "inspect", image, "--format", format])
        .kill_on_drop(true)
        .output()
        .await
        .context("running podman inspect")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("Failed to inspect image '{}': {}", image, stderr);
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    if !pulled {
        return parse_image_cache_ref(image, &stdout);
    }
    let (fields, tags) = stdout
        .trim_end()
        .rsplit_once('\t')
        .with_context(|| format!("unexpected `podman image inspect` output: {stdout:?}"))?;
    let tags: Option<Vec<String>> = serde_json::from_str(tags)
        .with_context(|| format!("parsing the tags of '{image}': {tags:?}"))?;
    let mut found = parse_image_cache_ref(image, fields)?;
    let id = found.image_id.as_deref().unwrap_or_default();
    found.archive_tag = pulled_archive_tag(image, id, &tags.unwrap_or_default());
    Ok(found)
}

/// Carries [`HostImages::find`]'s answer, and the image it is for, to the `podman run` of a
/// process that starts many: each of its own podman lookups takes about 30 ms, and longer in
/// a burst.
pub(crate) const HOST_IMAGE_ENV: &str = "FCVM_HOST_IMAGE";

/// The value of [`HOST_IMAGE_ENV`].
pub(crate) fn host_image_env(image: &str, found: &ImageCacheRef) -> Result<String> {
    serde_json::to_string(&(image, found)).context("writing the host image for a run")
}

/// What the process that started this run found for `image`, if it looked.
pub(super) fn given_host_image(given: Option<&str>, image: &str) -> Result<Option<ImageCacheRef>> {
    let Some(given) = given else { return Ok(None) };
    let (of, found): (String, ImageCacheRef) =
        serde_json::from_str(given).with_context(|| format!("reading {HOST_IMAGE_ENV}"))?;
    Ok((of == image).then_some(found))
}

/// The images a long-lived process found in the host's podman, each looked up again once
/// podman has changed its image index. podman replaces the index file whenever an image or a
/// name is added, moved or removed, and a lookup leaves it alone.
pub(crate) struct HostImages {
    podman: String,
    /// The index file, once found. None inside when podman did not say where it is, and then
    /// nothing is remembered.
    index: tokio::sync::OnceCell<Option<std::path::PathBuf>>,
    found: tokio::sync::Mutex<std::collections::HashMap<String, (IndexVersion, ImageCacheRef)>>,
}

/// One version of the index file: device, inode, mtime in seconds and nanoseconds, length.
type IndexVersion = (u64, u64, i64, i64, u64);

impl HostImages {
    pub(crate) fn new(podman: &str) -> Self {
        Self {
            podman: podman.to_string(),
            index: Default::default(),
            found: Default::default(),
        }
    }

    /// The host's image `image`, or None when podman does not have it or cannot be asked. The
    /// run then looks for itself, pulls the image if it may, and reports what went wrong.
    pub(crate) async fn find(&self, image: &str) -> Option<ImageCacheRef> {
        // Held through the lookup, so that a burst makes one.
        let mut found = self.found.lock().await;
        let index = self.index.get_or_init(|| self.index_path()).await;
        let version = index.as_deref().and_then(index_version);
        if let (Some(version), Some((at, known))) = (version, found.get(image)) {
            if *at == version {
                return Some(known.clone());
            }
        }
        let looked = inspect_host_image(&self.podman, image)
            .await
            .inspect_err(|e| debug!(image, error = %format!("{e:#}"), "no host image yet"))
            .ok()?;
        // Read before the lookup: a change during it leaves an old version here, and the next
        // start looks again.
        if let Some(version) = version {
            found.insert(image.to_string(), (version, looked.clone()));
        }
        Some(looked)
    }

    async fn index_path(&self) -> Option<std::path::PathBuf> {
        let output = tokio::process::Command::new(&self.podman)
            .args([
                "info",
                "--format",
                "{{.Store.GraphRoot}}\t{{.Store.GraphDriverName}}",
            ])
            .kill_on_drop(true)
            .output()
            .await
            .ok()?;
        let said = String::from_utf8(output.stdout).ok()?;
        let (root, driver) = said.trim_end().split_once('\t')?;
        Some(std::path::Path::new(root).join(format!("{driver}-images/images.json")))
    }
}

fn index_version(index: &std::path::Path) -> Option<IndexVersion> {
    use std::os::unix::fs::MetadataExt;
    let at = std::fs::metadata(index).ok()?;
    Some((at.dev(), at.ino(), at.mtime(), at.mtime_nsec(), at.len()))
}

/// Parse the `{{.Digest}}\t{{.Id}}` output of `podman image inspect` into an
/// [`ImageCacheRef`]. Split out from the command call so the empty-digest fallback can
/// be unit-tested without a live podman.
pub(super) fn parse_image_cache_ref(image: &str, stdout: &str) -> Result<ImageCacheRef> {
    // Strip ONLY the trailing newline. A locally-built image reports an EMPTY digest,
    // so podman emits "\t<id>" — a leading tab. `str::trim()` would eat that leading tab
    // (a tab is whitespace), collapsing the two fields into one and making `split_once`
    // fail before the empty-digest fallback below could run (#623).
    let line = stdout.trim_end_matches(['\n', '\r']);
    let (digest, id) = line.split_once('\t').ok_or_else(|| {
        anyhow::anyhow!(
            "unexpected `podman image inspect` output for '{}': {:?}",
            image,
            line
        )
    })?;

    let image_id = id.trim().to_string();
    if image_id.is_empty() {
        bail!("podman returned an empty image id for '{}'", image);
    }

    // A locally-built image can report an empty manifest digest. Fall back to the
    // (always-present, immutable) image id so distinct images never collide on an empty
    // cache key — which would conflate their cached archives/snapshots.
    let mut cache_key = digest.trim().trim_start_matches("sha256:").to_string();
    if cache_key.is_empty() {
        cache_key = image_id.trim_start_matches("sha256:").to_string();
    }

    Ok(ImageCacheRef {
        cache_key,
        image_id: Some(image_id),
        archive_tag: image.to_string(),
    })
}

/// Export a localhost image's content to a docker-archive at `dest`, by immutable
/// image ID, tagged as `repo_tag`.
///
/// `skopeo copy containers-storage:<image_id>` reads the exact image content named by
/// the ID — immune to a concurrent `podman build` repointing the tag (#598) — while the
/// `docker-archive:<dest>:<repo_tag>` destination records `repo_tag` in the archive's
/// RepoTags so the guest can `podman load` and run it by name. This is non-destructive:
/// unlike `podman tag <id> <repo_tag>`, it never mutates the caller's live image store.
///
/// `repo_tag` may contain a `:` (e.g. `localhost/foo:latest`); skopeo treats everything
/// after the archive path as the reference, so the colon is preserved.
///
/// `holder`, when given, keeps the owner of `dest` live while skopeo runs
/// (`crate::reclaim::Holder`).
pub async fn export_image_archive(
    image_id: &str,
    repo_tag: &str,
    dest: &Path,
    holder: Option<&crate::reclaim::Holder>,
) -> Result<()> {
    let dest_str = dest
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("archive path is not valid UTF-8: {}", dest.display()))?;

    let mut skopeo = tokio::process::Command::new("skopeo");
    if let Some(holder) = holder {
        holder.hold_in(&mut skopeo);
    }
    let output = skopeo
        .args([
            "copy",
            &format!(
                "containers-storage:{}{}",
                podman_store_specifier().await,
                image_id
            ),
            &format!("docker-archive:{}:{}", dest_str, repo_tag),
        ])
        .output()
        .await
        .context("running skopeo copy")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "skopeo copy failed for image '{}' (id {}): {}",
            repo_tag,
            image_id,
            stderr
        );
    }

    // docker-archive format requires manifest.json; guard against a malformed archive.
    if !validate_docker_archive(dest)? {
        bail!(
            "skopeo copy produced an invalid archive (missing manifest.json) for image '{}'",
            repo_tag
        );
    }

    Ok(())
}

/// The explicit `[driver@graphroot+runroot]` store specifier for skopeo's
/// `containers-storage:` transport, taken from the store podman itself uses.
///
/// skopeo resolves the store from storage.conf alone and does not apply
/// podman's rootless remap, so on a host whose /etc/containers/storage.conf
/// pins a root-only runroot (e.g. `/run/containers/storage`), a rootless
/// `skopeo copy containers-storage:<id>` fails with `mkdir ... permission
/// denied` for an image rootless podman built moments earlier. Naming the
/// store explicitly makes skopeo read the same store podman wrote. Empty on
/// any failure: the bare transport then behaves exactly as before.
async fn podman_store_specifier() -> String {
    let output = tokio::process::Command::new("podman")
        .args([
            "info",
            "--format",
            "{{.Store.GraphDriverName}}@{{.Store.GraphRoot}}+{{.Store.RunRoot}}",
        ])
        .output()
        .await;
    match output {
        Ok(out) if out.status.success() => {
            store_specifier(String::from_utf8_lossy(&out.stdout).trim())
        }
        _ => String::new(),
    }
}

/// Format podman's `driver@graphroot+runroot` triple as a skopeo store
/// specifier, or empty when the triple is incomplete (skopeo then falls back
/// to its own storage.conf resolution rather than getting a malformed name).
fn store_specifier(triple: &str) -> String {
    // `podman info` can print warnings around the formatted line; a specifier
    // built from multi-line output would embed a newline in the skopeo source
    // name. Require exactly one line.
    if triple.lines().count() != 1 {
        return String::new();
    }
    let (driver, paths) = match triple.split_once('@') {
        Some(parts) => parts,
        None => return String::new(),
    };
    let (graphroot, runroot) = match paths.split_once('+') {
        Some(parts) => parts,
        None => return String::new(),
    };
    if driver.is_empty() || !graphroot.starts_with('/') || !runroot.starts_with('/') {
        return String::new();
    }
    format!("[{}]", triple)
}

#[cfg(test)]
mod store_specifier_tests {
    use super::store_specifier;

    #[test]
    fn well_formed_triple_becomes_a_bracketed_specifier() {
        assert_eq!(
            store_specifier(
                "overlay@/home/u/.local/share/containers/storage+/run/user/1000/containers"
            ),
            "[overlay@/home/u/.local/share/containers/storage+/run/user/1000/containers]"
        );
    }

    #[test]
    fn incomplete_triples_fall_back_to_the_bare_transport() {
        // A malformed specifier would make skopeo fail on EVERY host; an
        // empty one only fails on hosts whose storage.conf is wrong for
        // rootless, which is the pre-existing behavior.
        assert_eq!(store_specifier(""), "");
        assert_eq!(store_specifier("overlay"), "");
        assert_eq!(store_specifier("overlay@/graph"), "");
        assert_eq!(store_specifier("@/graph+/run"), "");
        assert_eq!(store_specifier("overlay@graph+run"), "");
        // A warning line around the triple must not become part of a
        // bracketed source name with an embedded newline.
        assert_eq!(store_specifier("overlay@/graph+/run\nWARN: something"), "");
    }
}

/// Create an ext4 disk image from a directory's contents.
///
/// When `shrink` is true, runs `resize2fs -M` after creation to minimize the image size.
/// Use `shrink: true` for read-only images (e.g. additionalImageStore) and
/// `shrink: false` for read-write images (e.g. --disk-dir) that need free space.
pub(super) async fn create_disk_from_dir(
    source_dir: &std::path::Path,
    output_path: &std::path::Path,
    shrink: bool,
    holder: Option<&crate::reclaim::Holder>,
) -> Result<()> {
    create_disk_from_dir_as(source_dir, output_path, shrink, StoreReader::Caller, holder).await
}

/// [`create_disk_from_dir`], reading `source_dir` as `reader`.
async fn create_disk_from_dir_as(
    source_dir: &std::path::Path,
    output_path: &std::path::Path,
    shrink: bool,
    reader: StoreReader,
    holder: Option<&crate::reclaim::Holder>,
) -> Result<()> {
    // Each helper runs as `reader` and keeps the owner of `output_path` live while it runs,
    // when it has one.
    let command = |program: &str| {
        let mut command = reader.command(program);
        if let Some(holder) = holder {
            holder.hold_in(&mut command);
        }
        command
    };
    // Calculate directory size for ext4 image sizing
    let dir_size = command("du")
        .args(["-sb", source_dir.to_str().unwrap()])
        .output()
        .await
        .context("calculating directory size")?;

    let size_str = String::from_utf8_lossy(&dir_size.stdout);
    let size_bytes: u64 = size_str
        .split_whitespace()
        .next()
        .and_then(|s| s.parse().ok())
        .unwrap_or(16 * 1024 * 1024);

    // Use 2x the data size for the image. mkfs.ext4 needs space for inodes, journal,
    // superblock, and directory entries — 20% is insufficient for images with many small
    // files (like CA certificate bundles). Since the image is a sparse file, unused space
    // doesn't consume actual disk. After mkfs, we shrink with resize2fs -M.
    let image_size = std::cmp::max(size_bytes * 2, 64 * 1024 * 1024);

    info!(
        "Creating disk image from {}: {} bytes -> {} bytes",
        source_dir.display(),
        size_bytes,
        image_size
    );

    // Create sparse file
    let truncate_status = command("truncate")
        .args(["-s", &image_size.to_string(), output_path.to_str().unwrap()])
        .status()
        .await
        .context("creating sparse file")?;

    if !truncate_status.success() {
        bail!(
            "truncate failed with exit code: {:?}",
            truncate_status.code()
        );
    }

    // Format as ext4 and populate from source directory in one step.
    // Uses mkfs.ext4 -d which doesn't require root (no mount/loop device needed).
    let mkfs = command("mkfs.ext4")
        .args([
            "-q",
            "-F",
            // The guest's page size, which a DAX mount needs, whatever the host's
            // mke2fs.conf picks for a small filesystem.
            "-b",
            "4096",
            "-d",
            source_dir.to_str().unwrap(),
            output_path.to_str().unwrap(),
        ])
        .output()
        .await
        .context("formatting as ext4 with directory contents")?;

    if !mkfs.status.success() {
        bail!(
            "mkfs.ext4 -d failed: {}",
            String::from_utf8_lossy(&mkfs.stderr)
        );
    }

    if shrink {
        // Shrink the filesystem to its minimum size. The sparse file was deliberately
        // oversized to ensure mkfs.ext4 had enough space; resize2fs -M reclaims the slack.
        // Only used for read-only images; read-write images need the free space.
        let resize = command("resize2fs")
            .args(["-M", output_path.to_str().unwrap()])
            .output()
            .await
            .context("shrinking ext4 image")?;

        if !resize.status.success() {
            warn!(
                "resize2fs -M failed (non-fatal): {}",
                String::from_utf8_lossy(&resize.stderr)
            );
        }
    }

    info!("Created disk image: {}", output_path.display());
    Ok(())
}

/// The longest `--runroot` podman accepts before 5.1.0. Older ones stop with "the
/// specified runroot is longer than 50 characters", a guard for the unix socket paths
/// conmon creates below the runroot. containers/podman fcf9327773 removed it once podman
/// and conmon could open longer socket paths. Ubuntu 24.04 ships 4.9.3, and the image
/// cache's own path is already longer than this on a default install.
const PODMAN_RUNROOT_LIMIT: usize = 50;

/// Where a temporary store's runroot is created. Not `std::env::temp_dir()`: TMPDIR can
/// be any length, and the path has to fit `PODMAN_RUNROOT_LIMIT` on every host.
const RUNROOT_PARENT: &str = "/tmp";

const RUNROOT_PREFIX: &str = "fcvm-rr-";

/// Characters of the UUID that names a runroot: a simple UUID, so the name is this
/// store's alone and can be recorded before it exists (`crate::reclaim`).
const RUNROOT_RANDOM_CHARS: usize = 32;

// `/tmp/fcvm-rr-<32 hex>` is 45 bytes. A change here that stops it fitting fails the build.
const _: () = assert!(
    RUNROOT_PARENT.len() + 1 + RUNROOT_PREFIX.len() + RUNROOT_RANDOM_CHARS <= PODMAN_RUNROOT_LIMIT
);

/// A temporary podman store: a graphroot, and a runroot of its own that is removed when
/// this is dropped.
///
/// Every podman call against a temporary store is built by `podman()`, because `--root`
/// alone does not keep the store apart from the default one. `--root` moves only the
/// graphroot. The runroot stays the default one, and podman keeps its record of mounted
/// layers there (`overlay-layers/mountpoints.json`). A store rewrites that record from
/// the layers it knows, so a temporary store sharing the runroot erases the record of
/// every container running in the default store. The next podman process to exit then
/// finds no mounted layer and lazily unmounts the default store's overlay home. Each
/// running container loses its merged root from the host's view: inspect reports no
/// MergedDir and `podman exec -u <name>` fails with "unable to find user" until the
/// container is recreated (#944).
///
/// The runroot is not inside the graphroot, where it would be deleted with the store:
/// that path is too long for podman before 5.1 (`PODMAN_RUNROOT_LIMIT`). It holds lock
/// files, the mount record and the overlay driver's feature checks, a few kilobytes.
struct TempStore {
    graphroot: PathBuf,
    runroot: Runroot,
    /// Keeps the owner of the store's temporaries live while a podman of it runs.
    holder: Option<crate::reclaim::Holder>,
}

/// A temporary store's runroot, removed when this is dropped.
struct Runroot(PathBuf);

impl Runroot {
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Runroot {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_dir_all(&self.0) {
            if error.kind() != std::io::ErrorKind::NotFound {
                warn!(runroot = %self.0.display(), %error, "removing a podman runroot");
            }
        }
    }
}

impl TempStore {
    /// A store at `graphroot` with a new runroot. With `temps`, the runroot is recorded
    /// with that owner before it exists, and every podman of the store keeps the owner
    /// live while it runs.
    fn new(graphroot: &Path, temps: Option<&crate::reclaim::Owner>) -> Result<Self> {
        let path = Path::new(RUNROOT_PARENT)
            .join(format!("{RUNROOT_PREFIX}{}", uuid::Uuid::new_v4().simple()));
        let holder = match temps {
            Some(temps) => {
                temps.record(crate::reclaim::Resource::Temp { path: path.clone() })?;
                Some(temps.holder()?)
            }
            None => None,
        };
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .with_context(|| format!("creating podman runroot {}", path.display()))?;
        Ok(Self {
            graphroot: graphroot.to_path_buf(),
            runroot: Runroot(path),
            holder,
        })
    }

    /// `podman` aimed at this store.
    fn podman(&self) -> tokio::process::Command {
        let mut podman = tokio::process::Command::new("podman");
        if let Some(holder) = &self.holder {
            holder.hold_in(&mut podman);
        }
        podman
            .arg("--root")
            .arg(&self.graphroot)
            .arg("--runroot")
            .arg(self.runroot.path())
            .args(["--storage-driver", "overlay"]);
        podman
    }
}

/// Load `archive` into a new temporary store at `graphroot` and return what podman
/// printed. The store's runroot exists only inside this function, so it is removed on
/// every way out of it.
async fn load_into_temp_store(
    graphroot: &Path,
    archive: &Path,
    temps: &crate::reclaim::Owner,
) -> Result<String> {
    let store = TempStore::new(graphroot, Some(temps))?;
    let output = store
        .podman()
        .arg("load")
        .arg("-i")
        .arg(archive)
        .output()
        .await
        .context("running podman load into storage root")?;
    if !output.status.success() {
        bail!(
            "podman load into storage root failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// Remove a temporary store, logging what could not be removed.
async fn remove_temp_store(dir: &Path) {
    if let Err(e) = remove_store_paths(&[dir.to_path_buf()]).await {
        warn!("removing the temporary podman store: {e:#}");
    }
}

/// Build a podman storage image from a Docker archive.
///
/// Loads the archive into a temporary podman storage root using the overlay driver,
/// then packages the result as an ext4 image. The guest can mount this read-only
/// and use it as an `additionalImageStore`, eliminating the need for `podman load`.
pub async fn build_storage_image(
    archive_path: &std::path::Path,
    output_path: &std::path::Path,
) -> Result<()> {
    // Use output_path's parent (the image-cache dir on btrfs) for temp storage,
    // not /tmp which may be tmpfs with limited space.
    let cache_dir = output_path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("output_path has no parent directory"))?;

    // Temp paths are UUID-keyed because the image-cache dir is shared across VMs and the
    // per-digest flock does not coordinate cross-VM (see `crate::setup::store_temp_path`). A shared
    // "tmp-storage-{pid}" would collide too — separate PID namespaces reuse pid numbers.
    let tmp_dir = cache_dir.join(format!("tmp-storage-{}", uuid::Uuid::new_v4()));
    let tmp_img = crate::setup::store_temp_path(output_path);

    // Both temporaries are recorded before they exist, so a SIGKILLed build leaves them
    // to the next sweep to reclaim (crate::reclaim). Completing the owner removes
    // whatever the build did not remove or rename into place.
    let temps = temp_owner()?;
    for path in [&tmp_dir, &tmp_img] {
        temps.record(crate::reclaim::Resource::Temp { path: path.clone() })?;
    }
    let built = build_storage_image_in(archive_path, output_path, &tmp_dir, &tmp_img, &temps).await;
    complete_temps(temps).await;
    built
}

/// Complete an owner of image-cache temporaries. A temporary that cannot be removed does
/// not fail the operation, as it did not before it was recorded: it stays recorded, and
/// the next sweep tries again.
pub(super) async fn complete_temps(temps: crate::reclaim::Owner) {
    if let Err(error) = temps.complete().await {
        warn!(error = %format!("{error:#}"), "image-cache temporaries remain");
    }
}

async fn build_storage_image_in(
    archive_path: &Path,
    output_path: &Path,
    tmp_dir: &Path,
    tmp_img: &Path,
    temps: &crate::reclaim::Owner,
) -> Result<()> {
    crate::paths::ensure_dir_async(tmp_dir)
        .await
        .context("creating temp storage dir")?;

    // Load the docker archive into a custom podman storage root
    info!(
        "Loading archive into podman storage: {} -> {}",
        archive_path.display(),
        tmp_dir.display()
    );

    let loaded_msg = match load_into_temp_store(tmp_dir, archive_path, temps).await {
        Ok(message) => message,
        Err(e) => {
            remove_temp_store(tmp_dir).await;
            return Err(e);
        }
    };
    info!("podman load output: {}", loaded_msg);

    // Remove podman state files that contain hardcoded paths from the temp dir.
    // Keep only image/layer data directories. When the guest mounts this read-only
    // at a different path, stale state files cause "database graph driver does not match".
    clean_podman_state(tmp_dir, &["overlay", "overlay-images", "overlay-layers"]).await;

    // Package the storage tree as an ext4 image, building into a UUID-keyed temp and
    // atomically renaming (see `crate::setup::store_temp_path`: a shared "<digest>.tmp" lets two VMs
    // mkfs/resize2fs the same file and one's rename ENOENTs the other's in-flight temp).
    let result = create_disk_from_dir_as(
        tmp_dir,
        tmp_img,
        true,
        StoreReader::PodmanUserNamespace,
        Some(&temps.holder()?),
    )
    .await;

    // Clean up temp storage dir regardless of result
    remove_temp_store(tmp_dir).await;

    if let Err(e) = result {
        // Clean up partial .tmp image file on failure
        tokio::fs::remove_file(tmp_img).await.ok();
        return Err(e).context("creating ext4 image from storage dir");
    }

    // Pad, then rename to the final path: the file has its final length from the
    // moment anything can see it.
    if let Err(e) = publish_storage_image(tmp_img, output_path).await {
        // Clean up .tmp image file if publishing fails
        tokio::fs::remove_file(tmp_img).await.ok();
        return Err(e);
    }

    info!("Built storage image: {}", output_path.display());
    Ok(())
}

/// Give the finished storage image its name, with a length virtio-pmem can map: a
/// multiple of 2 MiB ([`crate::storage::pmem::PMEM_ALIGNMENT`]). The added bytes are a
/// hole after the end of the filesystem.
async fn publish_storage_image(built: &Path, output: &Path) -> Result<()> {
    let file = tokio::fs::OpenOptions::new()
        .write(true)
        .open(built)
        .await
        .with_context(|| format!("opening {} to pad it", built.display()))?;
    let len = file.metadata().await?.len();
    file.set_len(len.next_multiple_of(crate::storage::pmem::PMEM_ALIGNMENT))
        .await
        .with_context(|| format!("padding {}", built.display()))?;
    tokio::fs::rename(built, output)
        .await
        .context("renaming storage image to final path")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_published_storage_image_is_a_multiple_of_2_mib() {
        const TWO_MIB: u64 = 2 * 1024 * 1024;
        let dir = tempfile::tempdir().unwrap();
        for (len, padded) in [(TWO_MIB + 4096, 2 * TWO_MIB), (TWO_MIB, TWO_MIB)] {
            let (built, output) = (dir.path().join("built"), dir.path().join("image"));
            std::fs::write(&built, vec![7u8; len as usize]).unwrap();
            publish_storage_image(&built, &output).await.unwrap();
            let bytes = std::fs::read(&output).unwrap();
            assert_eq!(bytes.len() as u64, padded, "from {len} bytes");
            assert!(bytes[..len as usize].iter().all(|byte| *byte == 7));
            assert!(bytes[len as usize..].iter().all(|byte| *byte == 0));
        }
    }

    #[test]
    fn empty_digest_falls_back_to_image_id() {
        // Locally-built image: podman reports an empty .Digest, so the line begins with
        // a tab. The cache key must fall back to the image id (regression test for #623,
        // where `stdout.trim()` ate the leading tab and the fallback was dead code).
        let out = "\tsha256:abc123def456\n";
        let r = parse_image_cache_ref("localhost/foo", out).expect("must parse empty digest");
        assert_eq!(r.cache_key, "abc123def456");
        assert_eq!(r.image_id.as_deref(), Some("sha256:abc123def456"));
    }

    #[test]
    fn present_digest_used_as_cache_key() {
        let out = "sha256:digest9999\tsha256:id0000\n";
        let r = parse_image_cache_ref("localhost/bar", out).expect("must parse");
        assert_eq!(r.cache_key, "digest9999");
        assert_eq!(r.image_id.as_deref(), Some("sha256:id0000"));
    }

    #[test]
    fn empty_image_id_is_an_error() {
        // An empty id (both fields blank) is unusable and must error, not silently key
        // the cache on "".
        assert!(parse_image_cache_ref("localhost/baz", "\t\n").is_err());
    }

    #[test]
    fn missing_separator_is_an_error() {
        assert!(parse_image_cache_ref("localhost/qux", "no-tab-here\n").is_err());
    }

    /// Flag names are assembled here so that the source scan below finds the literal
    /// only where a podman command line is built.
    fn flag(name: &str) -> String {
        format!("--{name}")
    }

    /// The value that follows `flag` on a command line.
    fn flag_value<'a>(args: &[&'a std::ffi::OsStr], flag: &str) -> Option<&'a std::ffi::OsStr> {
        let at = args.iter().position(|arg| *arg == flag)?;
        args.get(at + 1).copied()
    }

    /// The store path build_storage_image uses with the default assets directory.
    fn default_graphroot() -> PathBuf {
        Path::new("/mnt/fcvm-btrfs/image-cache")
            .join(format!("tmp-storage-{}", uuid::Uuid::new_v4()))
    }

    #[test]
    fn a_temporary_store_gets_a_runroot_of_its_own() {
        // #944: with only a graphroot, the temporary store shares the default runroot and
        // erases the mount records of the default store's running containers.
        let graphroot = default_graphroot();
        let first = TempStore::new(&graphroot, None).unwrap();
        let second = TempStore::new(&graphroot, None).unwrap();
        let podman = first.podman();
        let args: Vec<&std::ffi::OsStr> = podman.as_std().get_args().collect();

        assert_eq!(
            flag_value(&args, &flag("root")),
            Some(graphroot.as_os_str())
        );
        assert_eq!(
            flag_value(&args, &flag("runroot")),
            Some(first.runroot.path().as_os_str())
        );
        assert_eq!(
            flag_value(&args, &flag("storage-driver")),
            Some(std::ffi::OsStr::new("overlay"))
        );
        assert!(first.runroot.path().is_dir());
        assert_ne!(first.runroot.path(), second.runroot.path());
    }

    #[test]
    fn the_runroot_fits_what_podman_before_5_1_accepts() {
        let store = TempStore::new(&default_graphroot(), None).unwrap();
        let runroot = store.runroot.path();
        assert!(
            runroot.as_os_str().len() <= PODMAN_RUNROOT_LIMIT,
            "podman before 5.1 refuses this runroot, {} bytes: {runroot:?}",
            runroot.as_os_str().len()
        );
        // Its length does not come from the environment or from the graphroot.
        assert_eq!(runroot.parent(), Some(Path::new(RUNROOT_PARENT)));
    }

    #[test]
    fn the_runroot_is_removed_with_the_store() {
        let store = TempStore::new(&default_graphroot(), None).unwrap();
        let runroot = store.runroot.path().to_path_buf();
        std::fs::create_dir(runroot.join("overlay-layers")).unwrap();
        std::fs::write(runroot.join("overlay-layers/mountpoints.json"), "[]").unwrap();
        drop(store);
        assert!(!runroot.exists(), "{runroot:?} outlived its store");
    }

    /// Source files that name a podman graphroot in code, how often, and why that is fine.
    const GRAPHROOT_FLAG_SITES: &[(&str, usize, &str)] = &[
        (
            "src/commands/podman/image.rs",
            1,
            "TempStore::podman, which pairs the graphroot with a runroot of its own",
        ),
        (
            "fc-mock/src/container.rs",
            1,
            "rootless_storage_args: fc-mock gives its podman an XDG_RUNTIME_DIR of its own \
             (apply_user_ns_env), and that is where a rootless default runroot lives",
        ),
        (
            "fc-agent/src/exec.rs",
            1,
            "not podman: crun's own flag of that name, its state directory, in the `crun \
             exec` of a plain container command",
        ),
        (
            "fc-agent/src/ready.rs",
            1,
            "not podman: crun's own flag of that name, its state directory, in the `crun \
             exec` that waits for a command",
        ),
        (
            "fc-agent/src/snapshot_network.rs",
            3,
            "not podman: crun's own flag of that name, its state directory, in the restore \
             hook's `crun state` and `crun exec` and the two tests of their arguments",
        ),
        (
            "src/fleet/renders/mod.rs",
            1,
            "not podman: corpus_serve.py's flag of that name, the directory of captured \
             pages a replay process serves",
        ),
    ];

    /// Occurrences of the podman graphroot flag in the code part of `line`. Comments
    /// are cut at the first `//`, and a longer flag that starts the same way
    /// (`--rootfs-size`) is another flag.
    fn graphroot_flags_in(line: &str) -> usize {
        let graphroot_flag = flag("root");
        let code = line.split("//").next().unwrap_or_default();
        code.match_indices(&graphroot_flag)
            .filter(|(at, _)| {
                !code[at + graphroot_flag.len()..].starts_with(|next: char| {
                    next.is_ascii_alphanumeric() || next == '-' || next == '_'
                })
            })
            .count()
    }

    #[test]
    fn the_scan_tells_the_graphroot_flag_from_its_neighbours() {
        let graphroot_flag = flag("root");
        for (line, expected) in [
            (format!(".arg(\"{graphroot_flag}\")"), 1),
            (format!("\"{graphroot_flag}=/tmp/store\","), 1),
            (
                format!("[\"{graphroot_flag}\", dir, \"{graphroot_flag}\"]"),
                2,
            ),
            (
                format!("\"{graphroot_flag}fs-size\", \"{graphroot_flag}-dir\""),
                0,
            ),
            (
                format!("/// `{graphroot_flag}` moves only the graphroot"),
                0,
            ),
            (format!("let x = 1; // then pass {graphroot_flag}"), 0),
            (format!("podman {graphroot_flag}"), 1),
        ] {
            assert_eq!(graphroot_flags_in(&line), expected, "{line}");
        }
    }

    /// A hand-built podman call that names a graphroot would bring the shared runroot
    /// back, and tests/test_storage_image_runroot.rs only sees calls that
    /// build_storage_image makes. So every source file that names the flag in code is
    /// listed above with a count and a reason.
    ///
    /// It counts per file, so reformatting or moving a call does not trip it. What it
    /// cannot see: a flag assembled at run time (`format!`, `concat!`), a graphroot chosen
    /// through the environment or a config file (`CONTAINERS_STORAGE_CONF`,
    /// `STORAGE_OPTS`), podman reached through a shell script, a line where `//` inside
    /// a string comes before the flag, and crates other than the three scanned here.
    #[test]
    fn every_podman_graphroot_flag_is_accounted_for() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut found = std::collections::BTreeMap::new();
        let mut pending = vec![
            repo.join("src"),
            repo.join("fc-agent/src"),
            repo.join("fc-mock/src"),
        ];
        while let Some(dir) = pending.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                // The entry's own type, not its target's: an editor's lock file is a
                // dangling symlink with a source file's name (`.#image.rs`).
                let kind = entry.file_type().unwrap();
                if kind.is_dir() {
                    pending.push(path);
                    continue;
                }
                if !(kind.is_file() && path.extension().is_some_and(|extension| extension == "rs"))
                {
                    continue;
                }
                let Ok(bytes) = std::fs::read(&path) else {
                    continue;
                };
                let count: usize = String::from_utf8_lossy(&bytes)
                    .lines()
                    .map(graphroot_flags_in)
                    .sum();
                if count > 0 {
                    let file = path.strip_prefix(repo).unwrap().display().to_string();
                    found.insert(file, count);
                }
            }
        }
        let expected: std::collections::BTreeMap<String, usize> = GRAPHROOT_FLAG_SITES
            .iter()
            .map(|(file, count, _)| (file.to_string(), *count))
            .collect();
        assert_eq!(
            found, expected,
            "a podman call that names a graphroot goes through TempStore::podman, or gets an entry with a reason in GRAPHROOT_FLAG_SITES"
        );

        // The reason fc-mock is listed for, checked where it is decided.
        let fc_mock = std::fs::read_to_string(repo.join("fc-mock/src/container.rs")).unwrap();
        assert!(
            fc_mock.contains("cmd.env(\"XDG_RUNTIME_DIR\""),
            "fc-mock no longer gives podman a runtime directory of its own, so its graphroot needs a runroot"
        );
    }
}

#[cfg(test)]
mod host_pull_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use tokio_util::sync::CancellationToken;

    const ID: &str = "d465dffe275a416c4cf6fbd2dc0470791424c2b58d101f4b18df22d125314521";
    const DIGEST: &str = "feed0000feed0000feed0000feed0000feed0000feed0000feed0000feed0000";

    /// A stand-in for the host's podman. It logs each call. It has the image once a pull
    /// succeeded, or from the start with `has`; `pull` is what its pull does.
    struct FakePodman {
        dir: tempfile::TempDir,
    }

    impl FakePodman {
        fn new(has: bool, tags: &str, pull: &str) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().display().to_string();
            if has {
                std::fs::write(dir.path().join("has"), "").unwrap();
            }
            let script = format!(
                "#!/bin/sh\necho \"$*\" >> {root}/calls\ncase \"$1 $2\" in\n\
                 'image exists') test -e {root}/has; exit ;;\n\
                 'image inspect') test -e {root}/has || {{ echo 'no such image' >&2; exit 125; }}\n\
                 printf 'sha256:{DIGEST}\\t{ID}\\t%s\\n' '{tags}'; exit ;;\n\
                 esac\n{pull}\n"
            );
            let path = dir.path().join("podman");
            std::fs::write(&path, script).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            Self { dir }
        }

        fn path(&self) -> PathBuf {
            self.dir.path().join("podman")
        }

        fn calls(&self) -> Vec<String> {
            std::fs::read_to_string(self.dir.path().join("calls"))
                .unwrap_or_default()
                .lines()
                .map(str::to_owned)
                .collect()
        }

        fn pulled(&self) -> bool {
            self.calls().iter().any(|call| call.starts_with("pull "))
        }

        async fn resolve(&self, image: &str, from_host: bool) -> Result<ImageCacheRef> {
            get_image_cache_ref(self.path().to_str().unwrap(), image, from_host).await
        }
    }

    const TAGS: &str = r#"["docker.io/library/python:3.12-slim","docker.io/library/python:3"]"#;

    #[tokio::test]
    async fn a_guest_pulled_image_asks_the_host_nothing() {
        let podman = FakePodman::new(false, "[]", "exit 1");
        let found = podman.resolve("python:3.12-slim", false).await.unwrap();
        assert_eq!(found.cache_key, "python:3.12-slim");
        assert_eq!(found.image_id, None);
        assert!(podman.calls().is_empty(), "{:?}", podman.calls());
    }

    /// The digest, not the name, keys a host-pulled image, and an image the host has is
    /// not asked of the registry again.
    #[tokio::test]
    async fn an_image_the_host_has_is_not_pulled() {
        let podman = FakePodman::new(true, TAGS, "exit 1");
        let found = podman.resolve("python:3.12-slim", true).await.unwrap();
        assert!(!podman.pulled(), "{:?}", podman.calls());
        assert_eq!(found.cache_key, DIGEST);
        assert_eq!(found.image_id.as_deref(), Some(ID));
        assert_eq!(found.archive_tag, "docker.io/library/python:3.12-slim");
    }

    #[tokio::test]
    async fn an_image_the_host_lacks_is_pulled_by_the_host() {
        let podman = FakePodman::new(false, TAGS, "touch \"$(dirname \"$0\")\"/has");
        let found = podman.resolve("python:3.12-slim", true).await.unwrap();
        assert!(podman.pulled(), "{:?}", podman.calls());
        assert!(
            podman
                .calls()
                .contains(&"pull python:3.12-slim".to_string()),
            "{:?}",
            podman.calls()
        );
        assert_eq!(found.cache_key, DIGEST);
    }

    /// No tag of the image names a digest reference, so the archive gets one of its own:
    /// a store without a name is one the guest finds no image in.
    #[tokio::test]
    async fn a_digest_reference_gets_a_name_of_its_own() {
        let podman = FakePodman::new(true, "[]", "exit 1");
        let image = format!("docker.io/library/python@sha256:{DIGEST}");
        let found = podman.resolve(&image, true).await.unwrap();
        assert_eq!(
            found.archive_tag,
            format!("localhost/fcvm-pull:{}", &ID[..12])
        );
    }

    #[tokio::test]
    async fn a_failed_host_pull_says_what_podman_said_and_that_the_host_pulled() {
        let podman = FakePodman::new(false, "[]", "echo 'manifest unknown' >&2; exit 125");
        let error = podman
            .resolve("python:3.12-slim", true)
            .await
            .expect_err("the pull failed");
        let error = format!("{error:#}");
        assert!(error.contains("manifest unknown"), "{error}");
        assert!(error.contains("the host's podman"), "{error}");
        assert!(error.contains("python:3.12-slim"), "{error}");
    }

    #[tokio::test]
    async fn a_localhost_image_is_never_pulled() {
        let podman = FakePodman::new(false, "[]", "exit 0");
        let error = podman
            .resolve("localhost/app:latest", true)
            .await
            .unwrap_err();
        assert!(!podman.pulled(), "{:?}", podman.calls());
        assert!(format!("{error:#}").contains("no such image"), "{error:#}");
    }

    fn write_index(podman: &FakePodman, text: &str) {
        let images = podman.dir.path().join("overlay-images");
        std::fs::create_dir_all(&images).unwrap();
        std::fs::write(images.join("new"), text).unwrap();
        std::fs::rename(images.join("new"), images.join("images.json")).unwrap();
    }

    /// A burst makes one lookup, and a change of podman's index, as a tag or a pull makes,
    /// makes the next start look again.
    #[tokio::test]
    async fn a_host_image_is_looked_up_once_for_each_version_of_the_index() {
        let podman = FakePodman::new(
            true,
            TAGS,
            "[ \"$1\" = info ] && printf '%s\\toverlay\\n' \"$(dirname \"$0\")\"",
        );
        write_index(&podman, "first");
        let images = HostImages::new(podman.path().to_str().unwrap());
        let image = "python:3.12-slim";
        let inspects = || {
            let calls = podman.calls();
            calls.iter().filter(|c| c.starts_with("image ")).count()
        };
        let (a, b, c) = tokio::join!(images.find(image), images.find(image), images.find(image));
        assert_eq!(a.as_ref().unwrap().cache_key, DIGEST);
        assert!(a == b && b == c);
        assert_eq!(inspects(), 1, "{:?}", podman.calls());

        write_index(&podman, "again");
        assert_eq!(images.find(image).await, a);
        assert_eq!(inspects(), 2, "{:?}", podman.calls());

        // An image that is gone is not answered from memory.
        std::fs::remove_file(podman.dir.path().join("has")).unwrap();
        write_index(&podman, "third");
        assert_eq!(images.find(image).await, None);
        assert!(!podman.pulled(), "{:?}", podman.calls());
    }

    /// Without an index to watch, nothing says when an answer is old.
    #[tokio::test]
    async fn without_an_index_every_start_looks() {
        let podman = FakePodman::new(true, TAGS, "exit 1");
        let images = HostImages::new(podman.path().to_str().unwrap());
        for _ in 0..2 {
            assert!(images.find("python:3.12-slim").await.is_some());
        }
        let inspect = "image inspect python:3.12-slim";
        let calls = podman.calls();
        assert_eq!(calls.iter().filter(|c| c.starts_with(inspect)).count(), 2);
    }

    #[test]
    fn a_run_takes_what_it_was_given_for_its_own_image_only() {
        let found = ImageCacheRef {
            cache_key: DIGEST.to_string(),
            image_id: Some(ID.to_string()),
            archive_tag: "localhost/a:1".to_string(),
        };
        let given = host_image_env("localhost/a:1", &found).unwrap();
        let read = |given, image| given_host_image(given, image);
        assert_eq!(read(Some(&given), "localhost/a:1").unwrap(), Some(found));
        assert_eq!(read(Some(&given), "localhost/b:1").unwrap(), None);
        assert_eq!(read(None, "localhost/a:1").unwrap(), None);
        assert!(read(Some("junk"), "localhost/a:1").is_err());
    }

    /// A shutdown ends a pull that would not end by itself.
    #[tokio::test]
    async fn a_shutdown_ends_the_host_pull() {
        let podman = FakePodman::new(false, "[]", "exec sleep 100000");
        let cancel = CancellationToken::new();
        cancel.cancel();
        let path = podman.path();
        let pull = pull_host_image(path.to_str().unwrap(), "python:3.12-slim", &cancel);
        let error = tokio::time::timeout(std::time::Duration::from_secs(120), pull)
            .await
            .expect("the cancelled pull did not end")
            .expect_err("a cancelled pull is a failure");
        assert!(format!("{error:#}").contains("interrupted"), "{error:#}");
    }
}
