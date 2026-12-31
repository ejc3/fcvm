//! Guards on the FUSE `remap_file_range` kernel patch.
//!
//! These exist because the 6.18.3 -> 7.0.14 kernel rebase silently dropped the
//! u32-truncation fix from the patch, and nothing caught it: the largest FICLONE
//! test in the tree clones 1 MiB, while the defect only appears above 4 GiB.
//! A reviewer reading the patch found it. No test could have.
//!
//! The defect: `fuse_write_out.size` is a `u32`, so a clone larger than 4 GiB
//! saturates it. Using that value to update the destination inode records ~4 GiB
//! for a larger file, and subsequent guest reads past the cached boundary come
//! back short even though the host clone completed correctly.
//!
//! Why a static check on the patch text rather than a >4 GiB runtime clone:
//! the runtime path needs the patched guest kernel built and booted, which makes
//! it a poor guard against the thing that actually went wrong — a rebase
//! dropping a hunk. This catches that at `cargo test` speed, with no kernel.
//! `test_ficlone_cp_reflink_in_vm` covers the runtime behaviour by booting the
//! exact patched nested-profile kernel; it never substitutes the runner's
//! potentially older host kernel for the artifact under test.

use std::path::PathBuf;

fn repo_file(path: &str) -> String {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(path);
    std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("cannot read {}: {e}", p.display()))
}

fn patch_text() -> String {
    repo_file("kernel/patches/0001-fuse-add-remap_file_range-support.patch")
}

fn added_fuse_remap_callback(patch: &str) -> String {
    let added: Vec<&str> = patch
        .lines()
        .filter_map(|line| {
            if line.starts_with("+++") {
                None
            } else {
                line.strip_prefix('+')
            }
        })
        .collect();
    let start = added
        .iter()
        .position(|line| line.starts_with("static loff_t fuse_remap_file_range("))
        .expect("added fuse_remap_file_range callback is missing");
    let end = added[start..]
        .iter()
        .position(|line| *line == "}")
        .map(|offset| start + offset)
        .expect("added fuse_remap_file_range callback is unterminated");
    added[start..=end].join("\n")
}

fn toml_section<'a>(config: &'a str, name: &str) -> &'a str {
    let marker = format!("[{name}]");
    let start = config
        .lines()
        .position(|line| line == marker)
        .unwrap_or_else(|| panic!("missing TOML section {marker}"));
    let lines: Vec<&str> = config.lines().collect();
    let end = lines[start + 1..]
        .iter()
        .position(|line| line.starts_with('['))
        .map(|offset| start + 1 + offset)
        .unwrap_or(lines.len());
    let byte_start: usize = lines[..=start].iter().map(|line| line.len() + 1).sum();
    let byte_end: usize = lines[..end].iter().map(|line| line.len() + 1).sum();
    &config[byte_start.min(config.len())..byte_end.min(config.len())]
}

/// The value a patch gives `FUSE_REMAP_FILE_RANGE`.
fn remap_opcode(path: &str) -> u32 {
    let patch = repo_file(path);
    let line = patch
        .lines()
        .find(|line| line.starts_with("+\tFUSE_REMAP_FILE_RANGE") && line.contains('='))
        .unwrap_or_else(|| panic!("{path} does not define FUSE_REMAP_FILE_RANGE"));
    let value = line.split('=').nth(1).unwrap().trim().trim_end_matches(',');
    match value.strip_prefix("0x") {
        Some(hex) => u32::from_str_radix(hex, 16),
        None => value.parse(),
    }
    .unwrap_or_else(|e| panic!("{path}: {value}: {e}"))
}

/// The opcode was 54 until Linux 7.5 gave that number to `FUSE_OPEN_ATOMIC` (#3246). A 7.5 guest
/// could then not open a file with a name of 15 bytes or more on a volume: the server took the
/// request for a remap. Mainline counts up from the last number and has its CUSE opcode at 4096,
/// so ours stays far above both, and is the one that the fuser fork reads.
#[test]
fn remap_opcode_is_out_of_mainlines_reach() {
    let kernel = remap_opcode("kernel/patches/0001-fuse-add-remap_file_range-support.patch");
    let libfuse = remap_opcode("fuse-pipe/tests/libfuse_remap/libfuse-remap.patch");
    assert_eq!(kernel, 0xfc54, "the kernel patch and the fuser fork differ");
    assert_eq!(
        libfuse, kernel,
        "the libfuse patch and the kernel patch differ"
    );
}

