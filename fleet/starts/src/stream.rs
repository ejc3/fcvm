//! Compact 20 Hz binary stream codec shared between the coordinator and browser UI.
//!
//! Layout is little-endian throughout so the browser decodes straight from `DataView` with
//! zero JSON parsing at 1,000 starts/s (~44 KB/s full detail).

use serde::{Deserialize, Serialize};

pub const STREAM_MAGIC: [u8; 4] = *b"FSTR";
pub const STREAM_VERSION: u8 = 1;
pub const STREAM_HEADER_LEN: usize = 24;
pub const VM_RECORD_LEN: usize = 44;
pub const LINEAGE_SUMMARY_LEN: usize = 32;

pub const BOARD_COLS: u16 = 40;
pub const BOARD_ROWS: u16 = 25;
pub const BOARD_TILES: usize = (BOARD_COLS as usize) * (BOARD_ROWS as usize);

pub const FRAME_TICK: u8 = 0;
pub const FRAME_KEYFRAME: u8 = 1;
pub const FRAME_SECOND_SUMMARY: u8 = 2;
pub const FRAME_GAP: u8 = 3;

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartsMode {
    Ping = 0,
    Remember = 1,
    Show = 2,
}

impl StartsMode {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Ping),
            1 => Some(Self::Remember),
            2 => Some(Self::Show),
            _ => None,
        }
    }
}

pub const REC_FLAG_VERIFIED_MAC: u8 = 1 << 0;
pub const REC_FLAG_REMEMBER_GET_OK: u8 = 1 << 1;
pub const REC_FLAG_DISK_VERIFIED: u8 = 1 << 2;
pub const REC_FLAG_BEAT_ARMED: u8 = 1 << 3;
pub const REC_FLAG_FAILED: u8 = 1 << 4;
/// Verified VM completed after a mode or scene transition superseded its target; keep in audit
/// and 1 Hz digest, do not overwrite the newer scene's tile on the board.
pub const REC_FLAG_STALE_BOARD: u8 = 1 << 5;

/// Stream header flags (byte 7 of `StreamFrame`).
pub const STREAM_FLAG_AUDIO_SYNC: u8 = 1 << 1;
pub const STREAM_FLAG_RAM_DISK: u8 = 1 << 2;
/// Set when the feed is driven by a synthetic/simulated backend rather than live Firecracker KVM VMs.
pub const STREAM_FLAG_SIMULATED: u8 = 1 << 3;
/// Set only in the keyframe of a socket that found nobody else connected, for which the host put
/// the board back to its default.
pub const STREAM_FLAG_RESET: u8 = 1 << 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct VmRecord {
    pub tile: u16,
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub glyph: u8,
    pub host_idx: u8,
    pub flags: u8,
    pub vm_seq: u32,
    pub gen: u32,
    /// Start timestamp relative to frame `base_us` in microseconds.
    pub t_start_du: i32,
    /// `start -> ready` in microseconds.
    pub d_ready_us: u32,
    /// `ready -> ping_sent` in microseconds (includes beat arm hold when armed).
    pub d_ping_us: u32,
    /// `ping_sent -> pong_verified` in microseconds.
    pub d_pong_us: u32,
    /// `pong_verified -> teardown_gone` in microseconds.
    pub d_gone_us: u32,
    pub mac_tag: u32,
    pub nonce_lo: u32,
}

