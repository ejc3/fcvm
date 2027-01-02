//! Tests for CLI argument parsing
//!
//! Verifies that options like --publish, --map, --env don't consume positional arguments

use std::process::Command;

mod common;

#[test]
fn test_publish_does_not_consume_image() {
    // This was a bug: --publish 8080:80 nginx:alpine would fail because
    // nginx:alpine was consumed as a value for --publish

    // Verify the command structure is valid (use dry-run style check)
    let fcvm_path = common::find_fcvm_binary().expect("fcvm binary not found");

    // Check that --publish with a value followed by image parses the image correctly
    let output = Command::new(&fcvm_path)
        .args([
            "podman",
            "run",
            "--name",
            "test",
            "--publish",
            "8080:80",
            "nginx:alpine",
            "--help",
        ])
        .output()
        .expect("failed to run fcvm");

    // Should not complain about missing IMAGE
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("required arguments were not provided"),
        "--publish should not consume the image argument. stderr: {}",
        stderr
    );
}

#[test]
fn test_map_does_not_consume_image() {
    let fcvm_path = common::find_fcvm_binary().expect("fcvm binary not found");

    let output = Command::new(&fcvm_path)
        .args([
            "podman",
            "run",
            "--name",
            "test",
            "--map",
            "/host:/guest",
            "nginx:alpine",
            "--help",
        ])
        .output()
        .expect("failed to run fcvm");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("required arguments were not provided"),
        "--map should not consume the image argument. stderr: {}",
        stderr
    );
}

#[test]
fn test_env_does_not_consume_image() {
    let fcvm_path = common::find_fcvm_binary().expect("fcvm binary not found");

    let output = Command::new(&fcvm_path)
        .args([
            "podman",
            "run",
            "--name",
            "test",
            "--env",
            "FOO=bar",
            "nginx:alpine",
            "--help",
        ])
        .output()
        .expect("failed to run fcvm");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("required arguments were not provided"),
        "--env should not consume the image argument. stderr: {}",
        stderr
    );
}

#[test]
fn test_multiple_options_do_not_consume_image() {
    let fcvm_path = common::find_fcvm_binary().expect("fcvm binary not found");

    // Test all options together
    let output = Command::new(&fcvm_path)
        .args([
            "podman",
            "run",
            "--name",
            "test",
            "--publish",
            "8080:80",
            "--map",
            "/host:/guest",
            "--env",
            "FOO=bar",
            "nginx:alpine",
            "--help",
        ])
        .output()
        .expect("failed to run fcvm");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("required arguments were not provided"),
        "combined options should not consume the image argument. stderr: {}",
        stderr
    );
}

#[test]
fn test_comma_separated_publish_works() {
    let fcvm_path = common::find_fcvm_binary().expect("fcvm binary not found");

    // Multiple ports comma-separated
    let output = Command::new(&fcvm_path)
        .args([
            "podman",
            "run",
            "--name",
            "test",
            "--publish",
            "8080:80,8443:443",
            "nginx:alpine",
            "--help",
        ])
        .output()
        .expect("failed to run fcvm");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("required arguments were not provided"),
        "comma-separated --publish should work. stderr: {}",
        stderr
    );
}

#[test]
fn test_repeated_publish_works() {
    let fcvm_path = common::find_fcvm_binary().expect("fcvm binary not found");

    // Multiple --publish flags
    let output = Command::new(&fcvm_path)
        .args([
            "podman",
            "run",
            "--name",
            "test",
            "--publish",
            "8080:80",
            "--publish",
            "8443:443",
            "nginx:alpine",
            "--help",
        ])
        .output()
        .expect("failed to run fcvm");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("required arguments were not provided"),
        "repeated --publish should work. stderr: {}",
        stderr
    );
}

#[test]
fn an_unknown_firecracker_log_level_stops_the_command_before_it_starts() {
    let fcvm_path = common::find_fcvm_binary().expect("fcvm binary not found");
    let output = Command::new(&fcvm_path)
        .env("FCVM_FIRECRACKER_LOG_LEVEL", "verbose")
        .args(["ls"])
        .output()
        .expect("failed to run fcvm");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(
        stderr.contains("FCVM_FIRECRACKER_LOG_LEVEL")
            && stderr.contains("Error, Warning, Info, Debug"),
        "{stderr}"
    );
}

