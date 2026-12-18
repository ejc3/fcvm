//! Makefile recipes that run `fcvm setup` under sudo must forward FCVM_CONFIG_DIR.
//!
//! sudo resets the environment, so a caller that isolates its config with
//! FCVM_CONFIG_DIR loses it on those lines: `fcvm setup --generate-config` then
//! rewrites root's config, and the setup steps read it instead of the caller's.

use std::os::unix::fs::PermissionsExt;
use std::process::Command;

fn makefile() -> String {
    std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/Makefile"))
        .expect("read Makefile")
}

#[test]
fn sudo_fcvm_setup_recipes_forward_the_config_dir() {
    let makefile = makefile();
    let bare: Vec<String> = makefile
        .lines()
        .enumerate()
        .filter(|(_, line)| line.contains("sudo ./target/release/fcvm setup"))
        .map(|(index, line)| format!("Makefile:{}: {}", index + 1, line.trim()))
        .collect();
    assert!(
        bare.is_empty(),
        "these recipes run fcvm setup under a bare sudo, which drops FCVM_CONFIG_DIR; \
         use $(SUDO_FCVM) instead:\n{}",
        bare.join("\n")
    );
    let forwarded = makefile
        .lines()
        .filter(|line| forwards_config_dir(line))
        .count();
    assert!(
        forwarded >= 8,
        "expected every sudo fcvm setup recipe to use $(SUDO_FCVM), found {forwarded}"
    );
}

/// True when `line` runs `fcvm setup` through `$(SUDO_FCVM)` with the forwarded
/// FCVM_CONFIG_DIR intact. `$(SUDO_FCVM) env VAR=value ./target/release/fcvm setup`
/// forwards it too: SUDO_FCVM's own env sets it, and a further env only adds
/// variables, unless one of them is FCVM_CONFIG_DIR, which replaces the value
/// SUDO_FCVM forwarded.
fn forwards_config_dir(line: &str) -> bool {
    line.split("$(SUDO_FCVM) ").skip(1).any(|rest| {
        let mut words = rest.split_whitespace().peekable();
        if words.peek() == Some(&"env") {
            words.next();
            while let Some(word) = words.peek() {
                let Some((name, _)) = word.split_once('=') else {
                    break;
                };
                if name == "FCVM_CONFIG_DIR" {
                    return false;
                }
                words.next();
            }
        }
        words.next() == Some("./target/release/fcvm") && words.next() == Some("setup")
    })
}

#[test]
fn an_env_prefix_that_overrides_the_config_dir_does_not_count_as_forwarding() {
    let setup = "./target/release/fcvm setup --kernel-profile nested";
    assert!(forwards_config_dir(&format!("\t$(SUDO_FCVM) {setup}")));
    assert!(forwards_config_dir(&format!(
        "\t$(SUDO_FCVM) env FCVM_HOST_KERNEL_BUILD_DIR=\"$$dir\" {setup}"
    )));
    for overriding in [
        format!("\t$(SUDO_FCVM) env FCVM_CONFIG_DIR= {setup}"),
        format!("\t$(SUDO_FCVM) env FCVM_CONFIG_DIR=/elsewhere {setup}"),
        format!("\t$(SUDO_FCVM) env A=1 FCVM_CONFIG_DIR= B=2 {setup}"),
    ] {
        assert!(
            !forwards_config_dir(&overriding),
            "counted as forwarding although it replaces FCVM_CONFIG_DIR: {overriding}"
        );
    }
}

/// What the stub sudo received when a recipe ran `$(SUDO_FCVM) probe-args`.
#[derive(Debug, PartialEq)]
struct SudoCall {
    argv: Vec<String>,
    /// FCVM_CONFIG_DIR in sudo's environment, or None when it was absent.
    config_dir_env: Option<String>,
}

/// Where a probe run puts the FCVM_CONFIG_DIR value.
#[derive(Clone, Copy)]
enum Origin {
    CommandLine,
    Environment,
}

