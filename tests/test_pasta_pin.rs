//! Both pasta builds pin the same upstream commit, the same verified archive,
//! and the same carried patches. `fcvm setup` (src/setup/pasta.rs) and
//! scripts/build-passt.sh must agree on all three, or a host builds a pasta that
//! differs from CI's. A patch is dropped once the pin moves past its upstream
//! merge.
//!
//! The last four tests run `fill_build_dir()` from scripts/build-passt.sh, the
//! step that decides what that script builds from.

use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// The pin contains the upstream fix that keeps `-a`, `-g` and `-n` on a host
/// without IPv4 (4e8aa70379a3). It also contains 3f57f0382f6a, the upstream
/// merge of the addr_seen fix for issue #661 that this repo used to carry as a
/// patch (stable patch-id 340576aef02fa19411e69e3587566f3c4950057a):
/// `git merge-base --is-ancestor 3f57f0382f6a a39d958da8eb` holds upstream.
/// Nothing here checks that ancestry, so a later pin has to be checked the same
/// way.
const PINNED_COMMIT: &str = "a39d958da8eb1ca6b582648f328408623f0a04e4";
const ARCHIVE_SHA256: &str = "156080a3260005ca99f428caa800c52e7e326d49ef55d9d8783992a01715eff3";

/// `scripts/passt-flow-log-null-flow.patch`, carried on top of the pin and
/// applied by both build paths, so it is hashed into the pasta binary's
/// identity. It is the fix prepared for upstream, as `git format-patch` wrote
/// it. Pinning its content keeps the patch and the archive from drifting apart;
/// `the_carried_patch_keeps_flow_log_from_reading_a_null_flows_state` checks
/// what the patch does.
const PATCH_FILE: &str = "scripts/passt-flow-log-null-flow.patch";
const PATCH_SHA256: &str = "b3301e2cbc804afa1a00bc362a9867fb900c0c9439cbe5869a35bb82b8fde31e";

