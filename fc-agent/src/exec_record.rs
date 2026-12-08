//! The `fcvm exec` commands an agent is running, recorded so that the agent systemd starts
//! after this one dies can end them (#2305).
//!
//! An exec session kills its command's process group when the host's connection goes away
//! (`SessionSpec::kill_on_disconnect`). An agent that dies closes every connection, and the
//! host takes each command for ended, but with the unit's `KillMode=process` the commands
//! run on: nothing is left to kill them. So the command's child records itself, between
//! fork and exec, as `<dir>/<pid>.<start time>` (field 22 of its `/proc/<pid>/stat`), the
//! session removes the record once it has reaped the command, and an agent that starts
//! ends every command a record names ([`end_recorded_sessions`]) before it opens exec.
//!
//! The record is written by the child before it execs, so no command runs unrecorded: an
//! agent that dies between the fork and the exec leaves a record or a child that never
//! runs the command. The start time tells a recorded process from a later one that got its
//! PID. The ending signals through a pidfd it opened before that check, and the group by
//! the pidfd too (`PIDFD_SIGNAL_PROCESS_GROUP`), never by number: a number can be taken by
//! another process once the last one using it is reaped, and a pidfd cannot.
//!
//! Detached commands are not recorded (they are meant to outlive the session), nor those
//! whose own protocol covers an agent's death (`exec_proto::outlives_its_agent`).

use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

/// Where the agent records the commands of its exec sessions. In /run, a tmpfs.
pub const DIR: &str = "/run/fcvm/exec-sessions";

/// Make `cmd`'s child record itself in `dir` before it execs. A child that cannot fails
/// its spawn: an unrecorded command would outlive an agent that died.
pub fn record_in_child(cmd: &mut tokio::process::Command, dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let dir = dir.as_os_str().as_bytes().to_vec();
    // SAFETY: the closure makes only getpid, open, read, write and close system calls, on
    // memory that was allocated before the fork.
    unsafe {
        cmd.pre_exec(move || write_record(&dir));
    }
    Ok(())
}

/// The record of the process `pid`, read while it cannot have been reaped.
pub fn record_of(dir: &Path, pid: u32) -> Option<PathBuf> {
    let stat = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
    let start = start_time(&stat)?;
    Some(dir.join(format!("{pid}.{start}")))
}

/// Field 22 of a `/proc/<pid>/stat` line: the process's start time in clock ticks since
/// boot. The command name in field 2 can hold spaces and parentheses, so the fields are
/// counted from the last `)`.
fn start_time(stat: &[u8]) -> Option<u64> {
    let close = stat.iter().rposition(|&b| b == b')')?;
    // After ") " field 3 begins; field 22 is the 20th from there.
    let mut field = 2;
    let mut value: Option<u64> = None;
    for &b in &stat[close + 1..] {
        if b == b' ' {
            if field == 22 && value.is_some() {
                return value;
            }
            field += 1;
            continue;
        }
        if field == 22 {
            if !b.is_ascii_digit() {
                return None;
            }
            value = Some(
                value
                    .unwrap_or(0)
                    .checked_mul(10)?
                    .checked_add(u64::from(b - b'0'))?,
            );
        }
    }
    if field == 22 {
        value
    } else {
        None
    }
}

