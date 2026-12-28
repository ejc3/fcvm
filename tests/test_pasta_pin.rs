//! Both pasta builds pin the same upstream commit and the same verified archive, the
//! commit with fcvm's carried patches applied. `fcvm setup` (src/setup/pasta.rs) and
//! scripts/build-passt.sh must agree on both, or a host builds a pasta that differs
//! from CI's. scripts/publish-passt-archive.sh makes that archive from the patches, and
//! no source embeds a patch: the fcvm binary carries none of passt's code.
//!
//! The fill_build_dir tests run `fill_build_dir()` from scripts/build-passt.sh, the
//! step that decides what that script builds from, and the packing test runs
//! `pack_tree()` from scripts/publish-passt-archive.sh.

use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// The pin contains the upstream fix that keeps `-a`, `-g` and `-n` on a host
/// without IPv4 (4e8aa70379a3). It also contains 3f57f0382f6a, the upstream
/// merge of the addr_seen fix for issue #661 that this repo used to carry as a
/// patch (stable patch-id 340576aef02fa19411e69e3587566f3c4950057a):
/// It also contains e055de0, the upstream copy of the fix that keeps
/// `flow_log_()` from reading the state of a NULL flow, which this repo carried
/// as scripts/passt-flow-log-null-flow.patch (the two diffs are the same):
/// `git merge-base --is-ancestor 3f57f0382f6a f65ebe0cb0ae` and
/// `git merge-base --is-ancestor e055de0 f65ebe0cb0ae` hold upstream.
/// Nothing here checks that ancestry, so a later pin has to be checked the same
/// way.
const PINNED_COMMIT: &str = "f65ebe0cb0ae6f7c1cfa75721b749c4a8368d919";
/// passt.top's snapshot archive of the pin, which scripts/publish-passt-archive.sh
/// patches.
const UPSTREAM_ARCHIVE_SHA256: &str =
    "9343080edb28514ab6a89d602ab7e1240c1956ac71f2bcadc82a6cd2f5ae5656";
/// The archive both builds build: the pin with the patches below applied, as
/// scripts/publish-passt-archive.sh packs it, uploaded as a release asset.
const ARCHIVE_SHA256: &str = "f4cb23a5debb49b8390d0a6728665a2cef3f995c5eacc8bd62b120d6362e4fca";

/// Every carried patch, in the order scripts/publish-passt-archive.sh applies them,
/// pinned by content: a patch that changes needs a new archive. All but the last five serve
/// the pastas of a namespace pool (`fcvm netpool serve`): an option to run without the
/// neighbour listener, and four that give the control socket a reset answered with
/// a status (`src/network/pesto.rs` is the client). Of the last five, one keeps pasta
/// from taking the bridge's MAC address for the guest's, one keeps it from going through
/// its table of connections after every few events, one keeps it from writing all of
/// its empty packet tables at start, and two size the TCP window for a connection to this
/// host by the space in pasta's send buffer.
const PATCHES: &[(&str, &str)] = &[
    (
        "scripts/passt-no-neigh-notify.patch",
        "2de3d6f7879db82d397e8b99b462dbed6b6947bfb02202c4784d3edeabb25242",
    ),
    (
        "scripts/passt-control-1-forget-guest.patch",
        "859f3c402c6aa886414d1e52bfcbd083e6317ec955018f22e6c15f9c5b965963",
    ),
    (
        "scripts/passt-control-2-async-conf-socket.patch",
        "684e0501192e92134f96eb5f2cf279f7851f5fb7d1370438028f319ecb24b993",
    ),
    (
        "scripts/passt-control-3-reset-request.patch",
        "7ad449cec21acd3fc5746b9ea8c36da3a02eea3f2163528286e2422d2268529b",
    ),
    (
        "scripts/passt-control-4-reset-test.patch",
        "6f90a93055df2387be9b0636abb14bf155a71856c4d06ed58d76284c2a46fcb9",
    ),
    (
        "scripts/passt-skip-empty-fwd-sync.patch",
        "a2c48027aefeb1e159d67a7d388fa3fce3b738c11b442602e8f4730f38d052c0",
    ),
    (
        "scripts/passt-guest-mac.patch",
        "37f02d8e98d3675e75eeb5d45e9606f02e33df4958314d5d319cd12546a50c0d",
    ),
    (
        "scripts/passt-flow-table-walks.patch",
        "3734da56a800d2e55599aa79276799274a582dfe30fc8c41a54599470f8b718e",
    ),
    (
        "scripts/passt-pool-init.patch",
        "c333b2e5f21d0db687f273f6432b87d0a2a3529437c1db484caf112b6346327f",
    ),
    (
        "scripts/passt-window-1-underflow.patch",
        "c6499c069f5b55ba807501306c5811deae36d76ae460a8ab5525622bb5fe4707",
    ),
    (
        "scripts/passt-window-2-local.patch",
        "d598d0f1dc472cdb3502bc4d1384739efb980aede2a37dbf2bbda19efdfb62c0",
    ),
];

