//! Shared wire protocol, cryptographic guest proof, and compact binary browser stream codec
//! for the `?mode=starts` Solari split-flap demo.
//!
//! Two protocols live here:
//! 1. **Guest 64-byte vsock protocol** (`GuestReq` / `GuestReply`): fixed-size frames sent
//!    between host agent and microVM over `AF_VSOCK` port [`GUEST_VSOCK_PORT`]. The guest
//!    computes `HMAC-SHA256(key, ...)` over the coordinator's fresh `nonce` and its current
//!    state so a verified `PONG` proves the guest process ran and saw that nonce.
//! 2. **Browser 20 Hz binary stream** (`StreamFrame`): compact 36-byte per-VM records
//!    (`36 KB/s` at 1,000 starts/s), 1 Hz `SecondSummary` frames carrying a deterministic
//!    64-bit digest, explicit `Gap` markers, and `Keyframe` snapshots for reconnects.

pub mod scenes;
pub mod stream;

use sha2::{Digest, Sha256};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::Path;

/// Virtio-vsock port the guest binary listens on inside every split-flap microVM.
pub const GUEST_VSOCK_PORT: u32 = 5000;

/// Fixed size of every guest request and reply frame.
pub const GUEST_FRAME_LEN: usize = 64;

pub const GUEST_MAGIC: [u8; 4] = *b"FCST";
pub const GUEST_VERSION: u8 = 1;

pub const OP_PING: u8 = 1;
pub const OP_GET: u8 = 2;
pub const OP_SET: u8 = 3;

pub const REPLY_PONG: u8 = 0x81;
pub const REPLY_STATE: u8 = 0x82;
pub const REPLY_ERR: u8 = 0xFF;

pub const REQ_FLAG_PERSIST_DISK: u8 = 1 << 0;

pub const REPLY_FLAG_DISK_PERSISTED: u8 = 1 << 0;
pub const REPLY_FLAG_DISK_VERIFIED: u8 = 1 << 1;

pub const ERR_BAD_GEN: u8 = 1;
pub const ERR_DISK_IO: u8 = 2;
pub const ERR_BAD_REQUEST: u8 = 3;

/// Default demo HMAC key (32 bytes). Note: this proves the guest process executed and
/// received the coordinator's fresh nonce, not cryptographic distrust of the host.
pub const DEFAULT_GUEST_KEY: [u8; 32] = *b"fcvm-starts-demo-guest-hmac-v001";

pub type Chain = [u8; 32];
pub const CHAIN_ZERO: Chain = [0u8; 32];