/// Runs a `$(SUDO_FCVM) probe-args` recipe with FCVM_CONFIG_DIR set to
/// `config_dir`, or unset for `None`, and returns what sudo received. A set
/// value is tried both on make's command line and in its environment, and the
/// two must agree.
///
/// make test-root runs this test as root, and the Makefile refuses to run as
/// root, so the probe copies the Makefile's SHELL line and every line that uses
/// FCVM_CONFIG_DIR into a minimal makefile. A stub sudo first on PATH records
/// its arguments and environment, so make's expansion and the recipe shell's
/// word splitting are the real ones.
fn sudo_fcvm_call(config_dir: Option<&str>) -> SudoCall {
    let makefile = makefile();
    let lines: Vec<&str> = makefile.lines().collect();
    let shell: Vec<&str> = lines
        .iter()
        .copied()
        .filter(|line| line.starts_with("SHELL := "))
        .collect();
    assert_eq!(shell.len(), 1, "expected one `SHELL := ` line: {shell:?}");
    let uses: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, line)| line.contains("FCVM_CONFIG_DIR") && !line.trim_start().starts_with('#'))
        .map(|(index, _)| index)
        .collect();
    let (first, last) = match (uses.first(), uses.last()) {
        (Some(&first), Some(&last)) => (first, last),
        _ => panic!("the Makefile never uses FCVM_CONFIG_DIR"),
    };
    assert!(
        lines[last].starts_with("SUDO_FCVM := "),
        "the last Makefile line using FCVM_CONFIG_DIR must define SUDO_FCVM, found: {}",
        lines[last]
    );
    let probe = format!(
        "{}\n{}\n.PHONY: probe\nprobe:\n\t$(SUDO_FCVM) probe-args\n",
        shell[0],
        lines[first..=last].join("\n")
    );
    let Some(config_dir) = config_dir else {
        return run_probe(&probe, None);
    };
    let from_command_line = run_probe(&probe, Some((config_dir, Origin::CommandLine)));
    let from_environment = run_probe(&probe, Some((config_dir, Origin::Environment)));
    assert_eq!(
        from_command_line, from_environment,
        "FCVM_CONFIG_DIR must reach sudo the same way from make's command line and \
         from its environment"
    );
    from_command_line
}

