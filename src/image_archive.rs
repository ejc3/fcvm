//! A container image given as a file, so a host without podman can run it.
//!
//! `docker-archive:<path>` is what `podman save` and `skopeo copy` write. A run attaches the
//! file and the guest loads it. `podman-store:<path>` is an ext4 image of a podman store
//! (`overlay/`, `overlay-images/` and `overlay-layers/`) that holds one image. A run attaches
//! it, the guest mounts it, and podman runs the image from there with nothing to load.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Deserialize;

const PREFIX: &str = "docker-archive:";
const STORE_PREFIX: &str = "podman-store:";
/// Where a store lists its images.
const STORE_IMAGES: &str = "/overlay-images/images.json";

/// The file `image` names, when it names one.
pub fn path_of(image: &str) -> Option<PathBuf> {
    image.strip_prefix(PREFIX).map(PathBuf::from)
}

/// The file `image` names, when it names a podman store.
pub fn store_path_of(image: &str) -> Option<PathBuf> {
    image.strip_prefix(STORE_PREFIX).map(PathBuf::from)
}

/// What names the image in the file at `path`. A name is text, so the path has to be.
pub fn name_of(path: &Path) -> Result<String> {
    let text = path
        .to_str()
        .with_context(|| format!("{} is not UTF-8", path.display()))?;
    Ok(format!("{PREFIX}{text}"))
}