fn in_manifest(path: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(path)
}

fn read(path: &str) -> String {
    std::fs::read_to_string(in_manifest(path)).unwrap_or_else(|e| panic!("reading {path}: {e}"))
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// The patched archive's file name: the pin and the first 12 hex digits of the
/// sha256 of the patches, concatenated in order, as scripts/publish-passt-archive.sh
/// names it.
fn archive_file() -> String {
    let mut all = Vec::new();
    for (file, _) in PATCHES {
        all.extend(std::fs::read(in_manifest(file)).unwrap());
    }
    format!(
        "passt-{PINNED_COMMIT}-fcvm-{}.tar.xz",
        &sha256_hex(&all)[..12]
    )
}

#[test]
fn both_pasta_builds_pin_the_same_patched_archive() {
    let config: toml::Value = toml::from_str(&read("rootfs-config.toml")).unwrap();
    assert_eq!(config["pasta"]["commit"].as_str(), Some(PINNED_COMMIT));
    assert_eq!(
        config["pasta"]["repo"].as_str(),
        Some("https://passt.top/passt")
    );
    assert_eq!(
        config["pasta"]["archive_sha256"].as_str(),
        Some(ARCHIVE_SHA256)
    );

    let script = read("scripts/build-passt.sh");
    for (name, value) in [
        ("PASST_COMMIT", PINNED_COMMIT),
        ("PASST_TARBALL_SHA256", ARCHIVE_SHA256),
    ] {
        assert!(
            script
                .lines()
                .any(|line| line == format!("{name}=\"{value}\"")),
            "runner build must use the same upstream commit and verified archive: {name}"
        );
    }

    // The carried patches: pinned by content, and listed by the script that makes the
    // archive, in order.
    let publish = read("scripts/publish-passt-archive.sh");
    assert!(
        publish
            .lines()
            .any(|line| line == format!("UPSTREAM_SHA256=\"{UPSTREAM_ARCHIVE_SHA256}\"")),
        "scripts/publish-passt-archive.sh must patch the pinned upstream archive"
    );
    let mut at = 0;
    for (file, sha256) in PATCHES {
        assert_eq!(
            sha256_hex(read(file).as_bytes()),
            *sha256,
            "{file} changed; re-review it, update its hash, and publish and pin a new archive"
        );
        let found = publish[at..]
            .find(&format!("\n    {file}\n"))
            .unwrap_or_else(|| {
                panic!("scripts/publish-passt-archive.sh must apply {file}, in order")
            });
        at += found + 1;
    }
    let carried = std::fs::read_dir(in_manifest("scripts"))
        .unwrap()
        .filter_map(|entry| entry.unwrap().file_name().into_string().ok())
        .filter(|name| name.starts_with("passt-") && name.ends_with(".patch"))
        .count();
    assert_eq!(
        carried,
        PATCHES.len(),
        "a scripts/passt-*.patch the archive does not carry"
    );

    // The addr_seen fix that this repo once carried is in the pin; its patch
    // files must stay deleted so no archive re-applies an upstream change.
    for patch in [
        "pasta/patches/0001-tap-dont-let-overheard-traffic-move-addr_seen.patch",
        "scripts/passt-addr-seen.patch",
    ] {
        assert!(
            !in_manifest(patch).exists(),
            "upstream already contains {patch}"
        );
    }
}

/// Both builds take the patched archive from the release asset the publish script
/// uploads, named for the patches it carries, so a patch edited without a new
/// archive fails here instead of building the old patch set.
#[test]
fn both_pasta_builds_fetch_the_archive_named_for_the_carried_patches() {
    let config: toml::Value = toml::from_str(&read("rootfs-config.toml")).unwrap();
    let archives: Vec<&str> = config["pasta"]["archives"]
        .as_array()
        .expect("[pasta] archives is a list")
        .iter()
        .map(|url| url.as_str().unwrap())
        .collect();
    assert_eq!(
        archives,
        [format!(
            "https://github.com/ejc3/fcvm/releases/download/passt-{}/{}",
            &PINNED_COMMIT[..12],
            archive_file()
        )],
        "the release asset scripts/publish-passt-archive.sh uploads"
    );

    let script = read("scripts/build-passt.sh");
    let line = script
        .lines()
        .find_map(|line| line.strip_prefix("PASST_TARBALL_URLS=\""))
        .and_then(|rest| rest.strip_suffix('"'))
        .expect("scripts/build-passt.sh sets PASST_TARBALL_URLS");
    let expanded = line
        .replace("${PASST_COMMIT:0:12}", &PINNED_COMMIT[..12])
        .replace("${PASST_COMMIT}", PINNED_COMMIT);
    assert_eq!(
        expanded.split(' ').collect::<Vec<_>>(),
        archives,
        "scripts/build-passt.sh and rootfs-config.toml must list the same sources"
    );

    let setup = read("src/setup/pasta.rs");
    assert!(
        !setup.contains("\"clone\"") && !setup.contains("\"apply\""),
        "src/setup/pasta.rs must build the verified archive as it is"
    );
}

/// The carried patches are passt's code (GPL-2.0-or-later), and the fcvm binary
/// must carry none of it: the build takes them from the patched archive. This fails
/// if any Rust source outside `tests/` embeds a `scripts/passt-*.patch` with
/// `include_str!` or `include_bytes!`, as src/setup/pasta.rs did.
#[test]
fn no_source_embeds_a_passt_patch() {
    fn walk(dir: &Path, found: &mut Vec<String>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name().to_string_lossy().into_owned();
            let kind = entry.file_type().unwrap();
            let path = entry.path();
            if kind.is_dir() {
                if !(name.starts_with('.')
                    || name == "target"
                    || name == "tests"
                    || name == "node_modules")
                {
                    walk(&path, found);
                }
            } else if kind.is_file() && name.ends_with(".rs") {
                let text = std::fs::read_to_string(&path).unwrap();
                for (n, line) in text.lines().enumerate() {
                    let embeds = line.contains("include_str!") || line.contains("include_bytes!");
                    if embeds && line.contains("passt-") && line.contains(".patch") {
                        found.push(format!("{}:{}: {}", path.display(), n + 1, line.trim()));
                    }
                }
            }
        }
    }
    let mut found = Vec::new();
    walk(Path::new(env!("CARGO_MANIFEST_DIR")), &mut found);
    assert!(
        found.is_empty(),
        "sources embed passt patches, so the binary would carry passt's code:\n{}",
        found.join("\n")
    );
}

