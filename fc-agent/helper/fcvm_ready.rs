//! `fcvm-ready`: the process of an exec session that was started before there was a command
//! for it (`fc-agent/src/ready.rs`).
//!
//! fc-agent runs this program in the container with `crun exec`, so it has the namespaces,
//! cgroup, user, capabilities, seccomp filter and limits of any exec. It waits on the
//! seqpacket socket in descriptor 3 for one command, takes it on, and execs it.
//!
//! `build.rs` compiles this file alone into a static binary that fc-agent embeds, and
//! fc-agent also has it as a module, so both ends share the protocol below. It uses no
//! crate but std.
//!
//! # Protocol
//!
//! | from | datagram |
//! |------|----------|
//! | helper | [`READY`], once it is waiting |
//! | agent | one byte, [`WITH_STDIN`] or [`NO_STDIN`], with the descriptors of the [`payload`], a status pipe, stdin (only with stdin), stdout and stderr |
//!
//! The helper answers on the status pipe: [`EXECUTING`] before the exec, and/or
//! [`FAILED`], a [`Step`] and the errno. Only the helper holds that pipe, close-on-exec,
//! so after [`EXECUTING`] its end of file says the command runs. After [`FAILED`] nothing
//! of the command has run. The socket cannot say that: `crun exec` keeps a copy of the
//! descriptor it preserved for as long as the command runs.

#![allow(dead_code)]

use std::ffi::{CString, OsString};
use std::io::{Read, Seek};
use std::os::fd::{FromRawFd, IntoRawFd, RawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::sync::atomic::{AtomicI32, Ordering};

/// The socket's descriptor in the helper.
pub const SOCKET_FD: RawFd = 3;
/// The descriptor the helper is executed from.
pub const EXE_FD: RawFd = 4;

pub const READY: u8 = b'R';
pub const EXECUTING: u8 = b'X';
pub const FAILED: u8 = b'F';
pub const NO_STDIN: u8 = 0;
pub const WITH_STDIN: u8 = 1;

/// What could not be done.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Step {
    /// Taking the message and its descriptors.
    Setup = 1,
    Chdir = 2,
    Exec = 3,
}

/// A command as the agent sends it, in a memfd since it can be larger than a datagram.
#[derive(Debug, PartialEq, Eq)]
pub struct Command {
    pub cwd: OsString,
    pub argv: Vec<OsString>,
    /// `KEY=VALUE` entries over the helper's own environment, the last of a name winning.
    pub env: Vec<OsString>,
}

/// The bytes of a command: the argument count, then the directory, the arguments and the
/// environment entries, each ended by a NUL. None when a string has a NUL, which no
/// command can be given.
pub fn payload(cwd: &str, argv: &[String], env: &[String]) -> Option<Vec<u8>> {
    let mut bytes = u32::try_from(argv.len()).ok()?.to_le_bytes().to_vec();
    for text in std::iter::once(cwd).chain(argv.iter().chain(env).map(String::as_str)) {
        if text.contains('\0') {
            return None;
        }
        bytes.extend_from_slice(text.as_bytes());
        bytes.push(0);
    }
    Some(bytes)
}

/// The command [`payload`] wrote.
pub fn parse(bytes: &[u8]) -> Option<Command> {
    let (count, rest) = bytes.split_first_chunk::<4>()?;
    let count = u32::from_le_bytes(*count) as usize;
    let mut texts = rest
        .strip_suffix(&[0])?
        .split(|&byte| byte == 0)
        .map(|text| OsString::from_vec(text.to_vec()));
    let cwd = texts.next()?;
    let argv: Vec<OsString> = texts.by_ref().take(count).collect();
    if argv.len() != count || count == 0 {
        return None;
    }
    Some(Command {
        cwd,
        argv,
        env: texts.collect(),
    })
}