/// Append the decimal digits of `n` to `buf` at `at`. Returns the new length.
fn push_decimal(buf: &mut [u8], mut at: usize, n: u64) -> Option<usize> {
    let mut digits = [0u8; 20];
    let mut count = 0;
    let mut n = n;
    loop {
        digits[count] = b'0' + (n % 10) as u8;
        count += 1;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    for &digit in digits[..count].iter().rev() {
        *buf.get_mut(at)? = digit;
        at += 1;
    }
    Some(at)
}

/// In the child, between fork and exec: write `<dir>/<pid>.<start time>`. Allocates
/// nothing.
fn write_record(dir: &[u8]) -> std::io::Result<()> {
    let invalid = || std::io::Error::from(std::io::ErrorKind::InvalidData);
    let mut stat = [0u8; 1024];
    // SAFETY: a NUL-terminated path, a buffer of the length passed, and a descriptor this
    // function opened.
    let read = unsafe {
        let fd = libc::open(
            c"/proc/self/stat".as_ptr(),
            libc::O_RDONLY | libc::O_CLOEXEC,
        );
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let read = libc::read(fd, stat.as_mut_ptr().cast(), stat.len());
        let error = std::io::Error::last_os_error();
        libc::close(fd);
        if read <= 0 {
            return Err(error);
        }
        read as usize
    };
    let start = start_time(&stat[..read]).ok_or_else(invalid)?;
    // SAFETY: getpid has no preconditions.
    let pid = unsafe { libc::getpid() } as u64;

    let mut path = [0u8; 512];
    let mut at = dir.len();
    path.get_mut(..at).ok_or_else(invalid)?.copy_from_slice(dir);
    *path.get_mut(at).ok_or_else(invalid)? = b'/';
    at = push_decimal(&mut path, at + 1, pid).ok_or_else(invalid)?;
    *path.get_mut(at).ok_or_else(invalid)? = b'.';
    at = push_decimal(&mut path, at + 1, start).ok_or_else(invalid)?;
    // The NUL: the buffer is zeroed, and one byte must be left for it.
    if at >= path.len() {
        return Err(invalid());
    }
    // SAFETY: `path` is NUL-terminated within its length.
    unsafe {
        let fd = libc::open(
            path.as_ptr().cast(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC | libc::O_CLOEXEC,
            0o600,
        );
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        libc::close(fd);
    }
    Ok(())
}

/// The `(pid, start time)` a record's file name holds.
fn parse_name(name: &std::ffi::OsStr) -> Option<(libc::pid_t, u64)> {
    let (pid, start) = name.to_str()?.split_once('.')?;
    let pid = pid.parse::<libc::pid_t>().ok().filter(|&pid| pid > 0)?;
    Some((pid, start.parse::<u64>().ok()?))
}

/// What a look at a recorded process found.
#[derive(Debug, PartialEq, Eq)]
enum Liveness {
    /// The process that started at the recorded time runs (or is a zombie).
    Runs,
    /// No process has the PID, or another one does.
    Gone,
    /// The look failed for another reason (out of descriptors or memory): the process
    /// may run, so its record is kept.
    Unknown(String),
}

/// Whether the process `pid` is the one that started at `start`.
fn runs(pid: libc::pid_t, start: u64) -> Liveness {
    liveness(std::fs::read(format!("/proc/{pid}/stat")), start)
}

/// [`runs`] on what reading its `/proc/<pid>/stat` returned. Only "no such process" or
/// another start time means gone.
fn liveness(stat: std::io::Result<Vec<u8>>, start: u64) -> Liveness {
    match stat {
        Ok(stat) if start_time(&stat) == Some(start) => Liveness::Runs,
        Ok(_) => Liveness::Gone,
        Err(e)
            if e.kind() == std::io::ErrorKind::NotFound
                || e.raw_os_error() == Some(libc::ESRCH) =>
        {
            Liveness::Gone
        }
        Err(e) => Liveness::Unknown(e.to_string()),
    }
}

/// Remove the records in `dir` whose process is gone. A child that recorded itself and
/// then failed its exec (a command that does not exist) is reaped by the spawn, which
/// never learns its PID, so a failed spawn removes what it left this way.
pub fn remove_stale(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let gone = parse_name(&entry.file_name())
            .is_none_or(|(pid, start)| runs(pid, start) == Liveness::Gone);
        if gone {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// End every command a record in `dir` names that still runs: its process group gets
/// SIGKILL, as a session gives it when the host's connection goes away, and so does the
/// command itself if it left its group. Every record is removed but one whose process could
/// not be looked at, which is kept for the next agent with a warning. Returns how many
/// commands were ended.
///
/// Run by an agent before it opens exec: every record is then a dead agent's, since this
/// agent's own sessions have not started.
pub fn end_recorded_sessions(dir: &Path) -> usize {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return 0,
        Err(e) => {
            eprintln!("[fc-agent] WARNING: listing {dir:?} failed: {e}; the exec commands of an agent that died are left running");
            return 0;
        }
    };
    let mut ended = 0;
    for entry in entries.flatten() {
        if let Some((pid, start)) = parse_name(&entry.file_name()) {
            match end_session(pid, start) {
                Ok(true) => {
                    ended += 1;
                    eprintln!(
                        "[fc-agent] ended exec command {pid}: the agent that ran its session is gone"
                    );
                }
                Ok(false) => {}
                Err(e) => {
                    eprintln!(
                        "[fc-agent] WARNING: exec command {pid} of an agent that died may still \
                         run, and is left: {e}"
                    );
                    continue;
                }
            }
        }
        if let Err(e) = std::fs::remove_file(entry.path()) {
            eprintln!(
                "[fc-agent] WARNING: removing {:?} failed: {e}",
                entry.path()
            );
        }
    }
    ended
}

/// SIGKILL the process group of `pid`, and `pid` itself, if `pid` is still the process
/// that started at `start`: `Ok(true)` when it was, `Ok(false)` when it is gone. Both
/// signals go through a pidfd opened before the check, so neither can reach a process that
/// took the number after the command was reaped.
fn end_session(pid: libc::pid_t, start: u64) -> Result<bool, String> {
    let pidfd = match pidfd_open(pid) {
        Ok(pidfd) => pidfd,
        // ESRCH, and the ENOENT or EINVAL a number now used by a thread or a group gives.
        Err(e) => {
            return match runs(pid, start) {
                Liveness::Gone => Ok(false),
                Liveness::Runs => Err(format!("pidfd_open: {e}")),
                Liveness::Unknown(look) => {
                    Err(format!("pidfd_open: {e}; reading its /proc entry: {look}"))
                }
            }
        }
    };
    match runs(pid, start) {
        Liveness::Runs => {}
        Liveness::Gone => return Ok(false),
        Liveness::Unknown(e) => return Err(format!("reading its /proc entry: {e}")),
    }
    // The group, which the command may have left and its children not, and the command
    // itself, each whatever came of the other. A group with no process left is ESRCH; a
    // kernel older than 6.9 refuses the group's flag (EINVAL).
    let group = pidfd_signal(&pidfd, libc::SIGKILL, PIDFD_SIGNAL_PROCESS_GROUP);
    let own = pidfd_signal(&pidfd, libc::SIGKILL, 0);
    let failed = |what: &str, sent: std::io::Result<()>| match sent {
        Err(e) if e.raw_os_error() != Some(libc::ESRCH) => Some(format!("signalling {what}: {e}")),
        _ => None,
    };
    match (failed("its process group", group), failed("it", own)) {
        (None, None) => Ok(true),
        (Some(e), None) | (None, Some(e)) => Err(e),
        (Some(group), Some(own)) => Err(format!("{group}; {own}")),
    }
}

/// `pidfd_send_signal`'s flag that signals the process group whose leader the pidfd
/// names (Linux 6.9). Not in the libc crate for every target.
const PIDFD_SIGNAL_PROCESS_GROUP: libc::c_uint = 1 << 2;

/// A pidfd of `pid`.
fn pidfd_open(pid: libc::pid_t) -> std::io::Result<std::os::fd::OwnedFd> {
    use std::os::fd::FromRawFd;
    // SAFETY: pidfd_open takes a pid and flags and returns a new fd or -1.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: pidfd_open returned a fresh, owned fd.
    Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd as std::os::fd::RawFd) })
}

