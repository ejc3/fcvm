//! Static guards for the simple nested-VM smoke-test harness.
//!
//! Environment variables from the host test process do not automatically cross
//! the exec boundary into L1. Keep the snapshot-mode matrix wired through to
//! the L2 `fcvm` process explicitly.

use std::path::PathBuf;

fn nested_test_source() -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/test_kvm.rs");
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()))
}

/// The body of `active_fcvm_config_dir` in the shared test helpers.
fn active_config_dir_helper() -> String {
    let source = shared_test_helpers_source();
    let start = source
        .find("pub fn active_fcvm_config_dir()")
        .expect("the shared active_fcvm_config_dir helper is missing");
    let end = source[start..]
        .find("\n}\n")
        .map(|offset| start + offset)
        .expect("active_fcvm_config_dir has no closing brace");
    source[start..end].to_string()
}

fn nested_smoke_test_source() -> String {
    let source = nested_test_source();
    let start = source
        .find("async fn test_nested_run_fcvm_inside_vm()")
        .expect("simple nested smoke test is missing");
    let end = source[start..]
        .find("/// Run an nested chain test")
        .map(|offset| start + offset)
        .expect("nested-chain helper must follow the simple smoke test");

    source[start..end].to_owned()
}

fn makefile_source() -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Makefile");
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()))
}

fn test_config_wrapper_source() -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scripts/with-test-config.sh");
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()))
}

fn privileged_runner_source() -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scripts/root-test-runner.sh");
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()))
}

fn shared_test_helpers_source() -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/common/mod.rs");
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()))
}

/// #3227: a root `podman build` that inherits the invoking user's XDG_RUNTIME_DIR makes
/// `crun` there owned by root, and the user's next rootless container fails.
#[test]
fn the_privileged_runner_does_not_pass_on_the_callers_runtime_dir() {
    let runner = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scripts/root-test-runner.sh");
    let output = std::process::Command::new(&runner)
        .args(["sh", "-c", "echo \"${XDG_RUNTIME_DIR-unset}\""])
        .env("XDG_RUNTIME_DIR", "/run/user/12345")
        .output()
        .unwrap_or_else(|e| panic!("cannot run {}: {e}", runner.display()));
    assert!(output.status.success(), "{output:?}");
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "unset");
}

#[test]
fn simple_nested_smoke_test_propagates_the_snapshot_mode_into_l2() {
    let source = nested_smoke_test_source();

    assert!(
        source.contains("export FCVM_NO_SNAPSHOT=1"),
        "the nested test matrix's FCVM_NO_SNAPSHOT mode must cross the VM-exec \
         boundary; otherwise SnapshotDisabled still pauses and snapshots the L2 VM"
    );
}

/// #1393: every fcvm a nested test runs in L1 has a data dir of its own. The host's data
/// dir reaches L1 through the fuse-pipe map of /mnt/fcvm-btrfs, and flock over fuse-pipe is
/// granted in each guest kernel, so an L1 fcvm using it would see the host's owner locks as
/// free and its reclaim pass would undo a live host fcvm's resources.
///
/// RED BEFORE THE FIX: the smoke test's `timeout 600 fcvm podman run` had no FCVM_DATA_DIR.
#[test]
fn every_inner_fcvm_run_has_a_data_dir_of_its_own() {
    let source = nested_test_source();
    let mut runs = 0;
    for (at, _) in source.match_indices("fcvm podman run \\") {
        let line_start = source[..at].rfind('\n').map_or(0, |i| i + 1);
        let line = &source[line_start..at];
        // The host's own run of a built binary (`./target/release/fcvm`) is not in L1.
        if line.ends_with('/') {
            continue;
        }
        runs += 1;
        assert!(
            line.contains("FCVM_DATA_DIR=$NESTED_DATA"),
            "an inner fcvm run in tests/test_kvm.rs uses the host's data dir: {line}fcvm podman run"
        );
        let before = &source[..line_start];
        let defined = before
            .rfind("NESTED_DATA=/mnt/fcvm-btrfs/nd/$(cut -c1-8 /proc/sys/kernel/random/uuid)")
            .expect("FCVM_DATA_DIR=$NESTED_DATA with no NESTED_DATA defined before it");
        assert!(
            !before[defined..].contains("fcvm podman run"),
            "an inner fcvm run reuses the NESTED_DATA of an earlier run"
        );
    }
    assert!(
        runs >= 4,
        "found {runs} inner fcvm runs in tests/test_kvm.rs, expected at least 4"
    );
}