/// `own` with `over`'s entries: an entry of a name `own` has takes its place, a new name
/// goes last. What `crun exec` makes of a process's environment with entries appended.
pub fn merge_env(mut own: Vec<OsString>, over: Vec<OsString>) -> Vec<OsString> {
    let name = |entry: &OsString| -> Vec<u8> {
        let bytes = entry.as_bytes();
        let end = bytes.iter().position(|&byte| byte == b'=');
        bytes[..end.unwrap_or(bytes.len())].to_vec()
    };
    for entry in over {
        let wanted = name(&entry);
        match own.iter_mut().find(|held| name(held) == wanted) {
            Some(held) => *held = entry,
            None => own.push(entry),
        }
    }
    own
}

/// The kernel's `struct iovec`, `msghdr` and `cmsghdr` on the 64-bit little-endian
/// targets fc-agent is built for: musl's 32-bit lengths and their padding read as these.
#[repr(C)]
pub struct IoVec {
    pub base: *mut u8,
    pub len: usize,
}

#[repr(C)]
pub struct MsgHdr {
    pub name: *mut u8,
    pub name_len: u32,
    pub iov: *mut IoVec,
    pub iov_len: usize,
    pub control: *mut u8,
    pub control_len: usize,
    pub flags: i32,
}

/// A control message of up to five descriptors.
#[repr(C)]
pub struct Rights {
    pub len: usize,
    pub level: i32,
    pub kind: i32,
    pub fds: [RawFd; 5],
}

pub const SOL_SOCKET: i32 = 1;
pub const SCM_RIGHTS: i32 = 1;
const MSG_CMSG_CLOEXEC: i32 = 0x4000_0000;
const MSG_NOSIGNAL: i32 = 0x4000;
const F_SETFD: i32 = 2;
const FD_CLOEXEC: i32 = 1;
const PR_SET_DUMPABLE: i32 = 4;
const PR_SET_NAME: i32 = 15;
const SIG_SETMASK: i32 = 2;
#[cfg(target_arch = "x86_64")]
const SYS_RT_SIGACTION: i64 = 13;
#[cfg(target_arch = "aarch64")]
const SYS_RT_SIGACTION: i64 = 134;
const CLOSE_RANGE_CLOEXEC: u32 = 4;
/// The same number on x86_64 and aarch64.
const SYS_CLOSE_RANGE: i64 = 436;
const X_OK: i32 = 1;
const ENOENT: i32 = 2;
const EINTR: i32 = 4;
const EINVAL: i32 = 22;

mod sys {
    extern "C" {
        pub fn recvmsg(fd: i32, message: *mut super::MsgHdr, flags: i32) -> isize;
        pub fn write(fd: i32, buf: *const std::ffi::c_void, len: usize) -> isize;
        pub fn send(fd: i32, buf: *const u8, len: usize, flags: i32) -> isize;
        pub fn dup2(from: i32, to: i32) -> i32;
        pub fn close(fd: i32) -> i32;
        pub fn fcntl(fd: i32, command: i32, ...) -> i32;
        pub fn prctl(option: i32, ...) -> i32;
        pub fn chdir(path: *const u8) -> i32;
        pub fn access(path: *const u8, mode: i32) -> i32;
        pub fn execve(path: *const u8, argv: *const *const u8, envp: *const *const u8) -> i32;
        pub fn sigprocmask(how: i32, set: *const [u64; 16], old: *mut [u64; 16]) -> i32;
        pub fn syscall(number: i64, ...) -> i64;
    }
}

fn errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

/// The status pipe's descriptor, once the message brought it.
static STATUS_FD: AtomicI32 = AtomicI32::new(-1);

fn say(message: &[u8]) {
    // SAFETY: the buffer is valid for its length. With no status pipe the write fails,
    // and an agent that is gone makes it fail too: std has SIGPIPE ignored.
    unsafe {
        sys::write(
            STATUS_FD.load(Ordering::Relaxed),
            message.as_ptr().cast(),
            message.len(),
        )
    };
}

