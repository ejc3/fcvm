//! HTTP/1.1 range requests, each connection on a thread of its own.
//!
//! One connection to an object store carries about 100 MB/s, so a fast host needs hundreds of
//! them, and each has to be one: a client that pools connections or speaks HTTP/2 would share
//! fewer.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};

const SILENCE: Duration = Duration::from_secs(10);
/// What one read of the socket takes. rustls by itself asks for 4 KiB at a time.
const READ: usize = 256 << 10;
/// Lookups of the host's name at once. The resolver waits 5 s for a lost answer, so with one
/// lookup the whole fetch now and then waited that long. A store may also give other addresses
/// in each answer.
const LOOKUPS: usize = 8;

/// The addresses of a host, filled by its lookups.
#[derive(Default)]
struct Addresses {
    found: Mutex<(Vec<SocketAddr>, usize)>,
    answered: Condvar,
}

impl Addresses {
    /// Look `host` up. Nobody waits for the threads: one can outlive the fetch.
    fn of(host: &str, port: u16) -> Result<Arc<Self>> {
        let addresses = Arc::new(Self::default());
        for _ in 0..LOOKUPS {
            let (addresses, host) = (addresses.clone(), host.to_string());
            std::thread::Builder::new()
                .name("lookup".to_string())
                .spawn(move || {
                    let answer = (host.as_str(), port).to_socket_addrs();
                    addresses.add(answer.into_iter().flatten());
                })?;
        }
        Ok(addresses)
    }

    fn add(&self, answer: impl Iterator<Item = SocketAddr>) {
        let mut found = self.found.lock().unwrap_or_else(PoisonError::into_inner);
        for address in answer {
            if !found.0.contains(&address) {
                found.0.push(address);
            }
        }
        found.1 += 1;
        self.answered.notify_all();
    }

    /// One of the addresses, as soon as a lookup has any.
    fn one(&self, at: usize) -> Option<SocketAddr> {
        let found = self.found.lock().unwrap_or_else(PoisonError::into_inner);
        let none = |found: &mut (Vec<_>, usize)| found.0.is_empty() && found.1 < LOOKUPS;
        let found = self.answered.wait_while(found, none);
        let found = found.unwrap_or_else(PoisonError::into_inner);
        (!found.0.is_empty()).then(|| found.0[at % found.0.len()])
    }
}

/// An object. Its query can be a signature that lets anybody read it, so it is never shown.
pub struct Object {
    host: String,
    /// The Host header, which a signature covers: with the port if the URL names one.
    header: String,
    port: u16,
    addresses: Mutex<Arc<Addresses>>,
    target: String,
    tls: Option<Arc<rustls::ClientConfig>>,
    /// Without a byte for this long a connection is given up.
    silence: Duration,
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
        let host = url.host_str().context("a URL without a host")?;
        let host = host.trim_matches(['[', ']']).to_string();
        let port = url.port_or_known_default().context("no port")?;
        let named = url.port().map(|port| format!(":{port}"));
        Ok(Self {
            header: format!(
                "{}{}",
                url.host_str().unwrap_or_default(),
                named.unwrap_or_default()
            ),
            addresses: Mutex::new(Addresses::of(&host, port)?),
            port,
            host,
            target: format!("{}{}", url.path(), query.unwrap_or_default()),
            tls,
            silence: SILENCE,
        })
    }

    fn lock_addresses(&self) -> std::sync::MutexGuard<'_, Arc<Addresses>> {
        let lock = self.addresses.lock();
        lock.unwrap_or_else(PoisonError::into_inner)
    }

    fn addresses(&self) -> Arc<Addresses> {
        self.lock_addresses().clone()
    }

    /// A connection. `at` spreads them over the addresses that the host's name has.
    pub fn connect(&self, at: usize) -> Result<Connection> {
        let name = &self.host;
        let addresses = self.addresses();
        let Some(address) = addresses.one(at) else {
            // The next connection asks again, once for all threads that found none.
            let mut current = self.lock_addresses();
            if Arc::ptr_eq(&current, &addresses) {
                *current = Addresses::of(name, self.port)?;
            }
            bail!("{name} has no address");
        };
        let stream = TcpStream::connect_timeout(&address, Duration::from_secs(5))
            .with_context(|| format!("connecting to {name}"))?;
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(self.silence))?;
        stream.set_write_timeout(Some(self.silence))?;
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

    /// The whole object, which has up to `most` bytes.
    pub fn get(&self, most: u64) -> Result<Vec<u8>> {
        let mut connection = self.connect(0)?;
        let length = self.ask(&mut connection, None)?;
        ensure!(length <= most, "{length} bytes, more than {most}");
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
        let mut request = format!("GET {} HTTP/1.1\r\nHost: {}\r\n", self.target, self.header);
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
        ensure!(
            !status.starts_with('3'),
            "the store answered {status} and fcvm follows no redirect, so give the URL that answers \
             with the object itself"
        );
        ensure!(
            range.is_none() || status != "200",
            "the store answered 200 to a request for a part of the object, so put the objects into \
             a store that answers range requests with 206"
        );
        let length = head.lines().find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<u64>().ok())?
        });
        let length = length.context("an answer without a length")?;
        let wanted = if range.is_some() { "206" } else { "200" };
        if status != wanted {
            let mut text = String::new();
            let _ = (&mut connection.stream)
                .take(300.min(length))
                .read_to_string(&mut text);
            bail!("the store answered {status} {}", code_in(&text));
        }
        Ok(length)
    }
}

