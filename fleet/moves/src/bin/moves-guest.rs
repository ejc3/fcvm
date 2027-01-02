//! The VM's program in the moves demo (docs/fleet/moves.md): the WebSocket that browsers hold
//! into the VM, and the VM's one connection to the echo server.
//!
//! A move can silence every connection for many seconds, so silence ends none of them, and no
//! TCP keepalive or user timeout is set.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{bail, Context};
use clap::Parser;
use fleet_moves::tls::Certs;
use fleet_moves::{Allowance, Count, Out, Status};
use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, Semaphore};
use tokio::time::{interval, sleep, timeout, Instant, MissedTickBehavior};
use tokio_rustls::TlsAcceptor;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, WebSocketConfig};
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tokio_tungstenite::{accept_async_with_config, WebSocketStream};

const MESSAGE_MAX: usize = 128;
const RATE: u32 = 40;
/// The VM's clock stands still while it moves, so what a browser sent meanwhile earns nothing: room
/// for all that a page sends in two long moves in a row (MAX_OUTSTANDING in fleet/web/core/moves.ts).
const BURST: u32 = 700;
/// Echoes waiting for a browser that does not read. A whole burst fits, with room to spare, so
/// only a browser that is behind fills it.
const BEHIND: usize = BURST as usize + 8;
/// For the TLS and WebSocket handshakes together.
const HANDSHAKE: Duration = Duration::from_secs(10);
/// Connections in their handshake (or being told that the VM is full) at once.
const HANDSHAKES: usize = 256;
/// For a close frame to be written and the browser to hang up.
const CLOSE: Duration = Duration::from_secs(5);
/// For the echo server to answer a SYN. No connection exists yet that this could end.
const CONNECT: Duration = Duration::from_secs(10);
const PAUSE_MIN: Duration = Duration::from_millis(100);
const PAUSE_MAX: Duration = Duration::from_secs(5);

#[derive(Parser)]
struct Args {
    #[arg(long, default_value = "0.0.0.0:443")]
    listen: SocketAddr,
    /// The echo server.
    #[arg(long)]
    echo: SocketAddr,
    /// Directory of cert.pem and key.pem. They may appear and change while the program runs.
    #[arg(long, required_unless_present = "plain", conflicts_with = "plain")]
    tls: Option<PathBuf>,
    /// No TLS, for tests.
    #[arg(long)]
    plain: bool,
    #[arg(long, default_value_t = 500)]
    max_browsers: usize,
}

struct Vm {
    start: Instant,
    /// The outward connection: its id, whether it is up, and its numbers.
    out: Mutex<(String, bool, Count)>,
    browsers: Semaphore,
}

impl Vm {
    fn now(&self) -> Duration {
        self.start.elapsed()
    }

    fn status(&self, conn: &str) -> Message {
        let now = self.now();
        let mut out = self.out.lock().unwrap();
        let (id, up, count) = &mut *out;
        let out = if id.is_empty() {
            Out::default()
        } else {
            Out {
                conn: id.clone(),
                up: *up,
                lines: count.lines,
                lost: count.lost,
                age_ms: count.age(now).as_millis() as u64,
            }
        };
        let status = Status {
            v: 1,
            conn: conn.into(),
            out,
        };
        Message::text(serde_json::to_string(&status).expect("a status serializes"))
    }
}

/// One connection to the echo server, until it ends or fails.
async fn outward(vm: &Vm, echo: SocketAddr) -> anyhow::Result<()> {
    let stream = timeout(CONNECT, TcpStream::connect(echo)).await??;
    stream.set_nodelay(true)?;
    let since = vm.now();
    let (read, mut write) = stream.into_split();
    let mut read = BufReader::new(read);
    let send = async {
        let mut tick = interval(Duration::from_millis(100));
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        for n in 0u64.. {
            tick.tick().await;
            write.write_all(format!("{n}\n").as_bytes()).await?;
        }
        Ok(())
    };
    let receive = async {
        let mut line = String::new();
        let mut counts = false;
        loop {
            line.clear();
            (&mut read).take(32).read_line(&mut line).await?;
            let n = line.strip_suffix('\n').context("the echo server hung up")?;
            let n = n.parse()?;
            let mut out = vm.out.lock().unwrap();
            // Only the first line shows that the server is there: a proxy on the way may take a
            // connection that it cannot make.
            if !std::mem::replace(&mut counts, true) {
                *out = (uuid::Uuid::new_v4().to_string(), true, Count::new(since));
            }
            out.2.returned(n);
        }
    };
    tokio::select! {
        sent = send => sent,
        received = receive => received,
    }
}

async fn keep_outward(vm: Arc<Vm>, echo: SocketAddr) {
    let mut pause = PAUSE_MIN;
    loop {
        let ended = outward(&vm, echo).await;
        {
            let mut out = vm.out.lock().unwrap();
            if out.1 {
                out.1 = false;
                out.2.end(vm.now());
                // A server that takes a connection and drops it gets a growing pause too.
                if out.2.lines > 0 {
                    pause = PAUSE_MIN;
                }
            }
        }
        if let Err(e) = ended {
            eprintln!("echo server: {e:#}");
        }
        sleep(pause).await;
        pause = (pause * 2).min(PAUSE_MAX);
    }
}