fn fail(step: Step, errno: i32) -> ! {
    let mut message = [FAILED, step as u8, 0, 0, 0, 0];
    message[2..].copy_from_slice(&errno.to_le_bytes());
    say(&message);
    std::process::exit(127)
}

/// Wait for the agent's message: whether stdin is among the descriptors, and them. Ends
/// the process when the agent is gone.
fn receive() -> (u8, Vec<RawFd>) {
    let mut flag = 0u8;
    let mut iov = IoVec {
        base: &mut flag,
        len: 1,
    };
    let mut rights = Rights {
        len: 0,
        level: 0,
        kind: 0,
        fds: [-1; 5],
    };
    let mut message = MsgHdr {
        name: std::ptr::null_mut(),
        name_len: 0,
        iov: &mut iov,
        iov_len: 1,
        control: (&mut rights as *mut Rights).cast(),
        control_len: std::mem::size_of::<Rights>(),
        flags: 0,
    };
    loop {
        // SAFETY: every pointer in `message` is to a live local of the length given.
        match unsafe { sys::recvmsg(SOCKET_FD, &mut message, MSG_CMSG_CLOEXEC) } {
            1 => break,
            -1 if errno() == EINTR => continue,
            _ => std::process::exit(0),
        }
    }
    let count = rights.len.saturating_sub(16) / std::mem::size_of::<RawFd>();
    if rights.level != SOL_SOCKET || rights.kind != SCM_RIGHTS || count > rights.fds.len() {
        fail(Step::Setup, EINVAL);
    }
    (flag, rights.fds[..count].to_vec())
}

fn c_string(text: OsString, step: Step) -> CString {
    CString::new(text.into_vec()).unwrap_or_else(|_| fail(step, EINVAL))
}

/// The file `crun exec` would run for `program`: a name with a slash as it is, any other
/// the first regular file of that name in `PATH` that may be executed.
fn resolve(program: &OsString, env: &[OsString]) -> Option<OsString> {
    if program.as_bytes().contains(&b'/') {
        return Some(program.clone());
    }
    if program.is_empty() {
        return None;
    }
    let path = env
        .iter()
        .find_map(|entry| entry.as_bytes().strip_prefix(b"PATH="))?;
    path.split(|&byte| byte == b':').find_map(|dir| {
        let dir = if dir.is_empty() { b"." } else { dir };
        let file = OsString::from_vec([dir, b"/", program.as_bytes()].concat());
        let c_file = CString::new(file.as_bytes()).ok()?;
        let regular = std::fs::metadata(&file).is_ok_and(|found| found.is_file());
        // SAFETY: a NUL-terminated path.
        let executable = unsafe { sys::access(c_file.as_ptr().cast(), X_OK) } == 0;
        (regular && executable).then_some(file)
    })
}