/// fcvm logs to stderr. When whoever reads it has gone (a fleet agent that died, a pipe
/// whose reader exited) the write fails, and tracing-subscriber reported that with
/// `eprintln!`, which panics on the same broken stderr: fcvm exited 101 from the first log
/// line after the reader went. A VM's teardown logs, so a SIGTERMed `podman run` died
/// halfway and left a routed VM's namespace, veth and host route behind. A broken stderr
/// must change nothing about what fcvm does.
#[test]
fn a_broken_stderr_does_not_change_the_exit_status() {
    let fcvm_path = common::find_fcvm_binary().expect("fcvm binary not found");
    let run = |stderr: std::process::Stdio| {
        Command::new(&fcvm_path)
            .arg("ls")
            .env("RUST_LOG", "debug")
            .stdout(std::process::Stdio::null())
            .stderr(stderr)
            .status()
            .expect("failed to run fcvm")
    };
    let control = run(std::process::Stdio::null());
    let (reader, writer) = std::io::pipe().expect("pipe");
    drop(reader);
    let broken = run(writer.into());
    assert!(
        control.success(),
        "fcvm ls failed with stderr discarded ({control}), so the comparison proves nothing"
    );
    assert_eq!(
        broken.code(),
        control.code(),
        "fcvm ls exited {broken} with a broken stderr and {control} with stderr discarded"
    );
}

/// An error that ends fcvm before logging is set up is printed with `eprintln!`, which panics
/// on a broken stderr: fcvm exited 101 in place of 1.
#[test]
fn an_early_error_with_a_broken_stderr_keeps_its_exit_status() {
    let fcvm_path = common::find_fcvm_binary().expect("fcvm binary not found");
    // A level with no name stops the command before it sets up logging.
    let run = |stderr: std::process::Stdio| {
        Command::new(&fcvm_path)
            .arg("ls")
            .env("FCVM_FIRECRACKER_LOG_LEVEL", "example-level")
            .stdout(std::process::Stdio::null())
            .stderr(stderr)
            .status()
            .expect("failed to run fcvm")
    };
    let control = run(std::process::Stdio::null());
    let (reader, writer) = std::io::pipe().expect("pipe");
    drop(reader);
    let broken = run(writer.into());
    assert_eq!(control.code(), Some(1), "the command did not fail early");
    assert_eq!(broken.code(), control.code(), "with a broken stderr");
}

/// The arguments `fcvm snapshot export` parses to.
fn parse_snapshot_export(args: &[&str]) -> Result<fcvm::cli::SnapshotExportArgs, clap::Error> {
    use clap::Parser;
    let mut line = vec!["fcvm", "snapshot", "export"];
    line.extend_from_slice(args);
    match fcvm::cli::Cli::try_parse_from(line)?.cmd {
        fcvm::cli::Commands::Snapshot(snapshot) => match snapshot.cmd {
            fcvm::cli::SnapshotCommands::Export(export) => Ok(export),
            other => panic!("`snapshot export` parsed as {other:?}"),
        },
        other => panic!("`snapshot export` parsed as {other:?}"),
    }
}

#[test]
fn snapshot_export_takes_a_tag_and_writes_to_stdout_unless_given_a_file() {
    let export = parse_snapshot_export(&["my-tag"]).unwrap();
    assert_eq!(export.tag, "my-tag");
    assert_eq!(export.output, None);

    for args in [
        ["my-tag", "--output", "/example/out.archive"],
        ["--output", "/example/out.archive", "my-tag"],
    ] {
        let export = parse_snapshot_export(&args).unwrap();
        assert_eq!(export.tag, "my-tag", "{args:?}");
        assert_eq!(
            export.output.as_deref(),
            Some(std::path::Path::new("/example/out.archive")),
            "{args:?}"
        );
    }
}

#[test]
fn snapshot_export_needs_exactly_one_tag_and_a_file_for_output() {
    use clap::error::ErrorKind;
    let kind = |args: &[&str]| parse_snapshot_export(args).unwrap_err().kind();
    assert_eq!(kind(&[]), ErrorKind::MissingRequiredArgument);
    assert_eq!(kind(&["one", "two"]), ErrorKind::UnknownArgument);
    assert_eq!(kind(&["my-tag", "--output"]), ErrorKind::InvalidValue);
}

