//! The echo server of the moves demo: returns every byte (docs/fleet/moves.md).

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use clap::Parser;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio::time::timeout;

#[derive(Parser)]
struct Args {
    #[arg(long)]
    listen: SocketAddr,
    /// Connections at once.
    #[arg(long, default_value_t = 16)]
    max: usize,
    /// Seconds without a byte after which a connection is taken to be dead. A VM that was lost
    /// sends no FIN, and its connection would hold a place for good.
    #[arg(long, default_value_t = 600)]
    idle: u64,
}

async fn echo(mut stream: TcpStream, idle: Duration) {
    let _ = stream.set_nodelay(true);
    let mut buf = [0u8; 4096];
    while let Ok(Ok(n @ 1..)) = timeout(idle, stream.read(&mut buf)).await {
        if !matches!(timeout(idle, stream.write_all(&buf[..n])).await, Ok(Ok(()))) {
            break;
        }
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    let listener = TcpListener::bind(args.listen).await?;
    println!("{}", listener.local_addr()?);
    let places = Arc::new(Semaphore::new(args.max));
    let idle = Duration::from_secs(args.idle);
    loop {
        let stream = match listener.accept().await {
            Ok((stream, _)) => stream,
            Err(e) => {
                eprintln!("accept: {e}");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        // One over the limit is closed at once.
        if let Ok(place) = places.clone().try_acquire_owned() {
            tokio::spawn(async move {
                echo(stream, idle).await;
                drop(place);
            });
        }
    }
}