async fn close<S>(ws: &mut WebSocketStream<S>, code: CloseCode)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let _ = timeout(CLOSE, async {
        let frame = CloseFrame {
            code,
            reason: "".into(),
        };
        ws.send(Message::Close(Some(frame))).await?;
        // Closing with unread input resets the connection, which can lose the close frame.
        let mut sink = [0u8; 512];
        while ws.get_mut().read(&mut sink).await? > 0 {}
        Ok::<_, WsError>(())
    })
    .await;
}

/// Echoes a browser's numbers until it leaves or breaks a limit.
async fn serve<S>(vm: &Vm, ws: &mut WebSocketStream<S>) -> Option<CloseCode>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let conn = uuid::Uuid::new_v4().to_string();
    let (mut sink, mut stream) = ws.split();
    let (echo, mut queued) = mpsc::channel(BEHIND);
    let receive = async {
        let mut allowance = Allowance::new(RATE, BURST, vm.now());
        let mut next = 0u64;
        while let Some(message) = stream.next().await {
            let message = match message {
                Ok(Message::Close(_)) => return None,
                Ok(message) => message,
                Err(WsError::Capacity(_)) => return Some(CloseCode::Policy),
                Err(_) => return None,
            };
            if !allowance.take(vm.now()) {
                return Some(CloseCode::Policy);
            }
            match &message {
                Message::Text(text) if text.as_str() == next.to_string() => {}
                Message::Ping(_) | Message::Pong(_) => continue,
                _ => return Some(CloseCode::Policy),
            }
            next += 1;
            if echo.try_send(message).is_err() {
                return Some(CloseCode::Policy);
            }
        }
        None
    };
    let send = async {
        let mut tick = interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            let message = tokio::select! {
                biased;
                _ = tick.tick() => vm.status(&conn),
                Some(message) = queued.recv() => message,
            };
            if sink.send(message).await.is_err() {
                return;
            }
        }
    };
    tokio::select! {
        code = receive => code,
        () = send => None,
    }
}

async fn browser<S>(vm: &Vm, stream: S, handshake: tokio::sync::OwnedSemaphorePermit, by: Instant)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let config = WebSocketConfig::default()
        .read_buffer_size(1024)
        .write_buffer_size(0)
        .max_message_size(Some(MESSAGE_MAX))
        .max_frame_size(Some(MESSAGE_MAX));
    let accept = accept_async_with_config(stream, Some(config));
    let Ok(Ok(mut ws)) = tokio::time::timeout_at(by, accept).await else {
        return;
    };
    let Ok(_place) = vm.browsers.try_acquire() else {
        return close(&mut ws, CloseCode::Again).await;
    };
    drop(handshake);
    match serve(vm, &mut ws).await {
        Some(code) => close(&mut ws, code).await,
        // Sends the reply to a browser's close.
        None => drop(timeout(CLOSE, ws.flush()).await),
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    let certs = args.tls.map(|dir| Arc::new(Certs::new(dir)));
    if certs.is_none() && !args.plain {
        bail!("--tls or --plain is required");
    }
    let listener = TcpListener::bind(args.listen).await?;
    println!("{}", listener.local_addr()?);
    let start = Instant::now();
    let vm = Arc::new(Vm {
        start,
        out: Mutex::new((String::new(), false, Count::new(Duration::ZERO))),
        browsers: Semaphore::new(args.max_browsers),
    });
    tokio::spawn(keep_outward(vm.clone(), args.echo));
    let handshakes = Arc::new(Semaphore::new(HANDSHAKES));
    loop {
        let stream = match listener.accept().await {
            Ok((stream, _)) => stream,
            Err(e) => {
                eprintln!("accept: {e}");
                sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let Ok(handshake) = handshakes.clone().try_acquire_owned() else {
            continue;
        };
        let _ = stream.set_nodelay(true);
        let (vm, certs) = (vm.clone(), certs.clone());
        tokio::spawn(async move {
            let by = Instant::now() + HANDSHAKE;
            let Some(certs) = certs else {
                return browser(&vm, stream, handshake, by).await;
            };
            let Some(config) = certs.current() else {
                return;
            };
            let tls = TlsAcceptor::from(config).accept(stream);
            if let Ok(Ok(stream)) = tokio::time::timeout_at(by, tls).await {
                browser(&vm, stream, handshake, by).await;
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_long_moves_in_a_row_cost_a_page_nothing() {
        const MAX_OUTSTANDING: u32 = 300;
        let page = include_str!("../../../web/core/moves.ts");
        assert!(page.contains(&format!("MAX_OUTSTANDING = {MAX_OUTSTANDING};")));
        let mut allowance = Allowance::new(RATE, BURST, Duration::ZERO);
        for at in [0, 2] {
            for line in 0..MAX_OUTSTANDING {
                assert!(allowance.take(Duration::from_secs(at)), "{line} at {at} s");
            }
        }
    }
}