/// Compute RFC 2104 HMAC-SHA256 without adding external crate dependencies to the static
/// musl guest binary.
pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut block_key = [0u8; 64];
    if key.len() > 64 {
        let hashed = Sha256::digest(key);
        block_key[..32].copy_from_slice(&hashed);
    } else {
        block_key[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..64 {
        ipad[i] ^= block_key[i];
        opad[i] ^= block_key[i];
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(data);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    outer.finalize().into()
}

/// Advance the stateful lineage chain: `SHA256(prev || gen_le || color_le || token_le)`.
pub fn chain_step(prev: &Chain, gen: u32, color_rgb: u32, token: u64) -> Chain {
    let mut h = Sha256::new();
    h.update(prev);
    h.update(gen.to_le_bytes());
    h.update(color_rgb.to_le_bytes());
    h.update(token.to_le_bytes());
    h.finalize().into()
}

/// Compute the truncated 16-byte MAC included in every [`GuestReply`].
pub fn compute_reply_mac(key: &[u8], reply: &GuestReply) -> [u8; 16] {
    let mut msg = [0u8; 27];
    msg[0] = reply.op;
    msg[1] = reply.flags;
    msg[2] = reply.glyph;
    msg[3..11].copy_from_slice(&reply.nonce.to_le_bytes());
    msg[11..15].copy_from_slice(&reply.color_rgb.to_le_bytes());
    msg[15..19].copy_from_slice(&reply.gen.to_le_bytes());
    msg[19..27].copy_from_slice(&reply.chain_prefix);
    let full = hmac_sha256(key, &msg);
    let mut out = [0u8; 16];
    out.copy_from_slice(&full[..16]);
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GuestReq {
    pub op: u8,
    pub flags: u8,
    pub glyph: u8,
    pub nonce: u64,
    pub ticket_or_token: u64,
    pub color_rgb: u32,
    pub expected_gen: u32,
}

impl GuestReq {
    pub fn ping(nonce: u64, ticket: u64, color_rgb: u32, glyph: u8) -> Self {
        Self {
            op: OP_PING,
            flags: 0,
            glyph,
            nonce,
            ticket_or_token: ticket,
            color_rgb,
            expected_gen: 0,
        }
    }

    pub fn get(nonce: u64, check_disk: bool) -> Self {
        Self {
            op: OP_GET,
            flags: if check_disk { REQ_FLAG_PERSIST_DISK } else { 0 },
            glyph: 0,
            nonce,
            ticket_or_token: 0,
            color_rgb: 0,
            expected_gen: 0,
        }
    }

    pub fn set(
        nonce: u64,
        expected_gen: u32,
        color_rgb: u32,
        glyph: u8,
        token: u64,
        persist_disk: bool,
    ) -> Self {
        Self {
            op: OP_SET,
            flags: if persist_disk {
                REQ_FLAG_PERSIST_DISK
            } else {
                0
            },
            glyph,
            nonce,
            ticket_or_token: token,
            color_rgb,
            expected_gen,
        }
    }

    pub fn encode(&self) -> [u8; GUEST_FRAME_LEN] {
        let mut buf = [0u8; GUEST_FRAME_LEN];
        buf[0..4].copy_from_slice(&GUEST_MAGIC);
        buf[4] = GUEST_VERSION;
        buf[5] = self.op;
        buf[6] = self.flags;
        buf[7] = self.glyph;
        buf[8..16].copy_from_slice(&self.nonce.to_le_bytes());
        buf[16..24].copy_from_slice(&self.ticket_or_token.to_le_bytes());
        buf[24..28].copy_from_slice(&self.color_rgb.to_le_bytes());
        buf[28..32].copy_from_slice(&self.expected_gen.to_le_bytes());
        buf
    }

    pub fn decode(buf: &[u8; GUEST_FRAME_LEN]) -> Result<Self, &'static str> {
        if buf[0..4] != GUEST_MAGIC {
            return Err("bad guest request magic");
        }
        if buf[4] != GUEST_VERSION {
            return Err("unsupported guest request version");
        }
        Ok(Self {
            op: buf[5],
            flags: buf[6],
            glyph: buf[7],
            nonce: u64::from_le_bytes(buf[8..16].try_into().unwrap()),
            ticket_or_token: u64::from_le_bytes(buf[16..24].try_into().unwrap()),
            color_rgb: u32::from_le_bytes(buf[24..28].try_into().unwrap()),
            expected_gen: u32::from_le_bytes(buf[28..32].try_into().unwrap()),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GuestReply {
    pub op: u8,
    pub flags: u8,
    pub glyph: u8,
    pub nonce: u64,
    pub color_rgb: u32,
    pub gen: u32,
    pub chain_prefix: [u8; 8],
    pub mac: [u8; 16],
    pub guest_pid: u32,
    pub guest_uptime_us: u64,
}

impl GuestReply {
    pub fn encode(&self) -> [u8; GUEST_FRAME_LEN] {
        let mut buf = [0u8; GUEST_FRAME_LEN];
        buf[0..4].copy_from_slice(&GUEST_MAGIC);
        buf[4] = GUEST_VERSION;
        buf[5] = self.op;
        buf[6] = self.flags;
        buf[7] = self.glyph;
        buf[8..16].copy_from_slice(&self.nonce.to_le_bytes());
        buf[16..20].copy_from_slice(&self.color_rgb.to_le_bytes());
        buf[20..24].copy_from_slice(&self.gen.to_le_bytes());
        buf[24..32].copy_from_slice(&self.chain_prefix);
        buf[32..48].copy_from_slice(&self.mac);
        buf[48..52].copy_from_slice(&self.guest_pid.to_le_bytes());
        buf[52..60].copy_from_slice(&self.guest_uptime_us.to_le_bytes());
        buf
    }

    pub fn decode(buf: &[u8; GUEST_FRAME_LEN]) -> Result<Self, &'static str> {
        if buf[0..4] != GUEST_MAGIC {
            return Err("bad guest reply magic");
        }
        if buf[4] != GUEST_VERSION {
            return Err("unsupported guest reply version");
        }
        Ok(Self {
            op: buf[5],
            flags: buf[6],
            glyph: buf[7],
            nonce: u64::from_le_bytes(buf[8..16].try_into().unwrap()),
            color_rgb: u32::from_le_bytes(buf[16..20].try_into().unwrap()),
            gen: u32::from_le_bytes(buf[20..24].try_into().unwrap()),
            chain_prefix: buf[24..32].try_into().unwrap(),
            mac: buf[32..48].try_into().unwrap(),
            guest_pid: u32::from_le_bytes(buf[48..52].try_into().unwrap()),
            guest_uptime_us: u64::from_le_bytes(buf[52..60].try_into().unwrap()),
        })
    }

    /// Constant-time check that the reply carries the expected `nonce` and a valid HMAC.
    pub fn verify_mac(&self, key: &[u8], expected_nonce: u64) -> bool {
        if self.nonce != expected_nonce || self.op == REPLY_ERR {
            return false;
        }
        let expected = compute_reply_mac(key, self);
        let mut diff = 0u8;
        for (a, b) in self.mac.iter().zip(expected.iter()) {
            diff |= a ^ b;
        }
        diff == 0
    }

    /// First 4 bytes of `mac` as a little-endian `u32` for compact streaming and UI inspection.
    pub fn mac_tag(&self) -> u32 {
        u32::from_le_bytes(self.mac[0..4].try_into().unwrap())
    }
}

/// In-memory (and optionally disk-persisted) guest state machine shared between the guest
/// binary and unit tests.
#[derive(Debug, Clone)]
pub struct GuestState {
    pub color_rgb: u32,
    pub glyph: u8,
    pub gen: u32,
    pub chain: Chain,
    pub key: [u8; 32],
    pub pid: u32,
}

impl GuestState {
    pub fn new(key: [u8; 32], pid: u32) -> Self {
        Self {
            color_rgb: 0,
            glyph: b' ',
            gen: 0,
            chain: CHAIN_ZERO,
            key,
            pid,
        }
    }

    pub fn chain_prefix(&self) -> [u8; 8] {
        self.chain[0..8].try_into().unwrap()
    }

    /// Apply one request and return the signed 64-byte reply.
    pub fn handle(
        &mut self,
        req: GuestReq,
        uptime_us: u64,
        state_file: Option<&Path>,
    ) -> GuestReply {
        match req.op {
            OP_PING => {
                // Ephemeral launch ping: reflect requested color/glyph if provided, else keep
                // current state, and sign over the coordinator's fresh nonce.
                let color = if req.color_rgb != 0 {
                    req.color_rgb
                } else {
                    self.color_rgb
                };
                let glyph = if req.glyph != 0 {
                    req.glyph
                } else {
                    self.glyph
                };
                let prefix = self.chain_prefix();
                let mut reply = GuestReply {
                    op: REPLY_PONG,
                    flags: 0,
                    glyph,
                    nonce: req.nonce,
                    color_rgb: color,
                    gen: self.gen,
                    chain_prefix: prefix,
                    mac: [0u8; 16],
                    guest_pid: self.pid,
                    guest_uptime_us: uptime_us,
                };
                reply.mac = compute_reply_mac(&self.key, &reply);
                reply
            }
            OP_GET => {
                let mut flags = 0u8;
                if (req.flags & REQ_FLAG_PERSIST_DISK) != 0 {
                    if let Some(path) = state_file {
                        if verify_disk_state(path, self.gen, self.color_rgb, &self.chain).is_ok() {
                            flags |= REPLY_FLAG_DISK_VERIFIED;
                        }
                    }
                }
                let prefix = self.chain_prefix();
                let mut reply = GuestReply {
                    op: REPLY_STATE,
                    flags,
                    glyph: self.glyph,
                    nonce: req.nonce,
                    color_rgb: self.color_rgb,
                    gen: self.gen,
                    chain_prefix: prefix,
                    mac: [0u8; 16],
                    guest_pid: self.pid,
                    guest_uptime_us: uptime_us,
                };
                reply.mac = compute_reply_mac(&self.key, &reply);
                reply
            }
            OP_SET => {
                if req.expected_gen != 0 && req.expected_gen != self.gen {
                    return GuestReply {
                        op: REPLY_ERR,
                        flags: ERR_BAD_GEN,
                        glyph: self.glyph,
                        nonce: req.nonce,
                        color_rgb: self.color_rgb,
                        gen: self.gen,
                        chain_prefix: self.chain_prefix(),
                        mac: [0u8; 16],
                        guest_pid: self.pid,
                        guest_uptime_us: uptime_us,
                    };
                }
                let next_gen = self.gen.wrapping_add(1);
                let next_chain =
                    chain_step(&self.chain, next_gen, req.color_rgb, req.ticket_or_token);
                let mut flags = 0u8;
                if (req.flags & REQ_FLAG_PERSIST_DISK) != 0 {
                    if let Some(path) = state_file {
                        if write_disk_state(path, next_gen, req.color_rgb, &next_chain).is_err() {
                            return GuestReply {
                                op: REPLY_ERR,
                                flags: ERR_DISK_IO,
                                glyph: self.glyph,
                                nonce: req.nonce,
                                color_rgb: self.color_rgb,
                                gen: self.gen,
                                chain_prefix: self.chain_prefix(),
                                mac: [0u8; 16],
                                guest_pid: self.pid,
                                guest_uptime_us: uptime_us,
                            };
                        }
                        flags |= REPLY_FLAG_DISK_PERSISTED;
                    }
                }
                self.gen = next_gen;
                self.color_rgb = req.color_rgb;
                if req.glyph != 0 {
                    self.glyph = req.glyph;
                }
                self.chain = next_chain;
                let prefix = self.chain_prefix();
                let mut reply = GuestReply {
                    op: REPLY_STATE,
                    flags,
                    glyph: self.glyph,
                    nonce: req.nonce,
                    color_rgb: self.color_rgb,
                    gen: self.gen,
                    chain_prefix: prefix,
                    mac: [0u8; 16],
                    guest_pid: self.pid,
                    guest_uptime_us: uptime_us,
                };
                reply.mac = compute_reply_mac(&self.key, &reply);
                reply
            }
            _ => GuestReply {
                op: REPLY_ERR,
                flags: ERR_BAD_REQUEST,
                glyph: 0,
                nonce: req.nonce,
                color_rgb: self.color_rgb,
                gen: self.gen,
                chain_prefix: self.chain_prefix(),
                mac: [0u8; 16],
                guest_pid: self.pid,
                guest_uptime_us: uptime_us,
            },
        }
    }
}

const DISK_STATE_LEN: usize = 40; // gen(4) + color(4) + chain(32)

fn write_disk_state(path: &Path, gen: u32, color_rgb: u32, chain: &Chain) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("tmp");
    let mut buf = [0u8; DISK_STATE_LEN];
    buf[0..4].copy_from_slice(&gen.to_le_bytes());
    buf[4..8].copy_from_slice(&color_rgb.to_le_bytes());
    buf[8..40].copy_from_slice(chain);
    {
        let mut f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&tmp)?;
        f.write_all(&buf)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)?;
    if let Some(parent) = path.parent() {
        if let Ok(dir) = File::open(parent) {
            let _ = dir.sync_all();
        }
    }
    Ok(())
}

fn verify_disk_state(path: &Path, gen: u32, color_rgb: u32, chain: &Chain) -> io::Result<()> {
    let mut f = File::open(path)?;
    let mut buf = [0u8; DISK_STATE_LEN];
    f.read_exact(&mut buf)?;
    let disk_gen = u32::from_le_bytes(buf[0..4].try_into().unwrap());
    let disk_color = u32::from_le_bytes(buf[4..8].try_into().unwrap());
    if disk_gen != gen || disk_color != color_rgb || &buf[8..40] != chain {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "disk state mismatch",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guest_ping_pong_roundtrip_and_hmac_verification() {
        let mut state = GuestState::new(DEFAULT_GUEST_KEY, 4242);
        let req = GuestReq::ping(0x1122_3344_5566_7788, 99, 0x00FF_AA22, b'F');
        let wire = req.encode();
        let decoded_req = GuestReq::decode(&wire).unwrap();
        assert_eq!(decoded_req, req);

        let reply = state.handle(decoded_req, 1234, None);
        let reply_wire = reply.encode();
        let decoded_reply = GuestReply::decode(&reply_wire).unwrap();
        assert_eq!(decoded_reply, reply);
        assert_eq!(decoded_reply.op, REPLY_PONG);
        assert_eq!(decoded_reply.color_rgb, 0x00FF_AA22);
        assert_eq!(decoded_reply.glyph, b'F');
        assert_eq!(decoded_reply.guest_pid, 4242);
        assert!(decoded_reply.verify_mac(&DEFAULT_GUEST_KEY, 0x1122_3344_5566_7788));

        // Wrong nonce or tampered color must fail verification.
        assert!(!decoded_reply.verify_mac(&DEFAULT_GUEST_KEY, 0xDEAD_BEEF));
        let mut tampered = decoded_reply;
        tampered.color_rgb ^= 1;
        assert!(!tampered.verify_mac(&DEFAULT_GUEST_KEY, 0x1122_3344_5566_7788));
    }

    #[test]
    fn remember_set_get_chain_and_disk_persistence() {
        let dir = tempfile::tempdir().unwrap();
        let state_path = dir.path().join("state/color");
        let mut state = GuestState::new(DEFAULT_GUEST_KEY, 1001);

        // Gen 0 -> 1 with disk persistence.
        let r1 = state.handle(
            GuestReq::set(1, 0, 0x00E6_3946, b'1', 0xABCD, true),
            500,
            Some(&state_path),
        );
        assert_eq!(r1.op, REPLY_STATE);
        assert_eq!(r1.gen, 1);
        assert_eq!(
            r1.flags & REPLY_FLAG_DISK_PERSISTED,
            REPLY_FLAG_DISK_PERSISTED
        );
        assert!(r1.verify_mac(&DEFAULT_GUEST_KEY, 1));
        let expected_chain_1 = chain_step(&CHAIN_ZERO, 1, 0x00E6_3946, 0xABCD);
        assert_eq!(r1.chain_prefix, expected_chain_1[..8]);

        // GET verifies both RAM chain and disk file.
        let g1 = state.handle(GuestReq::get(2, true), 900, Some(&state_path));
        assert_eq!(g1.op, REPLY_STATE);
        assert_eq!(g1.gen, 1);
        assert_eq!(g1.color_rgb, 0x00E6_3946);
        assert_eq!(
            g1.flags & REPLY_FLAG_DISK_VERIFIED,
            REPLY_FLAG_DISK_VERIFIED
        );
        assert!(g1.verify_mac(&DEFAULT_GUEST_KEY, 2));

        // Stale expected_gen is rejected cleanly without mutating state.
        let bad = state.handle(
            GuestReq::set(3, 99, 0x0011_2233, b'X', 77, true),
            1100,
            Some(&state_path),
        );
        assert_eq!(bad.op, REPLY_ERR);
        assert_eq!(bad.flags, ERR_BAD_GEN);
        assert_eq!(state.gen, 1);

        // Corrupting the disk file clears REPLY_FLAG_DISK_VERIFIED on GET.
        std::fs::write(&state_path, [0u8; DISK_STATE_LEN]).unwrap();
        let g_bad_disk = state.handle(GuestReq::get(4, true), 1200, Some(&state_path));
        assert_eq!(g_bad_disk.flags & REPLY_FLAG_DISK_VERIFIED, 0);
    }
}
