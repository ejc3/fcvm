//! The split-flap guest worker binary (`fleet/starts`).
//!
//! Listens on virtio-vsock port `5000` (`AF_VSOCK`, `VMADDR_CID_ANY`) by default, or on a
//! TCP / Unix socket when `STARTS_LISTEN=tcp:<addr>` or `STARTS_LISTEN=unix:<path>` is set
//! (used by host tests without KVM).
//!
//! Each connection exchanges fixed 64-byte binary [`GuestReq`] / [`GuestReply`] frames
//! (`PING`, `GET`, `SET`). Because `GuestState` lives in process memory (and optionally
//! `fsync`s to `STARTS_STATE_FILE` = `/state/color`), snapshot/restore preserves RAM state
//! across distinct host VM PIDs and verifies both RAM and disk continuity on `GET`.

use fleet_starts::{GuestReq, GuestState, DEFAULT_GUEST_KEY, GUEST_FRAME_LEN, GUEST_VSOCK_PORT};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Instant;

const AF_VSOCK: libc::c_int = 40;
const VMADDR_CID_ANY: u32 = u32::MAX;

#[repr(C)]
struct SockAddrVm {
    svm_family: libc::sa_family_t,
    svm_reserved1: u16,
    svm_port: u32,
    svm_cid: u32,
    svm_flags: u8,
    svm_zero: [u8; 3],
}

fn load_key() -> [u8; 32] {
    if let Ok(hex_key) = std::env::var("STARTS_GUEST_KEY_HEX") {
        let s = hex_key.trim();
        if s.len() == 64 {
            let mut out = [0u8; 32];
            let mut ok = true;
            for i in 0..32 {
                if let Ok(b) = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16) {
                    out[i] = b;
                } else {
                    ok = false;
                    break;
                }
            }
            if ok {
                return out;
            }
        }
    }
    DEFAULT_GUEST_KEY
}

fn serve_stream<S: Read + Write>(
    mut stream: S,
    state: &Arc<Mutex<GuestState>>,
    boot: Instant,
    state_file: Option<&PathBuf>,
) {
    let mut req_buf = [0u8; GUEST_FRAME_LEN];
    loop {
        if stream.read_exact(&mut req_buf).is_err() {
            return;
        }
        let Ok(req) = GuestReq::decode(&req_buf) else {
            return;
        };
        let uptime_us = boot.elapsed().as_micros() as u64;
        let reply = {
            let mut guard = state.lock().expect("guest state lock poisoned");
            guard.handle(req, uptime_us, state_file.map(|p| p.as_path()))
        };
        if stream.write_all(&reply.encode()).is_err() {
            return;
        }
        let _ = stream.flush();
    }
}

fn serve_vsock(
    port: u32,
    state: Arc<Mutex<GuestState>>,
    boot: Instant,
    state_file: Option<PathBuf>,
) -> std::io::Result<()> {
    // SAFETY: standard Linux AF_VSOCK socket/bind/listen/accept calls.
    let raw = unsafe { libc::socket(AF_VSOCK, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    if raw < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let listener = unsafe { OwnedFd::from_raw_fd(raw) };
    let addr = SockAddrVm {
        svm_family: AF_VSOCK as libc::sa_family_t,
        svm_reserved1: 0,
        svm_port: port,
        svm_cid: VMADDR_CID_ANY,
        svm_flags: 0,
        svm_zero: [0; 3],
    };
    let rc = unsafe {
        libc::bind(
            listener.as_raw_fd(),
            (&addr as *const SockAddrVm).cast::<libc::sockaddr>(),
            std::mem::size_of::<SockAddrVm>() as libc::socklen_t,
        )
    };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    if unsafe { libc::listen(listener.as_raw_fd(), 128) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    loop {
        let conn = unsafe {
            libc::accept4(
                listener.as_raw_fd(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                libc::SOCK_CLOEXEC,
            )
        };
        if conn < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        // SAFETY: `conn` is a valid connected socket fd owned by this loop iteration.
        let file = unsafe { std::fs::File::from_raw_fd(conn) };
        let state = Arc::clone(&state);
        let state_file = state_file.clone();
        let _ = std::thread::Builder::new()
            .stack_size(256 * 1024)
            .spawn(move || serve_stream(file, &state, boot, state_file.as_ref()));
    }
}

fn main() {
    let boot = Instant::now();
    let key = load_key();
    let pid = std::process::id();
    let state = Arc::new(Mutex::new(GuestState::new(key, pid)));
    let state_file = std::env::var("STARTS_STATE_FILE")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| Some(PathBuf::from("/state/color")));

    let listen =
        std::env::var("STARTS_LISTEN").unwrap_or_else(|_| format!("vsock:{GUEST_VSOCK_PORT}"));
    if let Some(addr) = listen.strip_prefix("tcp:") {
        let listener = TcpListener::bind(addr).expect("bind tcp listener");
        for conn in listener.incoming().flatten() {
            let _ = conn.set_nodelay(true);
            let state = Arc::clone(&state);
            let state_file = state_file.clone();
            let _ = std::thread::Builder::new()
                .stack_size(256 * 1024)
                .spawn(move || serve_stream(conn, &state, boot, state_file.as_ref()));
        }
    } else if let Some(path) = listen.strip_prefix("unix:") {
        let _ = std::fs::remove_file(path);
        let listener = UnixListener::bind(path).expect("bind unix listener");
        for conn in listener.incoming().flatten() {
            let state = Arc::clone(&state);
            let state_file = state_file.clone();
            let _ = std::thread::Builder::new()
                .stack_size(256 * 1024)
                .spawn(move || serve_stream(conn, &state, boot, state_file.as_ref()));
        }
    } else if let Some(port_str) = listen.strip_prefix("vsock:") {
        let port: u32 = port_str.parse().expect("valid vsock port");
        serve_vsock(port, state, boot, state_file).expect("serve vsock");
    } else {
        panic!("unsupported STARTS_LISTEN={listen:?}; expected vsock:<port>, tcp:<addr>, or unix:<path>");
    }
}