/// The arguments `fcvm snapshot import` parses to.
fn parse_snapshot_import(args: &[&str]) -> Result<fcvm::cli::SnapshotImportArgs, clap::Error> {
    use clap::Parser;
    let mut line = vec!["fcvm", "snapshot", "import"];
    line.extend_from_slice(args);
    match fcvm::cli::Cli::try_parse_from(line)?.cmd {
        fcvm::cli::Commands::Snapshot(snapshot) => match snapshot.cmd {
            fcvm::cli::SnapshotCommands::Import(import) => Ok(import),
            other => panic!("`snapshot import` parsed as {other:?}"),
        },
        other => panic!("`snapshot import` parsed as {other:?}"),
    }
}

#[test]
fn snapshot_import_reads_stdin_unless_given_a_file() {
    assert_eq!(parse_snapshot_import(&[]).unwrap().input, None);

    let import = parse_snapshot_import(&["--input", "/example/in.archive"]).unwrap();
    assert_eq!(
        import.input.as_deref(),
        Some(std::path::Path::new("/example/in.archive"))
    );
}

/// The tag comes from the archive, and the command has no other flag.
#[test]
fn snapshot_import_takes_no_tag_and_needs_a_file_for_input() {
    use clap::error::ErrorKind;
    let kind = |args: &[&str]| parse_snapshot_import(args).unwrap_err().kind();
    assert_eq!(kind(&["my-tag"]), ErrorKind::UnknownArgument);
    assert_eq!(kind(&["--input"]), ErrorKind::InvalidValue);
    assert_eq!(
        kind(&["--output", "/example/out.archive"]),
        ErrorKind::UnknownArgument
    );
}

/// A command that needs the config, run with a config that will not load, returns an error:
/// exit status 1 and the reason on stderr, not a panic (exit status 101). A runner that reads
/// fcvm's exit status (www_sim's VM runner) cannot tell a panic from a crash.
///
/// The config is made unloadable with a relative FCVM_CONFIG_DIR, which the lookup refuses
/// before any fallback, so the result does not depend on the build profile (a debug binary
/// also searches its CARGO_MANIFEST_DIR) or on a system config in /etc/fcvm.
#[test]
fn a_config_that_will_not_load_is_an_error_not_a_panic() {
    let fcvm_path = common::find_fcvm_binary().expect("fcvm binary not found");
    let output = Command::new(&fcvm_path)
        .args(["ls", "--json"])
        .env("FCVM_CONFIG_DIR", "relative-config-dir")
        .env_remove("FCVM_DATA_DIR")
        .output()
        .expect("failed to run fcvm");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "stderr: {stderr}");
    assert!(!stderr.contains("panicked"), "stderr: {stderr}");
    assert!(
        stderr.contains("FCVM_CONFIG_DIR must be absolute"),
        "stderr: {stderr}"
    );
}

/// `fcvm paths --json` prints the directories `fcvm::paths` resolves, as one JSON object: the
/// data directory FCVM_DATA_DIR names and its state directory (`paths::state_dir`: the
/// `state` directory of the runtime directory `fcvm::runtime_dir::locate` names for that data
/// directory; here a named base, FCVM_RUNTIME_DIR, so the answer does not depend on the
/// host's /run). It reads no VM state and makes nothing: the data directory and the base are
/// still empty afterwards.
#[test]
fn paths_prints_the_directories_the_path_functions_resolve() {
    let fcvm_path = common::find_fcvm_binary().expect("fcvm binary not found");
    let data = tempfile::tempdir().expect("temporary data directory");
    let base = tempfile::tempdir().expect("temporary runtime base");
    let output = Command::new(&fcvm_path)
        .args(["paths", "--json"])
        .env("FCVM_DATA_DIR", data.path())
        .env("FCVM_RUNTIME_DIR", base.path())
        .output()
        .expect("failed to run fcvm");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "stderr: {stderr}");
    let stdout = String::from_utf8(output.stdout).expect("UTF-8 stdout");
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 1, "one JSON line, got: {stdout}");
    let value: serde_json::Value = serde_json::from_str(lines[0]).expect("a JSON object");
    assert_eq!(
        value["data_dir"],
        data.path().to_str().expect("UTF-8 temp path"),
        "{stdout}"
    );
    let host = fcvm::runtime_dir::Host::current().expect("this host's boot id and uid");
    let runtime = fcvm::runtime_dir::locate(
        Some(base.path().as_os_str().to_owned()),
        None,
        data.path(),
        std::path::Path::new("/run"),
        &host,
    );
    assert_eq!(
        value["state_dir"],
        runtime.dir.join("state").to_str().expect("UTF-8 temp path"),
        "{stdout}"
    );
    for dir in [data.path(), base.path()] {
        let made: Vec<_> = std::fs::read_dir(dir)
            .expect("read the directory")
            .collect();
        assert!(
            made.is_empty(),
            "fcvm paths created {made:?} in {}",
            dir.display()
        );
    }
}

