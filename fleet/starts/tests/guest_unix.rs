use fleet_starts::{
    chain_step, GuestReply, GuestReq, CHAIN_ZERO, DEFAULT_GUEST_KEY, GUEST_FRAME_LEN,
    REPLY_FLAG_DISK_PERSISTED, REPLY_FLAG_DISK_VERIFIED, REPLY_PONG, REPLY_STATE,
};
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

struct ChildGuard(Child);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn rpc(stream: &mut UnixStream, req: GuestReq) -> GuestReply {
    stream.write_all(&req.encode()).unwrap();
    stream.flush().unwrap();
    let mut buf = [0u8; GUEST_FRAME_LEN];
    stream.read_exact(&mut buf).unwrap();
    GuestReply::decode(&buf).unwrap()
}

#[test]
fn starts_guest_binary_serves_ping_and_stateful_chain_over_unix_socket() {
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("guest.sock");
    let state_file = dir.path().join("state/color");

    let child = Command::new(env!("CARGO_BIN_EXE_starts-guest"))
        .env("STARTS_LISTEN", format!("unix:{}", sock.display()))
        .env("STARTS_STATE_FILE", &state_file)
        .spawn()
        .expect("spawn starts-guest");
    let _guard = ChildGuard(child);

    let deadline = Instant::now() + Duration::from_secs(3);
    let mut stream = loop {
        match UnixStream::connect(&sock) {
            Ok(s) => break s,
            Err(_) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            Err(e) => panic!("failed to connect to starts-guest: {e}"),
        }
    };

    let pong = rpc(
        &mut stream,
        GuestReq::ping(0x1234_5678, 1, 0x00F4_A261, b'A'),
    );
    assert_eq!(pong.op, REPLY_PONG);
    assert_eq!(pong.color_rgb, 0x00F4_A261);
    assert_eq!(pong.glyph, b'A');
    assert!(pong.verify_mac(&DEFAULT_GUEST_KEY, 0x1234_5678));

    let s1 = rpc(
        &mut stream,
        GuestReq::set(100, 0, 0x002A_9D8F, b'1', 0xBEEF, true),
    );
    assert_eq!(s1.op, REPLY_STATE);
    assert_eq!(s1.gen, 1);
    assert_ne!(s1.flags & REPLY_FLAG_DISK_PERSISTED, 0);
    assert!(s1.verify_mac(&DEFAULT_GUEST_KEY, 100));
    let c1 = chain_step(&CHAIN_ZERO, 1, 0x002A_9D8F, 0xBEEF);
    assert_eq!(s1.chain_prefix, c1[..8]);

    // Open a brand-new connection (simulating reconnect after snapshot/restore) and verify GET.
    let mut stream2 = UnixStream::connect(&sock).unwrap();
    let g1 = rpc(&mut stream2, GuestReq::get(101, true));
    assert_eq!(g1.op, REPLY_STATE);
    assert_eq!(g1.gen, 1);
    assert_eq!(g1.color_rgb, 0x002A_9D8F);
    assert_eq!(g1.chain_prefix, c1[..8]);
    assert_ne!(g1.flags & REPLY_FLAG_DISK_VERIFIED, 0);
    assert!(g1.verify_mac(&DEFAULT_GUEST_KEY, 101));
}