/// The clone length must be derived from the REQUEST, not from the 32-bit reply.
#[test]
fn remap_patch_derives_length_from_the_request_not_the_u32_reply() {
    let patch = patch_text();
    assert!(
        patch.contains("effective"),
        "the `effective` length variable is gone from the remap patch. That is \
         the u32-truncation fix: without it the destination inode is updated \
         from `fuse_write_out.size`, a u32 that saturates above 4 GiB, so a \
         >4 GiB FICLONE records ~4 GiB and later reads come back short. This \
         hunk was dropped once already by the 6.18.3 -> 7.0.14 rebase."
    );
}

/// The token alone is not enough: preserve the complete request-derived data
/// flow so `effective = outarg.size` cannot satisfy the regression guard.
#[test]
fn remap_patch_propagates_the_prepared_length_through_inode_updates() {
    let patch = patch_text();
    let added: Vec<&str> = patch
        .lines()
        .filter(|line| line.starts_with('+') && !line.starts_with("+++"))
        .map(|line| line.trim_start_matches('+').trim())
        .collect();

    assert!(
        added.contains(&"effective = len;"),
        "the clone result must come from the length prepared in the request"
    );
    assert!(
        !added
            .iter()
            .any(|line| line.contains("effective = outarg.size")),
        "the 32-bit reply must never feed the effective clone length"
    );
    assert!(
        added
            .iter()
            .any(|line| line.contains("ALIGN(pos_out + effective, PAGE_SIZE)")),
        "cache invalidation must cover the request-derived effective length"
    );
    assert!(
        added.iter().any(|line| {
            line.contains("fuse_write_update_attr(inode_out, pos_out + effective, effective)")
        }),
        "the destination inode update must use the request-derived effective length"
    );
}

/// The reason must survive next to the code, or the next rebase drops it again.
#[test]
fn remap_patch_explains_why_outarg_size_is_unusable() {
    let patch = patch_text();
    let explains = patch.contains("u32") || patch.contains("32-bit") || patch.contains("4 GiB");
    assert!(
        explains,
        "the remap patch no longer explains WHY `outarg.size` must not be used \
         to update the inode. The previous rebase dropped this fix precisely \
         because nothing in the patch said it was load-bearing."
    );
}

/// Added lines must not feed `outarg.size` into the post-success inode update.
/// Anchored on added (`+`) lines so context from surrounding kernel code, which
/// legitimately references the field, does not trip it.
#[test]
fn remap_patch_does_not_size_the_destination_from_outarg() {
    let patch = patch_text();
    let offenders: Vec<&str> = patch
        .lines()
        .filter(|l| l.starts_with('+') && !l.starts_with("+++"))
        .filter(|l| l.contains("outarg.size"))
        // Assigning INTO the struct, or reading it to build `effective`, is fine;
        // what must not happen is sizing the destination directly from it.
        .filter(|l| {
            let t = l.trim_start_matches('+').trim();
            !t.starts_with("outarg.size =") && !t.contains("effective")
        })
        .filter(|l| {
            l.contains("i_size_write")
                || l.contains("truncate_setsize")
                || l.contains("fuse_write_update_attr")
                || l.contains("invalidate_inode_pages2_range")
        })
        .collect();

    assert!(
        offenders.is_empty(),
        "these added lines size the destination from the 32-bit `outarg.size` \
         instead of the request-derived `effective` length, which truncates any \
         clone above 4 GiB:\n{}",
        offenders.join("\n")
    );
}