/// `fill_build_dir()` from scripts/build-passt.sh, verbatim. It is extracted and
/// not sourced, so no test here can reach the script's download from upstream,
/// its build or its install.
fn fill_build_dir_source() -> String {
    let script = read("scripts/build-passt.sh");
    let start = script
        .find("fill_build_dir() {")
        .expect("scripts/build-passt.sh has no fill_build_dir()");
    let rest = &script[start..];
    let end = rest
        .find("\n}\n")
        .expect("fill_build_dir() has no closing brace")
        + 2;
    rest[..end].to_string()
}

/// `fetch_archive()` from scripts/build-passt.sh, which `fill_build_dir()` calls.
fn fetch_archive_source() -> String {
    let script = read("scripts/build-passt.sh");
    let start = script
        .find("fetch_archive() {")
        .expect("scripts/build-passt.sh has no fetch_archive()");
    let rest = &script[start..];
    let end = rest
        .find("\n}\n")
        .expect("fetch_archive() has no closing brace")
        + 2;
    rest[..end].to_string()
}

/// Call `fill_build_dir <kept> <build> <url> <sha256>` under the script's own shell
/// options. `build` is created empty first, as the script
/// creates it with `mktemp -d`.
fn fill_build_dir(kept: &Path, build: &Path, url: &str, sha256: &str) -> Output {
    std::fs::create_dir_all(build).unwrap();
    // The arguments go through the environment and are never pasted into the
    // program text.
    let program = format!(
        "set -euo pipefail\n{}\n{}\nfill_build_dir \"$KEPT\" \"$BUILD\" \"$URL\" \"$SHA256\"\n",
        fetch_archive_source(),
        fill_build_dir_source()
    );
    Command::new("bash")
        .arg("-c")
        .arg(program)
        .env("KEPT", kept)
        .env("BUILD", build)
        .env("URL", url)
        .env("SHA256", sha256)
        .env("PASST_FETCH_RETRY_DELAY", "0")
        .output()
        .expect("running bash")
}

fn said(run: &Output) -> String {
    format!(
        "{}\nstdout: {}\nstderr: {}",
        run.status,
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    )
}

