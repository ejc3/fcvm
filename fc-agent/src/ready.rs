//! The ready exec session (`--ready-exec`): a `crun exec` that was started before there is
//! a command for it, so that a plain container command does not pay for starting one.
//!
//! The process crun starts is `fcvm-ready` (`helper/fcvm_ready.rs`), from the container's
//! own exec process, so it is what any exec of the container is. It waits for one command
//! and execs it, with crun as its parent, whose exit status is then the command's.
//!
//! [`KEEP`] sessions wait. They are started when the container runs, and another each time
//! one is taken. A command that finds none waiting runs as it does without the mode. They
//! are also in every snapshot of the VM, so a clone's first commands find them.
//!
//! A command is sent to a session at most once. It runs some other way afterwards only
//! when the session says that nothing of it has run.
//!
//! An agent that dies closes the session's socket, and the helper ends at the end of file.

use std::collections::VecDeque;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use exec_proto::ExecRequest;
use tokio::io::unix::AsyncFd;
use tokio::io::{AsyncReadExt, Interest};

#[path = "../helper/fcvm_ready.rs"]
#[allow(clippy::module_inception)]
pub(crate) mod helper;

/// The helper's static binary (`build.rs`).
const HELPER: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/fcvm-ready"));

/// How long crun is given to start a session before it is given up.
const PARK_LIMIT: Duration = Duration::from_secs(30);

/// How many sessions wait. Two, because a session takes longer to start than a short
/// command to run: with one, the second of two commands back to back found none. A clone
/// shares the memory of the ones in its snapshot, so the second costs it next to none.
const KEEP: usize = 2;

/// Starts `crun exec`: $1 is crun's log, $2 its state root, $3 the process file and $4 the
/// container. The shell is given the helper's socket as stdin and the helper's binary as
/// stdout, and moves them to the descriptors crun preserves.
const PARK_SCRIPT: &str = r#"exec crun --log "$1" --log-level error --root "$2" exec --preserve-fds 2 --process "$3" "$4" 3<&0 4<&1 </dev/null >/dev/null"#;

/// A session waiting for its command.
struct Parked {
    /// `crun exec`, the helper's parent.
    child: tokio::process::Child,
    socket: OwnedFd,
    /// The container it runs in.
    id: String,
    /// The directory of the container's exec process.
    cwd: String,
    /// Its user and group.
    user: (u32, u32),
}

impl Parked {
    /// Whether the helper still waits: crun has not ended and nothing, an end of file
    /// included, is to be read from it. Does not block.
    fn alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None)) && !readable(self.socket.as_raw_fd())
    }
}

fn readable(fd: RawFd) -> bool {
    let mut poll = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one pollfd, and a zero timeout.
    unsafe { libc::poll(&mut poll, 1, 0) != 0 }
}

/// The sessions of this VM's container.
struct Sessions {
    /// Those that wait for a command, the oldest first.
    waiting: VecDeque<Parked>,
    /// Whether a call of [`prepare`] is starting more.
    starting: bool,
}

static ENABLED: AtomicBool = AtomicBool::new(false);
static SESSIONS: Mutex<Sessions> = Mutex::new(Sessions {
    waiting: VecDeque::new(),
    starting: false,
});

fn sessions() -> std::sync::MutexGuard<'static, Sessions> {
    SESSIONS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Turn the mode on for this boot.
pub fn enable() {
    ENABLED.store(true, Ordering::Release);
}

pub fn enabled() -> bool {
    ENABLED.load(Ordering::Acquire)
}

/// Start sessions, one after another, until [`KEEP`] wait. Returns when they do, or when
/// one could not be started; at once when a call before this one is still at it.
pub async fn prepare() {
    {
        let mut held = sessions();
        if !enabled() || held.starting || held.waiting.len() >= KEEP {
            return;
        }
        held.starting = true;
    }
    loop {
        let parked = park().await;
        let mut held = sessions();
        match parked {
            Ok(parked) => {
                crate::console::line_for_host(format_args!(
                    "[fc-agent] ready session: waiting for a command"
                ));
                held.waiting.push_back(parked);
                if held.waiting.len() < KEEP {
                    continue;
                }
            }
            Err(e) => eprintln!("[fc-agent] ready session: could not start one: {e:#}"),
        }
        held.starting = false;
        return;
    }
}

pub fn prepare_in_background() {
    tokio::spawn(prepare());
}