/// Every carried patch, in the order both builds apply them, pinned by content.
/// The first is the NULL-flow fix above; the rest serve the pastas of a
/// namespace pool (`fcvm netpool serve`): an option to run without the
/// neighbour listener, and four that give the control socket a reset answered
/// with a status (`src/network/pesto.rs` is the client).
const PATCHES: &[(&str, &str)] = &[
    (PATCH_FILE, PATCH_SHA256),
    (
        "scripts/passt-no-neigh-notify.patch",
        "cdeb7aac1a12cd0c665a8e0de7ea7984f1d83e1d66a7310049470129343f2490",
    ),
    (
        "scripts/passt-control-1-forget-guest.patch",
        "f4ddcf3659fcefc9d28ca5a5bb99658551dedac55bf5efb6aa31d29b71183622",
    ),
    (
        "scripts/passt-control-2-async-conf-socket.patch",
        "66bd54ea5720b68473d209db2f8f71a0dd3712024c92b34163d4a443a4b2afb1",
    ),
    (
        "scripts/passt-control-3-reset-request.patch",
        "6c3b5c7c49af290f18f257393c9a60b4fe124240d501ec990171a54ce0e5f7fc",
    ),
    (
        "scripts/passt-control-4-reset-test.patch",
        "91399ce945e196f81d885f2adc700ba3a2fa58690b27eff80f1e9839890f184d",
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

#[test]
fn both_pasta_builds_pin_the_same_upstream_commit_and_patch() {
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

    // The carried patches: pinned by content, and applied by both build paths in one
    // order.
    let setup = read("src/setup/pasta.rs");
    let (mut script_at, mut setup_at) = (0, 0);
    for (file, sha256) in PATCHES {
        let basename = file.rsplit('/').next().unwrap();
        assert_eq!(
            sha256_hex(read(file).as_bytes()),
            *sha256,
            "{file} changed; re-review it and update its hash"
        );
        let in_script = script[script_at..]
            .find(&format!("\"$SCRIPT_DIR/{basename}\""))
            .unwrap_or_else(|| panic!("scripts/build-passt.sh must apply {basename}, in order"));
        script_at += in_script + 1;
        let in_setup = setup[setup_at..]
            .find(&format!("include_str!(\"../../scripts/{basename}\")"))
            .unwrap_or_else(|| panic!("src/setup/pasta.rs must embed {basename}, in order"));
        setup_at += in_setup + 1;
    }
    let carried = std::fs::read_dir(in_manifest("scripts"))
        .unwrap()
        .filter_map(|entry| entry.unwrap().file_name().into_string().ok())
        .filter(|name| name.starts_with("passt-") && name.ends_with(".patch"))
        .count();
    assert_eq!(
        carried,
        PATCHES.len(),
        "a scripts/passt-*.patch no build applies"
    );

    // The addr_seen fix that this repo once carried is in the pin; its patch
    // files must stay deleted so neither build re-applies an upstream change.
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

/// passt.top refused TLS handshakes from the runners for hours on 2026-09-24,
/// and every CI job that built pasta failed with it (#1008). Both builds take
/// the archive from a list of sources, the first of them not on passt.top, and
/// the two lists are the same.
#[test]
fn both_pasta_builds_fetch_the_archive_from_a_source_off_passt_top_first() {
    let config: toml::Value = toml::from_str(&read("rootfs-config.toml")).unwrap();
    let archives: Vec<&str> = config["pasta"]["archives"]
        .as_array()
        .expect("[pasta] archives is a list")
        .iter()
        .map(|url| url.as_str().unwrap())
        .collect();
    let file = format!("passt-{PINNED_COMMIT}.tar.xz");
    assert_eq!(
        archives,
        [
            format!(
                "https://github.com/ejc3/fcvm/releases/download/passt-{}/{file}",
                &PINNED_COMMIT[..12]
            ),
            format!("https://passt.top/passt/snapshot/{file}"),
        ],
        "the release asset scripts/publish-passt-archive.sh uploads, then passt.top"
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
        !setup.contains("\"clone\""),
        "src/setup/pasta.rs must build from the verified archive, not a clone of passt.top"
    );
}

/// The flow logging macros (`flow_dbg()`, `flow_err_ratelimit()` and the rest)
/// all go through `flow_log_()`, which passed `(f_)->state` to `flow_log__()`.
/// `udp_sock_errs()` logs through them with the NULL flow `udp_sock_fwd()` hands
/// it for a listening socket, so pasta read the state of a NULL flow and died,
/// taking the network from a VM that publishes a UDP port. This fails if the
/// carried patch, which both build paths apply to the tree they compile, stops
/// reading the state in that one macro through `flow_log_state()`, which
/// returns `FLOW_STATE_FREE` for a NULL flow.
///
/// This is a source-level pin, not a run-time trigger: the crash needs an ICMP
/// error queued on the published port's listening socket after
/// `udp_sock_errs()` emptied its error queue, which this suite cannot produce.
#[test]
fn the_carried_patch_keeps_flow_log_from_reading_a_null_flows_state() {
    let patch = read(PATCH_FILE);
    // Only the diff: the commit message above it may hold lines that start
    // with '-' or '+' too.
    let diff = &patch[patch.find("\ndiff --git ").expect("the patch has a diff")..];
    let diff = &diff[..diff.rfind("\n-- \n").unwrap_or(diff.len())];
    let changed = |sign: char| -> Vec<&str> {
        diff.lines()
            .filter(|l| l.starts_with(sign) && !l.starts_with(&sign.to_string().repeat(3)))
            .map(|l| l[1..].trim())
            .collect()
    };
    assert!(
        diff.contains("\n--- a/flow.h\n+++ b/flow.h\n"),
        "the patch must change flow.h, where flow_log_() is defined"
    );
    assert!(
        diff.contains("\n #define flow_log_(f_, pri_, perror_, ...)"),
        "the patch must change the flow_log_() macro"
    );
    assert_eq!(
        changed('-'),
        ["(f_)->state, __VA_ARGS__)"],
        "the patch must replace the unguarded read of the flow's state, and nothing else"
    );
    let added = changed('+');
    assert_eq!(
        added.last().copied(),
        Some("flow_log_state(f_), __VA_ARGS__)"),
        "flow_log_() must read the state through flow_log_state()"
    );
    assert!(
        added
            .contains(&"static inline enum flow_state flow_log_state(const struct flow_common *f)")
            && added.contains(&"return f ? f->state : FLOW_STATE_FREE;"),
        "flow_log_state() must return FLOW_STATE_FREE for a NULL flow: {added:?}"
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

/// Call `fill_build_dir <kept> <build> <url> <sha256> <the carried patch>` under
/// the script's own shell options. `build` is created empty first, as the script
/// creates it with `mktemp -d`.
fn fill_build_dir(kept: &Path, build: &Path, url: &str, sha256: &str) -> Output {
    std::fs::create_dir_all(build).unwrap();
    // The arguments go through the environment and are never pasted into the
    // program text.
    let program = format!(
        "set -euo pipefail\n{}\n{}\nfill_build_dir \"$KEPT\" \"$BUILD\" \"$URL\" \"$SHA256\" \"$PATCH\"\n",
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
        .env("PATCH", in_manifest(PATCH_FILE))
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

/// How many times `flow.h` in `tree` carries the patch's guard: 1 once patched.
fn guards(tree: &Path) -> usize {
    std::fs::read_to_string(tree.join("flow.h"))
        .unwrap_or_else(|e| panic!("reading flow.h in {}: {e}", tree.display()))
        .matches("return f ? f->state : FLOW_STATE_FREE;")
        .count()
}

/// A stand-in for the upstream archive: one top-level directory holding a
/// `Makefile` and the part of `flow.h` the carried patch changes. That part is
/// read out of the patch (its context and removed lines, up to the signature
/// `git format-patch` ends it with), so the real patch applies to it and no copy
/// of upstream's source is kept here.
struct Fixture {
    dir: tempfile::TempDir,
    archive: PathBuf,
    url: String,
    sha256: String,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let tree = dir.path().join("tree/passt-fixture");
        std::fs::create_dir_all(&tree).unwrap();
        let mut unpatched = String::new();
        let mut in_hunk = false;
        for line in read(PATCH_FILE).lines() {
            if line == "-- " {
                break;
            }
            if line.starts_with("@@") {
                in_hunk = true;
            } else if in_hunk && !line.starts_with('+') {
                unpatched.push_str(line.get(1..).unwrap_or(""));
                unpatched.push('\n');
            }
        }
        std::fs::write(tree.join("flow.h"), unpatched).unwrap();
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
        Self {
            dir,
            archive,
            url,
            sha256,
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }
}

/// A run that is killed after `tar` has written `Makefile` and before the patch
/// loop has finished leaves an unpatched tree. Taken for a finished one, it makes
/// the next run build and install the unpatched pin. The directory left here
/// sits under the very name the next run keeps its source under.
#[test]
fn a_half_made_source_directory_is_never_built_from() {
    let fx = Fixture::new();
    let kept = fx.path("passt-build-0123456789ab");
    std::fs::create_dir_all(&kept).unwrap();
    let extracted = Command::new("tar")
        .arg("-xJf")
        .arg(&fx.archive)
        .arg("-C")
        .arg(&kept)
        .arg("--strip-components=1")
        .output()
        .expect("running tar");
    assert!(extracted.status.success(), "{}", said(&extracted));
    assert!(kept.join("Makefile").is_file());
    assert_eq!(guards(&kept), 0, "the fixture must start unpatched");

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
        "the next run would build an unpatched tree: it took the half-made directory \
         for a finished one. {}",
        said(&run)
    );

    // Whatever holds the kept name without being a finished tree is not this
    // run's to change, and a copy this run could not keep is removed.
    assert_eq!(guards(&kept), 0, "the half-made directory was modified");
    let left: Vec<String> = std::fs::read_dir(fx.dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains(".stage."))
        .collect();
    assert!(left.is_empty(), "staging directories left behind: {left:?}");
}

/// The source a run keeps for later runs is the verified and patched tree, and a
/// later run builds from it with no download.
#[test]
fn a_kept_source_tree_is_patched_and_serves_a_later_run_without_a_download() {
    let fx = Fixture::new();
    let kept = fx.path("passt-build-0123456789ab");

    let first_build = fx.path("passt-build-0123456789ab.build.first");
    let first = fill_build_dir(&kept, &first_build, &fx.url, &fx.sha256);
    assert!(first.status.success(), "first run: {}", said(&first));
    assert_eq!(guards(&first_build), 1);
    assert_eq!(guards(&kept), 1, "the kept tree is not the patched one");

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