/// How many times `flow.h` in `tree` carries the fixture's marker line: 1 in a
/// tree extracted from the fixture archive.
fn guards(tree: &Path) -> usize {
    std::fs::read_to_string(tree.join("flow.h"))
        .unwrap_or_else(|e| panic!("reading flow.h in {}: {e}", tree.display()))
        .matches("return f ? f->state : FLOW_STATE_FREE;")
        .count()
}

/// A stand-in for the patched archive: one top-level directory holding a
/// `Makefile` and a `flow.h` of one marker line (the NULL-flow guard of
/// upstream's `flow_log_state()`), so no copy of upstream's source is kept here.
struct Fixture {
    dir: tempfile::TempDir,
    url: String,
    sha256: String,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let tree = dir.path().join("tree/passt-fixture");
        std::fs::create_dir_all(&tree).unwrap();
        std::fs::write(
            tree.join("flow.h"),
            "\treturn f ? f->state : FLOW_STATE_FREE;\n",
        )
        .unwrap();
        std::fs::write(tree.join("Makefile"), "all:\n").unwrap();
        let archive = dir.path().join("passt-fixture.tar.xz");
        let packed = Command::new("tar")
            .arg("-cJf")
            .arg(&archive)
            .arg("-C")
            .arg(dir.path().join("tree"))
            .arg("passt-fixture")
            .output()
            .expect("running tar");
        assert!(
            packed.status.success(),
            "packing the fixture: {}",
            said(&packed)
        );
        let sha256 = sha256_hex(&std::fs::read(&archive).unwrap());
        let url = format!("file://{}", archive.display());
        Self { dir, url, sha256 }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }
}

/// A run that is killed after `tar` has written `Makefile` and before it has
/// written the rest leaves a partial tree. Taken for a finished one, it makes the
/// next run build from it. The directory left here sits under the very name the
/// next run keeps its source under.
#[test]
fn a_half_made_source_directory_is_never_built_from() {
    let fx = Fixture::new();
    let kept = fx.path("passt-build-0123456789ab");
    std::fs::create_dir_all(&kept).unwrap();
    std::fs::write(kept.join("Makefile"), "all:\n").unwrap();
    assert!(!kept.join("flow.h").exists());

    let build = fx.path("passt-build-0123456789ab.build.next-run");
    let run = fill_build_dir(&kept, &build, &fx.url, &fx.sha256);
    assert!(
        run.status.success(),
        "fill_build_dir failed: {}",
        said(&run)
    );
    assert_eq!(
        guards(&build),
        1,
        "the next run would build a partial tree: it took the half-made directory \
         for a finished one. {}",
        said(&run)
    );

    // Whatever holds the kept name without being a finished tree is not this
    // run's to change, and a copy this run could not keep is removed.
    assert!(
        !kept.join("flow.h").exists(),
        "the half-made directory was modified"
    );
    let left: Vec<String> = std::fs::read_dir(fx.dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains(".stage."))
        .collect();
    assert!(left.is_empty(), "staging directories left behind: {left:?}");
}

/// The source a run keeps for later runs is the verified tree, and a later run
/// builds from it with no download.
#[test]
fn a_kept_source_tree_serves_a_later_run_without_a_download() {
    let fx = Fixture::new();
    let kept = fx.path("passt-build-0123456789ab");

    let first_build = fx.path("passt-build-0123456789ab.build.first");
    let first = fill_build_dir(&kept, &first_build, &fx.url, &fx.sha256);
    assert!(first.status.success(), "first run: {}", said(&first));
    assert_eq!(guards(&first_build), 1);
    assert_eq!(guards(&kept), 1, "the kept tree is not the verified one");

    let nowhere = format!("file://{}", fx.path("absent.tar.xz").display());
    let second_build = fx.path("passt-build-0123456789ab.build.second");
    let second = fill_build_dir(&kept, &second_build, &nowhere, &fx.sha256);
    assert!(
        second.status.success(),
        "a run with a kept tree still needed the archive: {}",
        said(&second)
    );
    assert_eq!(guards(&second_build), 1);
}

/// The checksum stops a run before anything is extracted, and nothing appears
/// under the kept name.
#[test]
fn an_archive_with_the_wrong_checksum_is_neither_extracted_nor_kept() {
    let fx = Fixture::new();
    let kept = fx.path("passt-build-0123456789ab");
    let build = fx.path("passt-build-0123456789ab.build.only");
    let run = fill_build_dir(&kept, &build, &fx.url, &"0".repeat(64));
    assert!(
        !run.status.success(),
        "a wrong checksum was accepted: {}",
        said(&run)
    );
    assert!(!build.join("flow.h").exists(), "the archive was extracted");
    assert!(!kept.exists(), "a tree was kept from an unverified archive");
}