async fn park() -> Result<Parked> {
    anyhow::ensure!(
        crate::container::podman_cmd_prefix().is_empty(),
        "the container is another user's"
    );
    let (runtime, id) = crate::healthcheck::container_id().await?;
    let process = crate::snapshot_network::write_session_process(
        runtime,
        &id,
        &[format!("/proc/self/fd/{}", helper::EXE_FD)],
        None,
        &[],
        "ready.json",
    )
    .await?;
    let log = process.with_extension("log");
    let _ = std::fs::remove_file(&log);
    let parked = park_in(&runtime.crun_root, &id, &process, &log).await;
    // crun has read the file once the helper runs.
    let _ = std::fs::remove_file(&process);
    let _ = std::fs::remove_file(&log);
    parked
}

async fn park_in(
    crun_root: &std::path::Path,
    id: &str,
    process: &std::path::Path,
    log: &std::path::Path,
) -> Result<Parked> {
    let written: serde_json::Value = serde_json::from_slice(&std::fs::read(process)?)?;
    let cwd = written["cwd"].as_str().unwrap_or("/").to_string();
    let number = |id: &serde_json::Value| u32::try_from(id.as_u64().unwrap_or(0));
    let user = (
        number(&written["user"]["uid"])?,
        number(&written["user"]["gid"])?,
    );
    let (socket, theirs) = socket_pair()?;
    let mut command = tokio::process::Command::new("sh");
    command
        .args(["-c", PARK_SCRIPT, "sh"])
        .arg(log)
        .arg(crun_root)
        .arg(process)
        .arg(id)
        .stdin(Stdio::from(theirs))
        .stdout(Stdio::from(helper_fd()?.try_clone()?))
        .stderr(Stdio::null())
        .process_group(0);
    let mut child = command.spawn().context("starting crun exec")?;
    // The command holds this process's copy of the helper's end.
    drop(command);
    let first = tokio::time::timeout(PARK_LIMIT, receive(&socket)).await;
    if !matches!(&first, Ok(Ok(message)) if message.as_slice() == [helper::READY]) {
        let _ = child.start_kill();
        let status = child.wait().await;
        bail!(
            "crun exec did not start the helper ({status:?}): {}",
            std::fs::read_to_string(log).unwrap_or_default().trim()
        );
    }
    Ok(Parked {
        child,
        socket,
        id: id.to_string(),
        cwd,
        user,
    })
}

/// What became of a command offered to a waiting session.
pub enum Claim {
    /// The session runs it.
    Started(Box<crate::tty::Spawned>),
    /// Nothing of it has run: run it as without the mode.
    AsUsual,
    /// It was sent and whether it ran is not known. Nothing may run it again.
    Lost(String),
}

/// Offer `request`, a plain container command, to a waiting session. `id` is the
/// container the command goes to, if crun may run it at all, and `env` what its
/// environment gets on top of the container's. Never waits for a session to be started.
pub async fn claim(request: &ExecRequest, id: Option<&str>, env: &[String]) -> Claim {
    let Some(mut parked) = take(request, id) else {
        return Claim::AsUsual;
    };
    let cwd = request.workdir.as_deref().unwrap_or(&parked.cwd);
    let Some(payload) = helper::payload(cwd, &request.command, env) else {
        return Claim::AsUsual;
    };
    let started = start(&parked.socket, &payload, request.interactive, parked.user).await;
    let claim = match started {
        Ok(Start::Running { stdin, outputs }) => match spawned(parked.child, stdin, outputs) {
            Ok(spawned) => {
                crate::console::line_for_host(format_args!(
                    "[fc-agent] exec: the ready session runs the command"
                ));
                Claim::Started(Box::new(spawned))
            }
            Err(e) => Claim::Lost(format!("its output could not be read: {e}")),
        },
        Ok(Start::Refused { step, errno }) => {
            crate::console::line_for_host(format_args!(
                "[fc-agent] exec: the ready session could not start the command (step {step}, \
                 {}); running it as usual",
                std::io::Error::from_raw_os_error(errno)
            ));
            let _ = parked.child.wait().await;
            Claim::AsUsual
        }
        Ok(Start::Unsent(e)) => {
            eprintln!(
                "[fc-agent] exec: the ready session took no command ({e}); running it as usual"
            );
            Claim::AsUsual
        }
        Ok(Start::Lost) => Claim::Lost("it ended without saying".to_string()),
        Err(e) => {
            eprintln!("[fc-agent] exec: preparing the command failed ({e}); running it as usual");
            Claim::AsUsual
        }
    };
    prepare_in_background();
    claim
}