/// #875: an L1 whose resolv.conf sources name only a loopback stub fails the
/// inner fcvm with an error about the host's DNS, naming nothing about L1. The
/// smoke test must reach its own verdict on L1 before the inner run.
#[test]
fn simple_nested_smoke_test_gates_on_l1_dns_before_the_inner_run() {
    let source = nested_smoke_test_source();

    let gate = source
        .find("assert_l1_dns_is_usable")
        .expect("the smoke test must check L1's nameservers itself");
    let inner_run = source
        .find("timeout 600 fcvm podman run")
        .expect("the inner fcvm run is still the bounded exec");

    assert!(
        gate < inner_run,
        "the DNS gate must run before the inner fcvm, or the failure it explains          has already happened"
    );
}

/// The gate is only worth having if it decides the way the inner fcvm decides,
/// and if it shows the L1 state behind its verdict.
#[test]
fn l1_dns_gate_reuses_the_predicate_the_inner_fcvm_uses() {
    let source = nested_test_source();

    assert!(
        source.contains("fcvm::network::nameservers_from_sources"),
        "the gate must use the production predicate; a re-implementation can accept          an L1 the inner fcvm rejects"
    );
    assert!(
        source.contains("fcvm::network::RESOLV_CONF_SOURCES"),
        "the gate must read the same files the inner fcvm reads"
    );
    for evidence in [
        "--- {} ---",
        "--- /proc/cmdline ---",
        "L1 reports healthy with no nameserver the inner fcvm can use",
    ] {
        assert!(
            source.contains(evidence),
            "a firing gate must print the L1 state that produced its verdict,              missing: {evidence}"
        );
    }
}

#[test]
fn test_recipes_use_an_exact_worktree_local_config() {
    let makefile = makefile_source();
    let wrapper = test_config_wrapper_source();

    assert!(
        makefile.contains("TEST_CONFIG_WRAPPER := ./scripts/with-test-config.sh"),
        "all test recipes need one fail-closed config-isolation entrypoint"
    );
    assert!(
        makefile.matches("$(TEST_CONFIG_WRAPPER)").count() >= 4,
        "all four host nextest recipes must use config isolation"
    );
    assert!(
        wrapper.contains("mktemp -d \"$target_dir/test-config.XXXXXX\""),
        "each test run needs its own directory below the per-worktree cargo target"
    );
    assert!(
        wrapper.contains("target_dir=\"$(cd \"$target_dir\" && pwd -P)\""),
        "FCVM_CONFIG_DIR must be absolute; fcvm refuses relative values because they cross \
         process boundaries with different working directories"
    );
    assert!(
        wrapper.contains("export FCVM_CONFIG_DIR=\"$config_home\""),
        "the isolated config directory must reach nextest, sudo, and every fcvm child"
    );
    assert!(
        !wrapper.contains("export XDG_CONFIG_HOME"),
        "the wrapper must NOT touch XDG_CONFIG_HOME: podman and skopeo resolve \
         containers/storage.conf through it with version- and uid-dependent fallbacks, which \
         split the test's image store from fcvm's (rootless skopeo hex-ID failures locally; \
         root podman 'image not known' on a CI runner)"
    );
    assert!(
        wrapper.contains("./target/release/fcvm setup --generate-config --force"),
        "the exact branch binary must generate its embedded config before nextest starts"
    );
}

#[test]
fn isolated_config_wraps_the_fc_mock_recipe() {
    let makefile = makefile_source();
    let start = makefile
        .find("_test-fc-mock: cargo-target-link")
        .expect("fc-mock run-only recipe is missing");
    let end = makefile[start..]
        .find("test-fc-mock: show-notes")
        .map(|offset| start + offset)
        .expect("fc-mock public recipe must follow its run-only recipe");
    let recipe = &makefile[start..end];

    assert!(
        recipe.contains("$(TEST_CONFIG_WRAPPER) $(NEXTEST)"),
        "fc-mock must use the same per-worktree config isolation as every other host nextest recipe"
    );
}