/// The exec helpers join their command and run it through the guest's `sh -c`, so a command
/// that is itself `sh -c SCRIPT` would give the inner shell only SCRIPT's first word: a
/// `dd` with no operands that copies nothing and exits 0. The helpers refuse that form.
#[test]
fn the_exec_helpers_refuse_a_command_that_is_itself_a_shell_dash_c() {
    for shell in ["sh", "/bin/sh", "bash", "/usr/bin/bash", "ash", "/bin/dash"] {
        for refused in [
            format!("{shell} -c dd if=/dev/zero of=f"),
            format!("{shell} -c dd >/dev/null of=/tmp/example-output bs=1 count=1"),
            format!("{shell} -c dd >& /tmp/out of=f"),
            format!("{shell} -c true; echo done"),
        ] {
            let r = common::exec_script(&[refused.as_str()]);
            assert!(r.is_err(), "{refused} was accepted: {r:?}");
        }
        let split = common::exec_script(&[shell, "-c", "dd if=/dev/zero of=f"]);
        assert!(split.is_err(), "{shell} -c split was accepted: {split:?}");
        for ok in [
            format!("{shell} -c 'dd if=/dev/zero of=f'"),
            format!("{shell} -c 'sleep 600' >/dev/null 2>&1 &"),
            format!("{shell} -c 'true' 2>&1; echo status=$?"),
            format!("{shell} -c 'true'; echo status=$?"),
            format!("{shell} -c 'x'|grep y"),
            format!("{shell} -c 'echo \"$1\"' sh arg"),
            format!("{shell} -c \"echo hi\" > \"/tmp/my file\""),
            format!("{shell} -c true"),
        ] {
            assert_eq!(common::exec_script(&[ok.as_str()]).unwrap(), ok);
        }
    }
    assert_eq!(
        common::exec_script(&["dd if=/dev/zero of=f 2>&1 && echo done"]).unwrap(),
        "dd if=/dev/zero of=f 2>&1 && echo done"
    );
    assert_eq!(
        common::exec_script(&["head -c 1 /tmp/f"]).unwrap(),
        "head -c 1 /tmp/f"
    );
    assert_eq!(
        common::exec_script(&["ping", "-6", "-c", "1", "fd00::2"]).unwrap(),
        "ping -6 -c 1 fd00::2"
    );
}

