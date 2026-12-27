//! HTTP/1.1 range requests, each connection on a thread of its own.
//!
//! One connection to an object store carries about 100 MB/s, so a fast host needs hundreds of
//! them, and each has to be one: a client that pools connections or speaks HTTP/2 would share
//! fewer.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};

/// Without a byte for this long a connection is given up.
const SILENCE: Duration = Duration::from_secs(10);
/// What one read of the socket takes. rustls by itself asks for 4 KiB at a time.
const READ: usize = 256 << 10;

/// An object. Its query can be a signature that lets anybody read it, so it is never shown.
pub struct Object {
    host: String,
    port: u16,
    target: String,
    tls: Option<Arc<rustls::ClientConfig>>,
}

impl Object {
    pub fn parse(url: &str) -> Result<Self> {
        let url = reqwest::Url::parse(url).context("not a URL")?;
        let tls = match url.scheme() {
            "https" => Some(Arc::new(crate::tls_provider::client_config())),
            "http" => None,
            other => bail!("a snapshot is fetched over https or http, not {other}"),
        };
        let query = url.query().map(|query| format!("?{query}"));
        Ok(Self {
            host: url.host_str().context("a URL without a host")?.to_string(),
            port: url.port_or_known_default().context("no port")?,
            target: format!("{}{}", url.path(), query.unwrap_or_default()),
            tls,
        })
    }

    /// A connection. `at` spreads them over the addresses that the host's name has.
    pub fn connect(&self, at: usize) -> Result<Connection> {
        let name = self.host.trim_matches(['[', ']']);
        let addresses: Vec<_> = (name, self.port)
            .to_socket_addrs()
            .with_context(|| format!("looking up {name}"))?
            .collect();
        ensure!(!addresses.is_empty(), "{name} has no address");
        let address = addresses[at % addresses.len()];
        let stream = TcpStream::connect_timeout(&address, Duration::from_secs(5))
            .with_context(|| format!("connecting to {name}"))?;
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(SILENCE))?;
        stream.set_write_timeout(Some(SILENCE))?;
        let stream = Tcp(BufReader::with_capacity(READ, stream));
        let stream: Box<dyn ReadWrite> = match &self.tls {
            None => Box::new(stream),
            Some(config) => {
                let server = rustls::pki_types::ServerName::try_from(name.to_string())?;
                let mut session = rustls::ClientConnection::new(config.clone(), server)?;
                let mut stream = stream;
                while session.is_handshaking() {
                    session.complete_io(&mut stream)?;
                }
                Box::new(rustls::StreamOwned::new(session, stream))
            }
        };
        Ok(Connection {
            stream: BufReader::with_capacity(16 << 10, stream),
        })
    }

    /// The whole object.
    pub fn get(&self) -> Result<Vec<u8>> {
        let mut connection = self.connect(0)?;
        let length = self.ask(&mut connection, None)?;
        let mut body = vec![0; length as usize];
        connection.stream.read_exact(&mut body)?;
        Ok(body)
    }

    /// The bytes from `at` on, as many as `body` takes.
    pub fn get_range(&self, connection: &mut Connection, at: u64, body: &mut [u8]) -> Result<()> {
        let length = self.ask(connection, Some((at, body.len() as u64)))?;
        ensure!(
            length == body.len() as u64,
            "{length} bytes instead of {}",
            body.len()
        );
        Ok(connection.stream.read_exact(body)?)
    }

    /// Ask, and read the answer up to its body. How long that is.
    fn ask(&self, connection: &mut Connection, range: Option<(u64, u64)>) -> Result<u64> {
        let mut request = format!("GET {} HTTP/1.1\r\nHost: {}\r\n", self.target, self.host);
        if let Some((at, len)) = range {
            request += &format!("Range: bytes={at}-{}\r\n", at + len - 1);
        }
        request += "\r\n";
        let stream = connection.stream.get_mut();
        stream.write_all(request.as_bytes())?;
        stream.flush()?;

        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            let limit = (64 << 10) - head.len() as u64;
            let read = (&mut connection.stream)
                .take(limit)
                .read_until(b'\n', &mut head)?;
            ensure!(read > 0, "no whole answer");
        }
        let head = String::from_utf8_lossy(&head);
        let status = head.split(' ').nth(1).unwrap_or_default();
        let length = head.lines().find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<u64>().ok())?
        });
        let length = length.context("an answer without a length")?;
        let wanted = if range.is_some() { "206" } else { "200" };
        if status != wanted {
            // An error's text can name the bucket and the request, but not the signature.
            let mut text = String::new();
            let _ = (&mut connection.stream)
                .take(300.min(length))
                .read_to_string(&mut text);
            bail!("the store answered {status}: {text}");
        }
        Ok(length)
    }
}

pub struct Connection {
    stream: BufReader<Box<dyn ReadWrite>>,
}

trait ReadWrite: Read + Write + Send {}
impl<T: Read + Write + Send> ReadWrite for T {}

struct Tcp(BufReader<TcpStream>);

impl Read for Tcp {
    fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
        self.0.read(bytes)
    }
}

impl Write for Tcp {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.get_mut().write(bytes)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0.get_mut().flush()
    }
}