#[test]
fn isolated_config_mounts_the_active_xdg_config_into_nested_guests() {
    let source = active_config_dir_helper();

    assert!(
        source.contains("var_os(\"FCVM_CONFIG_DIR\")"),
        "nested launches must resolve the config mounted into L1 from the active FCVM_CONFIG_DIR"
    );
    assert!(
        source.contains("join(\"fcvm\")"),
        "the mounted host path must be XDG_CONFIG_HOME/fcvm"
    );
    let nested = nested_test_source();
    let mounts = nested.matches(":/root/.config/fcvm:ro").count();
    assert!(mounts >= 2, "the nested launch paths mount no config");
    assert_eq!(
        nested.matches("common::active_fcvm_config_dir()").count(),
        mounts,
        "every nested launch path must mount the config the active resolver names"
    );
    let vsock = std::fs::read_to_string(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/test_vsock_integrity.rs"),
    )
    .unwrap();
    assert!(
        vsock.contains("common::active_fcvm_config_dir()"),
        "test_vsock_integrity must mount the active config directory too"
    );
    assert!(
        nested_test_source().contains("config_dir.display()"),
        "the resolved XDG fcvm directory must feed the /root/.config/fcvm mount"
    );
}

#[test]
fn nested_config_fallback_matches_config_generation_path() {
    let source = active_config_dir_helper();

    assert!(
        source.contains("/tmp/fcvm-config"),
        "without XDG_CONFIG_HOME or HOME, nested launches must mount the same /tmp/fcvm-config directory where shared setup generates rootfs-config.toml"
    );
}

#[test]
fn test_unit_recipe_honors_its_filter() {
    let makefile = makefile_source();

    assert!(
        makefile.contains("$(TEST_CONFIG_WRAPPER) $(NEXTEST) --no-default-features $(FILTER)"),
        "make test-unit FILTER=<name> must pass the filter to nextest; otherwise \
         red/green verification silently runs unrelated tests instead of the named guard"
    );
}

#[test]
fn privileged_runner_keeps_the_isolated_xdg_config_authoritative() {
    let runner = privileged_runner_source();
    let guard = runner
        .find("[ -n \"${XDG_CONFIG_HOME:-}\" ]")
        .expect("the privileged runner must detect an isolated XDG config");
    let unset = runner
        .find("unset SUDO_USER")
        .expect("the privileged runner must remove sudo's shared-config override");
    let exec = runner
        .find("exec setpriv --pdeathsig KILL")
        .expect("the privileged runner must retain its pdeathsig exec");

    assert!(
        guard < unset && unset < exec,
        "SUDO_USER must be removed after confirming XDG isolation and before executing the \
         root test binary; otherwise fcvm reopens the shared ~/.config/fcvm path"
    );
}

#[test]
fn config_schema_check_reads_the_active_xdg_path() {
    let source = shared_test_helpers_source();
    let start = source
        .find("fn ensure_config_exists()")
        .expect("shared config setup helper is missing");
    let end = source[start..]
        .find("/// Make a spawned fcvm child")
        .map(|offset| start + offset)
        .expect("config setup helper must precede the child-lifecycle helper");
    let helper = &source[start..end];
    let xdg = helper
        .find("var_os(\"XDG_CONFIG_HOME\")")
        .expect("config validation must inspect XDG_CONFIG_HOME");
    let home = helper
        .find("var_os(\"HOME\")")
        .expect("config validation must retain the HOME fallback");

    assert!(
        xdg < home,
        "the isolated XDG config must be checked before falling back to ~/.config/fcvm"
    );
    assert!(
        helper.contains("join(\"fcvm/rootfs-config.toml\")"),
        "XDG_CONFIG_HOME must resolve to its fcvm/rootfs-config.toml child"
    );
}

/// The counter check compares a vDSO reading with the bracket of two syscall reads, not
/// with their midpoint: a deschedule between the reads must not fail a healthy clock,
/// and a real gap (one jump of 2^33 ns, or the 2125 s measured in L2) must still fail.
/// The script's own `--self-test` holds the cases; it needs no clock and no VM. With
/// the midpoint comparison the two delayed cases fail.
#[test]
fn the_counter_check_passes_a_delayed_reading_and_fails_a_real_gap() {
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/nested/counter_check.py");
    let output = std::process::Command::new("python3")
        .arg(&script)
        .arg("--self-test")
        .output()
        .expect("python3 is needed to run counter_check.py --self-test");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("counter_check self-test ok: "),
        "counter_check.py --self-test failed ({}): {stdout}{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
}

