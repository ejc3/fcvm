//! A container image given as a file: `docker-archive:<path>`, what `podman save` and
//! `skopeo copy` write. A run attaches the file and the guest loads it, so a host without
//! podman can run it.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Deserialize;

const PREFIX: &str = "docker-archive:";

/// The file `image` names, when it names one.
pub fn path_of(image: &str) -> Option<PathBuf> {
    image.strip_prefix(PREFIX).map(PathBuf::from)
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

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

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
