//! Memory for a chunk.

use anyhow::Result;
use memmap2::{Advice, MmapMut};

/// Bytes that a forked child does not get. fcvm forks to start a VM while gigabytes of its
/// snapshot are in such buffers, and to copy their page tables took it 130 ms.
pub struct Buffer {
    map: MmapMut,
    len: usize,
}

impl Buffer {
    pub fn new(capacity: usize) -> Result<Self> {
        let map = MmapMut::map_anon(capacity.max(1).next_multiple_of(2 << 20))?;
        map.advise(Advice::DontFork)?;
        // Fewer faults, where the host has huge pages.
        let _ = map.advise(Advice::HugePage);
        Ok(Self { map, len: 0 })
    }

    /// Room for `len` bytes, of which there is always enough for a chunk.
    pub fn of_len(&mut self, len: usize) -> &mut [u8] {
        self.len = len;
        &mut self.map[..len]
    }

    pub fn bytes(&self) -> &[u8] {
        &self.map[..self.len]
    }
}
