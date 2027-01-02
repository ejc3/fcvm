//! The two programs, run as they are shipped, on ports the kernel picks.

use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use fleet_moves::{Out, Status};
use futures_util::{SinkExt, StreamExt};
use rustls::pki_types::{pem::PemObject, CertificateDer, ServerName};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::process::{Child, Command};
use tokio::time::timeout;
use tokio_rustls::TlsConnector;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{client_async, WebSocketStream};

/// A guard against a hang, not a budget.
const HANG: Duration = Duration::from_secs(120);

async fn hang<F: std::future::Future>(what: &str, f: F) -> F::Output {
    timeout(HANG, f)
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
}

/// Starts a program and reads the address it listens on.
async fn run(program: &str, args: &[&str]) -> (Child, String) {
    let mut child = Command::new(program)
        .args(args)
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let address = hang("the listen address", lines.next_line()).await;
    (child, address.unwrap().expect("an address"))
}

async fn echo_server(listen: &str, more: &[&str]) -> (Child, String) {
    let mut args = vec!["--listen", listen];
    args.extend_from_slice(more);
    run(env!("CARGO_BIN_EXE_moves-echo"), &args).await
}

async fn guest(echo: &str, more: &[&str]) -> (Child, String) {
    let mut args = vec!["--listen", "127.0.0.1:0", "--echo", echo];
    args.extend_from_slice(more);
    run(env!("CARGO_BIN_EXE_moves-guest"), &args).await
}

type Socket<S = TcpStream> = WebSocketStream<S>;

async fn upgrade<S: AsyncRead + AsyncWrite + Unpin>(stream: S) -> Socket<S> {
    let shake = client_async("ws://localhost/", stream);
    hang("the WebSocket handshake", shake).await.unwrap().0
}

async fn connect(address: &str) -> Socket {
    upgrade(TcpStream::connect(address).await.unwrap()).await
}

async fn next<S: AsyncRead + AsyncWrite + Unpin>(ws: &mut Socket<S>) -> Message {
    hang("a message", ws.next()).await.expect("open").unwrap()
}

async fn status<S: AsyncRead + AsyncWrite + Unpin>(ws: &mut Socket<S>) -> Status {
    loop {
        let message = next(ws).await;
        if let Ok(status) = serde_json::from_str::<Status>(message.to_text().unwrap()) {
            return status;
        }
    }
}

/// The first status whose outward connection satisfies `ok`.
async fn outward(ws: &mut Socket, what: &str, ok: impl Fn(&Out) -> bool) -> Out {
    hang(what, async {
        loop {
            let out = status(ws).await.out;
            if ok(&out) {
                return out;
            }
        }
    })
    .await
}

async fn close_code(ws: &mut Socket) -> CloseCode {
    hang("the VM to close", async {
        loop {
            if let Message::Close(frame) = next(ws).await {
                return frame.expect("a close code").code;
            }
        }
    })
    .await
}

#[tokio::test]
async fn the_echo_server_returns_bytes_up_to_its_limit() {
    let (_echo, address) = echo_server("127.0.0.1:0", &["--max", "1", "--idle", "1"]).await;
    let mut first = TcpStream::connect(&address).await.unwrap();
    first.write_all(b"0\n1\n").await.unwrap();
    let mut back = [0u8; 4];
    hang("the echo", first.read_exact(&mut back)).await.unwrap();
    assert_eq!(&back, b"0\n1\n");
    let mut second = TcpStream::connect(&address).await.unwrap();
    let closed = hang("the refusal", second.read(&mut back)).await;
    assert!(matches!(closed, Ok(0) | Err(_)), "{closed:?}");
    let idle = hang("the idle close", first.read(&mut back)).await;
    assert!(matches!(idle, Ok(0) | Err(_)), "{idle:?}");
}

#[tokio::test]
async fn numbers_come_back_in_order_and_bad_ones_close() {
    let (_echo, echo) = echo_server("127.0.0.1:0", &[]).await;
    let (_guest, address) = guest(&echo, &["--plain"]).await;
    let mut ws = connect(&address).await;
    let first = next(&mut ws).await;
    let first: Status = serde_json::from_str(first.to_text().unwrap()).unwrap();
    assert_eq!(first.v, 1);
    assert!(!first.conn.is_empty());
    for n in 0..50 {
        ws.send(Message::text(n.to_string())).await.unwrap();
    }
    let mut back = Vec::new();
    while back.len() < 50 {
        let text = next(&mut ws).await.into_text().unwrap();
        if let Ok(n) = text.parse::<u64>() {
            back.push(n);
        }
    }
    assert_eq!(back, (0..50).collect::<Vec<_>>());
    ws.send(Message::text("51")).await.unwrap();
    assert_eq!(close_code(&mut ws).await, CloseCode::Policy);

    let mut ws = connect(&address).await;
    ws.send(Message::text("0".repeat(129))).await.unwrap();
    assert_eq!(close_code(&mut ws).await, CloseCode::Policy);

    let mut ws = connect(&address).await;
    for n in 0..1000 {
        if ws.feed(Message::text(n.to_string())).await.is_err() {
            break;
        }
    }
    let _ = ws.flush().await;
    assert_eq!(close_code(&mut ws).await, CloseCode::Policy);
}