/// Runs fcvm with `args` and `envs` in a new user namespace with RLIMIT_NPROC `nproc`, and
/// returns its exit status, `None` if it still ran after 20 s, and its stderr.
///
/// RLIMIT_NPROC is counted per user namespace from Linux 5.14, so in a new one the limit counts
/// this command's threads alone. The kernel exempts the host's root user from it, so a root test
/// run becomes `nobody` first, and starts the binary it opened as root.
fn run_with_nproc(
    args: &[&str],
    envs: &[(&str, &str)],
    nproc: libc::rlim_t,
) -> (Option<std::process::ExitStatus>, String) {
    use std::io::Read;
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;
    let fcvm = std::fs::File::open(common::find_fcvm_binary().expect("fcvm binary not found"))
        .expect("open the fcvm binary");
    let fd = fcvm.as_raw_fd();
    let mut cmd = Command::new(format!("/proc/self/fd/{fd}"));
    cmd.args(args)
        .envs(envs.iter().copied())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());
    let refused = |r: libc::c_int| match r {
        -1 => Err(std::io::Error::last_os_error()),
        _ => Ok(()),
    };
    // Safe: system calls only, between fork and exec.
    unsafe {
        cmd.pre_exec(move || {
            if libc::geteuid() == 0 {
                refused(libc::setgid(65534))?;
                refused(libc::setuid(65534))?;
            }
            refused(libc::unshare(libc::CLONE_NEWUSER))?;
            let limit = libc::rlimit {
                rlim_cur: nproc,
                rlim_max: nproc,
            };
            refused(libc::setrlimit(libc::RLIMIT_NPROC, &limit))?;
            refused(libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL))
        });
    }
    let mut child = cmd.spawn().expect("start fcvm");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let status = loop {
        if let Some(status) = child.try_wait().expect("wait for fcvm") {
            break Some(status);
        }
        if std::time::Instant::now() > deadline {
            child.kill().expect("kill fcvm");
            child.wait().expect("reap fcvm");
            break None;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    (status, stderr)
}

/// A command the system refuses a worker thread exits with an error that says so. Tokio's
/// builder returns the system's bare error; before 1.55 it panicked and waited for ever for the
/// workers it had started, so `fcvm snapshot create` never came back to its caller.
#[test]
fn a_command_that_cannot_start_its_threads_exits() {
    let (status, stderr) = run_with_nproc(
        &["snapshot", "create", "--pid", "1", "--tag", "t"],
        &[("FCVM_RUNTIME_WORKERS", "8")],
        4,
    );
    assert!(
        stderr.contains("(os error 11)"),
        "the limit was not reached: {stderr}"
    );
    let status = status.unwrap_or_else(|| panic!("fcvm still ran after 20 s: {stderr}"));
    assert_eq!(status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("Error: fcvm could not start its worker threads"),
        "{stderr}"
    );
}

/// A blocking-pool thread the system refuses after the runtime is up ends the command the
/// same way as a refused worker: one error and exit 1. Tokio panics on it, and the command
/// exited 101, which its caller cannot tell from a crash (#2627). With one worker the
/// runtime starts no thread, so under a limit of one the first thread fcvm asks for is a
/// blocking-pool thread: `snapshot import` first collects what killed commands left, on one.
#[test]
fn a_command_refused_a_blocking_pool_thread_exits() {
    use std::os::unix::fs::PermissionsExt;
    // A root run starts fcvm as nobody: the data directory is open to it, and so is a copy of
    // the config this run would read.
    let dir = tempfile::tempdir().expect("make a directory");
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755))
        .expect("open the directory");
    // fcvm reads `$FCVM_CONFIG_DIR/fcvm/rootfs-config.toml`.
    let config_dir = dir.path().join("config");
    std::fs::create_dir_all(config_dir.join("fcvm")).expect("make the config directory");
    std::fs::copy(
        fcvm::setup::rootfs::find_config_file(None).expect("find the config"),
        config_dir.join("fcvm").join("rootfs-config.toml"),
    )
    .expect("copy the config");
    let data_dir = dir.path().join("data");
    std::fs::create_dir(&data_dir).expect("make the data directory");
    std::fs::set_permissions(&data_dir, std::fs::Permissions::from_mode(0o777))
        .expect("open the data directory");
    let (status, stderr) = run_with_nproc(
        &["snapshot", "import", "--input", "/dev/null"],
        &[
            ("FCVM_RUNTIME_WORKERS", "1"),
            (
                "FCVM_CONFIG_DIR",
                config_dir.to_str().expect("a UTF-8 path"),
            ),
            ("FCVM_DATA_DIR", data_dir.to_str().expect("a UTF-8 path")),
        ],
        1,
    );
    assert!(
        stderr.contains("OS can't spawn worker thread"),
        "no blocking-pool thread was refused: {stderr}"
    );
    let status = status.unwrap_or_else(|| panic!("fcvm still ran after 20 s: {stderr}"));
    assert_eq!(status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("Error: fcvm could not start its worker threads"),
        "{stderr}"
    );
}

/// `snapshot check` reads the snapshot's config and nothing of this host's setup: a host asks
/// before it fetches an archive, and may not have been set up yet.
#[test]
fn snapshot_check_needs_no_rootfs_config() {
    let empty = tempfile::tempdir().unwrap();
    let config = empty.path().join("snapshot-config.json");
    std::fs::write(&config, "not a config").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_fcvm"))
        .args(["snapshot", "check", "--config"])
        .arg(&config)
        .current_dir(empty.path())
        .env("HOME", empty.path())
        .env("FCVM_CONFIG_DIR", empty.path())
        .env_remove("XDG_CONFIG_HOME")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(
        stderr.contains("the snapshot's config is not JSON"),
        "{stderr}"
    );
}