impl VmRecord {
    pub fn write_to(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.tile.to_le_bytes());
        out.push(self.r);
        out.push(self.g);
        out.push(self.b);
        out.push(self.glyph);
        out.push(self.host_idx);
        out.push(self.flags);
        out.extend_from_slice(&self.vm_seq.to_le_bytes());
        out.extend_from_slice(&self.gen.to_le_bytes());
        out.extend_from_slice(&self.t_start_du.to_le_bytes());
        out.extend_from_slice(&self.d_ready_us.to_le_bytes());
        out.extend_from_slice(&self.d_ping_us.to_le_bytes());
        out.extend_from_slice(&self.d_pong_us.to_le_bytes());
        out.extend_from_slice(&self.d_gone_us.to_le_bytes());
        out.extend_from_slice(&self.mac_tag.to_le_bytes());
        out.extend_from_slice(&self.nonce_lo.to_le_bytes());
    }

    pub fn read_from(buf: &[u8]) -> Result<Self, &'static str> {
        if buf.len() < VM_RECORD_LEN {
            return Err("truncated vm record");
        }
        Ok(Self {
            tile: u16::from_le_bytes(buf[0..2].try_into().unwrap()),
            r: buf[2],
            g: buf[3],
            b: buf[4],
            glyph: buf[5],
            host_idx: buf[6],
            flags: buf[7],
            vm_seq: u32::from_le_bytes(buf[8..12].try_into().unwrap()),
            gen: u32::from_le_bytes(buf[12..16].try_into().unwrap()),
            t_start_du: i32::from_le_bytes(buf[16..20].try_into().unwrap()),
            d_ready_us: u32::from_le_bytes(buf[20..24].try_into().unwrap()),
            d_ping_us: u32::from_le_bytes(buf[24..28].try_into().unwrap()),
            d_pong_us: u32::from_le_bytes(buf[28..32].try_into().unwrap()),
            d_gone_us: u32::from_le_bytes(buf[32..36].try_into().unwrap()),
            mac_tag: u32::from_le_bytes(buf[36..40].try_into().unwrap()),
            nonce_lo: u32::from_le_bytes(buf[40..44].try_into().unwrap()),
        })
    }
}

/// `LineageSummary::flags`: a viewer chose the card's colour, and its lineage is keeping it.
pub const LINEAGE_FLAG_VIEWER_COLOR: u8 = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LineageSummary {
    pub tile: u16,
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub phase: u8,
    pub flags: u8,
    pub gen: u32,
    pub last_pid: u32,
    pub prev_pid: u32,
    pub snapshot_us: u32,
    pub chain_prefix: [u8; 8],
}