/// Dedupe has different validation and metadata semantics from clone. Until the
/// FUSE protocol implements those semantics, the kernel callback must reject it
/// before generic preparation or any destination mutation.
#[test]
fn remap_patch_rejects_dedupe_before_preparation_or_mutation() {
    let patch = patch_text();
    let callback = added_fuse_remap_callback(&patch);
    let reject = callback
        .find("if (remap_flags & REMAP_FILE_DEDUP)")
        .expect("remap patch must explicitly reject REMAP_FILE_DEDUP");
    let prepare = callback
        .find("generic_remap_file_range_prep")
        .expect("remap patch must use generic remap preparation");

    assert!(
        reject < prepare,
        "REMAP_FILE_DEDUP must be rejected before generic preparation can mutate \
         destination metadata"
    );
}

/// `vfs_clone_file_range()` does not run the generic preparation helper for a
/// filesystem callback. The callback therefore owns canonical two-inode
/// locking and generic range validation/preparation.
#[test]
fn remap_patch_prepares_the_range_under_canonical_two_inode_locking() {
    let patch = patch_text();
    let callback = added_fuse_remap_callback(&patch);
    let lock = callback
        .find("lock_two_nondirectories(inode_in, inode_out)")
        .expect("remap patch must acquire the canonical two-inode lock");
    let prepare = callback
        .find("generic_remap_file_range_prep(file_in, pos_in, file_out, pos_out,")
        .expect("remap patch must prepare and validate the caller's range");
    let unlock = callback
        .find("unlock_two_nondirectories(inode_in, inode_out)")
        .expect("remap patch must release the canonical two-inode lock");

    assert!(
        lock < prepare && prepare < unlock,
        "generic remap preparation must run while both inodes are locked"
    );
    assert!(
        callback[prepare..unlock].contains("&len, remap_flags)"),
        "generic remap preparation must be allowed to adjust the concrete request length"
    );
    assert!(
        !callback.lines().any(|line| {
            line.contains("inode_lock(inode_in)") || line.contains("inode_lock(inode_out)")
        }),
        "separate source/destination inode locks leave a source-change race; use \
         lock_two_nondirectories()"
    );
}

/// Removed lines and added code outside the callback must not satisfy its
/// semantic guards.
#[test]
fn added_remap_callback_scope_excludes_diff_decoys() {
    let synthetic = r#"--- a/fs/fuse/file.c
+++ b/fs/fuse/file.c
-if (remap_flags & REMAP_FILE_DEDUP)
+static loff_t fuse_remap_file_range(void)
+{
+	return 0;
+}
+static void unrelated(void)
+{
+	lock_two_nondirectories(inode_in, inode_out);
+	generic_remap_file_range_prep(file_in, pos_in, file_out, pos_out, &len, remap_flags);
+	unlock_two_nondirectories(inode_in, inode_out);
+}
"#;
    let callback = added_fuse_remap_callback(synthetic);

    assert!(
        !callback.contains("REMAP_FILE_DEDUP"),
        "removed lines must not satisfy callback semantic checks"
    );
    assert!(
        !callback.contains("lock_two_nondirectories"),
        "unrelated added functions must not satisfy callback semantic checks"
    );
}

/// This VM test explicitly boots the patched nested profile on btrfs. Once
/// those preconditions are met, ENOSYS means the promised end-to-end backend
/// path is broken and must fail rather than silently pass as a skip.
#[test]
fn nested_profile_remap_test_does_not_skip_enosys() {
    let test = repo_file("tests/test_remap_file_range.rs");

    assert!(
        !test.contains("code == 38"),
        "the nested-profile VM remap test still treats ENOSYS (exit 38) as a \
         skip, so CI can pass without exercising FICLONE end to end"
    );
}