/// The code in the text of an S3 error. The rest can repeat the request, whose query is a signature.
fn code_in(text: &str) -> &str {
    let code = text
        .split_once("<Code>")
        .and_then(|(_, rest)| rest.split_once("</Code>"));
    let code = code.map_or("", |(code, _)| code);
    let is_code = code.len() < 64 && code.bytes().all(|byte| byte.is_ascii_alphabetic());
    if is_code {
        code
    } else {
        ""
    }
}

pub struct Connection {
    stream: BufReader<Box<dyn ReadWrite>>,
}

trait ReadWrite: Read + Write + Send {}
impl<T: Read + Write + Send> ReadWrite for T {}

struct Tcp(BufReader<TcpStream>);

/// A socket's timeout comes as EAGAIN, "Resource temporarily unavailable", which does not say
/// that the store is what gave nothing.
fn silent(error: std::io::Error, silence: Option<Duration>, did: &str) -> std::io::Error {
    use std::io::ErrorKind::{TimedOut, WouldBlock};
    match silence {
        Some(silence) if matches!(error.kind(), WouldBlock | TimedOut) => std::io::Error::new(
            TimedOut,
            format!(
                "the store {did} nothing for {silence:?}, so check that it is up and reachable \
                 and run the command again"
            ),
        ),
        _ => error,
    }
}

impl Read for Tcp {
    fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
        let silence = self.0.get_ref().read_timeout()?;
        self.0
            .read(bytes)
            .map_err(|error| silent(error, silence, "sent"))
    }
}

impl Write for Tcp {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let silence = self.0.get_ref().write_timeout()?;
        let written = self.0.get_mut().write(bytes);
        written.map_err(|error| silent(error, silence, "took"))
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0.get_mut().flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_host_header_has_the_port_that_the_url_names() {
        let header = |url| Object::parse(url).unwrap().header;
        assert_eq!(
            header("http://store.example:9000/a?b=c"),
            "store.example:9000"
        );
        assert_eq!(header("https://store.example/a"), "store.example");
    }

    /// A store can repeat the request in its text, and with it the signature.
    #[test]
    fn a_refusal_is_told_by_its_code_alone() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/data?s=TOKEN", listener.local_addr().unwrap());
        let store = std::thread::spawn(move || {
            let mut stream = listener.accept().unwrap().0;
            let text = "<Error><Code>AccessDenied</Code><Resource>/data?s=TOKEN</Resource></Error>";
            let head = format!(
                "HTTP/1.1 403 Forbidden\r\nContent-Length: {}\r\n\r\n",
                text.len()
            );
            stream.write_all((head + text).as_bytes()).unwrap();
            stream
        });
        let error = Object::parse(&url).unwrap().get(1 << 20).unwrap_err();
        let said = format!("{error:#}");
        assert!(
            said.contains("403") && said.contains("AccessDenied"),
            "{said}"
        );
        assert!(!said.contains("TOKEN"), "{said}");
        drop(store.join());
    }

    /// A store that takes the connection and never answers is named as that, not as the
    /// socket's EAGAIN.
    #[test]
    fn a_store_that_does_not_answer_is_said_to_be_silent() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/manifest", listener.local_addr().unwrap());
        let mut object = Object::parse(&url).unwrap();
        object.silence = Duration::from_millis(100);
        let error = object.get(1 << 20).unwrap_err();
        let said = format!("{error:#}");
        assert!(said.contains("the store sent nothing for"), "{said}");
        drop(listener);
    }

    #[test]
    fn a_store_without_ranges_is_told_what_it_lacks() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/data", listener.local_addr().unwrap());
        let store = std::thread::spawn(move || {
            let mut stream = listener.accept().unwrap().0;
            let head = "HTTP/1.1 200 OK\r\nContent-Length: 8\r\n\r\n01234567";
            stream.write_all(head.as_bytes()).unwrap();
            stream
        });
        let object = Object::parse(&url).unwrap();
        let mut connection = object.connect(0).unwrap();
        let error = object
            .get_range(&mut connection, 0, &mut [0; 4])
            .unwrap_err();
        let said = format!("{error:#}");
        assert!(said.contains("answers range requests with 206"), "{said}");
        drop(store.join());
    }

    /// Lookups that found nothing are not the answer for the whole fetch.
    #[test]
    fn a_name_without_an_address_is_looked_up_again() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut object = Object::parse(&format!("http://127.0.0.1:{port}/data")).unwrap();
        let none = Arc::new(Addresses::default());
        (0..LOOKUPS).for_each(|_| none.add(std::iter::empty()));
        object.addresses = none.into();
        assert!(object.connect(0).is_err());
        object.connect(0).unwrap();
    }

    #[test]
    fn an_object_larger_than_asked_for_is_not_read() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/manifest", listener.local_addr().unwrap());
        let store = std::thread::spawn(move || {
            let mut stream = listener.accept().unwrap().0;
            let head = "HTTP/1.1 200 OK\r\nContent-Length: 9000000000000000000\r\n\r\n";
            stream.write_all(head.as_bytes()).unwrap();
            stream
        });
        let error = Object::parse(&url).unwrap().get(1 << 20).unwrap_err();
        assert!(error.to_string().contains("more than"), "{error:#}");
        drop(store.join());
    }
}