fn main() {
    // SAFETY: system calls on this process's own descriptors and attributes, with
    // NUL-terminated strings.
    unsafe {
        sys::close(EXE_FD);
        // Until the command is exec'd, a process of the same user in the container may
        // not attach to this one, read its descriptors or open its executable. The exec
        // makes the command dumpable again.
        sys::prctl(PR_SET_DUMPABLE, 0u64, 0u64, 0u64, 0u64);
        sys::prctl(PR_SET_NAME, c"fcvm-ready".as_ptr(), 0u64, 0u64, 0u64);
        if sys::fcntl(SOCKET_FD, F_SETFD, FD_CLOEXEC) != 0 {
            std::process::exit(1);
        }
    }
    // SAFETY: the buffer is valid. A peer that is gone is not signalled.
    unsafe { sys::send(SOCKET_FD, &READY, 1, MSG_NOSIGNAL) };
    let (flag, fds) = receive();
    let mut fds = fds.into_iter();
    let payload = fds.next();
    STATUS_FD.store(fds.next().unwrap_or(-1), Ordering::Relaxed);
    let Some(mut payload) = payload
        // SAFETY: a descriptor the message carried, owned here.
        .map(|fd| unsafe { std::fs::File::from_raw_fd(fd) })
    else {
        fail(Step::Setup, EINVAL)
    };
    let mut bytes = Vec::new();
    if let Err(error) = payload
        .rewind()
        .and_then(|()| payload.read_to_end(&mut bytes))
    {
        fail(Step::Setup, error.raw_os_error().unwrap_or(EINVAL));
    }
    drop(payload);
    let Some(command) = parse(&bytes) else {
        fail(Step::Setup, EINVAL)
    };
    // Without stdin the command reads the container's /dev/null.
    let stdin = if flag == WITH_STDIN {
        fds.next()
    } else {
        match std::fs::File::open("/dev/null") {
            Ok(null) => Some(null.into_raw_fd()),
            Err(error) => fail(Step::Setup, error.raw_os_error().unwrap_or(ENOENT)),
        }
    };
    let (Some(stdin), Some(stdout), Some(stderr)) = (stdin, fds.next(), fds.next()) else {
        fail(Step::Setup, EINVAL)
    };
    for (from, to) in [(stdin, 0), (stdout, 1), (stderr, 2)] {
        // SAFETY: both are descriptor numbers of this process.
        if unsafe { sys::dup2(from, to) } < 0 {
            fail(Step::Setup, errno());
        }
    }
    // SAFETY: a zeroed `struct sigaction` of the kernel (at most 32 bytes on both
    // architectures) is the default disposition, with an 8-byte mask. SIGKILL and SIGSTOP
    // refuse it. The system call is used because the C library's function refuses the signals
    // it keeps for itself, which can be inherited as ignored. The mask is a zeroed sigset_t.
    unsafe {
        let default = [0u64; 4];
        for signal in 1..=64i64 {
            sys::syscall(
                SYS_RT_SIGACTION,
                signal,
                default.as_ptr(),
                std::ptr::null_mut::<u64>(),
                8usize,
            );
        }
        sys::sigprocmask(SIG_SETMASK, &[0; 16], std::ptr::null_mut());
        if sys::syscall(SYS_CLOSE_RANGE, 3u32, u32::MAX, CLOSE_RANGE_CLOEXEC) != 0 {
            fail(Step::Setup, errno());
        }
    }
    let cwd = c_string(command.cwd, Step::Chdir);
    // SAFETY: a NUL-terminated path.
    if unsafe { sys::chdir(cwd.as_ptr().cast()) } != 0 {
        fail(Step::Chdir, errno());
    }
    let own = std::env::vars_os()
        .map(|(name, value)| {
            let mut entry = name.into_vec();
            entry.push(b'=');
            entry.extend(value.into_vec());
            OsString::from_vec(entry)
        })
        .collect();
    let env = merge_env(own, command.env);
    let Some(program) = resolve(&command.argv[0], &env) else {
        fail(Step::Exec, ENOENT)
    };
    let program = c_string(program, Step::Exec);
    let strings = |texts: Vec<OsString>| -> Vec<CString> {
        texts
            .into_iter()
            .map(|text| c_string(text, Step::Exec))
            .collect()
    };
    let (argv, env) = (strings(command.argv), strings(env));
    let pointers = |texts: &[CString]| -> Vec<*const u8> {
        texts
            .iter()
            .map(|text| text.as_ptr().cast())
            .chain([std::ptr::null()])
            .collect()
    };
    let (argv_pointers, env_pointers) = (pointers(&argv), pointers(&env));
    say(&[EXECUTING]);
    // SAFETY: NULL-terminated arrays of pointers to strings that outlive the call.
    unsafe {
        sys::execve(
            program.as_ptr().cast(),
            argv_pointers.as_ptr(),
            env_pointers.as_ptr(),
        )
    };
    fail(Step::Exec, errno())
}