/// Runs the probe makefile with a stub sudo first on PATH.
fn run_probe(probe: &str, config_dir: Option<(&str, Origin)>) -> SudoCall {
    let dir = tempfile::tempdir().expect("probe directory");
    let sudo = dir.path().join("sudo");
    std::fs::write(
        &sudo,
        "#!/bin/bash\n\
         printf '%s\\0' \"$@\" > \"$FCVM_PROBE_ARGV\"\n\
         if [ \"${FCVM_CONFIG_DIR+set}\" = set ]; then \
         printf '%s' \"$FCVM_CONFIG_DIR\" > \"$FCVM_PROBE_ENV\"; fi\n",
    )
    .expect("write stub sudo");
    std::fs::set_permissions(&sudo, std::fs::Permissions::from_mode(0o755))
        .expect("make stub sudo executable");
    let makefile = dir.path().join("probe.mk");
    std::fs::write(&makefile, probe).expect("write probe makefile");
    let argv_file = dir.path().join("argv");
    let env_file = dir.path().join("env");
    let path = format!(
        "{}:{}",
        dir.path().display(),
        std::env::var("PATH").expect("PATH")
    );
    let mut make = Command::new("make");
    make.current_dir(dir.path())
        .args(["-s", "-f"])
        .arg(&makefile)
        .arg("probe")
        .env("PATH", path)
        .env("FCVM_PROBE_ARGV", &argv_file)
        .env("FCVM_PROBE_ENV", &env_file)
        .env_remove("FCVM_CONFIG_DIR")
        .env_remove("MAKEFLAGS")
        .env_remove("MAKELEVEL")
        .env_remove("MFLAGS");
    match config_dir {
        Some((value, Origin::CommandLine)) => {
            make.arg(format!("FCVM_CONFIG_DIR={value}"));
        }
        Some((value, Origin::Environment)) => {
            make.env("FCVM_CONFIG_DIR", value);
        }
        None => {}
    }
    let output = make.output().expect("run make");
    assert!(
        output.status.success(),
        "probe make failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let recorded = std::fs::read(&argv_file).expect("stub sudo recorded its arguments");
    let mut argv: Vec<String> = recorded
        .split(|&byte| byte == 0)
        .map(|arg| String::from_utf8(arg.to_vec()).expect("UTF-8 argument"))
        .collect();
    assert_eq!(
        argv.pop().as_deref(),
        Some(""),
        "stub sudo ends every argument with NUL"
    );
    let config_dir_env = match std::fs::read_to_string(&env_file) {
        Ok(value) => Some(value),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => panic!("read stub sudo's environment record: {error}"),
    };
    SudoCall {
        argv,
        config_dir_env,
    }
}

#[test]
fn sudo_fcvm_keeps_a_config_dir_with_spaces_as_one_argument() {
    assert_eq!(
        sudo_fcvm_call(Some("/nonexistent/fcvm config dir")).argv,
        [
            "env",
            "FCVM_CONFIG_DIR=/nonexistent/fcvm config dir",
            "probe-args"
        ],
        "SUDO_FCVM must hand env the whole config dir as one assignment"
    );
}

#[test]
fn sudo_fcvm_keeps_double_quotes_in_the_config_dir() {
    for dir in [
        "/nonexistent/fcvm\"config",
        "/nonexistent/fcvm \"config\" dir",
    ] {
        let assignment = format!("FCVM_CONFIG_DIR={dir}");
        assert_eq!(
            sudo_fcvm_call(Some(dir)).argv,
            ["env", assignment.as_str(), "probe-args"],
            "a double quote in the config dir must reach env unchanged"
        );
    }
}

#[test]
fn sudo_fcvm_adds_nothing_when_the_config_dir_is_unset() {
    assert_eq!(
        sudo_fcvm_call(None),
        SudoCall {
            argv: vec!["probe-args".to_string()],
            config_dir_env: None,
        },
        "with FCVM_CONFIG_DIR unset, SUDO_FCVM must run the command directly and \
         recipes must not see the variable at all (fcvm rejects an empty one)"
    );
}

/// Every setup step reads this checkout's rootfs-config.toml, not the shared
/// ~/.config/fcvm (or root's) copy. `make build` and `fcvm setup --generate-config`
/// rewrite that copy from whichever checkout ran last, so with two checkouts of
/// different kernels a setup step read the other's `kernel_sha` and refused this
/// checkout's patches: "kernel_sha '...' does not match build_inputs hash '...'",
/// seen on the btrfs step, the last of setup-fcvm.
#[test]
fn every_setup_step_reads_this_checkouts_config() {
    let makefile = makefile().replace("\\\n", " ");
    let steps: Vec<&str> = makefile
        .lines()
        .filter(|line| line.contains("./target/release/fcvm setup "))
        .filter(|line| !line.trim_start().starts_with('@'))
        .filter(|line| !line.contains("--generate-config"))
        .collect();
    assert!(
        steps.len() >= 10,
        "expected the setup steps of setup-default, setup-fcvm, setup-gpu and the others, found {steps:#?}"
    );
    let shared: Vec<&str> = steps
        .iter()
        .copied()
        .filter(|line| !line.contains(r#"--config "$(CURDIR)/rootfs-config.toml""#))
        .map(str::trim)
        .collect();
    assert!(
        shared.is_empty(),
        "these setup steps read the shared config, which another checkout may have rewritten; \
         pass --config \"$(CURDIR)/rootfs-config.toml\":\n{}",
        shared.join("\n")
    );
}

/// `make build` does not write the user-wide config (#2288): that file is shared by every
/// checkout, so a build in one rewrote the kernel tables another checkout's hand-run
/// `fcvm` read. The build writes the config beside its own binary instead.
#[test]
fn make_build_writes_the_config_beside_its_binary_not_the_user_wide_one() {
    let makefile = makefile().replace("\\\n", " ");
    let start = makefile
        .find("\nbuild: private SHELL")
        .expect("the build target");
    let recipe = &makefile[start..];
    let recipe = &recipe[..recipe.find("\n\n").unwrap()];
    let generate: Vec<&str> = recipe
        .lines()
        .filter(|line| line.contains("--generate-config"))
        .collect();
    assert_eq!(
        generate.len(),
        1,
        "the build recipe generates one config: {recipe}"
    );
    assert!(
        generate[0].contains("--build-config"),
        "make build writes the shared user-wide config: {}",
        generate[0]
    );
    assert!(
        !generate[0].contains("|| true"),
        "a build that cannot write its config or its checkout's path reports success: {}",
        generate[0]
    );
}

/// The recipe lines of `target`: the tab-indented lines after its rule line (the one
/// that is not a target-specific variable assignment).
fn recipe<'a>(makefile: &'a str, target: &str) -> Vec<&'a str> {
    let rule = format!("{target}:");
    let lines: Vec<&str> = makefile.lines().collect();
    let start = lines
        .iter()
        .position(|line| line.starts_with(&rule) && !line.contains(":="))
        .unwrap_or_else(|| panic!("no rule for {target}"));
    lines[start + 1..]
        .iter()
        .copied()
        .take_while(|line| line.starts_with('\t'))
        .collect()
}

/// `make setup-default`, and `make setup-fcvm` and every test target through it, leave
/// the tmpfs base for VM states made. A host set up without it keeps its states in the
/// data directory, where starts are slower (the quickstart's step 8 has the numbers).
#[test]
fn setup_default_makes_the_tmpfs_base_for_vm_states() {
    let makefile = makefile();
    let lines = recipe(&makefile, "setup-default");
    assert!(
        lines.iter().any(|line| forwards_config_dir(line)
            && line.contains("./target/release/fcvm setup --runtime-dir")),
        "setup-default does not run `$(SUDO_FCVM) ./target/release/fcvm setup --runtime-dir`:\n{}",
        lines.join("\n")
    );
    let fcvm = makefile
        .lines()
        .find(|line| line.starts_with("setup-fcvm:") && !line.contains(":="))
        .expect("a rule for setup-fcvm");
    assert!(
        fcvm.split_whitespace()
            .skip(1)
            .any(|word| word == "setup-default"),
        "setup-fcvm no longer depends on setup-default, so the quickstart's \
         `make setup-fcvm` would not make the base: {fcvm}"
    );
}
