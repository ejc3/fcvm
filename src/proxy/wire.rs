//! What a host and the proxy say to each other inside TLS: frames of one byte of kind, three
//! of length, then the body. Almost all of them carry one IP packet of the guest's.

use std::io;
use std::net::Ipv4Addr;

use serde::{de::DeserializeOwned, Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use super::Place;
use crate::network::PortMapping;

/// Raised when the two ends would misunderstand each other.
pub const VERSION: u32 = 2;
/// The longest body of a frame: an IP packet's length is a 16-bit number.
pub const MAX_BODY: usize = 65535;
/// The length of a frame before its body.
pub const HEADER: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Kind {
    /// One IP packet.
    Packet = 0,
    /// A host's first frame: [`VERSION`], as JSON like the next two.
    Hello = 1,
    /// A host wants something ([`Ask`]).
    Ask = 2,
    /// The proxy's [`Answer`].
    Answer = 3,
    /// Each end says now and then that it is there.
    Alive = 4,
    /// The host sends its VM's packets here from now on. The body is how many times it has turned
    /// from one proxy to another, four bytes, so that of several proxies the last is known.
    Turn = 5,
}

impl Kind {
    fn of(byte: u8) -> io::Result<Self> {
        [
            Self::Packet,
            Self::Hello,
            Self::Ask,
            Self::Answer,
            Self::Alive,
            Self::Turn,
        ]
        .into_iter()
        .find(|kind| *kind as u8 == byte)
        .ok_or_else(|| invalid(format!("a frame of unknown kind {byte}")))
    }
}

/// What a host asks of the proxy for the VMM process `nonce`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Ask {
    /// A session for the new VM `id`, and then to carry its packets.
    Open {
        id: String,
        nonce: String,
        published: Vec<PortMapping>,
    },
    /// To run the VM at `place`, whose epoch is one more than its snapshot's, and then to carry
    /// its packets.
    Claim { place: Place, nonce: String },
    /// To carry the packets of the VM it runs at `place`.
    Carry { place: Place, nonce: String },
    /// To end the session of the VM that ran at `place`.
    End { place: Place, nonce: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Answer {
    /// Packets follow, both ways.
    Carrying(Terms),
    Ended,
    /// The VM's document does not allow it, and never will.
    Refused(String),
    /// The proxy could not find out. Another may, or this one later.
    Unsure(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Terms {
    /// The VM's own address.
    pub address: Ipv4Addr,
    /// Which documents the proxy goes by. Two proxies that do not share theirs are not two
    /// proxies of one VM.
    pub store: String,
    /// The longest packet that the proxies carry.
    pub mtu: u32,
    /// The name server the proxy asks for its VMs, so that a host can tell the questions that
    /// were put to it by its own address ([`super::packet::Questions`]). A proxy that does not
    /// say it leaves those unanswered, and a host that does not know of it does too.
    pub resolver: Option<Ipv4Addr>,
}

fn invalid(what: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what)
}

fn header(kind: Kind, length: usize) -> [u8; HEADER] {
    debug_assert!(length <= MAX_BODY);
    let [_, a, b, c] = (length as u32).to_be_bytes();
    [kind as u8, a, b, c]
}

/// Write one frame. The caller flushes.
pub async fn write<W: AsyncWrite + Unpin>(out: &mut W, kind: Kind, body: &[u8]) -> io::Result<()> {
    if body.len() > MAX_BODY {
        return Err(invalid(format!("a frame body of {} bytes", body.len())));
    }
    out.write_all(&header(kind, body.len())).await?;
    out.write_all(body).await
}

/// Write one frame with `message` as its JSON body, and flush it.
pub async fn write_json<W: AsyncWrite + Unpin>(
    out: &mut W,
    kind: Kind,
    message: &impl Serialize,
) -> io::Result<()> {
    write(out, kind, &serde_json::to_vec(message)?).await?;
    out.flush().await
}

/// Frames that go out in one write, and so share their TLS records.
pub struct Batch {
    bytes: Vec<u8>,
    length: usize,
}

impl Batch {
    /// A batch with this much in it is full.
    const FULL: usize = 1 << 17;

    pub fn new() -> Self {
        Self {
            bytes: vec![0; Self::FULL + HEADER + MAX_BODY],
            length: 0,
        }
    }

    /// Where the body of the next frame can be put, for [`Self::keep`] to frame.
    pub fn room(&mut self) -> &mut [u8] {
        let at = self.length + HEADER;
        &mut self.bytes[at..at + MAX_BODY]
    }

    pub fn keep(&mut self, kind: Kind, length: usize) {
        let at = self.length;
        self.bytes[at..at + HEADER].copy_from_slice(&header(kind, length));
        self.length += HEADER + length;
    }

    pub fn push(&mut self, kind: Kind, body: &[u8]) {
        self.room()[..body.len()].copy_from_slice(body);
        self.keep(kind, body.len());
    }

    pub fn clear(&mut self) {
        self.length = 0;
    }

    pub fn is_full(&self) -> bool {
        self.length >= Self::FULL
    }

    pub async fn send<W: AsyncWrite + Unpin>(&mut self, out: &mut W) -> io::Result<()> {
        let length = std::mem::take(&mut self.length);
        out.write_all(&self.bytes[..length]).await?;
        out.flush().await
    }
}

impl Default for Batch {
    fn default() -> Self {
        Self::new()
    }
}

/// Read one frame into `body`, which is as long as the frame's body afterwards. `None` is the
/// end of the stream between two frames. Not cancel safe.
pub async fn read<R: AsyncRead + Unpin>(
    input: &mut R,
    body: &mut Vec<u8>,
) -> io::Result<Option<Kind>> {
    let mut head = [0u8; HEADER];
    match input.read(&mut head[..1]).await {
        Ok(0) => return Ok(None),
        // The other end's process is gone, and did not close TLS first.
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        read => read?,
    };
    input.read_exact(&mut head[1..]).await?;
    let kind = Kind::of(head[0])?;
    let length = u32::from_be_bytes([0, head[1], head[2], head[3]]) as usize;
    if length > MAX_BODY {
        return Err(invalid(format!("a frame body of {length} bytes")));
    }
    body.resize(length, 0);
    input.read_exact(body).await?;
    Ok(Some(kind))
}

/// Read a frame that has to be of kind `want` and parse its body.
pub async fn read_json<R: AsyncRead + Unpin, T: DeserializeOwned>(
    input: &mut R,
    want: Kind,
) -> io::Result<T> {
    let mut body = Vec::new();
    match read(input, &mut body).await? {
        Some(kind) if kind == want => Ok(serde_json::from_slice(&body)?),
        Some(kind) => Err(invalid(format!("a {kind:?} frame instead of {want:?}"))),
        None => Err(io::ErrorKind::UnexpectedEof.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn frames_come_back_as_they_were_written() {
        let mut stream = Vec::new();
        let longest = vec![7u8; MAX_BODY];
        for body in [&b"abc"[..], &[], &longest] {
            write(&mut stream, Kind::Packet, body).await.unwrap();
        }
        write(&mut stream, Kind::Alive, &[]).await.unwrap();
        let mut input = stream.as_slice();
        let mut body = Vec::new();
        for expected in [&b"abc"[..], &[], &longest] {
            assert_eq!(
                read(&mut input, &mut body).await.unwrap(),
                Some(Kind::Packet)
            );
            assert_eq!(body, expected);
        }
        assert_eq!(
            read(&mut input, &mut body).await.unwrap(),
            Some(Kind::Alive)
        );
        assert_eq!(read(&mut input, &mut body).await.unwrap(), None);
    }

    #[tokio::test]
    async fn a_batch_is_its_frames_one_after_the_other() {
        let (mut batch, mut sent, mut frames) = (Batch::new(), Vec::new(), 0);
        batch.push(Kind::Turn, &1u32.to_be_bytes());
        while !batch.is_full() {
            batch.push(Kind::Packet, &[7; 9000]);
            frames += 1;
        }
        batch.send(&mut sent).await.unwrap();
        batch.push(Kind::Alive, &[]);
        batch.send(&mut sent).await.unwrap();
        let (mut input, mut body) = (sent.as_slice(), Vec::new());
        let mut next = async || {
            let kind = read(&mut input, &mut body).await.unwrap();
            (kind, body.len())
        };
        assert_eq!(next().await, (Some(Kind::Turn), 4));
        for _ in 0..frames {
            assert_eq!(next().await, (Some(Kind::Packet), 9000));
        }
        assert_eq!(next().await, (Some(Kind::Alive), 0));
        assert!(input.is_empty());
    }

    #[tokio::test]
    async fn a_frame_that_is_cut_too_long_or_of_no_known_kind_is_an_error() {
        let mut body = Vec::new();
        for bytes in [
            &[0u8, 0, 0, 2, 1][..],
            &[0, 0][..],
            &[0, 1, 0, 0][..],
            &[9, 0, 0, 0][..],
        ] {
            read(&mut &bytes[..], &mut body).await.unwrap_err();
        }
        write(&mut Vec::new(), Kind::Packet, &vec![0; MAX_BODY + 1])
            .await
            .unwrap_err();
    }
}