impl LineageSummary {
    pub fn write_to(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.tile.to_le_bytes());
        out.push(self.r);
        out.push(self.g);
        out.push(self.b);
        out.push(self.phase);
        out.push(self.flags);
        out.push(0);
        out.extend_from_slice(&self.gen.to_le_bytes());
        out.extend_from_slice(&self.last_pid.to_le_bytes());
        out.extend_from_slice(&self.prev_pid.to_le_bytes());
        out.extend_from_slice(&self.snapshot_us.to_le_bytes());
        out.extend_from_slice(&self.chain_prefix);
    }

    pub fn read_from(buf: &[u8]) -> Result<Self, &'static str> {
        if buf.len() < LINEAGE_SUMMARY_LEN {
            return Err("truncated lineage summary");
        }
        Ok(Self {
            tile: u16::from_le_bytes(buf[0..2].try_into().unwrap()),
            r: buf[2],
            g: buf[3],
            b: buf[4],
            phase: buf[5],
            flags: buf[6],
            gen: u32::from_le_bytes(buf[8..12].try_into().unwrap()),
            last_pid: u32::from_le_bytes(buf[12..16].try_into().unwrap()),
            prev_pid: u32::from_le_bytes(buf[16..20].try_into().unwrap()),
            snapshot_us: u32::from_le_bytes(buf[20..24].try_into().unwrap()),
            chain_prefix: buf[24..32].try_into().unwrap(),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecondSummary {
    pub sec_unix: u64,
    pub verified_count: u32,
    pub failed_count: u32,
    pub p50_start_to_pong_us: u32,
    pub p99_start_to_pong_us: u32,
    pub p50_pong_rtt_us: u32,
    pub beat_err_p50_us: i32,
    pub beat_err_p99_us: i32,
    pub digest_fnv64: u64,
    pub active_hosts: u16,
    pub scene_id: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamPayload {
    Tick(Vec<VmRecord>),
    Keyframe {
        cols: u16,
        rows: u16,
        scene_id: u16,
        /// `cols * rows * 4` bytes (`r, g, b, glyph` per tile).
        board: Vec<u8>,
        lineages: Vec<LineageSummary>,
    },
    SecondSummary(SecondSummary),
    Gap {
        from_seq: u64,
        to_seq: u64,
        dropped_records: u32,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamFrame {
    pub mode: StartsMode,
    pub flags: u8,
    pub seq: u64,
    pub base_us: u64,
    pub payload: StreamPayload,
}

/// Deterministic FNV-1a 64-bit accumulator over verified records in a 1-second bucket so both
/// Rust and TypeScript compute the identical audit digest with zero extra dependencies.
pub struct Digest64(u64);

impl Default for Digest64 {
    fn default() -> Self {
        Self::new()
    }
}

impl Digest64 {
    pub fn new() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }

    pub fn update_record(&mut self, rec: &VmRecord) {
        let mut buf = Vec::with_capacity(VM_RECORD_LEN);
        rec.write_to(&mut buf);
        for b in buf {
            self.0 ^= u64::from(b);
            self.0 = self.0.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }

    pub fn finish(&self) -> u64 {
        self.0
    }
}

impl StreamFrame {
    pub fn encode(&self) -> Vec<u8> {
        let frame_type = match self.payload {
            StreamPayload::Tick(_) => FRAME_TICK,
            StreamPayload::Keyframe { .. } => FRAME_KEYFRAME,
            StreamPayload::SecondSummary(_) => FRAME_SECOND_SUMMARY,
            StreamPayload::Gap { .. } => FRAME_GAP,
        };
        let mut out = Vec::with_capacity(STREAM_HEADER_LEN + 64);
        out.extend_from_slice(&STREAM_MAGIC);
        out.push(STREAM_VERSION);
        out.push(frame_type);
        out.push(self.mode as u8);
        out.push(self.flags);
        out.extend_from_slice(&self.seq.to_le_bytes());
        out.extend_from_slice(&self.base_us.to_le_bytes());
        match &self.payload {
            StreamPayload::Tick(recs) => {
                let count = u16::try_from(recs.len()).expect("tick record count fits u16");
                out.extend_from_slice(&count.to_le_bytes());
                for r in recs {
                    r.write_to(&mut out);
                }
            }
            StreamPayload::Keyframe {
                cols,
                rows,
                scene_id,
                board,
                lineages,
            } => {
                let expected = (*cols as usize) * (*rows as usize) * 4;
                assert_eq!(board.len(), expected, "keyframe board length mismatch");
                let lcount = u16::try_from(lineages.len()).expect("lineage count fits u16");
                out.extend_from_slice(&cols.to_le_bytes());
                out.extend_from_slice(&rows.to_le_bytes());
                out.extend_from_slice(&lcount.to_le_bytes());
                out.extend_from_slice(&scene_id.to_le_bytes());
                out.extend_from_slice(board);
                for l in lineages {
                    l.write_to(&mut out);
                }
            }
            StreamPayload::SecondSummary(s) => {
                out.extend_from_slice(&s.sec_unix.to_le_bytes());
                out.extend_from_slice(&s.verified_count.to_le_bytes());
                out.extend_from_slice(&s.failed_count.to_le_bytes());
                out.extend_from_slice(&s.p50_start_to_pong_us.to_le_bytes());
                out.extend_from_slice(&s.p99_start_to_pong_us.to_le_bytes());
                out.extend_from_slice(&s.p50_pong_rtt_us.to_le_bytes());
                out.extend_from_slice(&s.beat_err_p50_us.to_le_bytes());
                out.extend_from_slice(&s.beat_err_p99_us.to_le_bytes());
                out.extend_from_slice(&s.digest_fnv64.to_le_bytes());
                out.extend_from_slice(&s.active_hosts.to_le_bytes());
                out.extend_from_slice(&s.scene_id.to_le_bytes());
            }
            StreamPayload::Gap {
                from_seq,
                to_seq,
                dropped_records,
            } => {
                out.extend_from_slice(&from_seq.to_le_bytes());
                out.extend_from_slice(&to_seq.to_le_bytes());
                out.extend_from_slice(&dropped_records.to_le_bytes());
            }
        }
        out
    }

    pub fn decode(buf: &[u8]) -> Result<Self, &'static str> {
        if buf.len() < STREAM_HEADER_LEN {
            return Err("truncated stream header");
        }
        if buf[0..4] != STREAM_MAGIC {
            return Err("bad stream magic");
        }
        if buf[4] != STREAM_VERSION {
            return Err("unsupported stream version");
        }
        let frame_type = buf[5];
        let mode = StartsMode::from_u8(buf[6]).ok_or("invalid starts mode")?;
        let flags = buf[7];
        let seq = u64::from_le_bytes(buf[8..16].try_into().unwrap());
        let base_us = u64::from_le_bytes(buf[16..24].try_into().unwrap());
        let body = &buf[STREAM_HEADER_LEN..];

        let payload = match frame_type {
            FRAME_TICK => {
                if body.len() < 2 {
                    return Err("truncated tick count");
                }
                let count = u16::from_le_bytes(body[0..2].try_into().unwrap()) as usize;
                let need = 2 + count * VM_RECORD_LEN;
                if body.len() != need {
                    return Err("tick payload size mismatch");
                }
                let mut recs = Vec::with_capacity(count);
                for i in 0..count {
                    let off = 2 + i * VM_RECORD_LEN;
                    recs.push(VmRecord::read_from(&body[off..off + VM_RECORD_LEN])?);
                }
                StreamPayload::Tick(recs)
            }
            FRAME_KEYFRAME => {
                if body.len() < 8 {
                    return Err("truncated keyframe header");
                }
                let cols = u16::from_le_bytes(body[0..2].try_into().unwrap());
                let rows = u16::from_le_bytes(body[2..4].try_into().unwrap());
                let lcount = u16::from_le_bytes(body[4..6].try_into().unwrap()) as usize;
                let scene_id = u16::from_le_bytes(body[6..8].try_into().unwrap());
                let board_len = (cols as usize) * (rows as usize) * 4;
                let need = 8 + board_len + lcount * LINEAGE_SUMMARY_LEN;
                if body.len() != need {
                    return Err("keyframe payload size mismatch");
                }
                let board = body[8..8 + board_len].to_vec();
                let mut lineages = Vec::with_capacity(lcount);
                let base = 8 + board_len;
                for i in 0..lcount {
                    let off = base + i * LINEAGE_SUMMARY_LEN;
                    lineages.push(LineageSummary::read_from(
                        &body[off..off + LINEAGE_SUMMARY_LEN],
                    )?);
                }
                StreamPayload::Keyframe {
                    cols,
                    rows,
                    scene_id,
                    board,
                    lineages,
                }
            }
            FRAME_SECOND_SUMMARY => {
                if body.len() != 48 {
                    return Err("second summary size mismatch");
                }
                StreamPayload::SecondSummary(SecondSummary {
                    sec_unix: u64::from_le_bytes(body[0..8].try_into().unwrap()),
                    verified_count: u32::from_le_bytes(body[8..12].try_into().unwrap()),
                    failed_count: u32::from_le_bytes(body[12..16].try_into().unwrap()),
                    p50_start_to_pong_us: u32::from_le_bytes(body[16..20].try_into().unwrap()),
                    p99_start_to_pong_us: u32::from_le_bytes(body[20..24].try_into().unwrap()),
                    p50_pong_rtt_us: u32::from_le_bytes(body[24..28].try_into().unwrap()),
                    beat_err_p50_us: i32::from_le_bytes(body[28..32].try_into().unwrap()),
                    beat_err_p99_us: i32::from_le_bytes(body[32..36].try_into().unwrap()),
                    digest_fnv64: u64::from_le_bytes(body[36..44].try_into().unwrap()),
                    active_hosts: u16::from_le_bytes(body[44..46].try_into().unwrap()),
                    scene_id: u16::from_le_bytes(body[46..48].try_into().unwrap()),
                })
            }
            FRAME_GAP => {
                if body.len() != 20 {
                    return Err("gap payload size mismatch");
                }
                StreamPayload::Gap {
                    from_seq: u64::from_le_bytes(body[0..8].try_into().unwrap()),
                    to_seq: u64::from_le_bytes(body[8..16].try_into().unwrap()),
                    dropped_records: u32::from_le_bytes(body[16..20].try_into().unwrap()),
                }
            }
            _ => return Err("unknown stream frame type"),
        };

        Ok(Self {
            mode,
            flags,
            seq,
            base_us,
            payload,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_frames_roundtrip_all_variants() {
        let rec = VmRecord {
            tile: 421,
            r: 230,
            g: 57,
            b: 70,
            glyph: b'X',
            host_idx: 2,
            flags: REC_FLAG_VERIFIED_MAC | REC_FLAG_BEAT_ARMED,
            vm_seq: 987_654,
            gen: 12,
            t_start_du: -35_000,
            d_ready_us: 1_250_000,
            d_ping_us: 150,
            d_pong_us: 120_210,
            d_gone_us: 840_000,
            mac_tag: 0xDEAD_BEEF,
            nonce_lo: 0xCAFE_BABE,
        };
        let mut digest = Digest64::new();
        digest.update_record(&rec);

        let tick = StreamFrame {
            mode: StartsMode::Ping,
            flags: 0,
            seq: 101,
            base_us: 1_700_000_000_000_000,
            payload: StreamPayload::Tick(vec![rec]),
        };
        let encoded_tick = tick.encode();
        assert_eq!(encoded_tick.len(), STREAM_HEADER_LEN + 2 + VM_RECORD_LEN);
        assert_eq!(StreamFrame::decode(&encoded_tick).unwrap(), tick);

        let summary = StreamFrame {
            mode: StartsMode::Show,
            flags: 2,
            seq: 102,
            base_us: 1_700_000_001_000_000,
            payload: StreamPayload::SecondSummary(SecondSummary {
                sec_unix: 1_700_000_001,
                verified_count: 1000,
                failed_count: 0,
                p50_start_to_pong_us: 37_200,
                p99_start_to_pong_us: 51_800,
                p50_pong_rtt_us: 240,
                beat_err_p50_us: 310,
                beat_err_p99_us: 1_450,
                digest_fnv64: digest.finish(),
                active_hosts: 1,
                scene_id: 2,
            }),
        };
        assert_eq!(StreamFrame::decode(&summary.encode()).unwrap(), summary);

        let gap = StreamFrame {
            mode: StartsMode::Ping,
            flags: 0,
            seq: 105,
            base_us: 1_700_000_002_000_000,
            payload: StreamPayload::Gap {
                from_seq: 102,
                to_seq: 105,
                dropped_records: 150,
            },
        };
        assert_eq!(StreamFrame::decode(&gap.encode()).unwrap(), gap);

        let kf = StreamFrame {
            mode: StartsMode::Remember,
            flags: 4,
            seq: 106,
            base_us: 1_700_000_003_000_000,
            payload: StreamPayload::Keyframe {
                cols: BOARD_COLS,
                rows: BOARD_ROWS,
                scene_id: 0,
                board: vec![0x22; BOARD_TILES * 4],
                lineages: vec![LineageSummary {
                    tile: 12,
                    r: 42,
                    g: 157,
                    b: 143,
                    phase: 2,
                    flags: 3,
                    gen: 7,
                    last_pid: 4100,
                    prev_pid: 3980,
                    snapshot_us: 185_000,
                    chain_prefix: [1, 2, 3, 4, 5, 6, 7, 8],
                }],
            },
        };
        assert_eq!(StreamFrame::decode(&kf.encode()).unwrap(), kf);
    }
}
