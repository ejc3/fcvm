//! Compile-time guards for architecture-specific kernel patches.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

#[path = "common/source_walk.rs"]
mod source_walk;

/// The excerpts in `fixtures/vncr/nested.c` stand in for the pinned kernel's
/// source. When the pin moved without them, the test below kept applying the
/// patch to a file the build never sees, and stayed green while the patch no
/// longer applied to the pinned kernel.
#[test]
fn the_vncr_fixture_is_cut_from_the_pinned_arm64_kernel() {
    let config: toml::Value = toml::from_str(
        &fs::read_to_string(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("rootfs-config.toml"))
            .expect("read rootfs-config.toml"),
    )
    .expect("parse rootfs-config.toml");
    let pinned = config["kernel_profiles"]["nested"]["arm64"]["kernel_version"]
        .as_str()
        .expect("nested.arm64 pins a kernel_version");
    let fixture = include_str!("fixtures/vncr/nested.c");
    assert!(
        fixture.contains(&format!("Linux v{pinned} arch/arm64/kvm/nested.c")),
        "tests/fixtures/vncr/nested.c is not cut from the pinned Linux {pinned}. Cut the \
         excerpts again from that release's arch/arm64/kvm/nested.c and record its SHA-256 in \
         the header. Editing the header alone hides a stale fixture: the VNCR code changed in \
         6.18.51 and 6.18.52"
    );
}