/// The oldest waiting session that can take `request`, when there is one. Starts more when
/// there is none.
fn take(request: &ExecRequest, id: Option<&str>) -> Option<Parked> {
    // Without an id crun may not run the command in the container now, and crun refuses a
    // relative directory; the usual path does what is right. The sessions keep waiting.
    let relative = |dir: &String| !dir.starts_with('/');
    if request.workdir.as_ref().is_some_and(relative) {
        return None;
    }
    let id = id?;
    let mut why = "none is waiting";
    {
        let mut held = sessions();
        while let Some(mut parked) = held.waiting.pop_front() {
            if parked.id != id {
                why = "it is in another container";
            } else if !parked.alive() {
                why = "the one that waited has ended";
            } else {
                return Some(parked);
            }
        }
        if held.starting {
            why = "one is being started";
        }
    }
    crate::console::line_for_host(format_args!(
        "[fc-agent] exec: no ready session ({why}); running it as usual"
    ));
    prepare_in_background();
    None
}

/// How the helper answered a command.
enum Start {
    Running {
        /// Our end of the command's stdin, with -i.
        stdin: Option<OwnedFd>,
        /// Our ends of its stdout and stderr.
        outputs: [OwnedFd; 2],
    },
    /// The helper failed before the command ran.
    Refused { step: u8, errno: i32 },
    /// The message did not leave: nothing has run.
    Unsent(nix::Error),
    /// The helper took the message and ended without a word.
    Lost,
}

/// Send the command in `payload` to the helper on `socket` and read what it says. An error
/// is one from before anything was sent.
async fn start(
    socket: &OwnedFd,
    payload: &[u8],
    interactive: bool,
    (uid, gid): (u32, u32),
) -> std::io::Result<Start> {
    let payload = memfd(c"fcvm-ready-command", payload, libc::MFD_CLOEXEC)?;
    let pipe = || nix::unistd::pipe2(nix::fcntl::OFlag::O_CLOEXEC).map_err(std::io::Error::from);
    let stdin = interactive.then(pipe).transpose()?;
    let (stdout_ours, stdout_theirs) = pipe()?;
    let (stderr_ours, stderr_theirs) = pipe()?;
    let (status_ours, status_theirs) = pipe()?;
    let mut status = tokio::process::ChildStdout::from_std(status_ours.into())?;
    // As `crun exec` does with a command's pipes, so that the command's user may open
    // them again, as /dev/stdout.
    let ends = stdin.as_ref().map(|(theirs, _)| theirs);
    for end in ends.into_iter().chain([&stdout_theirs, &stderr_theirs]) {
        std::os::unix::fs::fchown(end, Some(uid), Some(gid))?;
    }
    let mut fds = vec![payload.as_raw_fd(), status_theirs.as_raw_fd()];
    fds.extend(stdin.as_ref().map(|(theirs, _)| theirs.as_raw_fd()));
    fds.extend([stdout_theirs.as_raw_fd(), stderr_theirs.as_raw_fd()]);
    let flag = [if interactive {
        helper::WITH_STDIN
    } else {
        helper::NO_STDIN
    }];
    let sent = nix::sys::socket::sendmsg::<()>(
        socket.as_raw_fd(),
        &[std::io::IoSlice::new(&flag)],
        &[nix::sys::socket::ControlMessage::ScmRights(&fds)],
        nix::sys::socket::MsgFlags::MSG_NOSIGNAL,
        None,
    );
    if let Err(e) = sent {
        return Ok(Start::Unsent(e));
    }
    crate::console::line_for_host(format_args!(
        "[fc-agent] exec: sent a command to the ready session"
    ));
    // The command's ends are the helper's now.
    let stdin = stdin.map(|(_, ours)| ours);
    drop((stdout_theirs, stderr_theirs, status_theirs));

    let mut said = Vec::new();
    // A read that fails says as little as an end of file with nothing before it.
    if status.read_to_end(&mut said).await.is_err() {
        return Ok(Start::Lost);
    }
    Ok(match said.as_slice() {
        [helper::EXECUTING] => Start::Running {
            stdin,
            outputs: [stdout_ours, stderr_ours],
        },
        [helper::FAILED, step, errno @ ..]
        | [helper::EXECUTING, helper::FAILED, step, errno @ ..] => {
            let errno = errno.try_into().map(i32::from_le_bytes).unwrap_or(0);
            Start::Refused { step: *step, errno }
        }
        _ => Start::Lost,
    })
}

