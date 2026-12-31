//! What `--ready-exec` must not change, and what only it does, on real VMs. The output of
//! a command in a ready session is compared with podman's in `test_exec_podman_parity.rs`.

#![cfg(feature = "integration-fast")]

mod common;

use anyhow::{ensure, Context, Result};
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

const RAN: &str = "[fc-agent] exec: the ready session runs the command";

/// `fcvm exec --pid <pid> <flags> -- <command>`.
fn exec(pid: u32, flags: &[&str], command: &[&str]) -> Command {
    let mut exec = Command::new("timeout");
    exec.arg("120")
        .arg(common::find_fcvm_binary().expect("fcvm is built"))
        .args(["exec", "--pid", &pid.to_string()])
        .args(flags)
        .arg("--")
        .args(command)
        .env_remove("RUST_LOG")
        .stdin(Stdio::null());
    exec
}

fn run(pid: u32, flags: &[&str], command: &[&str]) -> Result<Output> {
    exec(pid, flags, command)
        .output()
        .context("running fcvm exec")
}

fn text(output: &Output) -> (Option<i32>, String, String) {
    (
        output.status.code(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

/// Run `command` with `-c` once a session waits, and require that it was given to it.
fn run_ready(pid: u32, log: &Path, command: &[&str]) -> Result<Output> {
    run_ready_from(pid, log, common::SessionsFrom::default(), command)
}

/// [`run_ready`], for a log that holds sessions that are gone.
fn run_ready_from(
    pid: u32,
    log: &Path,
    from: common::SessionsFrom,
    command: &[&str],
) -> Result<Output> {
    common::wait_for_ready_sessions_from(log, from)?;
    let (_, before) = common::ready_sessions(log);
    let output = run(pid, &[], command)?;
    let deadline = Instant::now() + Duration::from_secs(120);
    while common::ready_sessions(log).1 == before {
        ensure!(
            Instant::now() < deadline,
            "{command:?} did not go to the ready session: {:?}",
            text(&output)
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(output)
}

/// A shell loop over the helpers waiting in the container, with `$p` the /proc directory.
fn each_helper(body: &str) -> String {
    format!(
        "for p in /proc/[0-9]*; do [ \"$(cat $p/comm 2>/dev/null)\" = fcvm-ready ] || continue; \
         {body}; done"
    )
}

/// A localhost image whose USER is not root and is in its own files.
fn user_image() -> Result<String> {
    let image = "localhost/ready-exec-user";
    let context = tempfile::tempdir()?;
    std::fs::write(
        context.path().join("Containerfile"),
        format!(
            "FROM {}\nRUN adduser -D -u 1000 app\nUSER app\n",
            common::ALPINE_IMAGE
        ),
    )?;
    let _lock = common::podman_build_lock()?;
    let built = common::podman_build_blocking(&[
        "-t",
        image,
        context.path().to_str().context("a path in UTF-8")?,
    ])?;
    ensure!(built.status.success(), "podman build: {:?}", text(&built));
    Ok(image.to_string())
}

#[tokio::test(flavor = "multi_thread")]
async fn test_ready_exec_session() -> Result<()> {
    let (vm_name, ..) = common::unique_names("ready-exec");
    let image = tokio::task::spawn_blocking(user_image).await??;
    // The container ends when the file appears.
    let until_stopped = "until [ -e /tmp/stop ]; do sleep 0.2; done";
    let args = [
        "podman",
        "run",
        "--name",
        &vm_name,
        // For the check of the serial console: for 10 s after a restore every line of
        // fc-agent's goes to the host, whatever it is.
        "--no-snapshot",
        "--ready-exec",
        &image,
        "sh",
        "-c",
        until_stopped,
    ];
    let (mut vm, pid, log) = common::spawn_fcvm_with_log_path(&args, &vm_name).await?;
    if let Err(e) = common::poll_health_by_pid(pid, 300).await {
        common::kill_process(pid).await;
        return Err(e.context("VM failed to become healthy"));
    }

    // The same image without the mode, for what a command is answered there.
    let (plain_name, ..) = common::unique_names("ready-exec-off");
    let args = [
        "podman",
        "run",
        "--name",
        &plain_name,
        &image,
        "sleep",
        "infinity",
    ];
    let (_plain, plain) = common::spawn_fcvm(&args).await?;
    let checked = match common::poll_health_by_pid(plain, 300).await {
        Ok(()) => {
            let log = log.clone();
            tokio::task::spawn_blocking(move || session_behaves(pid, &log, plain))
                .await
                .context("the checks panicked")
                .and_then(|checked| checked)
        }
        Err(e) => Err(e.context("the VM without the mode failed to become healthy")),
    };
    common::kill_process(plain).await;
    let stopped = match &checked {
        // The container's init ends, which must not wait for the session in it.
        Ok(()) => {
            let _ = run(pid, &[], &["touch", "/tmp/stop"])?;
            tokio::time::timeout(Duration::from_secs(120), vm.wait())
                .await
                .context("the container did not stop with a session waiting")
        }
        Err(_) => {
            common::kill_process(pid).await;
            return checked;
        }
    };
    if stopped.is_err() {
        common::kill_process(pid).await;
    }
    ensure!(stopped??.success(), "fcvm podman run failed");
    Ok(())
}

fn session_behaves(pid: u32, log: &Path, plain: u32) -> Result<()> {
    // The command's user can open its own output again, as under podman. The pipes' mode
    // is not compared: podman's are 0777 and a direct exec's are 0600, with or without a
    // ready session.
    let stdio = "stat -L -c '%u:%g %F' /proc/self/fd/0 /proc/self/fd/1 /proc/self/fd/2; \
                 echo out > /dev/stdout; echo err > /dev/stderr; id";
    let podmans = run(
        pid,
        &["--vm"],
        &["podman", "exec", "--latest", "sh", "-c", stdio],
    )?;
    let ready = run_ready(pid, log, &["sh", "-c", stdio])?;
    ensure!(
        text(&ready) == text(&podmans) && ready.status.success(),
        "podman {:?}\nready {:?}",
        text(&podmans),
        text(&ready)
    );

    // What the session cannot do is answered as without it.
    for (flags, command) in [
        (&[][..], &["definitely-not-a-command-xyz"][..]),
        (&["-w", "/definitely/not/a/dir"][..], &["pwd"][..]),
    ] {
        let without = run(plain, flags, command)?;
        common::wait_for_ready_sessions(log)?;
        let ours = run(pid, flags, command)?;
        ensure!(
            text(&ours) == text(&without) && !ours.status.success(),
            "{command:?}\nwithout the mode {:?}\nwith it {:?}",
            text(&without),
            text(&ours)
        );
    }

    // Two commands at once each go to a session that waits, with their own output and status.
    common::wait_for_ready_sessions(log)?;
    let spawn = |word: &str, status: u8| {
        // Neither ends before the file appears, so the second command reaches the agent
        // while the first is still running.
        let script =
            format!("echo {word}; until [ -e /tmp/go ]; do sleep 0.1; done; exit {status}");
        exec(pid, &[], &["sh", "-c", &script])
            .stdout(Stdio::piped())
            .spawn()
    };
    let (_, ran_before) = common::ready_sessions(log);
    let (first, second) = (spawn("first", 3)?, spawn("second", 0)?);
    let deadline = Instant::now() + Duration::from_secs(120);
    while common::ready_sessions(log).1 < ran_before + 2 {
        ensure!(
            Instant::now() < deadline,
            "two commands at once did not both go to a ready session: {}",
            log.display()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let go = run(pid, &[], &["touch", "/tmp/go"])?;
    ensure!(go.status.success(), "{:?}", text(&go));
    let (first, second) = (first.wait_with_output()?, second.wait_with_output()?);
    ensure!(
        (first.status.code(), &first.stdout[..]) == (Some(3), b"first\n")
            && (second.status.code(), &second.stdout[..]) == (Some(0), b"second\n"),
        "{:?}\n{:?}",
        text(&first),
        text(&second)
    );

    // A client that goes leaves the command running, as for any container exec.
    common::wait_for_ready_sessions(log)?;
    let ran_before = std::fs::read_to_string(log)?.matches(RAN).count();
    // Not through `timeout`: the client itself is killed.
    let mut client = Command::new(common::find_fcvm_binary()?);
    client
        .args(["exec", "--pid", &pid.to_string(), "--"])
        .args(["sh", "-c", "echo up; exec sleep 37.3"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped());
    common::set_test_pdeathsig_std(&mut client);
    let mut client = client.spawn()?;
    let mut line = String::new();
    BufReader::new(client.stdout.take().context("no stdout")?).read_line(&mut line)?;
    client.kill()?;
    client.wait()?;
    ensure!(line == "up\n", "the command printed {line:?}");
    ensure!(
        std::fs::read_to_string(log)?.matches(RAN).count() > ran_before,
        "the command did not go to the ready session"
    );
    let processes = run_ready(pid, log, &["ps", "-o", "args"])?;
    ensure!(
        text(&processes).1.lines().any(|line| line == "sleep 37.3"),
        "the command ended with its client: {:?}",
        text(&processes)
    );

    // Root in the container, with and without every capability, finds the waiting helper
    // and can neither open nor change what it was executed from.
    common::wait_for_ready_sessions(log)?;
    for flags in [&["-u", "0"][..], &["-u", "0", "--privileged"][..]] {
        let attack = each_helper(
            "echo found; sha256sum $p/exe 2>/dev/null; \
             echo x 2>/dev/null >>$p/exe && echo appended; \
             true 2>/dev/null >$p/exe && echo truncated; \
             ls $p/fd/4 2>/dev/null; sha256sum $p/exe 2>/dev/null",
        );
        let found = run(pid, flags, &["sh", "-c", &attack])?;
        let lines: Vec<String> = text(&found).1.lines().map(str::to_string).collect();
        ensure!(
            lines.first().is_some_and(|line| line == "found")
                && !lines.iter().any(|line| line == "appended")
                && lines.split(|line| line == "found").all(|sums| {
                    sums.len() % 2 == 0 && sums.windows(2).all(|pair| pair[0] == pair[1])
                }),
            "{flags:?}: {:?}",
            text(&found)
        );
    }
    let after = run_ready(pid, log, &["echo", "still works"])?;
    ensure!(text(&after).1 == "still works\n", "{:?}", text(&after));

    // A helper that ends without answering may or may not have run the command, so the
    // client is told so and the command is not run some other way.
    common::wait_for_ready_sessions(log)?;
    let stop = each_helper("kill -STOP ${p#/proc/} && echo ${p#/proc/}");
    let stopped = run(pid, &["-u", "0"], &["sh", "-c", &stop])?;
    let helpers = text(&stopped).1;
    let helpers: Vec<&str> = helpers.split_whitespace().collect();
    ensure!(
        helpers.len() == common::READY_SESSIONS
            && helpers.iter().all(|pid| pid.parse::<u32>().is_ok()),
        "{:?}",
        text(&stopped)
    );
    let sent = "[fc-agent] exec: sent a command to the ready session";
    let sent_before = std::fs::read_to_string(log)?.matches(sent).count();
    let lost = exec(pid, &[], &["touch", "/tmp/ran"])
        .stderr(Stdio::piped())
        .spawn()?;
    let deadline = Instant::now() + Duration::from_secs(120);
    while std::fs::read_to_string(log)?.matches(sent).count() == sent_before {
        ensure!(Instant::now() < deadline, "the command was never sent");
        std::thread::sleep(Duration::from_millis(10));
    }
    let kill = [&["kill", "-KILL"], &helpers[..]].concat();
    let killed = run(pid, &["-u", "0"], &kill)?;
    ensure!(killed.status.success(), "{:?}", text(&killed));
    let lost = lost.wait_with_output()?;
    ensure!(
        lost.status.code() == Some(125) && text(&lost).2.contains("whether it ran is not known"),
        "{:?}",
        text(&lost)
    );
    let ran = run(pid, &["-u", "0"], &["ls", "/tmp/ran"])?;
    ensure!(!ran.status.success(), "the lost command was run again");
    // The other helper was killed while it waited. The agent drops it at the next command it
    // offers to a session, and starts another.
    let next = run(pid, &[], &["true"])?;
    ensure!(next.status.success(), "{:?}", text(&next));
    let mut from = common::SessionsFrom {
        offset: 0,
        ended: helpers.len() - 1,
    };

    // None of the lines a command logs went over the serial console, which would cost it an
    // exit of the vCPU for each byte.
    let logged = std::fs::read_to_string(log)?;
    for line in [
        "[fc-agent] exec server: accepted connection",
        "[fc-agent] exec: sent a command to the ready session",
        RAN,
        "[fc-agent] exec: command exited",
        "[fc-agent] ready session: waiting",
    ] {
        let mut lines = logged.lines().filter(|logged| logged.contains(line));
        ensure!(lines.clone().next().is_some(), "nothing logged {line:?}");
        let on_console = lines.find(|logged| !logged.contains("fcvm::agent"));
        ensure!(
            on_console.is_none(),
            "on the serial console: {on_console:?}"
        );
    }

    // A restarted agent does not hold the sockets: the helpers end, and others are started.
    common::wait_for_ready_sessions_from(log, from)?;
    let (waited, _) = common::ready_sessions(log);
    // Everything logged so far is about the sessions of the agent that is about to go.
    from = common::SessionsFrom {
        offset: std::fs::read_to_string(log)?.len(),
        ended: 0,
    };
    let restart = run(
        pid,
        &["--vm"],
        &["systemctl", "restart", "--no-block", "fc-agent"],
    )?;
    let deadline = Instant::now() + Duration::from_secs(120);
    while common::ready_sessions(log).0 == waited {
        ensure!(
            Instant::now() < deadline,
            "no session after the agent restarted: {:?}",
            text(&restart)
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    let helpers = each_helper("echo found");
    // The first command after the restart takes a new session, so count the ones that wait
    // while it runs: the one it was started in has become the command.
    let left = run_ready_from(pid, log, from, &["sh", "-c", &helpers])?;
    let left = text(&left).1.lines().count();
    ensure!(
        left <= common::READY_SESSIONS,
        "{left} helpers wait after the agent restarted"
    );
    Ok(())
}

/// The waiting processes are in the snapshot, and a clone's first command goes to one.
#[tokio::test(flavor = "multi_thread")]
async fn test_ready_exec_after_restore() -> Result<()> {
    let (baseline, clone, snapshot, _) = common::unique_names("ready-restore");
    let args = [
        "podman",
        "run",
        "--name",
        &baseline,
        "--ready-exec",
        common::ALPINE_IMAGE,
        "sleep",
        "infinity",
    ];
    let (_vm, pid, log) = common::spawn_fcvm_with_log_path(&args, &baseline).await?;
    let taken = async {
        common::poll_health_by_pid(pid, 300).await?;
        {
            let log = log.clone();
            tokio::task::spawn_blocking(move || common::wait_for_ready_sessions(&log)).await??;
        }
        common::create_snapshot_by_pid(pid, &snapshot).await?;
        // The source goes on using the session it was snapshotted with.
        let source = tokio::task::spawn_blocking(move || run_ready(pid, &log, &["echo", "source"]));
        let source = source.await??;
        ensure!(text(&source).1 == "source\n", "{:?}", text(&source));
        anyhow::Ok(())
    }
    .await;
    common::kill_process(pid).await;
    taken?;

    let args = ["snapshot", "run", "--snapshot", &snapshot, "--name", &clone];
    let (_vm, pid, log) = common::spawn_fcvm_with_log_path(&args, &clone).await?;
    let first = async {
        common::poll_health_by_pid(pid, 300).await?;
        let helpers = ["pgrep", "-c", "-x", "fcvm-ready"];
        let helpers = tokio::task::spawn_blocking(move || run(pid, &["--vm"], &helpers)).await??;
        ensure!(
            text(&helpers).1.trim() == common::READY_SESSIONS.to_string(),
            "sessions in the clone before its first command: {:?}",
            text(&helpers)
        );
        let output =
            tokio::task::spawn_blocking(move || run(pid, &[], &["echo", "clone"])).await??;
        ensure!(text(&output).1 == "clone\n", "{:?}", text(&output));
        // A session started after the restore would have said it waits before it ran one.
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            let said = std::fs::read_to_string(&log)?;
            if let Some(ran) = said.find(RAN) {
                ensure!(
                    !said[..ran].contains("[fc-agent] ready session: waiting"),
                    "the clone started a session before its first command: {}",
                    log.display()
                );
                return Ok(());
            }
            ensure!(
                Instant::now() < deadline,
                "the clone's first command did not go to a ready session: {}",
                log.display()
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
    .await;
    common::kill_process(pid).await;
    first
}