/// fcvm prints no URL's query, which can be a signature: not from its own errors, and not from
/// the parser's refusal of an argument.
#[test]
fn no_printed_error_shows_a_urls_query() {
    let empty = tempfile::tempdir().unwrap();
    let url = "http://store.example/manifest?sig=TOKEN";
    for args in [
        &["snapshot", "run", url][..],
        &["snapshot", "hold", url][..],
        // A query need not be a name and a value.
        &["snapshot", "run", "http://store.example/manifest?TOKEN"][..],
        // A query can hold quotes.
        &[
            "snapshot",
            "run",
            "http://store.example/manifest?name=O'Reilly&sig=TOKEN",
        ][..],
        &[
            "snapshot",
            "run",
            "http://store.example/manifest?token='TOKEN'",
        ][..],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_fcvm"))
            .args(args)
            .current_dir(empty.path())
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&output.stderr).into_owned()
            + &String::from_utf8_lossy(&output.stdout);
        assert!(!output.status.success(), "{said}");
        assert!(said.contains("store.example/manifest?"), "{args:?}: {said}");
        assert!(!said.contains("TOKEN"), "{args:?}: {said}");
    }
}

/// Help whose text holds a URL query (`fleet --help` names `?mode=starts`) is no refusal: it goes
/// to stdout.
#[test]
fn help_that_names_a_url_query_goes_to_stdout() {
    let fcvm_path = common::find_fcvm_binary().expect("fcvm binary");
    let output = Command::new(&fcvm_path)
        .args(["fleet", "--help"])
        .output()
        .expect("run fcvm");
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("starts-demo"), "stdout: {stdout:?}");
}

/// `fcvm serve` says at every start that its sandboxes keep their states on the store, where
/// starts are slower, and how to change that. fcvm also warns once per boot, from whichever
/// command first uses the data directory, and that one can be a command whose output is dropped.
#[test]
fn serve_warns_at_each_start_that_its_states_are_on_the_store() {
    use std::io::BufRead;
    let fcvm_path = common::find_fcvm_binary().expect("fcvm binary not found");
    let data = tempfile::tempdir().expect("temporary data directory");
    // This boot's directory on the store, in use: then it is the runtime directory whatever
    // the host has under /run.
    let boot: String = fcvm::runtime_dir::Host::current()
        .expect("this host's boot id and uid")
        .boot_id
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(16)
        .collect();
    let runtime = data.path().join("run").join(format!("boot-{boot}"));
    std::fs::create_dir_all(&runtime).expect("the store's runtime directory");
    std::fs::write(runtime.join("store"), "").expect("its record");

    let mut serve = Command::new(&fcvm_path);
    serve
        .args(["serve", "--port", "0", "--ready-networks", "0"])
        .env("FCVM_DATA_DIR", data.path())
        .env_remove("FCVM_RUNTIME_DIR")
        .env("RUST_LOG", "warn")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());
    common::set_test_pdeathsig_std(&mut serve);
    let mut serve = serve.spawn().expect("starting fcvm serve");
    let stderr = std::io::BufReader::new(serve.stderr.take().expect("piped stderr"));
    let (tx, rx) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        for line in stderr.lines().map_while(Result::ok) {
            if line.contains("slow path") {
                let _ = tx.send(line);
            }
        }
    });
    let warning = rx.recv_timeout(std::time::Duration::from_secs(60));
    serve.kill().expect("stopping fcvm serve");
    serve.wait().expect("reaping fcvm serve");
    reader.join().expect("the stderr reader");
    let warning = warning.expect("serve did not warn that its states are on the store");
    assert!(
        warning.contains("sudo fcvm setup --runtime-dir"),
        "{warning}"
    );
}

/// What `run` says to a command line, in a directory whose config file does not parse if `config`
/// is given.
fn said_by_fcvm(args: &[&str], config: Option<&str>) -> String {
    let home = tempfile::tempdir().unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_fcvm"));
    command
        .args(args)
        .current_dir(home.path())
        .env("HOME", home.path())
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("RUST_LOG");
    if let Some(config) = config {
        let dir = home.path().join("fcvm");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("rootfs-config.toml"), config).unwrap();
        command.env("FCVM_CONFIG_DIR", home.path());
    }
    let output = command.output().unwrap();
    assert!(!output.status.success(), "{args:?}");
    String::from_utf8_lossy(&output.stderr).into_owned() + &String::from_utf8_lossy(&output.stdout)
}