/// `pidfd_send_signal(pidfd, signal, NULL, flags)`.
fn pidfd_signal(
    pidfd: &std::os::fd::OwnedFd,
    signal: libc::c_int,
    flags: libc::c_uint,
) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    // SAFETY: a pidfd we own, a signal, a null siginfo (which makes it behave like kill),
    // and flags.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            pidfd.as_raw_fd(),
            signal,
            std::ptr::null::<libc::siginfo_t>(),
            flags,
        )
    };
    if rc < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_start_time_is_field_22_counted_from_the_last_parenthesis() {
        let stat = b"42 (a) b) c) S 1 42 42 0 -1 4194560 100 0 0 0 0 0 0 0 20 0 1 0 98765 1000 10";
        assert_eq!(start_time(stat), Some(98765));
        let own = std::fs::read("/proc/self/stat").unwrap();
        let text = String::from_utf8_lossy(&own);
        let after = &text[text.rfind(')').unwrap() + 2..];
        let field22: u64 = after.split(' ').nth(19).unwrap().parse().unwrap();
        assert_eq!(start_time(&own), Some(field22));
        assert_eq!(start_time(b"42 (a) S 1"), None);
    }

    /// A child records itself before it execs, under its own PID and start time, which is
    /// the name the session computes to remove it.
    #[tokio::test]
    async fn a_command_is_recorded_before_it_runs() {
        let dir = tempfile::tempdir().unwrap();
        let mut cmd = tokio::process::Command::new("sleep");
        cmd.arg("1000").kill_on_drop(true);
        record_in_child(&mut cmd, dir.path()).unwrap();
        let mut child = cmd.spawn().unwrap();
        let pid = child.id().unwrap();
        let record = record_of(dir.path(), pid).unwrap();
        assert!(record.exists(), "{record:?} was not written");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        child.kill().await.unwrap();
    }

    /// A child whose exec fails has recorded itself and is reaped by the spawn: the failed
    /// spawn's sweep removes its record and keeps a running command's.
    #[tokio::test]
    async fn a_failed_spawn_leaves_no_record() {
        let dir = tempfile::tempdir().unwrap();
        let mut running = tokio::process::Command::new("sleep");
        running.arg("1000").kill_on_drop(true);
        record_in_child(&mut running, dir.path()).unwrap();
        let mut running = running.spawn().unwrap();
        let mut missing = tokio::process::Command::new("/nonexistent/command");
        record_in_child(&mut missing, dir.path()).unwrap();
        assert!(missing.spawn().is_err());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
        remove_stale(dir.path());
        let left: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(
            left,
            vec![record_of(dir.path(), running.id().unwrap()).unwrap()]
        );
        running.kill().await.unwrap();
    }

    /// Whether the process `pid` has gone (or is a zombie nobody has reaped yet).
    fn gone(pid: u32) -> bool {
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Err(_) => true,
            Ok(stat) => stat[stat.rfind(')').unwrap() + 2..].starts_with('Z'),
        }
    }

    /// An agent that starts ends the commands its dead predecessor's sessions left
    /// running, with everything in their process groups, as the sessions would have when
    /// the host's connection went away (#2305, case 1). A record whose PID now names a
    /// process that started at another time is not that command's, and its process is left
    /// alone. Every record is removed.
    #[tokio::test]
    async fn the_commands_of_a_dead_agents_sessions_are_ended() {
        let dir = tempfile::tempdir().unwrap();
        let mut cmd = tokio::process::Command::new("sh");
        // A failed assertion drops the children: they must not outlive the test.
        cmd.kill_on_drop(true);
        // A background child in the command's group, which reports its PID.
        cmd.args(["-c", "sleep 1000 & echo $!; wait"])
            .stdout(std::process::Stdio::piped())
            .process_group(0);
        record_in_child(&mut cmd, dir.path()).unwrap();
        let mut command = cmd.spawn().unwrap();
        // The background child too, when an assertion fails first.
        // Through a pidfd, so the group's number cannot have been taken by then.
        struct KillGroup(std::os::fd::OwnedFd);
        impl Drop for KillGroup {
            fn drop(&mut self) {
                let _ = pidfd_signal(&self.0, libc::SIGKILL, PIDFD_SIGNAL_PROCESS_GROUP);
            }
        }
        let _group = KillGroup(pidfd_open(command.id().unwrap() as libc::pid_t).unwrap());
        let mut line = String::new();
        {
            use tokio::io::AsyncBufReadExt;
            let stdout = command.stdout.take().unwrap();
            tokio::io::BufReader::new(stdout)
                .read_line(&mut line)
                .await
                .unwrap();
        }
        let background: u32 = line.trim().parse().unwrap();

        // Another process, recorded under its PID with a start time that is not its own.
        let mut other = tokio::process::Command::new("sleep")
            .arg("1000")
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let other_pid = other.id().unwrap();
        std::fs::write(dir.path().join(format!("{other_pid}.1")), b"").unwrap();

        assert_eq!(end_recorded_sessions(dir.path()), 1);
        let status = command.wait().await.unwrap();
        assert_eq!(
            std::os::unix::process::ExitStatusExt::signal(&status),
            Some(libc::SIGKILL)
        );
        // The background child is the test's grandchild, reaped by init once killed; wait
        // for that event by its pidfd rather than a clock.
        // SAFETY: pidfd_open takes a pid and flags.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, background as libc::pid_t, 0) };
        if fd >= 0 {
            let mut poll = libc::pollfd {
                fd: fd as i32,
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: one pollfd; a hang guard of 120 s.
            unsafe {
                libc::poll(&mut poll, 1, 120_000);
                libc::close(fd as i32);
            }
            assert_ne!(
                poll.revents, 0,
                "the background child of the command still runs"
            );
        }
        assert!(gone(background) || fd < 0);
        assert!(
            !gone(other_pid),
            "a process the record did not name was killed"
        );
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
        other.kill().await.unwrap();
    }

    /// A record is given up only when its process is known to be gone: a look that fails
    /// for another reason, as `/proc` reads do when the agent is out of descriptors (which
    /// is when a spawn fails and [`remove_stale`] runs), keeps it.
    #[test]
    fn a_process_that_cannot_be_looked_at_is_not_taken_for_gone() {
        let own = std::fs::read("/proc/self/stat").unwrap();
        let start = start_time(&own).unwrap();
        assert_eq!(liveness(Ok(own.clone()), start), Liveness::Runs);
        assert_eq!(liveness(Ok(own), start + 1), Liveness::Gone);
        let missing = std::io::Error::from(std::io::ErrorKind::NotFound);
        assert_eq!(liveness(Err(missing), start), Liveness::Gone);
        let emfile = std::io::Error::from_raw_os_error(libc::EMFILE);
        assert!(matches!(liveness(Err(emfile), start), Liveness::Unknown(_)));
    }

    /// The ending signals the command and its group through a pidfd it opened before the
    /// start-time check, never by number: a number is free for another process once the
    /// last one using it is reaped, a pidfd is not.
    #[test]
    fn a_command_is_signalled_through_its_pidfd_never_by_its_number() {
        let body = include_str!("exec_record.rs");
        let code = &body[..body.find("#[cfg(test)]\nmod tests {").unwrap()];
        assert!(!code.contains("libc::kill("), "a signal is sent by number");
        let end = &code[code.find("fn end_session(").unwrap()..];
        let end = &end[..end.find("\n}\n").unwrap()];
        let opened = end.find("pidfd_open(pid)").unwrap();
        assert!(opened < end.find("runs(pid, start)").unwrap());
        let group = end
            .find("pidfd_signal(&pidfd, libc::SIGKILL, PIDFD_SIGNAL_PROCESS_GROUP)")
            .expect("the group is not signalled through the pidfd");
        let own = end
            .find("pidfd_signal(&pidfd, libc::SIGKILL, 0)")
            .expect("the command is not signalled through the pidfd");
        let (first, second) = (group.min(own), group.max(own));
        assert!(
            !end[first..second].contains("return") && !end[first..second].contains('?'),
            "a failed signal stops the other from being sent"
        );
        // A pidfd_open that fails asks whether the process is gone, whatever the error.
        let failed_open = &end[end.find("pidfd_open(pid)").unwrap()
            ..end
                .find("runs(pid, start) {\n        Liveness::Runs")
                .expect("no check of the process after its pidfd is open")];
        assert!(
            failed_open.contains("runs(pid, start)"),
            "a failed pidfd_open is not looked into"
        );
    }

    /// The agent ends its predecessor's commands before any exec server of its own opens,
    /// so every record it finds is a dead agent's.
    #[test]
    fn an_agent_ends_recorded_commands_before_it_opens_exec() {
        let agent = include_str!("agent.rs");
        let run = &agent[agent.find("pub async fn run() -> Result<()> {").unwrap()..];
        let ended = run
            .find("crate::exec_record::end_recorded_sessions(")
            .expect("the agent does not end its predecessor's exec commands");
        for opens in [
            "start_exec_server(",
            "exec::serve_only_the_boundary_resume();",
            "return take_over(",
        ] {
            assert!(
                ended < run.find(opens).unwrap(),
                "the commands are ended after {opens}"
            );
        }
    }
}