/// The session as `tty::run_session` runs one.
fn spawned(
    child: tokio::process::Child,
    stdin: Option<OwnedFd>,
    [stdout, stderr]: [OwnedFd; 2],
) -> std::io::Result<crate::tty::Spawned> {
    use tokio::process::{ChildStderr, ChildStdin, ChildStdout};
    crate::tty::Spawned::of_pipes(
        child,
        stdin
            .map(|fd| ChildStdin::from_std(std::process::ChildStdin::from(fd)))
            .transpose()?,
        ChildStdout::from_std(std::process::ChildStdout::from(stdout))?,
        ChildStderr::from_std(std::process::ChildStderr::from(stderr))?,
    )
}

/// A seqpacket pair: ours nonblocking, the helper's blocking, both close-on-exec.
fn socket_pair() -> std::io::Result<(OwnedFd, OwnedFd)> {
    use nix::sys::socket::{socketpair, AddressFamily, SockFlag, SockType};
    let (ours, theirs) = socketpair(
        AddressFamily::Unix,
        SockType::SeqPacket,
        None,
        SockFlag::SOCK_CLOEXEC,
    )?;
    nix::fcntl::fcntl(
        &ours,
        nix::fcntl::FcntlArg::F_SETFL(nix::fcntl::OFlag::O_NONBLOCK),
    )?;
    Ok((ours, theirs))
}

/// The next datagram from the helper; empty at the end of file.
async fn receive(socket: &OwnedFd) -> std::io::Result<Vec<u8>> {
    // SAFETY: the borrow of the descriptor outlives the registration.
    let socket = unsafe { AsyncFd::register_with_interest(socket.as_fd(), Interest::READABLE) }?;
    let mut buf = [0u8; 16];
    loop {
        let mut ready = socket.readable().await?;
        let read = ready.try_io(|fd| {
            // SAFETY: the buffer is valid for its length.
            let n = unsafe {
                libc::recv(
                    fd.get_ref().as_raw_fd(),
                    buf.as_mut_ptr().cast(),
                    buf.len(),
                    0,
                )
            };
            usize::try_from(n).map_err(|_| std::io::Error::last_os_error())
        });
        if let Ok(read) = read {
            return Ok(buf[..read?].to_vec());
        }
    }
}

/// A memfd holding `bytes`.
fn memfd(name: &std::ffi::CStr, bytes: &[u8], flags: libc::c_uint) -> std::io::Result<OwnedFd> {
    use std::io::Write;
    // SAFETY: a NUL-terminated name.
    let fd = unsafe { libc::memfd_create(name.as_ptr(), flags) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: a new descriptor nothing else owns.
    let mut file = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(fd) });
    file.write_all(bytes)?;
    Ok(file.into())
}