/// What `--from` says when the tag is taken by a snapshot directory in `state`.
fn said_of_a_taken_tag(state: &str) -> String {
    let snapshots = tempfile::tempdir().unwrap();
    let dir = snapshots.path().join("example");
    std::fs::create_dir(&dir).unwrap();
    let generation = "6f2c1a52-6d0f-4f43-9d8e-2f1d5b0f9c11";
    let kind = if state == "disk-only" {
        "DiskOnly"
    } else {
        "Full"
    };
    let config = serde_json::json!({ "generation_id": generation, "kind": kind });
    std::fs::write(dir.join("config.json"), config.to_string()).unwrap();
    if state == "installed" {
        std::fs::write(dir.join("memory.bin"), "").unwrap();
    }
    // Only an import whose memory stays away leaves this list, as `--from` does.
    if state == "held" || state == "running" {
        std::fs::write(dir.join("memory.runs"), "").unwrap();
    }
    if state == "running" {
        std::fs::write(snapshots.path().join(format!("{generation}.run")), "").unwrap();
    }
    if state == "held" {
        std::fs::write(snapshots.path().join(format!("{generation}.hold")), "").unwrap();
    }
    let taken = fcvm::commands::snapshot_import::TagTaken {
        tag: "example".to_string(),
        dir,
    };
    format!(
        "{:#}",
        fcvm::commands::snapshot_remote::explain_taken(taken.into())
    )
}

/// The cases of #3162, one row each: what was said, what it must hold and what it must not.
#[test]
fn errors_cut_url_queries_and_a_taken_tag_says_what_to_do() {
    let url = "http://store.example/manifest";
    let spaced = format!("{url}?name=Jane Doe&sig=TOKEN");
    let marks = format!("{url}?~-_-~");
    let rows: [(&str, String, &str, &[&str]); 8] = [
        (
            "a config file that does not parse",
            said_by_fcvm(
                &["ls"],
                Some("[kernel]\nkernel_url = \"http://store.example/k?sig=TOKEN\n"),
            ),
            "store.example/k?...",
            &["TOKEN"],
        ),
        (
            "a space in a query",
            said_by_fcvm(&["snapshot", "run", &spaced], None),
            "store.example/manifest?...",
            &["TOKEN", "Doe"],
        ),
        (
            "a query that begins a later one",
            said_by_fcvm(
                &[
                    "snapshot",
                    "run",
                    "--name",
                    "http://example/a?name=Jane",
                    &spaced,
                ],
                None,
            ),
            "store.example/manifest?...",
            &["TOKEN", "Doe"],
        ),
        (
            "a query with no letter or digit",
            said_by_fcvm(&["snapshot", "run", &marks], None),
            "store.example/manifest?...",
            &["~-_-~"],
        ),
        (
            "a disk-only snapshot",
            said_of_a_taken_tag("disk-only"),
            "`fcvm snapshot run --snapshot example` instead of --from",
            &["another command"],
        ),
        (
            "an installed snapshot",
            said_of_a_taken_tag("installed"),
            "`fcvm snapshot run --snapshot example` instead of --from",
            &["another command"],
        ),
        (
            "a snapshot that a hold has",
            said_of_a_taken_tag("held"),
            "--memory-base PATH` with the PATH that hold printed",
            &["another command", "hold --from"],
        ),
        (
            "a snapshot that another command runs",
            said_of_a_taken_tag("running"),
            "another command runs it",
            &["that hold printed"],
        ),
    ];
    let wrong: Vec<String> = rows
        .iter()
        .filter(|(_, said, holds, lacks)| {
            !said.contains(holds) || lacks.iter().any(|lacked| said.contains(lacked))
        })
        .map(|(case, said, ..)| format!("{case}: {said}"))
        .collect();
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The proxy's machine has no VMs and none of their configuration.
#[test]
fn the_proxy_needs_no_rootfs_config() {
    let empty = tempfile::tempdir().unwrap();
    let fcvm = common::find_fcvm_binary().expect("fcvm binary not found");
    // A config next to the binary would be found.
    let alone = empty.path().join("fcvm");
    std::fs::copy(fcvm, &alone).unwrap();
    let output = Command::new(&alone)
        .args(["proxy", "certs", "tls", "--host", "a"])
        .current_dir(empty.path())
        .env_clear()
        // Refused by whoever looks for one, or the host's own in /etc/fcvm would be found.
        .env("FCVM_CONFIG_DIR", "relative")
        .env("HOME", empty.path())
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(empty.path().join("tls/a").is_dir());
}