/// `test_nested_l2_user_space_reads_the_kernels_counter` runs as root and runs the
/// counter check on the host. It must hand the script to python3 on stdin: a file named
/// `counter_check-<pid>.py` in the shared temp directory could be made first, or
/// replaced before python3 read it, by any local user.
#[test]
fn the_host_counter_check_reaches_python_on_stdin_not_through_a_shared_directory() {
    let source = nested_test_source();
    let start = source
        .find("async fn test_nested_l2_user_space_reads_the_kernels_counter()")
        .expect("the nested counter test is missing");
    let end = source[start..]
        .find("\n}\n")
        .map(|offset| start + offset)
        .expect("the nested counter test has no end");
    let body = &source[start..end];
    for forbidden in ["temp_dir", "fs::write", "File::create", "/tmp"] {
        assert!(
            !body.contains(forbidden),
            "the nested counter test uses `{forbidden}`: the host's check must not be a file \
             another user could reach"
        );
    }
    assert!(
        body.contains(r#".args(["-", "0"])"#) && body.contains("Stdio::piped()"),
        "the nested counter test no longer pipes counter_check.py to `python3 - 0`"
    );
}

/// A nested test mounts the config directory the harness isolates (`active_fcvm_config_dir`),
/// never `$HOME/.config/fcvm`, which `make build` does not write (#2331).
#[test]
fn no_test_mounts_a_hardcoded_home_config_directory_into_a_guest() {
    let needle = format!("{}/fcvm:/root", ".config");
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests");
    let mut scanned = 0;
    let mut offenders = Vec::new();
    for entry in std::fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|e| e.to_str()) != Some("rs") {
            continue;
        }
        scanned += 1;
        let text = std::fs::read_to_string(&path).unwrap();
        for (index, line) in text.lines().enumerate() {
            if line.contains(&needle) {
                offenders.push(format!(
                    "{}:{}: {}",
                    path.file_name().unwrap().to_string_lossy(),
                    index + 1,
                    line.trim()
                ));
            }
        }
    }
    assert!(scanned > 20, "the scan saw {scanned} test files");
    assert!(
        offenders.is_empty(),
        "mount common::active_fcvm_config_dir() instead of a path under $HOME:\n  {}",
        offenders.join("\n  ")
    );
}

/// The test prints the first 20 lines of the L1 script's stdout, and those have to stay
/// the exit status and the inner fcvm's log, with L1's dmesg after them. The stall
/// capture (#2476) is printed by the test on its own, so the script puts it last:
/// placed before the inner log, it pushed the log out of the 20 lines.
#[test]
fn the_nested_smoke_tests_stall_capture_follows_the_inner_log_and_dmesg() {
    let source = nested_smoke_test_source();
    let at = |needle: &str| {
        source
            .find(needle)
            .unwrap_or_else(|| panic!("the nested smoke test's script no longer has {needle}"))
    };
    let exit_code = at(r#"echo "INNER_FCVM_EXIT_CODE=$rc""#);
    let inner_log = at(r#""$inner_log" | tail -c 131072"#);
    let dmesg = at(r#"echo "=== L1 dmesg tail ===""#);
    let stall = at(r#"echo "=== INNER FCVM STALL STATE ===""#);
    assert!(
        exit_code < inner_log && inner_log < dmesg && dmesg < stall,
        "the L1 script must print the exit status, the inner log and the dmesg tail \
         before the stall capture (offsets {exit_code}, {inner_log}, {dmesg}, {stall})"
    );
}

/// #2476: the smoke test passed whenever the marker appeared, so a run whose inner fcvm
/// printed it and then hung until `timeout 600` (exit 124, CI job 149648361470) passed in
/// 612 s. The test has to read the inner fcvm's status and fail on anything but 0.
///
/// RED BEFORE THE FIX: the test looked for the marker and never read
/// `INNER_FCVM_EXIT_CODE`.
#[test]
fn the_nested_smoke_test_fails_unless_the_inner_fcvm_exits_zero() {
    let source = nested_smoke_test_source();
    let reads = source
        .find(r#".strip_prefix("INNER_FCVM_EXIT_CODE=")"#)
        .expect("the nested smoke test must read the inner fcvm's INNER_FCVM_EXIT_CODE line");
    let requires_zero = source[reads..]
        .find(r#"if inner_exit.as_deref() != Some("0") {"#)
        .map(|offset| reads + offset)
        .expect("the nested smoke test must fail when the inner fcvm's status is not 0");
    let bails = source[requires_zero..]
        .find("bail!(")
        .expect("a nonzero inner status must fail the test");
    let pass = source
        .find(r#"println!("\n✅ NESTED TEST PASSED!");"#)
        .expect("the nested smoke test's pass line is missing");
    assert!(
        requires_zero + bails < pass,
        "the inner fcvm's status must be checked before the test can report a pass"
    );
}