/// Runtime coverage must keep both sides of the 32-bit boundary proof on the
/// branch-built guest kernel: exact length plus readable data at the last byte.
#[test]
fn nested_profile_remap_test_covers_request_lengths_above_u32() {
    let test = repo_file("tests/test_remap_file_range.rs");
    let helper_start = test
        .find("async fn run_remap_test_in_vm")
        .expect("nested-profile VM test helper is missing");
    let test_start = test
        .find("async fn test_ficlone_cp_reflink_in_vm")
        .expect("FICLONE VM regression is missing");
    let next_test = test[test_start + 1..]
        .find("#[tokio::test]")
        .map(|offset| test_start + 1 + offset)
        .unwrap_or(test.len());
    let helper = &test[helper_start..test_start];
    let regression = &test[test_start..next_test];

    assert!(
        helper.contains("\"--kernel-profile\"") && helper.contains("\"nested\""),
        "the >4 GiB regression must boot the branch-built nested-profile kernel"
    );
    assert!(
        regression.contains("size=5368709120"),
        "the runtime clone must remain larger than u32::MAX"
    );
    assert!(
        regression.contains("stat -c %s dest.bin")
            && regression.contains("test \"$actual\" -eq \"$size\""),
        "the runtime regression must verify the exact destination length"
    );
    assert!(
        regression.contains("tail -c 1 dest.bin")
            && regression.contains("cmp source.tail dest.tail"),
        "the runtime regression must read data beyond the 4 GiB boundary"
    );
}

/// Every `kernel_version` in the config, with the table that holds it.
fn kernel_versions(value: &toml::Value, path: &str, found: &mut Vec<(String, String)>) {
    let Some(table) = value.as_table() else {
        return;
    };
    for (key, child) in table {
        if key == "kernel_version" {
            if let Some(version) = child.as_str() {
                found.push((path.to_string(), version.to_string()));
            }
        } else if path.is_empty() {
            kernel_versions(child, key, found);
        } else {
            kernel_versions(child, &format!("{path}.{key}"), found);
        }
    }
}