/// What a run needs to know of the image in an archive.
#[derive(Debug, PartialEq, Eq)]
pub struct ArchivedImage {
    /// The name it goes by once it is loaded: the first tag its manifest gives it.
    pub name: String,
    pub labels: BTreeMap<String, String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Manifest {
    config: String,
    repo_tags: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct Config {
    config: Option<RunConfig>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RunConfig {
    labels: Option<BTreeMap<String, String>>,
}

pub fn read(archive: &Path) -> Result<ArchivedImage> {
    read_image(archive).with_context(|| format!("the image in {}", archive.display()))
}

fn read_image(archive: &Path) -> Result<ArchivedImage> {
    let images: Vec<Manifest> = member(archive, "manifest.json")?;
    let image = images
        .into_iter()
        .next()
        .context("manifest.json is empty")?;
    let name = image
        .repo_tags
        .and_then(|tags| tags.into_iter().next())
        .context("it has no tag to run it by")?;
    let config: Config = member(archive, &image.config)?;
    let labels = config.config.and_then(|run| run.labels).unwrap_or_default();
    Ok(ArchivedImage { name, labels })
}

/// The JSON file `name` of the archive. The layers are skipped, not read.
fn member<T: serde::de::DeserializeOwned>(archive: &Path, name: &str) -> Result<T> {
    let mut archive = tar::Archive::new(std::fs::File::open(archive)?);
    for entry in archive.entries_with_seek()? {
        let entry = entry?;
        if entry.path()?.to_str() == Some(name) {
            return serde_json::from_reader(entry).with_context(|| name.to_string());
        }
    }
    anyhow::bail!("it holds no {name}, so it is no Docker archive")
}

#[derive(Deserialize)]
struct StoredImage {
    names: Option<Vec<String>>,
}

/// The name of the image in the store at `store`, an ext4 image. debugfs reads it, which
/// needs no mount and no root.
pub fn name_in_store(store: &Path) -> Result<String> {
    let output = std::process::Command::new("debugfs")
        .arg("-R")
        .arg(format!("cat {STORE_IMAGES}"))
        .arg(store)
        .output()
        .context("running debugfs to read the image store")?;
    // debugfs exits 0 for a file that is not there and says so only on stderr.
    let images: Vec<StoredImage> = serde_json::from_slice(&output.stdout).with_context(|| {
        format!(
            "{} is no podman store: reading {STORE_IMAGES} in it: {}",
            store.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        )
    })?;
    let [image] = images.as_slice() else {
        anyhow::bail!("{} holds {} images, not one", store.display(), images.len());
    };
    let name = image.names.as_deref().and_then(|names| names.first());
    name.cloned()
        .with_context(|| format!("the image in {} has no name to run it by", store.display()))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// An ext4 image at `path` whose store lists `images`, or lists nothing for `None`.
    pub(crate) fn write_store(path: &Path, images: Option<&str>) {
        let dir = tempfile::tempdir().unwrap();
        if let Some(images) = images {
            std::fs::create_dir(dir.path().join("overlay-images")).unwrap();
            std::fs::write(dir.path().join(&STORE_IMAGES[1..]), images).unwrap();
        }
        std::fs::File::create(path)
            .unwrap()
            .set_len(4 << 20)
            .unwrap();
        let made = std::process::Command::new("mkfs.ext4")
            .args(["-q", "-F", "-d"])
            .args([dir.path(), path])
            .output()
            .unwrap();
        assert!(made.status.success(), "{made:?}");
    }

    #[test]
    fn a_store_names_its_one_image_or_says_why_it_cannot_run() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.ext4");
        let named = |images: Option<&str>| {
            write_store(&path, images);
            name_in_store(&path).map_err(|error| format!("{error:#}"))
        };
        assert_eq!(
            named(Some(r#"[{"id":"1","names":["localhost/www:a"]}]"#)),
            Ok("localhost/www:a".to_string())
        );
        for (images, why) in [
            (None, "is no podman store"),
            (Some("[]"), "holds 0 images"),
            (
                Some(r#"[{"names":["a"]},{"names":["b"]}]"#),
                "holds 2 images",
            ),
            (Some(r#"[{"id":"1"}]"#), "has no name"),
        ] {
            let error = named(images).unwrap_err();
            assert!(error.contains(why), "{images:?}: {error}");
        }
    }

    /// A Docker archive with `manifest` and one image config, at `path`.
    pub(crate) fn write(path: &Path, manifest: &str, config: &str) {
        let mut archive = tar::Builder::new(std::fs::File::create(path).unwrap());
        for (name, bytes) in [
            ("layer.tar", "layer"),
            ("config.json", config),
            ("manifest.json", manifest),
        ] {
            let mut header = tar::Header::new_gnu();
            header.set_size(bytes.len() as u64);
            header.set_mode(0o644);
            archive
                .append_data(&mut header, name, bytes.as_bytes())
                .unwrap();
        }
        archive.finish().unwrap();
    }

    /// An archive of an image tagged `tag`.
    pub(crate) fn tagged(path: &Path, tag: &str) {
        let manifest = format!(r#"[{{"Config":"config.json","RepoTags":["{tag}"]}}]"#);
        write(path, &manifest, r#"{"config":{"Labels":{"a":"b"}}}"#);
    }

    /// A name that lost bytes of its path would name another file.
    #[test]
    fn a_path_is_named_as_it_is_or_not_at_all() {
        use std::os::unix::ffi::OsStrExt;
        let path = Path::new("/cache/a.tar");
        assert_eq!(path_of(&name_of(path).unwrap()).unwrap(), path);
        let odd = Path::new(std::ffi::OsStr::from_bytes(b"/cache/\xff.tar"));
        assert!(name_of(odd).is_err());
    }

    #[test]
    fn an_archive_names_its_image_and_its_labels() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("image.tar");
        tagged(&path, "localhost/player:fleet");
        let image = read(&path).unwrap();
        assert_eq!(image.name, "localhost/player:fleet");
        assert_eq!(image.labels["a"], "b");
        // An image built with no label has no such key, or null.
        let manifest = r#"[{"Config":"config.json","RepoTags":["x:y"]}]"#;
        for config in ["{}", r#"{"config":{"Labels":null}}"#] {
            write(&path, manifest, config);
            assert!(read(&path).unwrap().labels.is_empty(), "{config}");
        }
    }

    #[test]
    fn an_archive_that_cannot_run_says_why() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("image.tar");
        let error = || format!("{:#}", read(&path).unwrap_err());
        assert!(error().contains("image.tar"), "{}", error());
        write(&path, r#"[{"Config":"config.json","RepoTags":null}]"#, "{}");
        assert!(error().contains("no tag"), "{}", error());
        write(
            &path,
            r#"[{"Config":"gone.json","RepoTags":["x:y"]}]"#,
            "{}",
        );
        assert!(error().contains("no gone.json"), "{}", error());
    }
}