/// A source that does not answer, or serves other bytes, costs its attempts and
/// the next source is tried; only when no source serves the pinned archive does
/// the run fail (#1008).
#[test]
fn a_source_that_fails_falls_through_to_the_next_one() {
    let fx = Fixture::new();
    let other = fx.path("other.tar.xz");
    std::fs::write(&other, b"not the pinned archive").unwrap();
    let absent = format!("file://{}", fx.path("absent.tar.xz").display());
    let wrong = format!("file://{}", other.display());
    for (i, first) in [&absent, &wrong].into_iter().enumerate() {
        let kept = fx.path(&format!("passt-build-0123456789a{i}"));
        let build = fx.path(&format!("passt-build-0123456789a{i}.build.only"));
        let run = fill_build_dir(&kept, &build, &format!("{first} {}", fx.url), &fx.sha256);
        assert!(
            run.status.success(),
            "{first} failed and the pinned archive behind it was not tried: {}",
            said(&run)
        );
        assert_eq!(guards(&build), 1);
    }

    let kept = fx.path("passt-build-0123456789b0");
    let build = fx.path("passt-build-0123456789b0.build.only");
    let run = fill_build_dir(&kept, &build, &format!("{absent} {wrong}"), &fx.sha256);
    assert!(
        !run.status.success(),
        "no source served the archive: {}",
        said(&run)
    );
    assert!(!build.join("flow.h").exists(), "the archive was extracted");
}

/// `pack_tree()` from scripts/publish-passt-archive.sh, verbatim.
fn pack_tree_source() -> String {
    let script = read("scripts/publish-passt-archive.sh");
    let start = script
        .find("pack_tree() {")
        .expect("scripts/publish-passt-archive.sh has no pack_tree()");
    let rest = &script[start..];
    let end = rest
        .find("\n}\n")
        .expect("pack_tree() has no closing brace")
        + 2;
    rest[..end].to_string()
}

fn pack(parent: &Path, name: &str, out: &Path, umask: &str) -> String {
    let program = format!(
        "set -euo pipefail\numask {umask}\n{}\npack_tree \"$PARENT\" \"$NAME\" \"$OUT\"\n",
        pack_tree_source()
    );
    let run = Command::new("bash")
        .arg("-c")
        .arg(program)
        .env("PARENT", parent)
        .env("NAME", name)
        .env("OUT", out)
        .output()
        .expect("running bash");
    assert!(run.status.success(), "pack_tree: {}", said(&run));
    sha256_hex(&std::fs::read(out).unwrap())
}

/// The archive's sha256 is what both builds pin, and anyone who runs the publish
/// script must get the same bytes: the archive may depend on the tree's paths and
/// contents only, not on when the files were written, their modes or the umask.
/// A changed content must change the archive.
#[test]
fn the_patched_archive_packs_reproducibly() {
    let dir = tempfile::tempdir().unwrap();
    let make = |root: &str, content: &str| {
        let tree = dir.path().join(root).join("passt-x");
        std::fs::create_dir_all(tree.join("doc")).unwrap();
        std::fs::write(tree.join("udp.c"), content).unwrap();
        std::fs::write(tree.join("doc/README"), "readme\n").unwrap();
        std::fs::write(tree.join("Makefile"), "all:\n").unwrap();
        tree
    };
    make("a", "int x;\n");
    let second = make("b", "int x;\n");
    // Different modes and times for the same paths and contents.
    let touched = Command::new("touch")
        .args(["-d", "2001-02-03 04:05:06"])
        .arg(second.join("udp.c"))
        .arg(second.join("doc"))
        .status()
        .unwrap();
    assert!(touched.success());
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(
        second.join("Makefile"),
        std::fs::Permissions::from_mode(0o600),
    )
    .unwrap();

    let a = pack(
        &dir.path().join("a"),
        "passt-x",
        &dir.path().join("a.tar.xz"),
        "022",
    );
    let b = pack(
        &dir.path().join("b"),
        "passt-x",
        &dir.path().join("b.tar.xz"),
        "077",
    );
    assert_eq!(a, b, "the same tree packed to different archives");

    let changed = make("c", "int y;\n");
    let c = pack(
        &dir.path().join("c"),
        "passt-x",
        &dir.path().join("c.tar.xz"),
        "022",
    );
    assert!(changed.exists());
    assert_ne!(a, c, "a changed file did not change the archive");
}