/// These profiles are user-deployable, so they must pin a kernel that is both
/// kernel.org-supported and actually works as an NV2 L1. Linux 7.0.14 reached
/// EOL on 2026-06-27. The 7.x guests probed on 6.18 hosts (7.0.14, 7.1.7,
/// 7.1.8) wedge nested guests: the L2 kernel boots and stays scheduled, but its
/// userspace freezes at the first burst of virtio-blk reads against the
/// FUSE-backed root disk. #659 found the condition is an L1 guest kernel newer
/// than its L0 host: from 6.19 the guest's vGIC stops clearing ICH_HCR_EL2.UIE
/// on fold (438e47b6) and keeps active interrupts out of the list registers
/// (05984ba6), which a 6.18 host does not emulate. On one c8g.metal, host 7.3.1
/// with guest 7.3.1 passed 15 of 15 nested checks and host 7.3.1 with guest
/// 6.18.60 passed 9 of 9, while host 6.18.60 with any guest from 6.19 wedged.
/// So the arm64 nested host kernel moved to the 7.3 series first (7.3.3, then 7.3.6). The
/// x86_64 guests stayed on the 6.18 longterm line until the hosts that run them were on
/// 7.3. Every deployable guest profile and both host kernels pin 7.3.8 now, the newest
/// stable release.
///
/// A profile on the 6.18 line has a floor.
///
/// The floor is 6.18.45. Older releases re-place the running entity in
/// `reweight_entity()` with `place_entity()`, which upstream reverted
/// (101f3498b4bd). A container process flooding a pipe to `conmon` reweights
/// the group entities above it tens of thousands of times a second, and on
/// 6.18.44 the guest then gives runnable kernel threads, the virtio-vsock
/// worker among them, no CPU for as long as the flood lasts.
/// `tests/test_exec_flood.rs` holds the behaviour.
///
/// The arm64 patches that touch
/// `arch/arm64/kvm/nested.c` are verified against excerpts of the pinned
/// release (`tests/fixtures/vncr/`, `tests/fixtures/nv2-s2-tracking-<series>/`), and
/// each fixture's test fails when its header names another release, so a pin
/// move has to cut them again. 6.18.52 took upstream's VNCR fixmap fix
/// (5949004d7032 and two follow-ups), which replaced the patch fcvm carried for
/// it, and 6.18.56 took the nested_mmus lifetime rework (e5843f4effaa), which
/// `nv2-targeted-shadow-s2-unmap.patch` is ported onto.
///
/// The mountinfo A/B pair stays on 6.16.1 on purpose. It times reads of
/// /proc/self/mountinfo, runs no container, and is not deployable.
#[test]
fn deployable_kernel_profiles_pin_a_supported_working_kernel() {
    let config = repo_file("rootfs-config.toml");

    assert!(
        !config.contains("kernel_version = \"7.0.14\""),
        "rootfs-config.toml still pins deployable profiles to EOL Linux 7.0.14"
    );
    for broken in ["7.0.14", "7.1.7", "7.1.8"] {
        assert!(
            !config.contains(&format!("kernel_version = \"{broken}\"")),
            "rootfs-config.toml pins {broken}, which wedges nested (NV2) guests: L2 \
             userspace freezes on its first heavy virtio-blk reads of the FUSE-backed \
             root disk (verified RED on c7gd.metal, 2026-08-10, with 6.18.x green as \
             the control)"
        );
    }

    let parsed: toml::Value = toml::from_str(&config).expect("parse rootfs-config.toml");
    let mut pins = Vec::new();
    kernel_versions(&parsed, "", &mut pins);
    assert!(
        pins.len() >= 8,
        "found only {} kernel_version pins",
        pins.len()
    );
    for (profile, version) in &pins {
        let Some(release) = version.strip_prefix("6.18.") else {
            continue;
        };
        let release: u32 = release
            .parse()
            .unwrap_or_else(|_| panic!("[{profile}] has an unparsable kernel_version {version:?}"));
        assert!(
            release >= 45,
            "[{profile}] pins 6.18.{release}. Releases before 6.18.45 starve the \
             guest's kernel threads under a pipe flood between a container and conmon: a \
             harness that leaves such floods behind stalled in 8 of 28 runs on 6.18.44, \
             and in 28 of 28 with NO_DELAY_DEQUEUE, against 0 of 71 and 0 of 70 on 6.18.50"
        );
    }

    for (profile, release) in [
        ("kernel_profiles.default.arm64", "7.3.8"),
        ("kernel_profiles.default.amd64", "7.3.8"),
        ("kernel_profiles.nested.arm64", "7.3.8"),
        ("kernel_profiles.nested.arm64.host_kernel", "7.3.8"),
        ("kernel_profiles.nested.amd64", "7.3.8"),
        ("kernel_profiles.nested.amd64.host_kernel", "7.3.8"),
        ("kernel_profiles.btrfs.arm64", "7.3.8"),
        ("kernel_profiles.btrfs.amd64", "7.3.8"),
    ] {
        assert!(
            toml_section(&config, profile)
                .lines()
                .any(|line| line.trim() == format!("kernel_version = \"{release}\"")),
            "[{profile}] must pin Linux {release}: an arm64 nested host of an older series \
             than its L1 guest wedges L2 (#659), and 7.3.1 hosts passed every nested check \
             with 7.3.1 guests"
        );
    }
}

/// The arm64 nested guest kernel runs the L1 hypervisor, so it must pin the same series as the
/// host kernel under it (#659). A guest newer than its host wedges L2 (6.19 and later on a 6.18
/// host). A guest older than its host is slow: with 6.18.60 guests on a 7.3.3 host the guest
/// hypervisors took 880 M system-register traps in one `test_nested_l3`, 732 M of them debug
/// registers, against 331 M on a 6.18.60 host and 334 M with 7.3.3 guests on the 7.3.3 host,
/// and the test ran 551 and 521 s against 441 and 411 s.
#[test]
fn the_arm64_nested_guest_runs_the_series_of_its_host() {
    let config: toml::Value =
        toml::from_str(&repo_file("rootfs-config.toml")).expect("parse rootfs-config.toml");
    let nested = &config["kernel_profiles"]["nested"]["arm64"];
    let series = |value: &toml::Value| {
        let version = value["kernel_version"].as_str().expect("kernel_version");
        version.splitn(3, '.').take(2).collect::<Vec<_>>().join(".")
    };
    assert_eq!(
        series(nested),
        series(&nested["host_kernel"]),
        "[kernel_profiles.nested.arm64] and its host_kernel must pin the same Linux series"
    );
}