/// The helper's binary in a memfd sealed against every change, open for reading only: the
/// container gets a descriptor to it, and nothing in the container may change what a later
/// session executes (the shape of CVE-2019-5736).
fn sealed_helper(bytes: &[u8]) -> std::io::Result<OwnedFd> {
    let flags = libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING;
    // A kernel before 6.3 has no MFD_EXEC, and makes every memfd executable.
    let memfd = match memfd(c"fcvm-ready", bytes, flags | libc::MFD_EXEC) {
        Err(e) if e.raw_os_error() == Some(libc::EINVAL) => memfd(c"fcvm-ready", bytes, flags)?,
        made => made?,
    };
    let seals = libc::F_SEAL_WRITE | libc::F_SEAL_GROW | libc::F_SEAL_SHRINK | libc::F_SEAL_SEAL;
    // SAFETY: fcntl with an integer argument.
    if unsafe { libc::fcntl(memfd.as_raw_fd(), libc::F_ADD_SEALS, seals) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(std::fs::File::open(format!("/proc/self/fd/{}", memfd.as_raw_fd()))?.into())
}

fn helper_fd() -> std::io::Result<&'static OwnedFd> {
    static FD: OnceLock<OwnedFd> = OnceLock::new();
    if let Some(fd) = FD.get() {
        return Ok(fd);
    }
    let made = sealed_helper(HELPER)?;
    Ok(FD.get_or_init(|| made))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    /// A helper waiting, started as crun would start it but with no container.
    async fn waiting() -> (tokio::process::Child, OwnedFd) {
        let (socket, theirs) = socket_pair().unwrap();
        let mut command = tokio::process::Command::new("sh");
        // SIGHUP and SIGUSR1 ignored, which the command must not inherit. The shell stays
        // the helper's parent and holds the socket's other end, as `crun exec` does with a
        // preserved descriptor.
        command
            .args([
                "-c",
                "trap '' HUP USR1; exec 3<&0 4<&1 </dev/null >/dev/null; /proc/self/fd/4; exit $?",
            ])
            .env_clear()
            .envs([("PATH", "/usr/bin:/bin"), ("KEPT", "own"), ("OVER", "own")])
            .stdin(Stdio::from(theirs))
            .stdout(Stdio::from(helper_fd().unwrap().try_clone().unwrap()))
            .kill_on_drop(true);
        // Signal 32, which the C library keeps for itself, ignored too: only the system call
        // can set it. SAFETY: a system call on a `struct sigaction` of SIG_IGN.
        unsafe {
            command.pre_exec(|| {
                let ignore = [libc::SIG_IGN as u64, 0, 0, 0];
                let set = libc::syscall(
                    libc::SYS_rt_sigaction,
                    32i64,
                    ignore.as_ptr(),
                    std::ptr::null_mut::<u64>(),
                    8usize,
                );
                (set == 0)
                    .then_some(())
                    .ok_or_else(std::io::Error::last_os_error)
            });
        }
        let child = command.spawn().unwrap();
        drop(command);
        assert_eq!(receive(&socket).await.unwrap(), [helper::READY]);
        (child, socket)
    }

    /// The user a test's command runs as, and so the owner of its pipes.
    fn me() -> (u32, u32) {
        (
            nix::unistd::getuid().as_raw(),
            nix::unistd::getgid().as_raw(),
        )
    }

    fn strings(texts: &[&str]) -> Vec<String> {
        texts.iter().map(|text| text.to_string()).collect()
    }

    /// What one command in a waiting helper gave: its exit status, stdout and stderr, or
    /// what the helper said it could not do.
    async fn run(
        cwd: &str,
        argv: &[&str],
        env: &[&str],
        stdin: Option<&[u8]>,
    ) -> Result<(Option<i32>, String, String), (u8, i32)> {
        let (mut child, socket) = waiting().await;
        let payload = helper::payload(cwd, &strings(argv), &strings(env)).unwrap();
        let started = start(&socket, &payload, stdin.is_some(), me());
        let started = tokio::time::timeout(Duration::from_secs(120), started)
            .await
            .expect("the helper's exec was never seen");
        match started.unwrap() {
            Start::Running {
                stdin: to,
                outputs: [stdout, stderr],
            } => {
                if let (Some(to), Some(bytes)) = (to, stdin) {
                    std::fs::File::from(to).write_all(bytes).unwrap();
                }
                let read = |fd: OwnedFd| -> String {
                    let mut text = String::new();
                    std::fs::File::from(fd).read_to_string(&mut text).unwrap();
                    text
                };
                // Both at once: either may fill its pipe.
                let stderr = std::thread::spawn(move || read(stderr));
                let stdout = read(stdout);
                let stderr = stderr.join().unwrap();
                let status = child.wait().await.unwrap();
                Ok((status.code(), stdout, stderr))
            }
            Start::Refused { step, errno } => {
                assert_eq!(child.wait().await.unwrap().code(), Some(127));
                Err((step, errno))
            }
            Start::Unsent(e) => panic!("the command did not leave: {e}"),
            Start::Lost => panic!("the helper said nothing"),
        }
    }

    #[tokio::test]
    async fn the_helper_runs_the_command_it_is_given() {
        let script = "pwd; echo $KEPT $OVER $NEW; cat; echo err >&2; exit 3";
        let ran = run(
            "/usr",
            &["sh", "-c", script, "a b"],
            &["OVER=theirs", "NEW=a=b"],
            Some(b"input\n"),
        )
        .await;
        assert_eq!(
            ran,
            Ok((
                Some(3),
                "/usr\nown theirs a=b\ninput\n".to_string(),
                "err\n".to_string()
            ))
        );
        // Without -i, stdin is at its end.
        let ran = run("/", &["cat"], &[], None).await;
        assert_eq!(ran, Ok((Some(0), String::new(), String::new())));
        // More output than a pipe holds: the command runs before the agent reads any.
        let ran = run("/", &["head", "-c", "1048576", "/dev/zero"], &[], None).await;
        assert_eq!(ran.unwrap().1.len(), 1 << 20);
        // Larger than a datagram.
        let long = "x".repeat(100_000);
        let ran = run("/", &["printf", "%s", &long, &long], &[], None).await;
        assert_eq!(ran.unwrap().1.len(), 200_000);
    }

    #[tokio::test]
    async fn the_command_has_default_signals_and_only_its_stdio() {
        let ran = run(
            "/",
            &["grep", "-E", "^Sig(Ign|Blk)", "/proc/self/status"],
            &[],
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            ran.1,
            "SigBlk:\t0000000000000000\nSigIgn:\t0000000000000000\n"
        );
        // ls's own descriptor of the directory is 3, the socket's number: it is free.
        let ran = run("/", &["ls", "/proc/self/fd"], &[], None).await.unwrap();
        assert_eq!(ran.1, "0\n1\n2\n3\n");
    }

    #[tokio::test]
    async fn the_helper_says_what_it_could_not_do() {
        use helper::Step;
        let refused = |step: Step, errno| Err((step as u8, errno));
        let ran = run("/no/such/dir", &["true"], &[], None).await;
        assert_eq!(ran, refused(Step::Chdir, libc::ENOENT));
        let ran = run("/", &["no-such-program"], &[], None).await;
        assert_eq!(ran, refused(Step::Exec, libc::ENOENT));
        let ran = run("/", &["/etc/passwd"], &[], None).await;
        assert_eq!(ran, refused(Step::Exec, libc::EACCES));
        // The PATH searched is the command's.
        let ran = run("/", &["true"], &["PATH=/nowhere"], None).await;
        assert_eq!(ran, refused(Step::Exec, libc::ENOENT));
    }

    #[tokio::test]
    async fn a_waiting_helper_is_closed_to_its_user_and_ends_with_its_socket() {
        use std::os::unix::fs::MetadataExt;
        let (mut child, socket) = waiting().await;
        let parent = child.id().unwrap();
        let children = format!("/proc/{parent}/task/{parent}/children");
        let pid = std::fs::read_to_string(children).unwrap();
        let pid = pid.trim();
        let name = std::fs::read_to_string(format!("/proc/{pid}/comm")).unwrap();
        assert_eq!(name, "fcvm-ready\n");
        // A process that is not dumpable has its /proc entries owned by root.
        let owner = std::fs::metadata(format!("/proc/{pid}/fd")).unwrap().uid();
        assert_eq!(owner, 0, "the waiting helper is dumpable");
        drop(socket);
        let status = tokio::time::timeout(Duration::from_secs(120), child.wait())
            .await
            .expect("the helper did not end with its socket")
            .unwrap();
        assert_eq!(status.code(), Some(0));
    }

    #[test]
    fn nothing_can_change_the_helpers_binary() {
        let path = format!("/proc/self/fd/{}", helper_fd().unwrap().as_raw_fd());
        assert_eq!(std::fs::read(&path).unwrap(), HELPER);
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .expect("a memfd opens for writing");
        let refused = |result: std::io::Result<()>| {
            assert_eq!(result.unwrap_err().raw_os_error(), Some(libc::EPERM));
        };
        refused(file.write_all(b"x"));
        refused(file.set_len(0));
        refused(file.set_len(HELPER.len() as u64 + 1));
        // The descriptor the container gets is read-only besides.
        // SAFETY: F_GETFL takes no argument.
        let flags = unsafe { libc::fcntl(helper_fd().unwrap().as_raw_fd(), libc::F_GETFL) };
        assert_eq!(flags & libc::O_ACCMODE, libc::O_RDONLY);
    }

    /// What `start` makes of a helper that answers `replies` and goes.
    async fn answered(replies: &[&[u8]]) -> Start {
        let (socket, theirs) = socket_pair().unwrap();
        let replies: Vec<Vec<u8>> = replies.iter().map(|reply| reply.to_vec()).collect();
        let helper = std::thread::spawn(move || {
            let mut message = [0u8; 8];
            let mut iov = [std::io::IoSliceMut::new(&mut message)];
            let mut space = nix::cmsg_space!([RawFd; 5]);
            let received = nix::sys::socket::recvmsg::<()>(
                theirs.as_raw_fd(),
                &mut iov,
                Some(&mut space),
                nix::sys::socket::MsgFlags::empty(),
            )
            .unwrap();
            let fds: Vec<OwnedFd> = received
                .cmsgs()
                .unwrap()
                .flat_map(|cmsg| match cmsg {
                    nix::sys::socket::ControlMessageOwned::ScmRights(fds) => fds,
                    _ => Vec::new(),
                })
                // SAFETY: descriptors the message carried, owned here.
                .map(|fd| unsafe { OwnedFd::from_raw_fd(fd) })
                .collect();
            for reply in replies {
                nix::unistd::write(&fds[1], &reply).unwrap();
            }
        });
        let answer = start(&socket, b"", false, me()).await.unwrap();
        helper.join().unwrap();
        answer
    }

    /// The command runs some other way only after a helper says nothing of it ran.
    #[tokio::test]
    async fn only_a_helper_that_says_so_has_not_run_the_command() {
        use helper::{EXECUTING, FAILED};
        let failed: &[u8] = &[FAILED, 3, 2, 0, 0, 0];
        for replies in [&[failed][..], &[&[EXECUTING][..], failed]] {
            assert!(matches!(
                answered(replies).await,
                Start::Refused { step: 3, errno: 2 }
            ));
        }
        assert!(matches!(
            answered(&[&[EXECUTING]]).await,
            Start::Running { .. }
        ));
        assert!(matches!(answered(&[]).await, Start::Lost));
        assert!(matches!(answered(&[b"?"]).await, Start::Lost));
    }

    /// A command never waits for a session being started, and one whose helper is gone is
    /// not used.
    #[tokio::test]
    async fn a_command_takes_only_a_session_that_is_waiting() {
        let request = ExecRequest {
            command: strings(&["true"]),
            in_container: true,
            ..Default::default()
        };
        sessions().starting = true;
        assert!(take(&request, Some("a")).is_none());
        sessions().starting = false;

        let parked = |(child, socket), cwd: &str| Parked {
            child,
            socket,
            id: "a".to_string(),
            cwd: cwd.to_string(),
            user: me(),
        };
        let wait = |parked: Parked| sessions().waiting.push_back(parked);
        let waiting_now = || sessions().waiting.len();
        // Two commands back to back each take one, the oldest first.
        wait(parked(waiting().await, "/first"));
        wait(parked(waiting().await, "/second"));
        assert_eq!(take(&request, Some("a")).unwrap().cwd, "/first");
        assert_eq!(take(&request, Some("a")).unwrap().cwd, "/second");
        assert!(take(&request, Some("a")).is_none());
        // Those of another container are given up.
        wait(parked(waiting().await, "/"));
        wait(parked(waiting().await, "/"));
        assert!(take(&request, Some("b")).is_none());
        assert_eq!(waiting_now(), 0);
        // One whose helper is dead is passed over.
        let (mut child, socket) = waiting().await;
        child.start_kill().unwrap();
        child.wait().await.unwrap();
        wait(parked((child, socket), "/dead"));
        wait(parked(waiting().await, "/alive"));
        assert_eq!(take(&request, Some("a")).unwrap().cwd, "/alive");
        assert_eq!(waiting_now(), 0);
        // A relative directory is the usual path's to refuse, and keeps the session.
        wait(parked(waiting().await, "/"));
        let relative = ExecRequest {
            workdir: Some("tmp".to_string()),
            ..request.clone()
        };
        assert!(take(&relative, Some("a")).is_none());
        assert_eq!(waiting_now(), 1);
        // No container crun may use now.
        assert!(take(&request, None).is_none());
        assert_eq!(waiting_now(), 1);
    }

    #[test]
    fn a_command_reads_as_it_was_written() {
        let bytes = helper::payload("/a", &strings(&["x", ""]), &strings(&["A=1"])).unwrap();
        let command = helper::parse(&bytes).unwrap();
        assert_eq!(command.cwd, "/a");
        assert_eq!(command.argv, ["x", ""]);
        assert_eq!(command.env, ["A=1"]);
        assert!(helper::payload("/", &strings(&["a\0b"]), &[]).is_none());
        for cut in [0, 3, 4, bytes.len() - 1] {
            assert_eq!(helper::parse(&bytes[..cut]), None, "{cut}");
        }
    }
}
