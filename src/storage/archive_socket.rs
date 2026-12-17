//! Reads a snapshot archive from a server on a Unix socket, at any offset.
//!
//! `snapshot import --input-socket` uses it. A pipe gives an archive once and in order, so
//! one thread hashes all of it. A server that answers for any offset lets the import read
//! several of the archive's files at once, each on a connection of its own.
//!
//! The protocol is the part of HTTP/1.1 that a range request needs. Each connection carries
//! one request, `GET /` with `Range: bytes=<offset>-`, and the server answers `206` with the
//! archive's bytes from that offset to its end, with a `Content-Range` that starts there and
//! a `Content-Length`. The import closes the connection once it has what it needs, so a
//! server has to expect a client that leaves early.

use std::io::{BufRead, BufReader, Error, ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;

use anyhow::{ensure, Context, Result};

/// The most bytes of a response ahead of its body.
const MAX_HEAD_BYTES: u64 = 16 << 10;

/// The archive's bytes from the offset asked for.
#[derive(Debug)]
pub struct ArchiveBody {
    stream: BufReader<UnixStream>,
    /// The bytes of the response not read yet.
    left: u64,
}

/// Ask the server on `socket` for the archive from `offset` on.
pub fn open_at(socket: &Path, offset: u64) -> Result<ArchiveBody> {
    request(socket, offset).with_context(|| {
        format!(
            "asking {} for the archive from byte {offset} on",
            socket.display()
        )
    })
}

fn request(socket: &Path, offset: u64) -> Result<ArchiveBody> {
    let mut stream = UnixStream::connect(socket).context("connecting")?;
    stream
        .write_all(
            format!(
                "GET / HTTP/1.1\r\nHost: archive\r\nRange: bytes={offset}-\r\nConnection: close\r\n\r\n"
            )
            .as_bytes(),
        )
        .context("sending the request")?;
    let mut stream = BufReader::new(stream);
    let mut head = Read::by_ref(&mut stream).take(MAX_HEAD_BYTES);
    let mut line = || -> Result<String> {
        let mut line = String::new();
        head.read_line(&mut line).context("reading the response")?;
        ensure!(
            line.ends_with('\n'),
            "the response ends inside its headers, or has more than {MAX_HEAD_BYTES} bytes of them"
        );
        Ok(line.trim_end().to_string())
    };

    let status = line()?;
    ensure!(
        status.starts_with("HTTP/1.1 206"),
        "the server answered {status:?}, not 206"
    );
    let (mut length, mut range) = (None, None);
    loop {
        let header = line()?;
        if header.is_empty() {
            break;
        }
        let (name, value) = header
            .split_once(':')
            .with_context(|| format!("the response has the header line {header:?}"))?;
        let value = value.trim();
        match name.to_ascii_lowercase().as_str() {
            "content-length" => {
                length = Some(
                    value
                        .parse()
                        .with_context(|| format!("the response has the length {value:?}"))?,
                );
            }
            "content-range" => range = Some(value.to_string()),
            _ => {}
        }
    }
    let range = range.context("the response has no Content-Range")?;
    ensure!(
        range.starts_with(&format!("bytes {offset}-")),
        "the server sent the range {range:?}"
    );
    Ok(ArchiveBody {
        stream,
        left: length.context("the response has no Content-Length")?,
    })
}

impl Read for ArchiveBody {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let count = usize::try_from(self.left).map_or(buf.len(), |left| left.min(buf.len()));
        if count == 0 {
            return Ok(0);
        }
        let read = self.stream.read(&mut buf[..count])?;
        if read == 0 {
            return Err(Error::new(
                ErrorKind::UnexpectedEof,
                format!(
                    "the server closed the connection with {} bytes of the archive left to send",
                    self.left
                ),
            ));
        }
        self.left -= read as u64;
        Ok(read)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    /// Ask a server that answers one request with `response` for the archive from byte 7
    /// on. Returns what the import would read, and the request the server got.
    fn ask(response: &'static [u8]) -> (Result<Vec<u8>>, String) {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("archive.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream);
            let mut request = String::new();
            while !request.ends_with("\r\n\r\n") {
                assert_ne!(reader.read_line(&mut request).unwrap(), 0);
            }
            reader.into_inner().write_all(response).unwrap();
            request
        });
        let read = open_at(&socket, 7).and_then(|mut body| {
            let mut bytes = Vec::new();
            body.read_to_end(&mut bytes)?;
            Ok(bytes)
        });
        (read, server.join().unwrap())
    }

    #[test]
    fn reads_the_archive_from_the_offset_asked_for() {
        let (read, request) = ask(
            b"HTTP/1.1 206 Partial Content\r\ncontent-range: bytes 7-10/11\r\nContent-Length: 4\r\n\r\nabcd",
        );
        assert_eq!(read.unwrap(), b"abcd");
        assert!(request.contains("\r\nRange: bytes=7-\r\n"), "{request}");
    }

    #[test]
    fn refuses_an_answer_that_is_not_the_archive_from_that_offset() {
        for (response, expected) in [
            // A server that ignores the range sends the archive from its start.
            (
                &b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\n\r\nabcdefghijk"[..],
                "not 206",
            ),
            (
                b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-10/11\r\nContent-Length: 11\r\n\r\nabcdefghijk",
                "the server sent the range \"bytes 0-10/11\"",
            ),
            (
                b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 7-10/11\r\n\r\nabcd",
                "no Content-Length",
            ),
            (b"HTTP/1.1 206 Partial Content\r\nContent-", "ends inside its headers"),
            // Cut short: an end of input here must not read as the end of the archive.
            (
                b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 7-10/11\r\nContent-Length: 4\r\n\r\nab",
                "with 2 bytes of the archive left to send",
            ),
        ] {
            let error = format!("{:#}", ask(response).0.unwrap_err());
            assert!(error.contains(expected), "{error}");
        }
    }
}