#[tokio::test]
async fn a_browser_over_the_limit_is_told_the_vm_is_full() {
    let (_echo, echo) = echo_server("127.0.0.1:0", &[]).await;
    let (_guest, address) = guest(&echo, &["--plain", "--max-browsers", "2"]).await;
    let mut first = connect(&address).await;
    status(&mut first).await;
    let mut second = connect(&address).await;
    status(&mut second).await;
    let mut third = connect(&address).await;
    assert_eq!(close_code(&mut third).await, CloseCode::Again);
    // A browser that leaves is answered, and gives up its place.
    first.close(None).await.unwrap();
    while !matches!(next(&mut first).await, Message::Close(_)) {}
}

#[tokio::test]
async fn silence_keeps_the_outward_connection_and_an_end_replaces_it() {
    let (mut echo, echo_address) = echo_server("127.0.0.1:0", &[]).await;
    let (_guest, address) = guest(&echo_address, &["--plain"]).await;
    let mut ws = connect(&address).await;
    let before = outward(&mut ws, "lines", |o| o.up && o.lines > 0).await;

    let pid = echo.id().unwrap() as libc::pid_t;
    assert_eq!(unsafe { libc::kill(pid, libc::SIGSTOP) }, 0);
    // Two reports with the same count are at least a second of silence apart.
    let mut silent = outward(&mut ws, "a report", |_| true).await;
    loop {
        let next = outward(&mut ws, "a report", |_| true).await;
        assert_eq!((&next.conn, next.up), (&before.conn, true));
        if next.lines == std::mem::replace(&mut silent, next).lines {
            break;
        }
    }
    assert_eq!(unsafe { libc::kill(pid, libc::SIGCONT) }, 0);
    let after = outward(&mut ws, "lines again", |o| o.lines > silent.lines + 10).await;
    assert_eq!((&after.conn, after.up, after.lost), (&before.conn, true, 0));

    hang("the server to die", echo.kill()).await.unwrap();
    let down = outward(&mut ws, "the end", |o| !o.up).await;
    assert_eq!(down.conn, before.conn);
    let (_echo, _) = echo_server(&echo_address, &[]).await;
    let new = outward(&mut ws, "a new connection", |o| o.up && o.lines > 0).await;
    assert_ne!(new.conn, before.conn);
    assert_eq!(new.lost, 0);
    assert!(new.age_ms < down.age_ms, "{new:?} {down:?}");
}

/// Writes a new self-signed pair and returns the certificate.
fn place_pair(dir: &Path) -> CertificateDer<'static> {
    let pair = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    std::fs::write(dir.join("key.pem"), pair.signing_key.serialize_pem()).unwrap();
    std::fs::write(dir.join("cert.pem"), pair.cert.pem()).unwrap();
    CertificateDer::from_pem_slice(pair.cert.pem().as_bytes()).unwrap()
}

/// A TLS connection that trusts `cert` alone, and the certificate the server showed.
async fn tls(address: &str, cert: &CertificateDer<'static>) -> CertificateDer<'static> {
    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert.clone()).unwrap();
    // Deprecated for lack of post-quantum key exchange, like src/tls_provider.rs.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let tcp = TcpStream::connect(address).await.unwrap();
    let name = ServerName::try_from("localhost").unwrap();
    let shake = TlsConnector::from(Arc::new(config)).connect(name, tcp);
    let stream = hang("the TLS handshake", shake).await.unwrap();
    let shown = stream.get_ref().1.peer_certificates().unwrap()[0].clone();
    let mut ws = upgrade(stream).await;
    status(&mut ws).await;
    shown
}

#[tokio::test]
async fn new_connections_use_the_newest_certificate() {
    let (_echo, echo) = echo_server("127.0.0.1:0", &[]).await;
    let dir = std::env::temp_dir().join(format!("moves-tls-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&dir).unwrap();
    let (_guest, address) = guest(&echo, &["--tls", dir.to_str().unwrap()]).await;

    let mut early = TcpStream::connect(&address).await.unwrap();
    let closed = hang("the close", early.read(&mut [0u8; 1])).await;
    assert!(matches!(closed, Ok(0) | Err(_)), "{closed:?}");

    let first = place_pair(&dir);
    assert_eq!(tls(&address, &first).await, first);
    let second = place_pair(&dir);
    assert_eq!(tls(&address, &second).await, second);
    // A pair that does not match leaves the one before in use.
    let other = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    std::fs::write(dir.join("key.pem"), other.signing_key.serialize_pem()).unwrap();
    assert_eq!(tls(&address, &second).await, second);
    std::fs::remove_dir_all(&dir).unwrap();
}