/// Exercise the pinned kernel's VNCR functions, unpatched: 6.18.52 took
/// upstream 5949004d7032 ("KVM: arm64: nv: Fully update VNCR fixmap state in
/// kvm_translate_vncr()"), which replaced the patch fcvm carried for it. Only
/// their dependencies are stubbed, so a pin without the fix (6.18.51 and
/// earlier) leaves the stale CPU/flag state that trips the BUG_ON in
/// kvm_vcpu_put_hw_mmu(), without running a kernel-crashing NV2 guest.
#[test]
fn arm64_vncr_retranslation_releases_cpu_mapping_before_vcpu_put() {
    let temp = tempfile::tempdir().expect("create isolated VNCR fixture");
    let source_dir = temp.path().join("arch/arm64/kvm");
    fs::create_dir_all(&source_dir).unwrap();
    fs::write(
        source_dir.join("nested.c"),
        include_str!("fixtures/vncr/nested.c"),
    )
    .unwrap();
    fs::write(
        temp.path().join("harness.c"),
        include_str!("fixtures/vncr/harness.c"),
    )
    .unwrap();

    let binary = temp.path().join("vncr-regression");
    let compiled = Command::new("cc")
        .args(["-std=gnu11", "-Werror=implicit-function-declaration", "-o"])
        .arg(&binary)
        .arg(temp.path().join("harness.c"))
        .output()
        .expect("compile the actual VNCR functions with test dependencies");
    assert!(
        compiled.status.success(),
        "VNCR fixture failed to compile:\n{}",
        String::from_utf8_lossy(&compiled.stderr)
    );

    let mut failures = Vec::new();
    for (scenario, name) in [
        ("1", "mapped successful retranslation"),
        ("2", "mapped translation failure"),
        ("0", "unmapped control"),
    ] {
        let result = Command::new(&binary).arg(scenario).output().unwrap();
        if !result.status.success() {
            failures.push(format!(
                "{name}: {}",
                String::from_utf8_lossy(&result.stderr)
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Bash's `local value=$(command)` reports the status of `local`, not of the
/// command substitution. A failed profile lookup must therefore be assigned
/// separately or validation can incorrectly treat the missing value as an
/// intentionally empty `patches_dir` and return success.
#[test]
fn kernel_patch_commands_do_not_mask_profile_lookup_failures() {
    let script_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scripts/kernel-patch.sh");
    let script = fs::read_to_string(&script_path)
        .unwrap_or_else(|e| panic!("cannot read {}: {e}", script_path.display()));

    assert!(
        !script.contains("local version=$(get_kernel_version \"$profile\")"),
        "`local version=$(...)` masks a failed kernel-version lookup"
    );
    assert!(
        !script.contains("local patches_dir=$(get_patches_dir \"$profile\")"),
        "`local patches_dir=$(...)` masks a failed patch-directory lookup"
    );
    assert_eq!(
        script.matches("local version patches_dir").count(),
        4,
        "create, finish, edit, and validate must declare lookup results before assignment"
    );
    assert_eq!(
        script
            .matches("version=$(get_kernel_version \"$profile\")")
            .count(),
        4,
        "all four kernel-patch command flows must resolve the version separately"
    );
    assert_eq!(
        script
            .matches("patches_dir=$(get_patches_dir \"$profile\")")
            .count(),
        4,
        "all four kernel-patch command flows must resolve patches_dir separately"
    );
}

/// A helper invoked from a checked command substitution runs in a context
/// where `set -e` does not stop its body. Propagate the architecture lookup
/// explicitly so an unsupported architecture cannot fall through to a
/// different profile or patch directory.
#[test]
fn kernel_patch_helpers_propagate_architecture_lookup_failures() {
    let script_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scripts/kernel-patch.sh");
    let script = fs::read_to_string(&script_path)
        .unwrap_or_else(|e| panic!("cannot read {}: {e}", script_path.display()));

    assert_eq!(
        script
            .matches("config_arch=$(get_config_arch) || return 1")
            .count(),
        2,
        "both kernel-version and patch-directory helpers must return when architecture resolution fails"
    );
    assert_eq!(
        script
            .lines()
            .filter(|line| line.trim() == "config_arch=$(get_config_arch)")
            .count(),
        0,
        "a bare architecture assignment can continue with an empty architecture when the caller checks the helper status"
    );
}

/// The four kernel files `nv2-targeted-shadow-s2-unmap.patch` changes. Each
/// `tests/fixtures/nv2-s2-tracking-<major>.<minor>` directory holds excerpts of
/// them cut from one pinned release.
const S2_TRACKING_FILES: [&str; 4] = [
    "arch/arm64/include/asm/kvm_host.h",
    "arch/arm64/include/asm/kvm_nested.h",
    "arch/arm64/kvm/mmu.c",
    "arch/arm64/kvm/nested.c",
];

/// One kernel that carries `nv2-targeted-shadow-s2-unmap.patch`: the release it
/// pins, the patch in its own patch set, and the fixture cut from that release.
struct S2Port {
    /// The table in rootfs-config.toml that pins it.
    table: &'static str,
    release: String,
    patch: PathBuf,
    fixture: PathBuf,
}

/// The arm64 nested guest kernel and its host kernel both carry the patch, each
/// from its own `patches_dir` (#659: a 7.3 host under 6.18 guests). Read both
/// from rootfs-config.toml, so the harness runs the patch the build applies,
/// against excerpts of the release the build compiles.
fn s2_ports() -> Vec<S2Port> {
    nested_arm64_ports("nv2-targeted-shadow-s2-unmap.patch", "nv2-s2-tracking")
}

/// The arm64 nested guest kernel and its host kernel, each with `patch` from its own
/// `patches_dir` and the fixture `tests/fixtures/<fixture>-<major>.<minor>` of its release.
fn nested_arm64_ports(patch: &str, fixture: &str) -> Vec<S2Port> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let config: toml::Value = toml::from_str(
        &fs::read_to_string(root.join("rootfs-config.toml")).expect("read rootfs-config.toml"),
    )
    .expect("parse rootfs-config.toml");
    let nested = &config["kernel_profiles"]["nested"]["arm64"];
    [
        ("kernel_profiles.nested.arm64", nested),
        (
            "kernel_profiles.nested.arm64.host_kernel",
            &nested["host_kernel"],
        ),
    ]
    .into_iter()
    .map(|(table, value)| {
        let release = value["kernel_version"]
            .as_str()
            .unwrap_or_else(|| panic!("[{table}] pins a kernel_version"))
            .to_string();
        let patches_dir = value["patches_dir"]
            .as_str()
            .unwrap_or_else(|| panic!("[{table}] names a patches_dir"));
        let series = release.splitn(3, '.').take(2).collect::<Vec<_>>().join(".");
        S2Port {
            table,
            patch: root.join(patches_dir).join(patch),
            fixture: root.join(format!("tests/fixtures/{fixture}-{series}")),
            release,
        }
    })
    .collect()
}

/// Fixtures cut from another release would let the patch apply here and fail
/// to apply in the build, or the reverse.
#[test]
fn the_nv2_s2_tracking_fixture_is_cut_from_the_pinned_arm64_kernels() {
    for port in s2_ports() {
        for file in S2_TRACKING_FILES {
            let text = fs::read_to_string(port.fixture.join(file)).unwrap_or_else(|e| {
                panic!(
                    "[{}] pins Linux {}, and {} has no {file} excerpt: {e}",
                    port.table,
                    port.release,
                    port.fixture.display()
                )
            });
            assert!(
                text.contains(&format!("Linux v{} {file}", port.release)),
                "{}/{file} is not cut from Linux {}, which [{}] pins. Cut the same line ranges \
                 again from that release and record its SHA-256 in the header.",
                port.fixture.display(),
                port.release,
                port.table
            );
        }
    }
}

/// Copy the lines from the one starting with `start` through the first line
/// equal to `end` (or just that line, for a `#define`).
fn extract_block(text: &str, start: &str, end: &str) -> Option<String> {
    let lines: Vec<&str> = text.lines().collect();
    let first = lines.iter().position(|line| line.starts_with(start))?;
    if start.starts_with("#define") {
        return Some(format!("{}\n", lines[first]));
    }
    let last = first + lines[first..].iter().position(|line| *line == end)?;
    Some(format!("{}\n\n", lines[first..=last].join("\n")))
}

/// Run each pinned kernel's shadow stage-2 unmap paths, with its own
/// `nv2-targeted-shadow-s2-unmap.patch` applied to the excerpts in its
/// `tests/fixtures/nv2-s2-tracking-<series>`, in a C harness that stubs the
/// page tables and logs every range KVM asks them to unmap (fcvm #1274).
///
/// Without the patch, an MMU notifier invalidation of one canonical page, or a
/// flush of a one-page memslot, unmaps every nested MMU over its whole IPA
/// range, and the `targeted` and `memslot` scenarios fail on that. With it they
/// must unmap only the shadow mappings of the invalidated range. The other
/// scenarios cover what the patch adds: record removal on a nested unmap, one
/// record per refaulted block, a record naming the right MMU after
/// kvm_vcpu_init_nested() adds MMUs, and an invalidation that rescheduled while
/// kvm_arch_flush_shadow_all() freed the shadow page tables and the canonical
/// MMU (built with AddressSanitizer, so a read of freed memory aborts).
#[test]
fn nv2_invalidation_unmaps_only_the_shadow_mappings_of_the_invalidated_range() {
    let mut failures = Vec::new();
    let mut ports = s2_ports();
    // The guest and host can share one patch set and release; run each once.
    ports.dedup_by(|a, b| a.patch == b.patch && a.fixture == b.fixture);
    for port in ports {
        failures.extend(
            run_s2_tracking_harness(&port)
                .into_iter()
                .map(|failure| format!("[{}] Linux {}: {failure}", port.table, port.release)),
        );
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// The kernel functions the harness compiles, in source order:
/// (file, first line, last line, present only with the patch). The 7.3 port
/// (upstream's series from v7.4-rc1) frees records in guest_s2_tracking_destroy()
/// when kvm_free_stage2_pgd() tears down the canonical MMU.
fn s2_tracking_blocks() -> Vec<(&'static str, &'static str, &'static str, bool)> {
    const HOST_H: &str = "arch/arm64/include/asm/kvm_host.h";
    const MMU_C: &str = "arch/arm64/kvm/mmu.c";
    const NESTED_C: &str = "arch/arm64/kvm/nested.c";
    vec![
        (HOST_H, "struct kvm_guest_s2_mapping {", "};", true),
        (NESTED_C, "#define S2_MMU_PER_VCPU", "", false),
        (NESTED_C, "#define S2_MMU_PER_VM", "", true),
        (NESTED_C, "int kvm_init_nested(", "}", false),
        (NESTED_C, "void kvm_destroy_nested(", "}", false),
        (NESTED_C, "static int init_nested_s2_mmu(", "}", false),
        (NESTED_C, "int kvm_vcpu_init_nested(", "}", false),
        (NESTED_C, "#define S2_MMU_IDX_MASK", "", true),
        (NESTED_C, "static void tag_s2_mapping_mmu(", "}", true),
        (
            NESTED_C,
            "static struct kvm_s2_mmu *s2_mapping_to_mmu(",
            "}",
            true,
        ),
        (
            NESTED_C,
            "static unsigned long s2_mapping_to_nested_start(",
            "}",
            true,
        ),
        (NESTED_C, "void kvm_record_guest_s2_mapping(", "}", true),
        (NESTED_C, "void kvm_remove_guest_s2_mappings(", "}", true),
        (NESTED_C, "void kvm_init_nested_s2_mmu(", "}", false),
        (
            NESTED_C,
            "static void kvm_invalidate_vncr_ipa_all(",
            "}",
            false,
        ),
        (NESTED_C, "void kvm_nested_unmap_cipa_range(", "}", true),
        (NESTED_C, "void kvm_nested_s2_unmap(", "}", false),
        (NESTED_C, "void kvm_arch_flush_shadow_all(", "}", false),
        (
            MMU_C,
            "static phys_addr_t __stage2_range_addr_end(",
            "}",
            false,
        ),
        (
            MMU_C,
            "static phys_addr_t stage2_range_addr_end(",
            "}",
            false,
        ),
        (MMU_C, "static int stage2_apply_range(", "}", false),
        (
            MMU_C,
            "static int kvm_pgtable_stage2_unmap_tracked(",
            "}",
            true,
        ),
        (MMU_C, "static void __unmap_stage2_range(", "}", false),
        (MMU_C, "void kvm_stage2_unmap_range(", "}", false),
        (MMU_C, "int kvm_init_stage2_mmu(", "}", false),
        (MMU_C, "void kvm_uninit_stage2_mmu(", "}", false),
        (MMU_C, "static void guest_s2_tracking_destroy(", "}", true),
        (MMU_C, "void kvm_free_stage2_pgd(", "}", false),
        (MMU_C, "bool kvm_unmap_gfn_range(", "}", false),
        (MMU_C, "void kvm_arch_flush_shadow_memslot(", "}", false),
    ]
}

/// Build the harness for one port and run its scenarios; returns the failures.
fn run_s2_tracking_harness(port: &S2Port) -> Vec<String> {
    let release = port.release.as_str();
    let temp = tempfile::tempdir().expect("create the shadow stage-2 fixture directory");
    for file in S2_TRACKING_FILES {
        let dest = temp.path().join(file);
        fs::create_dir_all(dest.parent().unwrap()).unwrap();
        fs::copy(port.fixture.join(file), &dest)
            .unwrap_or_else(|e| panic!("copy the {file} excerpt: {e}"));
    }

    // Without the patch, run the release's own functions and fail on what they
    // unmap, not on the missing file.
    let patched = port.patch.exists();
    if patched {
        let applied = Command::new("patch")
            .args(["--batch", "--forward", "--fuzz=0", "-p1", "-i"])
            .arg(&port.patch)
            .current_dir(temp.path())
            .output()
            .expect("run patch");
        assert!(
            applied.status.success(),
            "{} does not apply to the {release} excerpts:\n{}{}",
            port.patch.display(),
            String::from_utf8_lossy(&applied.stdout),
            String::from_utf8_lossy(&applied.stderr)
        );
    }

    let mut extracted = String::new();
    if patched {
        extracted.push_str("#define HAVE_GUEST_S2_TRACKING 1\n");
    }
    for (file, start, end, with_patch) in s2_tracking_blocks() {
        let source = fs::read_to_string(temp.path().join(file)).unwrap();
        match extract_block(&source, start, end) {
            Some(block) => extracted.push_str(&block),
            None => assert!(
                with_patch && !patched,
                "`{start}` is missing from the {} {release} excerpts",
                if patched { "patched" } else { "unpatched" }
            ),
        }
    }
    fs::write(temp.path().join("extracted.c"), extracted).unwrap();
    fs::copy(
        port.fixture.join("harness.c"),
        temp.path().join("harness.c"),
    )
    .unwrap();

    let harness = SanitizedHarness::build(
        &temp.path().join("harness.c"),
        &["-g", "-pthread", "-Werror=incompatible-pointer-types"],
        &format!("the {release} shadow stage-2 harness"),
    );

    let mut scenarios = vec!["targeted", "memslot"];
    if patched {
        scenarios.extend(["tlbi_removal", "tlbi_refault", "grow", "teardown_race"]);
    }
    let mut failures = Vec::new();
    for scenario in scenarios {
        let result = harness.run(&[scenario]);
        if !result.status.success() {
            failures.push(format!(
                "{scenario}: {}",
                String::from_utf8_lossy(&result.stderr)
            ));
        }
    }
    failures
}

/// The kernel files `nv-treat-s1ptw-permission-faults-specially.patch` changes or calls into,
/// excerpted in `tests/fixtures/nv-s1ptw-perm-<major>.<minor>`.
const S1PTW_FILES: [&str; 4] = [
    "arch/arm64/kvm/nested.c",
    "arch/arm64/include/asm/kvm_emulate.h",
    "arch/arm64/include/asm/kvm_nested.h",
    "arch/arm64/include/asm/esr.h",
];

const S1PTW_PATCH: &str = "nv-treat-s1ptw-permission-faults-specially.patch";

#[test]
fn the_s1ptw_fixture_is_cut_from_the_pinned_arm64_kernels() {
    for port in nested_arm64_ports(S1PTW_PATCH, "nv-s1ptw-perm") {
        for file in S1PTW_FILES {
            let text = fs::read_to_string(port.fixture.join(file)).unwrap_or_else(|e| {
                panic!(
                    "[{}] pins Linux {}, and {} has no {file} excerpt: {e}",
                    port.table,
                    port.release,
                    port.fixture.display()
                )
            });
            assert!(
                text.contains(&format!("Linux v{} {file}", port.release)),
                "{}/{file} is not cut from Linux {}, which [{}] pins. Cut the same line ranges \
                 again from that release and record its SHA-256 in the header.",
                port.fixture.display(),
                port.release,
                port.table
            );
        }
    }
}

/// Run each pinned arm64 kernel's `kvm_s2_handle_perm_fault()`, with its own
/// `nv-treat-s1ptw-permission-faults-specially.patch` applied to the excerpts in
/// `tests/fixtures/nv-s1ptw-perm-<series>`, in a C harness that decides one stage-2
/// permission fault of a nested guest per row (fcvm #2476).
///
/// A permission fault on L2's stage-1 walk (ESR_EL2.S1PTW) is on the page holding L2's
/// descriptors, so L1's read and write permissions for that page decide whether L1 gets
/// it. Without the patch an instruction abort with S1PTW set is checked against L1's
/// exec permission instead: on a descriptor page L1 maps R|X the host keeps the fault,
/// relaxes its shadow entry to R|X, which changes nothing, and L2 faults again (ESR
/// 0x8200008f, about 950k host exits per second on an m7g.metal host). The harness
/// fails on three rows without the patch; the other rows pin the instruction aborts
/// without S1PTW and the data aborts, which the patch leaves as they were.
#[test]
fn an_s1ptw_permission_fault_goes_to_the_guest_hypervisor_when_its_stage_2_forbids_the_walk() {
    let mut failures = Vec::new();
    let mut ports = nested_arm64_ports(S1PTW_PATCH, "nv-s1ptw-perm");
    // The host's patch is a link to the guest's: run each patch text and fixture once.
    ports.dedup_by(|a, b| {
        a.fixture == b.fixture && fs::read(&a.patch).ok() == fs::read(&b.patch).ok()
    });
    for port in ports {
        let release = port.release.as_str();
        let temp = tempfile::tempdir().expect("create the S1PTW fixture directory");
        for file in S1PTW_FILES {
            let dest = temp.path().join(file);
            fs::create_dir_all(dest.parent().unwrap()).unwrap();
            fs::copy(port.fixture.join(file), &dest)
                .unwrap_or_else(|e| panic!("copy the {file} excerpt: {e}"));
        }
        // Without the patch, run the release's own function and fail on what it decides.
        if port.patch.exists() {
            let applied = Command::new("patch")
                .args(["--batch", "--forward", "--fuzz=0", "-p1", "-i"])
                .arg(&port.patch)
                .current_dir(temp.path())
                .output()
                .expect("run patch");
            assert!(
                applied.status.success(),
                "{} does not apply to the {release} excerpts:\n{}{}",
                port.patch.display(),
                String::from_utf8_lossy(&applied.stdout),
                String::from_utf8_lossy(&applied.stderr)
            );
        }
        fs::copy(
            port.fixture.join("harness.c"),
            temp.path().join("harness.c"),
        )
        .unwrap();
        let harness = SanitizedHarness::build(
            &temp.path().join("harness.c"),
            &["-g", "-Werror=incompatible-pointer-types"],
            &format!("the {release} S1PTW permission fault harness"),
        );
        let result = harness.run(&["matrix"]);
        if !result.status.success() {
            failures.push(format!(
                "[{}] Linux {release} with{} {S1PTW_PATCH}:\n{}",
                port.table,
                if port.patch.exists() { "" } else { "out" },
                String::from_utf8_lossy(&result.stderr)
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// The patch that reads a SEQPACKET message its peer queued before closing, in the
/// directory it lives in; every other guest patch set links to it.
const SEQPACKET_EOF_PATCH: &str = "kernel/patches-default-7.3/0002-af_unix-read-a-seqpacket-message-queued-before-the-peer-closed.patch";

/// The kernel files the patch changes or runs, excerpted in
/// `tests/fixtures/af-unix-seqpacket-eof-<major>.<minor>`.
const SEQPACKET_EOF_FILES: [&str; 2] = ["net/unix/af_unix.c", "net/core/datagram.c"];

/// Every guest kernel table of rootfs-config.toml (`[kernel_profiles.<profile>.<arch>]`,
/// the `host_kernel` tables below them left out): its name, release and `patches_dir`.
fn guest_kernel_tables() -> Vec<(String, String, String)> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let config: toml::Value = toml::from_str(
        &fs::read_to_string(root.join("rootfs-config.toml")).expect("read rootfs-config.toml"),
    )
    .expect("parse rootfs-config.toml");
    let mut tables = Vec::new();
    for (profile, arches) in config["kernel_profiles"]
        .as_table()
        .expect("[kernel_profiles] is a table")
    {
        for (arch, table) in arches.as_table().into_iter().flatten() {
            let Some(release) = table.get("kernel_version").and_then(|v| v.as_str()) else {
                continue;
            };
            let name = format!("kernel_profiles.{profile}.{arch}");
            let dir = table
                .get("patches_dir")
                .and_then(|v| v.as_str())
                .unwrap_or_else(|| panic!("[{name}] names a patches_dir"));
            tables.push((name, release.to_string(), dir.to_string()));
        }
    }
    tables
}

/// The guest tables on the series the patch is cut from.
fn seqpacket_eof_tables() -> Vec<(String, String, String)> {
    let tables: Vec<_> = guest_kernel_tables()
        .into_iter()
        .filter(|(_, release, _)| release.starts_with("7.3."))
        .collect();
    assert!(!tables.is_empty(), "no guest kernel pins a 7.3 release");
    tables
}

/// podman exec reads a command's output from conmon's SEQPACKET attach socket, so every
/// guest kernel that runs containers needs the patch, not only the default one.
#[test]
fn every_7_3_guest_kernel_applies_the_seqpacket_eof_patch() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let patch = fs::canonicalize(root.join(SEQPACKET_EOF_PATCH)).expect("resolve the patch");
    for (table, _, dir) in seqpacket_eof_tables() {
        let applied = fs::read_dir(root.join(&dir))
            .unwrap_or_else(|e| panic!("read {dir}: {e}"))
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|e| e == "patch"))
            .any(|path| fs::canonicalize(path).ok().as_ref() == Some(&patch));
        assert!(
            applied,
            "[{table}] applies {dir}, which has no link to {SEQPACKET_EOF_PATCH}"
        );
    }
}

#[test]
fn the_seqpacket_eof_fixture_is_cut_from_the_pinned_guest_kernels() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    for (table, release, _) in seqpacket_eof_tables() {
        let fixture = root.join("tests/fixtures/af-unix-seqpacket-eof-7.3");
        for file in SEQPACKET_EOF_FILES {
            let text = fs::read_to_string(fixture.join(file))
                .unwrap_or_else(|e| panic!("{} has no {file} excerpt: {e}", fixture.display()));
            assert!(
                text.contains(&format!("Linux v{release} {file}")),
                "{}/{file} is not cut from Linux {release}, which [{table}] pins. Cut the same \
                 line ranges again from that release and record its SHA-256 in the header.",
                fixture.display()
            );
        }
    }
}

/// Run the pinned guest kernel's `__unix_dgram_recvmsg()` and the datagram queue look and
/// wait it calls, with `SEQPACKET_EOF_PATCH` applied to the excerpts in
/// `tests/fixtures/af-unix-seqpacket-eof-7.3`, in a C harness whose peer sends a message
/// and closes the socket between the reader's look at the queue and its look at
/// `sk_shutdown` (fcvm #2447).
///
/// Without the patch the read returns 0, the end of the stream, with the message still
/// queued: podman exec reads conmon's attach socket that way and exited 0 with none of the
/// command's output. The harness fails on three rows without the patch (a first message,
/// a last message after another, and a peek); the others pin the end with nothing queued,
/// a message queued before the close, an open empty socket and the blocking reads, which
/// the patch leaves as they were.
#[test]
fn a_seqpacket_message_queued_before_the_peer_closes_is_read_before_the_end() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let patch = root.join(SEQPACKET_EOF_PATCH);
    let fixture = root.join("tests/fixtures/af-unix-seqpacket-eof-7.3");
    let mut releases: Vec<String> = seqpacket_eof_tables()
        .into_iter()
        .map(|(_, release, _)| release)
        .collect();
    releases.sort();
    releases.dedup();
    let mut failures = Vec::new();
    for release in releases {
        let temp = tempfile::tempdir().expect("create the SEQPACKET fixture directory");
        for file in SEQPACKET_EOF_FILES.iter().chain(&["harness.c"]) {
            let dest = temp.path().join(file);
            fs::create_dir_all(dest.parent().unwrap()).unwrap();
            fs::copy(fixture.join(file), &dest)
                .unwrap_or_else(|e| panic!("copy the {file} excerpt: {e}"));
        }
        // Without the patch, run the release's own receive and fail on what it returns.
        if patch.exists() {
            let applied = Command::new("patch")
                .args(["--batch", "--forward", "--fuzz=0", "-p1", "-i"])
                .arg(&patch)
                .current_dir(temp.path())
                .output()
                .expect("run patch");
            assert!(
                applied.status.success(),
                "{} does not apply to the {release} excerpts:\n{}{}",
                patch.display(),
                String::from_utf8_lossy(&applied.stdout),
                String::from_utf8_lossy(&applied.stderr)
            );
        }
        let harness = SanitizedHarness::build(
            &temp.path().join("harness.c"),
            &["-g", "-Werror=incompatible-pointer-types"],
            &format!("the {release} SEQPACKET receive harness"),
        );
        let result = harness.run(&["matrix"]);
        if !result.status.success() {
            failures.push(format!(
                "Linux {release} with{} {SEQPACKET_EOF_PATCH}:\n{}",
                if patch.exists() { "" } else { "out" },
                String::from_utf8_lossy(&result.stderr)
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// The patch that takes the server's size and times of a file no guest process has open for
/// writing, in the directory it lives in; every other guest patch set links to it.
const FUSE_ATTRIBUTES_PATCH: &str =
    "kernel/patches-default/0002-fuse-trust-server-attributes-without-writers.patch";

/// Run the pinned guest kernels' `fuse_change_attributes()`, `fuse_prepare_release()` and
/// `fuse_do_setattr()`, with `FUSE_ATTRIBUTES_PATCH` applied to the excerpts in
/// `tests/fixtures/fuse-attributes-7.3`, in a C harness that orders a write, a close and the
/// reply to a `stat()` or a `chmod()`.
///
/// `stat()` returns what is left in the reply. The patch once left the server's old size there
/// when the last writer had closed the file after the `stat()` asked, so it returned a size older
/// than a finished `write()` (#3262: 31 of 1.3 million in a guest). A reply that is newer than the
/// inode, as after an invalidation, still reaches `stat()`. Without the patch the harness fails on
/// the rows of a file the host has changed (#1041).
///
/// A `chmod()`'s reply refreshes the attributes as well. The patch once left out its size and the
/// pages it makes stale, so a file the host had changed kept its old size for one more timeout and,
/// for a descriptor held open, its old bytes for good (#3262);
/// `test_chmod_takes_what_the_host_changed` is the same in a VM.
#[test]
fn a_guest_takes_the_servers_attributes_unless_it_has_newer_ones() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let patch = fs::canonicalize(root.join(FUSE_ATTRIBUTES_PATCH)).expect("resolve the patch");
    let fixture = root.join("tests/fixtures/fuse-attributes-7.3");
    let files = [
        "fs/fuse/inode.c",
        "fs/fuse/file.c",
        "fs/fuse/dir.c",
        "fs/fuse/fuse_i.h",
    ];
    for (table, release, dir) in seqpacket_eof_tables() {
        // The build applies *.patch and nothing else in the directory.
        let applied = fs::read_dir(root.join(&dir))
            .unwrap_or_else(|e| panic!("read {dir}: {e}"))
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|e| e == "patch"))
            .any(|path| fs::canonicalize(path).ok().as_ref() == Some(&patch));
        assert!(
            applied,
            "[{table}] applies {dir}, which has no link to {FUSE_ATTRIBUTES_PATCH}"
        );
        for file in files {
            let text = fs::read_to_string(fixture.join(file)).expect("read the excerpt");
            assert!(
                text.contains(&format!("Linux v{release} {file}")),
                "{}/{file} is not cut from Linux {release}, which [{table}] pins. Cut the same \
                 functions again from that release and record its SHA-256 in the header.",
                fixture.display()
            );
        }
    }

    let temp = tempfile::tempdir().expect("create the FUSE fixture directory");
    for file in files.iter().chain(&["harness.c"]) {
        let dest = temp.path().join(file);
        fs::create_dir_all(dest.parent().unwrap()).unwrap();
        fs::copy(fixture.join(file), &dest)
            .unwrap_or_else(|e| panic!("copy the {file} excerpt: {e}"));
    }
    let applied = Command::new("patch")
        .args(["--batch", "--forward", "--fuzz=0", "-p1", "-i"])
        .arg(&patch)
        .current_dir(temp.path())
        .output()
        .expect("run patch");
    assert!(
        applied.status.success(),
        "{FUSE_ATTRIBUTES_PATCH} does not apply to the excerpts:\n{}{}",
        String::from_utf8_lossy(&applied.stdout),
        String::from_utf8_lossy(&applied.stderr)
    );
    let harness = SanitizedHarness::build(
        &temp.path().join("harness.c"),
        &["-g", "-Werror=incompatible-pointer-types"],
        "the FUSE attributes harness",
    );
    let result = harness.run(&["matrix"]);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}

const DEBUG_OWNERSHIP_PATCH: &str = "nv-debug-ownership-needs-debug-enabled.vm.patch";

/// Run the nested arm64 guest kernel's `kvm_vcpu_load_debug()` and
/// `kvm_debug_set_guest_ownership()`, with its own
/// `nv-debug-ownership-needs-debug-enabled.vm.patch` applied to the excerpt in
/// `tests/fixtures/nv-debug-ownership-<series>`, in a C harness that loads a vCPU and
/// then takes one trapped debug register access per row.
///
/// For an ordinary guest the hand-over ends the traps: a guest kernel that single-steps a
/// program sets MDSCR_EL1.SS and neither KDE nor MDE, and accesses MDSCR_EL1 four times a step.
/// The exception is a guest hypervisor at virtual EL2 on a CPU without FEAT_FGT. KVM traps its
/// accesses whoever owns the registers, and a VHE one reads and writes MDSCR_EL1 on every world
/// switch, so every level above it switched all its debug registers on each entry and exit. On
/// a Graviton4 host L4 did not come up within 54 minutes of L3 starting it; with the patch
/// `test_nested_l4` passed in 1227 and 1424 s. There the registers go to the guest only while
/// it has KDE or MDE set.
///
/// The patch first withheld them from every guest without KDE or MDE, so that each access of a
/// single-stepping guest trapped (#3250);
/// `test_a_guest_that_single_steps_does_not_exit_for_every_access` counts the exits. Only the
/// guest kernel carries the patch: the host's patch set does not.
#[test]
fn a_trapped_debug_access_hands_the_registers_over_unless_it_traps_anyway() {
    let port = nested_arm64_ports(DEBUG_OWNERSHIP_PATCH, "nv-debug-ownership")
        .into_iter()
        .find(|p| p.table == "kernel_profiles.nested.arm64")
        .expect("the nested arm64 guest kernel is a port");
    let release = port.release.as_str();
    let file = "arch/arm64/kvm/debug.c";
    let excerpt = fs::read_to_string(port.fixture.join(file)).unwrap_or_else(|e| {
        panic!(
            "[{}] pins Linux {release}, and {} has no {file} excerpt: {e}",
            port.table,
            port.fixture.display()
        )
    });
    assert!(
        excerpt.contains(&format!("Linux v{release} {file}")),
        "{}/{file} is not cut from Linux {release}, which [{}] pins. Cut the same line range \
         again from that release and record its SHA-256 in the header.",
        port.fixture.display(),
        port.table
    );
    let temp = tempfile::tempdir().expect("create the debug ownership fixture directory");
    let dest = temp.path().join(file);
    fs::create_dir_all(dest.parent().unwrap()).unwrap();
    fs::write(&dest, &excerpt).unwrap();
    // Without the patch, run the release's own functions and fail on what they decide.
    if port.patch.exists() {
        let applied = Command::new("patch")
            .args(["--batch", "--forward", "--fuzz=0", "-p1", "-i"])
            .arg(&port.patch)
            .current_dir(temp.path())
            .output()
            .expect("run patch");
        assert!(
            applied.status.success(),
            "{} does not apply to the {release} excerpt:\n{}{}",
            port.patch.display(),
            String::from_utf8_lossy(&applied.stdout),
            String::from_utf8_lossy(&applied.stderr)
        );
    }
    fs::copy(
        port.fixture.join("harness.c"),
        temp.path().join("harness.c"),
    )
    .unwrap();
    let harness = SanitizedHarness::build(
        &temp.path().join("harness.c"),
        &["-g", "-Werror=incompatible-pointer-types"],
        &format!("the {release} debug ownership harness"),
    );
    let result = harness.run(&["matrix"]);
    assert!(
        result.status.success(),
        "Linux {release} with{} {DEBUG_OWNERSHIP_PATCH}:\n{}",
        if port.patch.exists() { "" } else { "out" },
        String::from_utf8_lossy(&result.stderr)
    );
}

/// Committing the whole kernel tree leaves tens of thousands of loose objects, so
/// git starts `gc --auto` in the background after the commit. `validate` then
/// removes its work directory while that gc still writes into `.git`, and the
/// removal fails with "Directory not empty", failing every validate run.
/// `arm64.nv2` must tell a nested guest it has NV2 and nothing more.
///
/// ID_AA64MMFR4_EL1.NV_frac is 0 NV_NV2, 1 NV2_ONLY, 2 NV2P1, 3 NV3
/// (arch/arm64/tools/sysreg, Linux 7.3.3). The alias set 2 until 2026-11-28, so every
/// nested guest believed in FEAT_NV2p1 on hardware without it, and in L2 the kernel and
/// user space then read counters 9 to 73 s apart
/// (`test_nested_l2_user_space_reads_the_kernels_counter` is the runtime side).
#[test]
fn the_nv2_boot_parameter_claims_nv2_only() {
    let patch = include_str!("../kernel/patches-arm64/mmfr4-override.vm.patch");
    let aliases: Vec<&str> = patch
        .lines()
        .filter(|line| line.starts_with('+') && line.contains("\"arm64.nv2\""))
        .collect();
    assert_eq!(
        aliases.len(),
        1,
        "the patch adds the arm64.nv2 alias once: {aliases:?}"
    );
    assert!(
        aliases[0].contains("\"id_aa64mmfr4.nv_frac=1\""),
        "arm64.nv2 must set ID_AA64MMFR4_EL1.NV_frac to 1 (NV2_ONLY); 2 is NV2P1 and 3 is NV3, \
         features the CPUs fcvm runs on do not have: {}",
        aliases[0]
    );
}

#[test]
fn the_kernel_source_repository_runs_no_background_gc() {
    let script = fs::read_to_string(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scripts/kernel-patch.sh"),
    )
    .expect("read scripts/kernel-patch.sh");
    let setup = extract_block(&script, "setup_kernel_source() {", "}")
        .expect("kernel-patch.sh defines setup_kernel_source");
    let init = setup
        .find("git init")
        .expect("setup_kernel_source makes a repository");
    let commit = setup[init..]
        .find("git commit")
        .map(|at| init + at)
        .expect("setup_kernel_source commits the tree");
    assert!(
        setup[init..commit].contains("git config gc.auto 0"),
        "setup_kernel_source must turn off automatic gc before its first commit"
    );
}

/// The NFS identity renewal (#1737) replaces an NFSv4.0 client's owner identifier only while it
/// holds the state manager's running bit, so no manager iteration is part way through a
/// SETCLIENTID under the old identifier or with the purge verifier when the purge is flagged;
/// that SETCLIENTID would have told the server the snapshot's client rebooted and dropped the
/// state of every other copy. It leaves v4.1 and later alone, whose session trunking sends
/// EXCHANGE_ID, which reads the identifier, outside the state manager. Pinned in the patch
/// text: the kernel build is the only other place it runs.
#[test]
fn the_nfs_identity_renewal_holds_the_state_manager_and_skips_sessions() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let name = "0006-nfs-give-restored-clients-identities-of-their-own.vm.patch";
    let arm64 = root.join("kernel/patches-arm64").join(name);
    let x86 = root
        .join("kernel/patches-x86")
        .join("0007-nfs-give-restored-clients-identities-of-their-own.vm.patch");
    assert_eq!(
        fs::canonicalize(&x86).expect("the x86 nested patch set links the NFS patch"),
        fs::canonicalize(&arm64).unwrap(),
        "the x86 nested kernel applies the same NFS patch as the arm64 one"
    );
    let patch = fs::read_to_string(&arm64).expect("read the NFS patch");
    let renew_one = extract_block(
        &patch,
        "+static void nfs4_renew_client_identity(struct nfs_client *clp, u32 salt)",
        "+}",
    )
    .expect("the patch defines nfs4_renew_client_identity");
    let mut at = 0;
    for step in [
        "wait_on_bit_lock_action(&clp->cl_state, NFS4CLNT_MANAGER_RUNNING",
        "spin_lock(&nn->nfs_client_lock);",
        "clp->cl_owner_id = NULL;",
        "spin_unlock(&nn->nfs_client_lock);",
        "set_bit(NFS4CLNT_PURGE_STATE, &clp->cl_state);",
        "nfs4_clear_state_manager_bit(clp);",
        "nfs4_schedule_state_manager(clp);",
    ] {
        let found = renew_one[at..]
            .find(step)
            .unwrap_or_else(|| panic!("nfs4_renew_client_identity lacks, or misorders, `{step}`"));
        at += found + step.len();
    }
    let renew_all = extract_block(
        &patch,
        "+void nfs4_renew_client_identities(struct net *net, u32 salt)",
        "+}",
    )
    .expect("the patch defines nfs4_renew_client_identities");
    assert!(
        renew_one.contains("clp->cl_owner_salt = salt;") && !renew_one.contains("get_random"),
        "nfs4_renew_client_identity salts the identifier with the kernel's own randomness, which \
         twin clones restored from one snapshot share"
    );
    assert!(
        renew_all.contains("clp->cl_minorversion != 0"),
        "nfs4_renew_client_identities renews v4.1+ clients, whose trunking reads the identifier \
         outside the state manager"
    );
}

/// The host kernel of a profile can carry a different release and patch set from its guest
/// kernel (#659: a 7.3 host under 6.18 guests). `kernel-patch.sh` must then work on the
/// host's own `[kernel_profiles.<p>.<arch>.host_kernel]` table, not the guest's.
#[test]
fn kernel_patch_resolves_a_host_kernel_profile_from_its_own_table() {
    let root = tempfile::tempdir().expect("create the fixture checkout");
    fs::create_dir_all(root.path().join("scripts")).unwrap();
    let script = root.path().join("scripts/kernel-patch.sh");
    fs::copy(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scripts/kernel-patch.sh"),
        &script,
    )
    .expect("copy kernel-patch.sh");
    fs::write(
        root.path().join("rootfs-config.toml"),
        "[kernel_profiles.nested.arm64]\n\
         kernel_version = \"6.18.60\"\n\
         patches_dir = \"kernel/patches-arm64\"\n\n\
         [kernel_profiles.nested.arm64.host_kernel]\n\
         kernel_version = \"7.3.3\"\n\
         patches_dir = \"kernel/patches-arm64-host\"\n",
    )
    .unwrap();
    let resolve = |profile: &str| {
        let out = Command::new("bash")
            .arg(&script)
            .args(["resolve", profile])
            .env("KERNEL_PATCH_ARCH", "aarch64")
            .output()
            .expect("run kernel-patch.sh resolve");
        assert!(
            out.status.success(),
            "resolve {profile} failed: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    let root = root.path().display();
    assert_eq!(
        resolve("nested.host_kernel"),
        format!("version=7.3.3\npatches_dir={root}/kernel/patches-arm64-host\n")
    );
    assert_eq!(
        resolve("nested"),
        format!("version=6.18.60\npatches_dir={root}/kernel/patches-arm64\n")
    );

    // A guest-only patch is not the host's to edit: the host build never applies it.
    let patches = std::path::Path::new(&root.to_string()).join("kernel/patches-arm64-host");
    fs::create_dir_all(&patches).unwrap();
    fs::write(patches.join("0006-guest-only.vm.patch"), "").unwrap();
    let edit = Command::new("bash")
        .arg(&script)
        .args(["edit", "nested.host_kernel", "0006"])
        .env("KERNEL_PATCH_ARCH", "aarch64")
        .output()
        .expect("run kernel-patch.sh edit");
    assert!(
        !edit.status.success() && String::from_utf8_lossy(&edit.stderr).contains("guest-only"),
        "edit on the host profile took a *.vm.patch: {}{}",
        String::from_utf8_lossy(&edit.stdout),
        String::from_utf8_lossy(&edit.stderr)
    );
}

/// A value in rootfs-config.toml can be followed by a comment on its line.
/// `kernel-patch.sh` took the comment for part of the value: for a `patches_dir` it then
/// looked in a directory that does not exist, `create` set up a tree with none of the
/// profile's patches applied, and `finish` could not write the new patch.
#[test]
fn kernel_patch_reads_a_value_that_a_comment_follows() {
    let root = tempfile::tempdir().expect("create the fixture checkout");
    fs::create_dir_all(root.path().join("scripts")).unwrap();
    let script = root.path().join("scripts/kernel-patch.sh");
    fs::copy(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scripts/kernel-patch.sh"),
        &script,
    )
    .expect("copy kernel-patch.sh");
    fs::write(
        root.path().join("rootfs-config.toml"),
        "[kernel_profiles.nested.amd64]\n\
         kernel_version = \"6.18.60\"  # the guest's release\n\
         patches_dir = \"kernel/patches-x86\"  # FUSE and \"KVM\" patches\n",
    )
    .unwrap();
    let out = Command::new("bash")
        .arg(&script)
        .args(["resolve", "nested"])
        .env("KERNEL_PATCH_ARCH", "x86_64")
        .output()
        .expect("run kernel-patch.sh resolve");
    assert!(out.status.success(), "{}", output_text(&out));
    assert_eq!(
        String::from_utf8(out.stdout).unwrap(),
        format!(
            "version=6.18.60\npatches_dir={}/kernel/patches-x86\n",
            root.path().display()
        )
    );
}

/// `kernel-patch.sh` reads `kernel_version` and `patches_dir` as `key = "value"` with an
/// optional comment after it. A TOML literal string, or a value with an escaped quote, is a
/// line it cannot read: it must stop and name the line, not go on with a wrong directory.
#[test]
fn kernel_patch_refuses_a_value_it_cannot_parse() {
    for (line, key) in [
        ("patches_dir = 'kernel/patches-x86'", "patches_dir"),
        (
            "patches_dir = \"kernel/patches-\\\"x86\\\"\"",
            "patches_dir",
        ),
        (
            "patches_dir = \"kernel/patches-x86\" trailing",
            "patches_dir",
        ),
        ("kernel_version = '6.18.60'", "kernel_version"),
    ] {
        let root = tempfile::tempdir().expect("create the fixture checkout");
        fs::create_dir_all(root.path().join("scripts")).unwrap();
        let script = root.path().join("scripts/kernel-patch.sh");
        fs::copy(
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scripts/kernel-patch.sh"),
            &script,
        )
        .expect("copy kernel-patch.sh");
        let mut table = String::from("[kernel_profiles.nested.amd64]\n");
        if key != "kernel_version" {
            table.push_str("kernel_version = \"6.18.60\"\n");
        }
        table.push_str(line);
        table.push('\n');
        if key != "patches_dir" {
            table.push_str("patches_dir = \"kernel/patches-x86\"\n");
        }
        fs::write(root.path().join("rootfs-config.toml"), table).unwrap();
        let out = Command::new("bash")
            .arg(&script)
            .args(["resolve", "nested"])
            .env("KERNEL_PATCH_ARCH", "x86_64")
            .output()
            .expect("run kernel-patch.sh resolve");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success() && stderr.contains(line),
            "resolve took `{line}`: status {:?}\n{}",
            out.status.code(),
            output_text(&out)
        );
        assert!(
            !String::from_utf8_lossy(&out.stdout).contains("patches_dir="),
            "resolve printed a patches_dir for `{line}`: {}",
            output_text(&out)
        );
    }
}

/// A checkout with `scripts/kernel-patch.sh`, a host kernel profile pinning release 9.9.9
/// with five patches to one 30-line file, and a work directory holding that release's
/// source, already extracted, so the script downloads nothing. In glob order `0001-first`,
/// `0002-second`, `vgic-other`, `vgic-quiet` and `world` change lines 4, 10, 16, 22 and 28.
struct KernelPatchFixture {
    root: tempfile::TempDir,
    work: tempfile::TempDir,
}

impl KernelPatchFixture {
    fn new() -> Self {
        let root = tempfile::tempdir().expect("create the fixture checkout");
        fs::create_dir_all(root.path().join("scripts")).unwrap();
        fs::copy(
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scripts/kernel-patch.sh"),
            root.path().join("scripts/kernel-patch.sh"),
        )
        .expect("copy kernel-patch.sh");
        fs::write(
            root.path().join("rootfs-config.toml"),
            "[kernel_profiles.nested.arm64.host_kernel]\n\
             kernel_version = \"9.9.9\"\n\
             patches_dir = \"kernel/patches-arm64-host\"\n",
        )
        .unwrap();
        let patches = root.path().join("kernel/patches-arm64-host");
        fs::create_dir_all(&patches).unwrap();
        let lines: Vec<String> = (1..=30).map(|n| format!("l{n}")).collect();
        // A unified diff of a.c changing line `n` to `to`, with three lines of context.
        let patch = |n: usize, to: &str| {
            let (from, until) = (n - 3, n + 3);
            let mut body = format!(
                "--- a/a.c\n+++ b/a.c\n@@ -{from},{len} +{from},{len} @@\n",
                len = until - from + 1
            );
            for i in from..=until {
                if i == n {
                    body.push_str(&format!("-l{i}\n+{to}\n"));
                } else {
                    body.push_str(&format!(" l{i}\n"));
                }
            }
            body
        };
        for (name, n, to) in [
            ("0001-first.patch", 4, "one-1"),
            ("0002-second.patch", 10, "two-2"),
            ("vgic-other.patch", 16, "other-o"),
            ("vgic-quiet.patch", 22, "quiet-q"),
            ("world.patch", 28, "world-w"),
        ] {
            fs::write(patches.join(name), patch(n, to)).unwrap();
        }
        let work = tempfile::tempdir().expect("create the work directory");
        fs::write(work.path().join("linux-9.9.9.tar.xz"), "").unwrap();
        fs::create_dir_all(work.path().join("linux-9.9.9")).unwrap();
        fs::write(work.path().join("linux-9.9.9/a.c"), lines.join("\n") + "\n").unwrap();
        Self { root, work }
    }

    fn run(&self, args: &[&str], stdin: &str) -> std::process::Output {
        use std::io::Write;
        let mut child = Command::new("bash")
            .arg(self.root.path().join("scripts/kernel-patch.sh"))
            .args(args)
            .env("KERNEL_PATCH_ARCH", "aarch64")
            .env("KERNEL_PATCH_WORKDIR", self.work.path())
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("run kernel-patch.sh");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stdin.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    }

    /// a.c in the work tree.
    fn source(&self) -> String {
        fs::read_to_string(self.work.path().join("linux-9.9.9/a.c")).unwrap()
    }

    fn patch(&self, name: &str) -> String {
        fs::read_to_string(
            self.root
                .path()
                .join("kernel/patches-arm64-host")
                .join(name),
        )
        .unwrap()
    }
}

impl KernelPatchFixture {
    /// `validate nested.host_kernel` with `workdir` as KERNEL_PATCH_WORKDIR, run from `cwd`.
    /// A `curl` ahead of the real one on PATH stands in for the download: it writes the
    /// fixture's release 9.9.9 source to the tarball the script asked for.
    fn validate(&self, workdir: &std::ffi::OsStr, cwd: &Path) -> std::process::Output {
        use std::os::unix::fs::PermissionsExt;
        let bin = self.root.path().join("bin");
        fs::create_dir_all(&bin).unwrap();
        fs::write(
            bin.join("curl"),
            "#!/bin/sh\n\
             # kernel-patch.sh runs: curl -fL -o <tarball> <url>\n\
             while [ $# -gt 0 ]; do [ \"$1\" = -o ] && out=$2; shift; done\n\
             exec tar -cf \"$out\" -C \"$KERNEL_SOURCE_PARENT\" --exclude=.git linux-9.9.9\n",
        )
        .unwrap();
        fs::set_permissions(bin.join("curl"), fs::Permissions::from_mode(0o755)).unwrap();
        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        Command::new("bash")
            .arg(self.root.path().join("scripts/kernel-patch.sh"))
            .args(["validate", "nested.host_kernel"])
            .current_dir(cwd)
            .env("PATH", path)
            .env("KERNEL_SOURCE_PARENT", self.work.path())
            .env("KERNEL_PATCH_ARCH", "aarch64")
            .env("KERNEL_PATCH_WORKDIR", workdir)
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .expect("run kernel-patch.sh validate")
    }
}

fn names_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("{}: {e}", dir.display()))
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// KERNEL_PATCH_WORKDIR names the directory `validate` works under. `validate` removed
/// the directory itself when it finished, so one that held anything else lost it: here,
/// the source tree an `edit` left there and a file beside it.
#[test]
fn validate_removes_only_the_directory_it_made() {
    let fixture = KernelPatchFixture::new();
    let work = fixture.work.path();
    fs::write(work.join("keep.txt"), "not validate's\n").unwrap();
    let before = names_in(work);
    let source = fixture.source();

    let out = fixture.validate(work.as_os_str(), fixture.root.path());
    assert!(out.status.success(), "{}", output_text(&out));
    assert!(
        output_text(&out).contains("All patches valid"),
        "validate did not reach its patches:\n{}",
        output_text(&out)
    );
    assert!(
        work.join("keep.txt").exists(),
        "validate deleted a file it did not make:\n{}",
        output_text(&out)
    );
    assert_eq!(
        names_in(work),
        before,
        "what validate left in its work directory"
    );
    assert_eq!(
        fixture.source(),
        source,
        "validate patched a tree it did not extract"
    );
}

/// A relative KERNEL_PATCH_WORKDIR is resolved where `validate` was started. It was
/// resolved again for the cleanup, from inside the kernel tree, so nothing was removed.
#[test]
fn validate_cleans_up_under_a_relative_work_directory() {
    let fixture = KernelPatchFixture::new();
    let here = tempfile::tempdir().expect("create the directory validate starts in");

    let out = fixture.validate(std::ffi::OsStr::new("scratch"), here.path());
    assert!(out.status.success(), "{}", output_text(&out));
    assert!(
        output_text(&out).contains("All patches valid"),
        "validate did not reach its patches:\n{}",
        output_text(&out)
    );
    assert_eq!(names_in(here.path()), ["scratch"]);
    assert_eq!(
        names_in(&here.path().join("scratch")),
        [] as [&str; 0],
        "validate left its work behind:\n{}",
        output_text(&out)
    );
}

fn output_text(out: &std::process::Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// `edit` takes a patch by its number, its full name or a prefix only it has, and sets the
/// tree up as the patches before it plus that patch. Unnumbered patches (the host kernel's
/// `vgic-v3-keep-hcr-on-quiet-exits.patch`) have no number: matching the first four
/// characters of each name against the argument applied every patch, the target and the
/// ones after it included, then applied the target a second time.
#[test]
fn kernel_patch_edit_finds_a_patch_by_its_name_or_a_unique_prefix() {
    for name in ["vgic-quiet", "vgic-quiet.patch", "vgic-q"] {
        let fixture = KernelPatchFixture::new();
        let out = fixture.run(&["edit", "nested.host_kernel", name], "");
        assert!(
            out.status.success(),
            "edit {name} failed:\n{}",
            output_text(&out)
        );
        let source = fixture.source();
        assert!(
            source.contains("one-1\n")
                && source.contains("two-2\n")
                && source.contains("other-o\n")
                && source.contains("quiet-q\n")
                && source.contains("\nl28\n"),
            "edit {name} must leave the patches before vgic-quiet.patch and vgic-quiet.patch \
             itself applied, and world.patch not:\n{source}"
        );
    }

    let fixture = KernelPatchFixture::new();
    let out = fixture.run(&["edit", "nested.host_kernel", "vgic"], "");
    assert!(
        !out.status.success() && output_text(&out).contains("more than one patch"),
        "edit with a prefix two patches share must refuse, not pick one:\n{}",
        output_text(&out)
    );
}

/// `edit` and `finish` of a patch that applies at an offset and is a link to a shared file. patch
/// leaves a.c.orig beside a file it changed at an offset, and that went into the finished patch.
/// `finish` also put a copy in the link's place, so the other profiles kept the old patch.
#[test]
fn kernel_patch_finish_leaves_backups_out_and_writes_through_a_link() {
    let fixture = KernelPatchFixture::new();
    let tree = fixture.work.path().join("linux-9.9.9/a.c");
    fs::write(&tree, format!("l0\n{}", fixture.source())).unwrap();
    let link = fixture
        .root
        .path()
        .join("kernel/patches-arm64-host/0002-second.patch");
    let shared = fixture.root.path().join("kernel/second.patch");
    fs::rename(&link, &shared).unwrap();
    std::os::unix::fs::symlink("../second.patch", &link).unwrap();

    let out = fixture.run(&["edit", "nested.host_kernel", "0002"], "");
    assert!(out.status.success(), "{}", output_text(&out));
    fs::write(&tree, fixture.source().replace("\nl13\n", "\nthirteen-e\n")).unwrap();
    let work = fixture.work.path().to_str().unwrap();
    let out = fixture.run(
        &["finish", "nested.host_kernel", "0002-second.patch", work],
        "subject\nbody\n",
    );
    assert!(out.status.success(), "{}", output_text(&out));

    let patch = fixture.patch("0002-second.patch");
    let files: Vec<&str> = patch
        .lines()
        .filter(|line| line.starts_with("diff --git"))
        .collect();
    let linked = fs::symlink_metadata(&link).unwrap().is_symlink();
    assert!(
        files == ["diff --git a/a.c b/a.c"] && linked,
        "the finished patch changes {files:?}, and is still a link: {linked}"
    );
    assert!(fs::read_to_string(&shared).unwrap().contains("+thirteen-e"));
}

/// `finish` after `edit` writes the whole patch: what it held before the edit and the
/// edit. It used to write only the newest commit, the edit alone, and so replaced the
/// patch with the change made to it.
#[test]
fn kernel_patch_finish_writes_the_whole_edited_patch() {
    let fixture = KernelPatchFixture::new();
    let out = fixture.run(&["edit", "nested.host_kernel", "0002"], "");
    assert!(
        out.status.success(),
        "edit 0002 failed:\n{}",
        output_text(&out)
    );
    let tree = fixture.work.path().join("linux-9.9.9/a.c");
    fs::write(&tree, fixture.source().replace("\nl13\n", "\nthirteen-e\n")).unwrap();
    let workdir = fixture.work.path().display().to_string();
    let out = fixture.run(
        &[
            "finish",
            "nested.host_kernel",
            "0002-second.patch",
            &workdir,
        ],
        "second, edited\nThe edited patch.\n",
    );
    assert!(
        out.status.success(),
        "finish failed:\n{}",
        output_text(&out)
    );
    let patch = fixture.patch("0002-second.patch");
    assert!(
        patch.contains("+two-2\n") && patch.contains("+thirteen-e\n") && !patch.contains("one-1"),
        "the finished patch must hold the patch's own change and the edit, and nothing from \
         the patches before it:\n{patch}"
    );
}

/// The three kernel files the arm64 host's vgic-v3 patch changes, excerpted in
/// `tests/fixtures/vgic-v3-hcr-<major>.<minor>` from the release the host pins.
const VGIC_HCR_FILES: [&str; 3] = [
    "arch/arm64/kvm/hyp/vgic-v3-sr.c",
    "arch/arm64/kvm/vgic/vgic.c",
    "include/kvm/arm_vgic.h",
];

const VGIC_HCR_PATCH: &str = "vgic-v3-keep-hcr-on-quiet-exits.patch";

/// The arm64 host kernel's release, one patch of its patch set and the fixture
/// `tests/fixtures/<fixture>-<major>.<minor>` cut from that release.
fn host_kernel_port(patch: &str, fixture: &str) -> (String, PathBuf, PathBuf) {
    host_kernel_port_of("arm64", patch, fixture)
}

/// The same for the host kernel of `arch` (`arm64` or `amd64`).
fn host_kernel_port_of(arch: &str, patch: &str, fixture: &str) -> (String, PathBuf, PathBuf) {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let config: toml::Value = toml::from_str(
        &fs::read_to_string(root.join("rootfs-config.toml")).expect("read rootfs-config.toml"),
    )
    .expect("parse rootfs-config.toml");
    let host = &config["kernel_profiles"]["nested"][arch]["host_kernel"];
    let release = host["kernel_version"]
        .as_str()
        .unwrap_or_else(|| {
            panic!("[kernel_profiles.nested.{arch}.host_kernel] pins a kernel_version")
        })
        .to_string();
    let patches_dir = host["patches_dir"].as_str().unwrap_or_else(|| {
        panic!("[kernel_profiles.nested.{arch}.host_kernel] names a patches_dir")
    });
    let series = release.splitn(3, '.').take(2).collect::<Vec<_>>().join(".");
    (
        release,
        root.join(patches_dir).join(patch),
        root.join(format!("tests/fixtures/{fixture}-{series}")),
    )
}

/// The arm64 host kernel's release, its patch set and the vgic-v3 fixture cut from it.
fn vgic_hcr_port() -> (String, PathBuf, PathBuf) {
    host_kernel_port(VGIC_HCR_PATCH, "vgic-v3-hcr")
}

/// A fixture cut from another release would let the patch apply here and fail to
/// apply in the host build, or the reverse.
#[test]
fn the_vgic_hcr_fixture_is_cut_from_the_pinned_arm64_host_kernel() {
    let (release, _, fixture) = vgic_hcr_port();
    for file in VGIC_HCR_FILES {
        let text = fs::read_to_string(fixture.join(file)).unwrap_or_else(|e| {
            panic!(
                "the arm64 host pins Linux {release}, and {} has no {file} excerpt: {e}",
                fixture.display()
            )
        });
        assert!(
            text.contains(&format!("Linux v{release} {file}")),
            "{}/{file} is not cut from Linux {release}, which the arm64 host kernel pins. \
             Cut the same line range again from that release and record its SHA-256 in the \
             header.",
            fixture.display()
        );
    }
}

/// Run the arm64 host kernel's GICv3 world switch with its own
/// `vgic-v3-keep-hcr-on-quiet-exits.patch` applied, in a C harness that models one CPU's
/// virtual CPU interface and computes ICH_MISR_EL2 from it (fcvm #659): vcpu load and put
/// and guest entry and exit from `arch/arm64/kvm/hyp/vgic-v3-sr.c`, and the run loop's
/// `kvm_vgic_flush_hwstate()` and `kvm_vgic_sync_hwstate()` from
/// `arch/arm64/kvm/vgic/vgic.c`.
///
/// Since 6.19 every exit walks the ap_list under its lock to fill and prune it, folds the
/// LRs back, clears ICH_HCR_EL2 and reads ICH_MISR_EL2, and every entry writes
/// ICH_HCR_EL2 again, whether or not an interrupt is in flight. On a c9g.metal-48xl host that took an HVC
/// exit from 396 ns on 6.18.60 to 453 ns on 7.3.3. Without the patch the `loop` scenario
/// fails on that work. `matrix` and `putload` pass with or without it: they fail a change
/// that leaves the host holding a register state that raises a maintenance interrupt, or
/// that enters the guest with ICH_HCR_EL2 other than what the vgic computed.
#[test]
fn quiet_vgic_exits_leave_ich_hcr_el2_programmed_without_a_host_maintenance_interrupt() {
    let (release, patch, fixture) = vgic_hcr_port();
    let temp = tempfile::tempdir().expect("create the vgic-v3 fixture directory");
    for file in VGIC_HCR_FILES {
        let dest = temp.path().join(file);
        fs::create_dir_all(dest.parent().unwrap()).unwrap();
        fs::copy(fixture.join(file), &dest)
            .unwrap_or_else(|e| panic!("copy the {file} excerpt: {e}"));
    }

    // Without the patch, run the release's own functions and fail on what they do.
    let patched = patch.exists();
    if patched {
        let applied = Command::new("patch")
            .args(["--batch", "--forward", "--fuzz=0", "-p1", "-i"])
            .arg(&patch)
            .current_dir(temp.path())
            .output()
            .expect("run patch");
        assert!(
            applied.status.success(),
            "{} does not apply to the {release} excerpts:\n{}{}",
            patch.display(),
            String::from_utf8_lossy(&applied.stdout),
            String::from_utf8_lossy(&applied.stderr)
        );
    }

    let read = |file: &str| fs::read_to_string(temp.path().join(file)).unwrap();
    let types = extract_block(
        &read("include/kvm/arm_vgic.h"),
        "struct vgic_v3_cpu_if {",
        "};",
    )
    .expect("struct vgic_v3_cpu_if is missing from the arm_vgic.h excerpt");
    fs::write(temp.path().join("extracted-types.c"), types).unwrap();
    let mut extracted = String::new();
    for (file, start, with_patch) in [
        (VGIC_HCR_FILES[0], "static u64 compute_ich_hcr(", false),
        (
            VGIC_HCR_FILES[0],
            "static bool __vgic_v3_hcr_can_signal_mi(",
            true,
        ),
        (VGIC_HCR_FILES[0], "void __vgic_v3_save_state(", false),
        (VGIC_HCR_FILES[0], "void __vgic_v3_restore_state(", false),
        (VGIC_HCR_FILES[0], "void __vgic_v3_activate_traps(", false),
        (VGIC_HCR_FILES[0], "void __vgic_v3_deactivate_traps(", false),
        (
            VGIC_HCR_FILES[1],
            "static inline void vgic_save_state(",
            false,
        ),
        (VGIC_HCR_FILES[1], "void kvm_vgic_sync_hwstate(", false),
        (
            VGIC_HCR_FILES[1],
            "static inline void vgic_restore_state(",
            false,
        ),
        (VGIC_HCR_FILES[1], "static void vgic_flush_no_lrs(", true),
        (VGIC_HCR_FILES[1], "static void vgic_flush_state(", false),
        (VGIC_HCR_FILES[1], "void kvm_vgic_flush_hwstate(", false),
    ] {
        match extract_block(&read(file), start, "}") {
            Some(block) => extracted.push_str(&block),
            None => assert!(
                with_patch && !patched,
                "`{start}` is missing from the {} {release} excerpts",
                if patched { "patched" } else { "unpatched" }
            ),
        }
    }
    fs::write(temp.path().join("extracted.c"), extracted).unwrap();
    fs::copy(fixture.join("harness.c"), temp.path().join("harness.c")).unwrap();

    let harness = SanitizedHarness::build(
        &temp.path().join("harness.c"),
        &["-g", "-Werror=incompatible-pointer-types"],
        &format!("the {release} vgic-v3 harness"),
    );

    let mut failures = Vec::new();
    for scenario in ["loop", "matrix", "putload"] {
        let result = harness.run(&[scenario]);
        if !result.status.success() {
            let stderr = String::from_utf8_lossy(&result.stderr);
            let first: Vec<&str> = stderr.lines().take(5).collect();
            failures.push(format!("{scenario}: {}", first.join("\n  ")));
        }
    }
    assert!(
        failures.is_empty(),
        "Linux {release} with{} {VGIC_HCR_PATCH}:\n{}",
        if patched { "" } else { "out" },
        failures.join("\n")
    );
}

const LOAD_HW_MMU_FILES: [&str; 2] = [
    "arch/arm64/kvm/nested.c",
    "arch/arm64/include/asm/kvm_mmu.h",
];

const LOAD_HW_MMU_PATCH: &str = "nv-load-shadow-s2-for-a-vcpu-restored-in-nested-context.patch";

/// Run the arm64 host kernel's `kvm_vcpu_load_hw_mmu()` with its own
/// `nv-load-shadow-s2-for-a-vcpu-restored-in-nested-context.patch` applied, in a C harness
/// that loads a vCPU in each context holding each MMU it can hold (fcvm #2179).
///
/// `kvm_arch_vcpu_create()` gives a vCPU the VM's canonical stage-2 MMU, and the load keeps
/// any MMU the vCPU holds. A vCPU that userspace restores in its nested guest's context (an
/// L1 snapshotted while L2 runs) therefore enters L2 on L1's own stage-2. Without the patch
/// the harness fails on that row; the others pin the shadow MMU taken after a put, the one
/// kept across a preemption with no second reference, and the guest hypervisor's context.
/// `test_nested_clone_of_l1_snapshotted_while_l2_runs_keeps_l2_interrupts` is the runtime side.
#[test]
fn a_vcpu_restored_in_its_nested_guests_context_loads_a_shadow_stage_2() {
    let (release, patch, fixture) = host_kernel_port(LOAD_HW_MMU_PATCH, "nv-load-hw-mmu");
    let temp = tempfile::tempdir().expect("create the load_hw_mmu fixture directory");
    for file in LOAD_HW_MMU_FILES {
        let text = fs::read_to_string(fixture.join(file)).unwrap_or_else(|e| {
            panic!(
                "the arm64 host pins Linux {release}, and {} has no {file} excerpt: {e}",
                fixture.display()
            )
        });
        assert!(
            text.contains(&format!("Linux v{release} {file}")),
            "{}/{file} is not cut from Linux {release}, which the arm64 host kernel pins. Cut \
             the same line range again from that release and record its SHA-256 in the header.",
            fixture.display()
        );
        let dest = temp.path().join(file);
        fs::create_dir_all(dest.parent().unwrap()).unwrap();
        fs::write(&dest, text).unwrap();
    }
    // Without the patch, run the release's own function and fail on what it loads.
    let patched = patch.exists();
    if patched {
        let applied = Command::new("patch")
            .args(["--batch", "--forward", "--fuzz=0", "-p1", "-i"])
            .arg(&patch)
            .current_dir(temp.path())
            .output()
            .expect("run patch");
        assert!(
            applied.status.success(),
            "{} does not apply to the {release} excerpts:\n{}{}",
            patch.display(),
            String::from_utf8_lossy(&applied.stdout),
            String::from_utf8_lossy(&applied.stderr)
        );
    }
    fs::copy(fixture.join("harness.c"), temp.path().join("harness.c")).unwrap();
    let harness = SanitizedHarness::build(
        &temp.path().join("harness.c"),
        &["-g", "-I", temp.path().to_str().unwrap()],
        &format!("the {release} load_hw_mmu harness"),
    );
    let result = harness.run(&["matrix"]);
    assert!(
        result.status.success(),
        "Linux {release} with{} {LOAD_HW_MMU_PATCH}:\n{}",
        if patched { "" } else { "out" },
        String::from_utf8_lossy(&result.stderr)
    );
}

const PV_KICK_FILES: [&str; 2] = ["arch/x86/kvm/x86.c", "arch/x86/kvm/x86.h"];

const PV_KICK_PATCH: &str = "0003-kvm-x86-keep-a-pending-pv-kick-across-async-page-ready.patch";

/// One x86_64 kernel that fcvm builds with KVM in it, from a release whose
/// `kvm_arch_async_page_present()` clears a pending PV kick (Linux 6.15 and later).
struct KvmKernel {
    /// Its table in rootfs-config.toml, e.g. `kernel_profiles.nested.amd64.host_kernel`.
    table: String,
    release: String,
    /// The table's `patches_dir`: empty when it names none.
    patches_dir: String,
    build_inputs: Vec<String>,
    /// A host kernel's build skips `*.vm.patch`.
    host: bool,
}

impl KvmKernel {
    /// The patch of this kernel's patch set that makes `kvm_arch_async_page_present()` set the
    /// run state directly, which is what keeps the kick. Found by what it changes, so each
    /// release can carry its own port under its own number.
    fn pv_kick_patch(&self, root: &Path) -> Option<PathBuf> {
        if self.patches_dir.is_empty() {
            return None;
        }
        let mut patches: Vec<PathBuf> = fs::read_dir(root.join(&self.patches_dir))
            .unwrap_or_else(|e| panic!("[{}] read {}: {e}", self.table, self.patches_dir))
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|e| e == "patch"))
            .filter(|path| !(self.host && path.to_string_lossy().ends_with(".vm.patch")))
            .collect();
        patches.sort();
        patches.into_iter().find(|path| {
            let text =
                fs::read_to_string(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
            text.contains("--- a/arch/x86/kvm/x86.c")
                && text.contains("void kvm_arch_async_page_present(")
                && text.contains("-\tkvm_set_mp_state(vcpu, KVM_MP_STATE_RUNNABLE);")
                && text.contains("+\tvcpu->arch.mp_state = KVM_MP_STATE_RUNNABLE;")
        })
    }

    /// `tests/fixtures/kvm-pv-kick-<major>.<minor>`, the excerpts cut from this release.
    fn fixture(&self, root: &Path) -> PathBuf {
        let series = self
            .release
            .splitn(3, '.')
            .take(2)
            .collect::<Vec<_>>()
            .join(".");
        root.join(format!("tests/fixtures/kvm-pv-kick-{series}"))
    }
}

/// The (major, minor) of a kernel release written as `<major>.<minor>` or
/// `<major>.<minor>.<patch>`, every part in digits. None for anything else (`6.15-rc1`,
/// `v6.18.60`, `6`), which cannot be ordered against 6.15.
fn release_series(release: &str) -> Option<(u32, u32)> {
    let parts: Vec<&str> = release.split('.').collect();
    if !(2..=3).contains(&parts.len()) {
        return None;
    }
    let numbers: Vec<u32> = parts
        .iter()
        .map(|part| {
            (!part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
                .then(|| part.parse().ok())
                .flatten()
        })
        .collect::<Option<_>>()?;
    Some((numbers[0], numbers[1]))
}

#[test]
fn a_kernel_release_is_ordered_only_when_every_part_is_a_number() {
    assert_eq!(release_series("6.18.60"), Some((6, 18)));
    assert_eq!(release_series("7.3"), Some((7, 3)));
    assert_eq!(release_series("6.14.11"), Some((6, 14)));
    for refused in [
        "6.15-rc1",
        "v6.18.60",
        "6.18.x",
        "6",
        "6.18.60.1",
        "6..60",
        "",
        "+6.18",
    ] {
        assert_eq!(release_series(refused), None, "{refused:?}");
    }
}

/// Every x86_64 kernel in rootfs-config.toml that builds KVM on Linux 6.15 or later: a host
/// kernel, which exists to run VMs, and a guest kernel whose `kernel_config` sets
/// `CONFIG_KVM`. A VM restored under such a kernel loses the kick its restore gave it,
/// unless the kernel carries the patch (fcvm #2132), and so does any VM whose own kick
/// meets a page-ready completion (fcvm #2125).
fn x86_kernels_that_build_kvm() -> Vec<KvmKernel> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let config: toml::Value = toml::from_str(
        &fs::read_to_string(root.join("rootfs-config.toml")).expect("read rootfs-config.toml"),
    )
    .expect("parse rootfs-config.toml");

    let mut kernels = Vec::new();
    for (name, arches) in config["kernel_profiles"]
        .as_table()
        .expect("[kernel_profiles] is a table")
    {
        let Some(guest) = arches.get("amd64") else {
            continue;
        };
        let guest_table = format!("kernel_profiles.{name}.amd64");
        let guest_builds_kvm = {
            let kernel_config = guest["kernel_config"]
                .as_str()
                .unwrap_or_else(|| panic!("[{guest_table}] names no kernel_config"));
            fs::read_to_string(root.join(kernel_config))
                .unwrap_or_else(|e| panic!("[{guest_table}] read {kernel_config}: {e}"))
                .lines()
                .any(|line| matches!(line.trim(), "CONFIG_KVM=y" | "CONFIG_KVM=m"))
        };
        let tables = [
            guest_builds_kvm.then(|| (guest_table.clone(), guest, false)),
            guest
                .get("host_kernel")
                .map(|host| (format!("{guest_table}.host_kernel"), host, true)),
        ];
        for (table, kernel, host) in tables.into_iter().flatten() {
            let release = kernel["kernel_version"]
                .as_str()
                .unwrap_or_else(|| panic!("[{table}] pins no kernel_version"))
                .to_string();
            let series = release_series(&release).unwrap_or_else(|| {
                panic!(
                    "[{table}] kernel_version {release:?} is not <major>.<minor> or \
                     <major>.<minor>.<patch> in digits, so it cannot be compared with 6.15"
                )
            });
            if series < (6, 15) {
                continue;
            }
            kernels.push(KvmKernel {
                table,
                release,
                // A table that names no patches_dir is read as applying none. The build
                // applies kernel/patches for such a table, so a kernel that got the patch
                // from there would fail these tests though it carries it: a false alarm,
                // answered by naming the directory in the table.
                patches_dir: kernel
                    .get("patches_dir")
                    .and_then(|dir| dir.as_str())
                    .unwrap_or_default()
                    .to_string(),
                build_inputs: kernel
                    .get("build_inputs")
                    .and_then(|inputs| inputs.as_array())
                    .into_iter()
                    .flatten()
                    .map(|input| input.as_str().unwrap().to_string())
                    .collect(),
                host,
            });
        }
    }
    assert!(
        kernels.iter().any(|kernel| kernel.host) && kernels.iter().any(|kernel| !kernel.host),
        "rootfs-config.toml should hold an x86_64 host kernel and a guest kernel that runs KVM, \
         both on Linux 6.15 or later; found {:?}",
        kernels.iter().map(|k| &k.table).collect::<Vec<_>>()
    );
    kernels
}

/// Every x86_64 kernel that builds KVM on Linux 6.15 or later applies the PV kick patch, and
/// the patch is part of what names the kernel. The host kernel got it first (#2130). The
/// guest kernels that run KVM themselves need it for the VMs restored inside them: the
/// Firecracker they run gives a restored vCPU its kick, and their own
/// `kvm_arch_async_page_present()` cleared it on the vCPU's first entry (#2132).
#[test]
fn every_x86_kernel_that_builds_kvm_carries_the_pv_kick_patch() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let mut missing = Vec::new();
    for kernel in x86_kernels_that_build_kvm() {
        let Some(patch) = kernel.pv_kick_patch(&root) else {
            missing.push(format!(
                "[{}] builds KVM on Linux {} and its patches_dir {:?} holds no patch that makes \
                 kvm_arch_async_page_present() set mp_state directly",
                kernel.table, kernel.release, kernel.patches_dir
            ));
            continue;
        };
        let name = patch.file_name().unwrap().to_string_lossy().to_string();
        let covered = kernel.build_inputs.iter().any(|input| {
            *input == format!("{}/*.patch", kernel.patches_dir)
                || *input == format!("{}/{name}", kernel.patches_dir)
        });
        if !covered {
            missing.push(format!(
                "[{}] build_inputs {:?} do not cover {}/{name}, so the patch would not change \
                 the kernel's content hash and no new kernel would be built",
                kernel.table, kernel.build_inputs, kernel.patches_dir
            ));
        }
    }
    assert!(
        missing.is_empty(),
        "a VM restored under these kernels loses its restore kick (#2132), and any VM under \
         them can lose a spinlock kick to a page-ready completion (#2125). Port \
         kernel/patches-x86-host/{PV_KICK_PATCH} to the release with scripts/kernel-patch.sh, \
         or link it into the patch set when the release is the host's:\n{}",
        missing.join("\n")
    );
}

#[test]
fn the_pv_kick_fixtures_are_cut_from_the_pinned_x86_kernels() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    for kernel in x86_kernels_that_build_kvm() {
        let fixture = kernel.fixture(&root);
        for file in PV_KICK_FILES {
            let text = fs::read_to_string(fixture.join(file)).unwrap_or_else(|e| {
                panic!(
                    "[{}] pins Linux {}, and {} has no {file} excerpt: {e}",
                    kernel.table,
                    kernel.release,
                    fixture.display()
                )
            });
            assert!(
                text.contains(&format!("Linux v{} {file}", kernel.release)),
                "{}/{file} is not cut from Linux {}, which [{}] pins. Cut the same functions \
                 again from that release and record its SHA-256 in the header.",
                fixture.display(),
                kernel.release,
                kernel.table
            );
        }
    }
}

/// Run `kvm_arch_async_page_present()` and `kvm_set_mp_state()` of every x86_64 kernel that
/// builds KVM, each from its own release with its own PV kick patch applied, in a C harness
/// that models the vCPU state they touch (fcvm #2125).
///
/// A PV spinlock waiter checks the lock and then executes HLT, with interrupts off when the
/// lock is taken from interrupt context. A kick (`KVM_HC_KICK_CPU`) that arrives between the
/// two sets `pv_unhalted`, and the HLT must then not block. Since Linux 6.15
/// `kvm_set_mp_state()` clears `pv_unhalted` on every move to runnable, and
/// `kvm_arch_async_page_present()` goes through it for a vCPU that is already runnable, so a
/// page-ready completion in that window erased the kick: the HLT blocked, nothing but an NMI
/// woke the vCPU, and every CPU that sent it an IPI and waited spun for ever. On an
/// oversubscribed x86_64 host 1 to 3 in 100 two-vCPU guests restored through userfaultfd
/// hung that way. Without the patch the `kick` scenario fails on it. `wake` and `helper` pass
/// with or without it: they fail a change that stops a completion waking a vCPU halted for
/// its page, or that stops `kvm_set_mp_state()` consuming the kick for its other callers.
#[test]
fn a_page_ready_completion_keeps_a_pending_pv_kick() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let mut failures = Vec::new();
    for kernel in x86_kernels_that_build_kvm() {
        let (release, fixture) = (&kernel.release, kernel.fixture(&root));
        let temp = tempfile::tempdir().expect("create the PV kick fixture directory");
        for file in PV_KICK_FILES {
            let dest = temp.path().join(file);
            fs::create_dir_all(dest.parent().unwrap()).unwrap();
            fs::copy(fixture.join(file), &dest)
                .unwrap_or_else(|e| panic!("[{}] copy the {file} excerpt: {e}", kernel.table));
        }

        // Without the patch, run the release's own functions and fail on what they do.
        let patch = kernel.pv_kick_patch(&root);
        if let Some(patch) = &patch {
            let applied = Command::new("patch")
                .args(["--batch", "--forward", "--fuzz=0", "-p1", "-i"])
                .arg(patch)
                .current_dir(temp.path())
                .output()
                .expect("run patch");
            assert!(
                applied.status.success(),
                "{} does not apply to the {release} excerpts:\n{}{}",
                patch.display(),
                String::from_utf8_lossy(&applied.stdout),
                String::from_utf8_lossy(&applied.stderr)
            );
        }

        let read = |file: &str| fs::read_to_string(temp.path().join(file)).unwrap();
        let mut extracted = String::new();
        for (file, start) in [
            (PV_KICK_FILES[1], "static inline void kvm_set_mp_state("),
            (PV_KICK_FILES[0], "void kvm_arch_async_page_present("),
        ] {
            extracted.push_str(
                &extract_block(&read(file), start, "}")
                    .unwrap_or_else(|| panic!("`{start}` is missing from the {release} excerpts")),
            );
        }
        fs::write(temp.path().join("extracted.c"), extracted).unwrap();
        fs::copy(fixture.join("harness.c"), temp.path().join("harness.c"))
            .unwrap_or_else(|e| panic!("copy {}/harness.c: {e}", fixture.display()));

        let harness = SanitizedHarness::build(
            &temp.path().join("harness.c"),
            &["-g", "-Wall", "-Werror"],
            &format!("the {release} PV kick harness"),
        );

        for scenario in ["kick", "wake", "helper"] {
            let result = harness.run(&[scenario]);
            if !result.status.success() {
                let stderr = String::from_utf8_lossy(&result.stderr);
                let first: Vec<&str> = stderr.lines().take(3).collect();
                failures.push(format!(
                    "[{}] Linux {release} with{} a PV kick patch, {scenario}: {}",
                    kernel.table,
                    if patch.is_some() { "" } else { "out" },
                    first.join("\n  ")
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// The x86_64 host kernel must apply the PV kick patch, and its bytes must be part of what
/// names the kernel: `build_inputs` of `[kernel_profiles.nested.amd64.host_kernel]` is what
/// the host kernel's content hash and the runner image's cache key are computed from, so a
/// patch outside it would change neither and no new kernel or image would be built. arm64
/// KVM has no async page faults, so the arm64 host does not carry the patch.
#[test]
fn the_x86_host_kernel_applies_the_pv_kick_patch() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let config: toml::Value = toml::from_str(
        &fs::read_to_string(root.join("rootfs-config.toml")).expect("read rootfs-config.toml"),
    )
    .expect("parse rootfs-config.toml");
    let hosts = &config["kernel_profiles"]["nested"];
    let dir = |arch: &str| {
        hosts[arch]["host_kernel"]["patches_dir"]
            .as_str()
            .unwrap()
            .to_string()
    };

    let x86_dir = dir("amd64");
    let patch = root.join(&x86_dir).join(PV_KICK_PATCH);
    let text = fs::read_to_string(&patch).unwrap_or_else(|e| {
        panic!(
            "the x86_64 host kernel's patch set has no {}: {e}",
            patch.display()
        )
    });
    assert!(
        text.contains("--- a/arch/x86/kvm/x86.c")
            && text.contains("+	vcpu->arch.mp_state = KVM_MP_STATE_RUNNABLE;"),
        "{PV_KICK_PATCH} no longer sets the run state directly in arch/x86/kvm/x86.c"
    );
    assert!(
        !PV_KICK_PATCH.ends_with(".vm.patch"),
        "a .vm.patch is applied to guest kernels only"
    );
    let inputs: Vec<&str> = hosts["amd64"]["host_kernel"]["build_inputs"]
        .as_array()
        .expect("the x86_64 host kernel lists its build_inputs")
        .iter()
        .map(|input| input.as_str().unwrap())
        .collect();
    assert!(
        inputs.contains(&format!("{x86_dir}/*.patch").as_str()),
        "the x86_64 host kernel's build_inputs {inputs:?} do not cover {x86_dir}/*.patch, so \
         the patch would not change the kernel's content hash"
    );
    assert!(
        !root.join(dir("arm64")).join(PV_KICK_PATCH).exists(),
        "the arm64 host kernel has no async page faults and must not carry the x86 patch"
    );
}

/// The kernel files the arm64 host's guest hypervisor exit patch changes, excerpted in
/// `tests/fixtures/nv-hyp-exit-<major>.<minor>` from the release the host pins.
const NV_EXIT_FILES: [&str; 4] = [
    "arch/arm64/kvm/hyp/vhe/switch.c",
    "arch/arm64/include/asm/kvm_host.h",
    "arch/arm64/include/asm/kvm_nested.h",
    "arch/arm64/include/asm/kvm_emulate.h",
];

const NV_EXIT_PATCH: &str = "nv-guest-hypervisor-exits-without-calls.patch";

/// The excerpts in `tests/fixtures/<fixture>-<major>.<minor>` with the host's `patch` applied
/// when it exists, in a temporary directory: (release, whether the patch was applied,
/// directory).
fn patched_host_excerpts(
    patch: &str,
    fixture: &str,
    files: &[&str],
) -> (String, bool, tempfile::TempDir) {
    let (release, patch, fixture) = host_kernel_port(patch, fixture);
    let temp = tempfile::tempdir().expect("create the excerpt directory");
    for file in files {
        let dest = temp.path().join(file);
        fs::create_dir_all(dest.parent().unwrap()).unwrap();
        fs::copy(fixture.join(file), &dest)
            .unwrap_or_else(|e| panic!("copy the {file} excerpt: {e}"));
    }
    // Without the patch, check the release's own code and fail on what it does.
    let patched = patch.exists();
    if patched {
        let applied = Command::new("patch")
            .args(["--batch", "--forward", "--fuzz=0", "-p1", "-i"])
            .arg(&patch)
            .current_dir(temp.path())
            .output()
            .expect("run patch");
        assert!(
            applied.status.success(),
            "{} does not apply to the {release} excerpts:\n{}{}",
            patch.display(),
            String::from_utf8_lossy(&applied.stdout),
            String::from_utf8_lossy(&applied.stderr)
        );
    }
    (release, patched, temp)
}

/// The guest hypervisor exit fixture with the host's patch applied when it exists.
fn nv_exit_excerpts() -> (String, bool, tempfile::TempDir) {
    patched_host_excerpts(NV_EXIT_PATCH, "nv-hyp-exit", &NV_EXIT_FILES)
}

#[test]
fn the_nv_exit_fixture_is_cut_from_the_pinned_arm64_host_kernel() {
    let (release, _, fixture) = host_kernel_port(NV_EXIT_PATCH, "nv-hyp-exit");
    for file in NV_EXIT_FILES {
        let text = fs::read_to_string(fixture.join(file)).unwrap_or_else(|e| {
            panic!(
                "the arm64 host pins Linux {release}, and {} has no {file} excerpt: {e}",
                fixture.display()
            )
        });
        assert!(
            text.contains(&format!("Linux v{release} {file}")),
            "{}/{file} is not cut from Linux {release}, which the arm64 host kernel pins. \
             Cut the same line ranges again from that release and record its SHA-256 in the \
             header.",
            fixture.display()
        );
    }
}

/// Run the arm64 host kernel's HCR_EL2 hand-off around a guest hypervisor's run, with
/// its own `nv-guest-hypervisor-exits-without-calls.patch` applied, in a C harness
/// (fcvm #659): `__compute_hcr()` and `fixup_nv_guest_exit()` from
/// `arch/arm64/kvm/hyp/vhe/switch.c`.
///
/// 7.3 (3fc7867a95c0) moved HCR_EL2 out of the VNCR page and copies it to the page's
/// NVHCR_EL2 slot on every entry in hyp context and back on every exit, each copy a
/// masked read and a masked write: four more out-of-line `kvm_vcpu_apply_reg_masks()`
/// calls per exit of a guest hypervisor's vCPU, two of them, on a host without
/// FEAT_NV3, for a register that has no masks. Without the patch the `quiet` scenario
/// fails on that masking. `write` and `nv3` pass with or without it: they fail a change
/// that leaves HCR_EL2 other than the guest's write sanitised, or publishes the guest
/// anything else on entry.
#[test]
fn a_guest_hypervisors_quiet_exit_does_not_mask_its_hcr_el2_copies() {
    let (release, patched, temp) = nv_exit_excerpts();
    let (_, _, fixture) = host_kernel_port(NV_EXIT_PATCH, "nv-hyp-exit");
    let text = fs::read_to_string(temp.path().join(NV_EXIT_FILES[0])).unwrap();
    let mut extracted = String::new();
    for start in [
        "#define NV_HCR_GUEST_EXCLUDE",
        "static u64 __compute_hcr(",
        "static void fixup_nv_guest_exit(",
    ] {
        let block = extract_block(&text, start, "}")
            .unwrap_or_else(|| panic!("`{start}` is missing from the {release} excerpt"));
        extracted.push_str(&block);
    }
    fs::write(temp.path().join("extracted.c"), extracted).unwrap();
    fs::copy(fixture.join("harness.c"), temp.path().join("harness.c")).unwrap();

    let harness = SanitizedHarness::build(
        &temp.path().join("harness.c"),
        &["-g", "-Werror=incompatible-pointer-types"],
        &format!("the {release} HCR_EL2 harness"),
    );

    let mut failures = Vec::new();
    for scenario in ["quiet", "write", "nv3"] {
        let result = harness.run(&[scenario]);
        if !result.status.success() {
            let stderr = String::from_utf8_lossy(&result.stderr);
            let first: Vec<&str> = stderr.lines().take(5).collect();
            failures.push(format!("{scenario}: {}", first.join("\n  ")));
        }
    }
    assert!(
        failures.is_empty(),
        "Linux {release} with{} {NV_EXIT_PATCH}:\n{}",
        if patched { "" } else { "out" },
        failures.join("\n")
    );
}

/// The accessors the VHE world switch calls on every exit of a guest hypervisor's vCPU
/// must be inlined there (fcvm #659). 7.3's 62ed180231f4 grew `__activate_traps()` and
/// `__kvm_vcpu_run_vhe()` until GCC stopped inlining `___ctxt_sys_reg()`, and with the
/// release's `static inline` the world switch calls out-of-line copies of it,
/// `vcpu_has_nv()`, `is_hyp_ctxt()` and `vcpu_el2_e2h_is_set()`: 173 more host
/// instructions per exit at that commit. `__always_inline` is what keeps a later change
/// from moving them out again, so the patched headers must declare each of them that
/// way, and apply the register masks inline in the VHE world switch, computing what
/// `kvm_vcpu_apply_reg_masks()` computes.
#[test]
fn the_world_switch_inlines_the_nv_accessors_it_calls_on_every_exit() {
    let (release, patched, temp) = nv_exit_excerpts();
    let read = |file: &str| fs::read_to_string(temp.path().join(file)).unwrap();
    let mut missing = Vec::new();
    for (file, definition) in [
        (NV_EXIT_FILES[2], "static __always_inline bool vcpu_has_nv("),
        (
            NV_EXIT_FILES[1],
            "static __always_inline u64 *___ctxt_sys_reg(",
        ),
        (
            NV_EXIT_FILES[1],
            "static __always_inline bool __vcpu_has_feature(",
        ),
        (
            NV_EXIT_FILES[3],
            "static __always_inline bool vcpu_el2_e2h_is_set(",
        ),
        (
            NV_EXIT_FILES[3],
            "static __always_inline bool vcpu_el2_tge_is_set(",
        ),
        (NV_EXIT_FILES[3], "static __always_inline bool is_hyp_ctxt("),
        (
            NV_EXIT_FILES[3],
            "static __always_inline bool is_nested_ctxt(",
        ),
    ] {
        if !read(file).lines().any(|line| line.starts_with(definition)) {
            missing.push(format!("{file}: `{definition}`"));
        }
    }
    let host = read(NV_EXIT_FILES[1]);
    let vhe = host
        .split("#ifdef __KVM_VHE_HYPERVISOR__")
        .nth(1)
        .and_then(|rest| rest.split("#else").next());
    if !vhe.is_some_and(|block| {
        block.contains("static __always_inline u64 __kvm_apply_reg_masks(")
            && block.contains("#define kvm_vcpu_apply_reg_masks(")
    }) {
        missing.push(format!(
            "{}: an `#ifdef __KVM_VHE_HYPERVISOR__` block defining kvm_vcpu_apply_reg_masks() \
             through an __always_inline helper",
            NV_EXIT_FILES[1]
        ));
    }
    assert!(
        missing.is_empty(),
        "Linux {release} with{} {NV_EXIT_PATCH} leaves the world switch calling out of line:\n{}",
        if patched { "" } else { "out" },
        missing.join("\n")
    );

    // The inline masking must compute what kvm_vcpu_apply_reg_masks() does.
    let (_, _, fixture) = host_kernel_port(NV_EXIT_PATCH, "nv-hyp-exit");
    let mut extracted = String::new();
    for (start, end) in [
        ("struct resx {", "};"),
        ("struct kvm_sysreg_masks {", "};"),
        ("static inline struct resx __kvm_get_sysreg_resx(", "}"),
        ("static __always_inline u64 __kvm_apply_reg_masks(", "}"),
    ] {
        let block = extract_block(&host, start, end)
            .unwrap_or_else(|| panic!("`{start}` is missing from the patched kvm_host.h excerpt"));
        extracted.push_str(&block);
    }
    fs::write(temp.path().join("extracted-masks.c"), extracted).unwrap();
    fs::copy(fixture.join("masks.c"), temp.path().join("masks.c")).unwrap();
    let harness = SanitizedHarness::build(
        &temp.path().join("masks.c"),
        &[],
        &format!("the {release} register masking harness"),
    );
    let result = harness.run(&[]);
    assert!(
        result.status.success(),
        "the VHE world switch's inline register masking in {NV_EXIT_PATCH} differs from \
         kvm_vcpu_apply_reg_masks():\n{}",
        String::from_utf8_lossy(&result.stderr)
    );
}

/// The headers of the VHE world switch helpers that
/// `world-switch-helpers-inline.patch` marks `__always_inline`, excerpted in
/// `tests/fixtures/world-switch-inline-<major>.<minor>` from the release the host pins.
const WS_INLINE_FILES: [&str; 3] = [
    "arch/arm64/kvm/hyp/include/hyp/sysreg-sr.h",
    "arch/arm64/kvm/hyp/include/hyp/switch.h",
    "arch/arm64/include/asm/kvm_emulate.h",
];

const WS_INLINE_PATCH: &str = "world-switch-helpers-inline.patch";

#[test]
fn the_world_switch_inline_fixture_is_cut_from_the_pinned_arm64_host_kernel() {
    let (release, _, fixture) = host_kernel_port(WS_INLINE_PATCH, "world-switch-inline");
    for file in WS_INLINE_FILES {
        let text = fs::read_to_string(fixture.join(file)).unwrap_or_else(|e| {
            panic!(
                "the arm64 host pins Linux {release}, and {} has no {file} excerpt: {e}",
                fixture.display()
            )
        });
        assert!(
            text.contains(&format!("Linux v{release} {file}")),
            "{}/{file} is not cut from Linux {release}, which the arm64 host kernel pins. \
             Cut the same line ranges again from that release and record its SHA-256 in the \
             header.",
            fixture.display()
        );
    }
}

/// The helpers the VHE world switch runs on every exit must be inlined there (fcvm #659).
/// Their source is the same in 6.18 and 7.3, and 6.18 inlined them, but on 7.3 GCC calls
/// `__sysreg_save_common_state()`, `__sysreg_restore_common_state()`, `ctxt_mdscr_el1()`
/// (four times per exit), `fpsimd_lazy_switch_to_guest()` and a partial copy of
/// `vserror_state_is_nested()` out of line: an SMC exit with a vGICv3 ran 149 more host
/// instructions on a c9g.metal-48xl host. `__always_inline` keeps them inline whatever
/// the size of their callers, so the patched headers must declare each of them that way.
#[test]
fn the_world_switch_inlines_the_helpers_it_runs_on_every_exit() {
    let (release, patched, temp) =
        patched_host_excerpts(WS_INLINE_PATCH, "world-switch-inline", &WS_INLINE_FILES);
    let read = |file: &str| fs::read_to_string(temp.path().join(file)).unwrap();
    let mut missing = Vec::new();
    for (file, definition) in [
        (
            WS_INLINE_FILES[0],
            "static __always_inline struct kvm_vcpu *ctxt_to_vcpu(",
        ),
        (
            WS_INLINE_FILES[0],
            "static __always_inline bool ctxt_is_guest(",
        ),
        (
            WS_INLINE_FILES[0],
            "static __always_inline u64 *ctxt_mdscr_el1(",
        ),
        (
            WS_INLINE_FILES[0],
            "static __always_inline void __sysreg_save_common_state(",
        ),
        (
            WS_INLINE_FILES[0],
            "static __always_inline void __sysreg_restore_common_state(",
        ),
        (
            WS_INLINE_FILES[1],
            "static __always_inline void fpsimd_lazy_switch_to_guest(",
        ),
        (
            WS_INLINE_FILES[1],
            "static __always_inline void fpsimd_lazy_switch_to_host(",
        ),
        (
            WS_INLINE_FILES[2],
            "static __always_inline bool vserror_state_is_nested(",
        ),
    ] {
        if !read(file).lines().any(|line| line.starts_with(definition)) {
            missing.push(format!("{file}: `{definition}`"));
        }
    }
    assert!(
        missing.is_empty(),
        "Linux {release} with{} {WS_INLINE_PATCH} leaves the world switch calling out of line:\n{}",
        if patched { "" } else { "out" },
        missing.join("\n")
    );
}

/// A C harness built with AddressSanitizer and UndefinedBehaviorSanitizer, every report
/// fatal. Every sanitizer harness in this file is built through it, and
/// `every_sanitizer_harness_is_built_by_sanitized_harness` fails on one that is not.
///
/// It links the harness as a fixed-address executable (`-no-pie`). The container CI
/// builds these harnesses in (rust:1.83-bookworm) has GCC 12's libasan, whose x86_64
/// allocator reserves the fixed range [0x600000000000, 0x640000000000). CI's x64
/// runners boot a kernel with vm.mmap_rnd_bits = 32, which loads a PIE executable
/// anywhere in the 16 TiB above 0x555555554000, a quarter of which is inside that
/// range. The runtime then dies in a loop of "AddressSanitizer:DEADLYSIGNAL" before
/// main. Measured in that image on x86_64 at mmap_rnd_bits = 32: 524 of 2000 PIE runs
/// died, each with the executable inside the range and none outside it; 0 of 2000
/// `-no-pie` runs died. Libraries, stack and heap are still randomized, and nothing the
/// sanitizers check depends on where the program is loaded. `setarch -R` also avoids
/// it, but it needs personality(2), and under Docker's default seccomp profile it failed
/// 2000 of 2000 runs in the same measurement.
struct SanitizedHarness {
    binary: PathBuf,
    what: String,
}

impl SanitizedHarness {
    /// Compiles `source` next to itself with `cc`, the sanitizers, `-std=gnu11 -O1`,
    /// implicit declarations as errors, and `flags`.
    fn build(source: &Path, flags: &[&str], what: &str) -> Self {
        let binary = source.with_extension("");
        let compiled = Self::cc(source, &binary, flags);
        if !compiled.status.success() {
            Self::require_runtimes();
        }
        assert!(
            compiled.status.success(),
            "{what} failed to compile:\n{}",
            String::from_utf8_lossy(&compiled.stderr)
        );
        Self {
            binary,
            what: what.to_owned(),
        }
    }

    fn cc(source: &Path, binary: &Path, flags: &[&str]) -> std::process::Output {
        Command::new("cc")
            .args(["-std=gnu11", "-O1", "-Werror=implicit-function-declaration"])
            .args(["-fsanitize=address,undefined", "-fno-sanitize-recover=all"])
            .arg("-no-pie")
            .args(flags)
            .arg("-o")
            .arg(binary)
            .arg(source)
            .output()
            .expect("run cc")
    }

    /// Fails, naming what to install, when `cc` cannot link an empty program the way it
    /// builds a harness. Distributions ship the sanitizer runtimes apart from the
    /// compiler: a CentOS Stream 10 host without them failed every harness with
    /// "/usr/bin/ld: cannot find /usr/lib64/libasan.so.8.0.0" (#2605).
    fn require_runtimes() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("empty.c");
        fs::write(&source, "int main(void) { return 0; }\n").unwrap();
        let linked = Self::cc(&source, &dir.path().join("empty"), &[]);
        assert!(
            linked.status.success(),
            "cc cannot link an empty program with AddressSanitizer and \
             UndefinedBehaviorSanitizer, which every harness here is built with: install \
             their runtimes (dnf install libasan libubsan on Fedora, CentOS Stream and RHEL; \
             on Debian and Ubuntu gcc's libgcc-N-dev pulls them in). cc said:\n{}",
            String::from_utf8_lossy(&linked.stderr)
        );
    }

    fn run(&self, args: &[&str]) -> std::process::Output {
        Command::new(&self.binary)
            .args(args)
            // The harnesses count their own allocations; LeakSanitizer needs ptrace,
            // which some CI containers refuse.
            .env("ASAN_OPTIONS", "detect_leaks=0")
            .output()
            .unwrap_or_else(|e| panic!("run {}: {e}", self.what))
    }
}

/// Two harnesses here were built as PIE executables and run with randomization on, and
/// failed Container-x64 on main (runs 43337645689 and 43437338165) with
/// "AddressSanitizer:DEADLYSIGNAL", while the two run under `setarch -R` passed in the
/// same jobs. Any `-fsanitize` outside `SanitizedHarness::cc`, in this file or another
/// test, is a harness built without `-no-pie`.
#[test]
fn every_sanitizer_harness_is_built_by_sanitized_harness() {
    let tests = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests");
    let mut sites = Vec::new();
    for path in source_walk::rust_files(&tests) {
        let text = fs::read_to_string(&path).unwrap();
        for (n, line) in text.lines().enumerate() {
            if line.contains(concat!("\"-f", "sanitize=")) {
                sites.push(format!("{}:{}", path.display(), n + 1));
            }
        }
    }
    let this = file!().rsplit('/').next().unwrap();
    assert!(
        sites.len() == 1 && sites[0].contains(this),
        "sanitizer flags must appear only in SanitizedHarness::cc, so every harness is \
         linked with -no-pie; found them at:\n{}",
        sites.join("\n")
    );
}

/// Every patch file kept under `kernel/` is applied by some kernel: a profile's
/// `patches_dir`, a host kernel's, or a `kernel/*.build.toml`'s, directly or
/// through a link. A rebase that pointed the arm64 host at the guest's set left
/// `kernel/patches-arm64-host`'s three host-only KVM patches applied by nothing,
/// while each still sat in the repository looking applied.
#[test]
fn every_kernel_patch_is_applied_by_some_kernel() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let config: toml::Value = toml::from_str(
        &fs::read_to_string(root.join("rootfs-config.toml")).expect("read rootfs-config.toml"),
    )
    .expect("parse rootfs-config.toml");

    let mut dirs: Vec<String> = Vec::new();
    for (_, arches) in config["kernel_profiles"]
        .as_table()
        .expect("[kernel_profiles] is a table")
    {
        for (_, table) in arches.as_table().into_iter().flatten() {
            for t in [Some(table), table.get("host_kernel")]
                .into_iter()
                .flatten()
            {
                if let Some(dir) = t.get("patches_dir").and_then(|v| v.as_str()) {
                    dirs.push(dir.to_string());
                }
            }
        }
    }
    for entry in fs::read_dir(root.join("kernel")).expect("read kernel/") {
        let path = entry.unwrap().path();
        if path.to_string_lossy().ends_with(".build.toml") {
            let build: toml::Value =
                toml::from_str(&fs::read_to_string(&path).unwrap()).expect("parse build.toml");
            if let Some(dir) = build.get("patches_dir").and_then(|v| v.as_str()) {
                dirs.push(dir.to_string());
            }
        }
    }

    let mut applied = std::collections::BTreeSet::new();
    for dir in &dirs {
        for entry in fs::read_dir(root.join(dir)).unwrap_or_else(|e| panic!("read {dir}: {e}")) {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|e| e == "patch") {
                applied.insert(fs::canonicalize(&path).expect("resolve patch"));
            }
        }
    }

    let mut unapplied = Vec::new();
    for entry in fs::read_dir(root.join("kernel")).expect("read kernel/") {
        let dir = entry.unwrap().path();
        if !dir.is_dir() {
            continue;
        }
        for patch in fs::read_dir(&dir).unwrap() {
            let path = patch.unwrap().path();
            let is_file = fs::symlink_metadata(&path).unwrap().file_type().is_file();
            if is_file
                && path.extension().is_some_and(|e| e == "patch")
                && !applied.contains(&fs::canonicalize(&path).unwrap())
            {
                unapplied.push(path.strip_prefix(&root).unwrap().display().to_string());
            }
        }
    }
    assert!(
        unapplied.is_empty(),
        "no kernel applies these patches (no patches_dir reaches them, directly or through a \
         link): {unapplied:?}. Point the kernel that needs each one at its directory, or link \
         it from that kernel's patches_dir"
    );
}
