//! `tokio::io::copy_bidirectional` for two TCP streams, moving bulk data with splice(2).
//!
//! A direction starts by copying through a small buffer, so a short exchange costs what
//! it did before and makes no pipe. The first read that fills the buffer moves that
//! direction to a pipe: socket to pipe to socket, without the bytes entering fcvm.
//!
//! Waiting: splice reports EAGAIN for either end. Socket to pipe can mean an empty socket
//! or a full pipe, pipe to socket an empty pipe or a full socket. tokio's readiness is
//! edge triggered and EAGAIN clears it, so clearing a socket's readiness because the pipe
//! caused the EAGAIN would wait for an event that never comes. Therefore the pipe is
//! filled only when it is empty and then drained completely: on the way in EAGAIN can
//! only be the socket, and on the way out, with bytes in the pipe, only the socket.
//!
//! Memory: a pipe keeps the default size, 16 pages, and the relays of this process have at
//! most [`PIPES`] open: 8192 x 64 KiB = 512 MiB with 4 KiB pages. A direction that gets none
//! copies, and asks again at the next read that fills its buffer. A direction that has had
//! nothing to read for [`QUIET`] closes its pipe and copies again. Each direction keeps its
//! buffer for as long as the connection is open, so a quiet connection holds 2 x 8 KiB.

use std::io;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::time::Duration;

use nix::fcntl::OFlag;
use nix::sys::socket::{recv, MsgFlags};
use tokio::io::{AsyncReadExt, AsyncWriteExt, Interest};
use tokio::net::tcp::{ReadHalf, WriteHalf};
use tokio::net::TcpStream;
use tokio::sync::{Semaphore, SemaphorePermit};
use tracing::debug;

/// The size of `copy_bidirectional`'s buffers.
const BUFFER: usize = 8 * 1024;
/// How long a direction with an empty pipe waits for its socket before it closes the pipe.
const QUIET: Duration = Duration::from_secs(10);
/// The most one splice from a socket asks for; the pipe's size bounds it further.
const SPLICE_MAX: usize = 1 << 20;
/// A direction yields to the runtime after moving this much by splice.
const YIELD_BYTES: usize = 1 << 20;
/// The most pipes the relays of this process have open, at two descriptors each.
pub(super) const PIPES: usize = 8192;

/// The pipes that may still be opened.
static FREE_PIPES: Semaphore = Semaphore::const_new(PIPES);

struct Pipe {
    /// The read end.
    output: OwnedFd,
    /// The write end.
    input: OwnedFd,
    /// Given back after the two ends have closed, being declared after them.
    _place: SemaphorePermit<'static>,
    /// Dropped after the two ends, being declared after them.
    #[cfg(test)]
    _open: tests::OpenPipe,
}

/// The settings of a relay; tests replace some and observe through others.
#[derive(Clone)]
struct Params {
    make_pipe: fn() -> io::Result<(OwnedFd, OwnedFd)>,
    free_pipes: &'static Semaphore,
    quiet: Duration,
    /// Told when a socket is full while the pipe holds bytes for it.
    #[cfg(test)]
    full: std::sync::Arc<tokio::sync::Notify>,
    /// The pipes that are open.
    #[cfg(test)]
    open: std::sync::Arc<tokio::sync::watch::Sender<usize>>,
}

impl Default for Params {
    fn default() -> Params {
        Params {
            make_pipe,
            free_pipes: &FREE_PIPES,
            quiet: QUIET,
            #[cfg(test)]
            full: Default::default(),
            #[cfg(test)]
            open: Default::default(),
        }
    }
}

impl Params {
    /// A new pipe, or `None` while as many are open as may be.
    fn pipe(&self) -> io::Result<Option<Pipe>> {
        let Ok(place) = self.free_pipes.try_acquire() else {
            return Ok(None);
        };
        let (output, input) = (self.make_pipe)()?;
        Ok(Some(Pipe {
            output,
            input,
            _place: place,
            #[cfg(test)]
            _open: tests::OpenPipe::count(&self.open),
        }))
    }
}

/// What one direction did.
#[derive(Debug, Default)]
struct Moved {
    bytes: u64,
    /// Pipes it made.
    pipes: u32,
}

/// Relay between `a` and `b` until both directions have ended, and return the bytes moved
/// from `a` to `b` and from `b` to `a`.
///
/// As `tokio::io::copy_bidirectional`: end of stream on one side shuts down writing on the
/// other once everything read has been written, and the other direction goes on. An error
/// in either direction ends both. Dropping the future closes its pipes.
pub(crate) async fn copy_bidirectional(
    a: &mut TcpStream,
    b: &mut TcpStream,
) -> io::Result<(u64, u64)> {
    let (ab, ba) = relay(a, b, &Params::default()).await?;
    Ok((ab.bytes, ba.bytes))
}

async fn relay(
    a: &mut TcpStream,
    b: &mut TcpStream,
    params: &Params,
) -> io::Result<(Moved, Moved)> {
    let (a_read, a_write) = a.split();
    let (b_read, b_write) = b.split();
    tokio::try_join!(
        one_way(a_read, b_write, params),
        one_way(b_read, a_write, params)
    )
}

async fn one_way(
    mut from: ReadHalf<'_>,
    mut to: WriteHalf<'_>,
    params: &Params,
) -> io::Result<Moved> {
    let mut moved = Moved::default();
    let mut buf = vec![0; BUFFER];
    let mut may_splice = true;
    loop {
        let n = from.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        to.write_all(&buf[..n]).await?;
        moved.bytes += n as u64;
        if n == buf.len() && may_splice {
            match params.pipe() {
                Ok(Some(pipe)) => {
                    moved.pipes += 1;
                    let end = splice_until_quiet(
                        &from,
                        &mut to,
                        pipe,
                        &mut buf,
                        &mut moved.bytes,
                        params,
                    )
                    .await?;
                    if matches!(end, End::Stream) {
                        break;
                    }
                }
                Ok(None) => {}
                Err(e) => {
                    debug!(error = %e, "relay: no pipe, copying");
                    may_splice = false;
                }
            }
        }
    }
    to.shutdown().await?;
    Ok(moved)
}

/// How bytes left the source socket.
enum Taken {
    /// Into the pipe.
    Spliced(usize),
    /// Into the buffer.
    Read(usize),
}

/// Why splicing stopped.
enum End {
    /// End of stream.
    Stream,
    /// Nothing to read for the quiet time.
    Quiet,
}

/// Move `from` to `to` through `pipe` until end of stream or a quiet spell, and close the
/// pipe. The pipe is empty at the top of the loop (see the module comment).
async fn splice_until_quiet(
    from: &ReadHalf<'_>,
    to: &mut WriteHalf<'_>,
    pipe: Pipe,
    buf: &mut [u8],
    bytes: &mut u64,
    params: &Params,
) -> io::Result<End> {
    let source: &TcpStream = from.as_ref();
    let mut since_yield = 0;
    loop {
        // Cancelling this wait loses nothing: the closure moves bytes only as it returns.
        let wait = source.async_io(Interest::READABLE, || {
            match splice(source.as_raw_fd(), pipe.input.as_raw_fd(), SPLICE_MAX) {
                Ok(n) if n > 0 => Ok(Taken::Spliced(n)),
                Err(e) if e.kind() != io::ErrorKind::WouldBlock => Err(e),
                // splice stops at TCP urgent data: it reports EAGAIN, or end of
                // stream if the FIN is in, with data still queued behind it. recv
                // steps over the urgent byte, as the copying loop does, and says
                // which of the two the socket really is.
                _ => recv(source.as_raw_fd(), buf, MsgFlags::MSG_DONTWAIT)
                    .map(Taken::Read)
                    .map_err(io::Error::from),
            }
        });
        let Ok(taken) = tokio::time::timeout(params.quiet, wait).await else {
            return Ok(End::Quiet);
        };
        let n = match taken? {
            Taken::Read(0) => return Ok(End::Stream),
            Taken::Read(n) => {
                to.write_all(&buf[..n]).await?;
                *bytes += n as u64;
                n
            }
            Taken::Spliced(n) => {
                let sink: &TcpStream = to.as_ref();
                let mut in_pipe = n;
                while in_pipe > 0 {
                    let written = sink
                        .async_io(Interest::WRITABLE, || {
                            let result = splice(pipe.output.as_raw_fd(), sink.as_raw_fd(), in_pipe);
                            #[cfg(test)]
                            if matches!(&result, Err(e) if e.kind() == io::ErrorKind::WouldBlock) {
                                params.full.notify_one();
                            }
                            result
                        })
                        .await?;
                    if written == 0 {
                        return Err(io::ErrorKind::WriteZero.into());
                    }
                    in_pipe -= written;
                    *bytes += written as u64;
                }
                n
            }
        };
        // tokio's cooperative budget counts these operations, not their size.
        since_yield += n;
        if since_yield >= YIELD_BYTES {
            since_yield = 0;
            tokio::task::yield_now().await;
        }
    }
}

fn splice(from: RawFd, to: RawFd, len: usize) -> io::Result<usize> {
    loop {
        // SAFETY: no pointer but the two null offsets, which pipes and sockets require.
        let n = unsafe {
            libc::splice(
                from,
                std::ptr::null_mut(),
                to,
                std::ptr::null_mut(),
                len,
                libc::SPLICE_F_MOVE | libc::SPLICE_F_NONBLOCK,
            )
        };
        if n >= 0 {
            return Ok(n as usize);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

fn make_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    Ok(nix::unistd::pipe2(OFlag::O_CLOEXEC | OFlag::O_NONBLOCK)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;
    use std::sync::Arc;
    use tokio::net::{TcpListener, TcpSocket};
    use tokio::sync::watch;
    use tokio::task::JoinHandle;

    /// Counts one open pipe while it lives.
    pub(super) struct OpenPipe(Arc<watch::Sender<usize>>);

    impl OpenPipe {
        pub(super) fn count(open: &Arc<watch::Sender<usize>>) -> OpenPipe {
            open.send_modify(|open| *open += 1);
            OpenPipe(open.clone())
        }
    }

    impl Drop for OpenPipe {
        fn drop(&mut self) {
            self.0.send_modify(|open| *open -= 1);
        }
    }

    async fn guard<T>(what: &str, wait: impl Future<Output = T>) -> T {
        tokio::time::timeout(Duration::from_secs(120), wait)
            .await
            .unwrap_or_else(|_| panic!("hung waiting for {what}"))
    }

    /// A connected pair on loopback, with small socket buffers when `small`.
    async fn pair(small: bool) -> (TcpStream, TcpStream) {
        let socket = || {
            let socket = TcpSocket::new_v4().unwrap();
            if small {
                socket.set_send_buffer_size(16 * 1024).unwrap();
                socket.set_recv_buffer_size(16 * 1024).unwrap();
            }
            socket
        };
        let listening = socket();
        listening.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let listener: TcpListener = listening.listen(1).unwrap();
        let connect = socket().connect(listener.local_addr().unwrap());
        let (near, far) = tokio::join!(connect, listener.accept());
        (near.unwrap(), far.unwrap().0)
    }

    struct Relayed {
        client: TcpStream,
        server: TcpStream,
        relay: JoinHandle<io::Result<(Moved, Moved)>>,
    }

    async fn relayed(params: Params, small: bool) -> Relayed {
        let (client, mut near) = pair(small).await;
        let (mut far, server) = pair(small).await;
        let relay = tokio::spawn(async move { relay(&mut near, &mut far, &params).await });
        Relayed {
            client,
            server,
            relay,
        }
    }

    /// Bytes that differ at every offset a reordering or a gap could move them to.
    fn pattern(len: usize, seed: u64) -> Vec<u8> {
        (0..len as u64 / 8)
            .flat_map(|word| (word ^ (seed << 56)).to_le_bytes())
            .collect()
    }

    async fn send(stream: &mut (impl AsyncWriteExt + Unpin), data: &[u8]) {
        guard("a send", stream.write_all(data)).await.unwrap();
        guard("a shutdown", stream.shutdown()).await.unwrap();
    }

    async fn receive(stream: &mut (impl AsyncReadExt + Unpin)) -> Vec<u8> {
        let mut got = Vec::new();
        guard("end of stream", stream.read_to_end(&mut got))
            .await
            .unwrap();
        got
    }

    fn assert_same(got: &[u8], sent: &[u8]) {
        assert_eq!(got.len(), sent.len(), "bytes received");
        let differs = got.iter().zip(sent).position(|(got, sent)| got != sent);
        assert_eq!(differs, None, "first byte that differs");
    }

    async fn finished(relay: JoinHandle<io::Result<(Moved, Moved)>>) -> io::Result<(Moved, Moved)> {
        guard("the relay to end", relay).await.unwrap()
    }

    /// Send `len` bytes each way at once and check both arrive.
    async fn both_ways(params: Params, len: usize) -> (Moved, Moved) {
        let Relayed {
            mut client,
            mut server,
            relay,
        } = relayed(params, false).await;
        let (up, down) = (pattern(len, 1), pattern(len, 2));
        {
            let (mut client_read, mut client_write) = client.split();
            let (mut server_read, mut server_write) = server.split();
            let (_, _, got_up, got_down) = tokio::join!(
                send(&mut client_write, &up),
                send(&mut server_write, &down),
                receive(&mut server_read),
                receive(&mut client_read),
            );
            assert_same(&got_up, &up);
            assert_same(&got_down, &down);
        }
        let moved = finished(relay).await.unwrap();
        assert_eq!((moved.0.bytes, moved.1.bytes), (len as u64, len as u64));
        moved
    }

    #[tokio::test]
    async fn bulk_arrives_whole_and_in_order_both_ways() {
        let (ab, ba) = both_ways(Params::default(), 48 << 20).await;
        assert!(ab.pipes > 0 && ba.pipes > 0, "both directions splice");
    }

    #[tokio::test]
    async fn a_refused_pipe_falls_back_to_copying() {
        let params = Params {
            make_pipe: || Err(io::Error::from_raw_os_error(libc::EMFILE)),
            ..Params::default()
        };
        let (ab, ba) = both_ways(params, 8 << 20).await;
        assert!(ab.pipes == 0 && ba.pipes == 0);
    }

    #[tokio::test]
    async fn a_short_exchange_makes_no_pipe() {
        let Relayed {
            mut client,
            mut server,
            relay,
        } = relayed(Params::default(), false).await;
        send(&mut client, b"request").await;
        assert_eq!(receive(&mut server).await, b"request");
        send(&mut server, b"response").await;
        assert_eq!(receive(&mut client).await, b"response");
        let (ab, ba) = finished(relay).await.unwrap();
        assert!(ab.pipes == 0 && ba.pipes == 0);
        assert_eq!((ab.bytes, ba.bytes), (7, 8));
    }

    #[tokio::test]
    async fn a_reader_that_starts_late_gets_everything() {
        let params = Params::default();
        let full = params.full.clone();
        let Relayed {
            mut client,
            mut server,
            relay,
        } = relayed(params, true).await;
        // Far more than the small socket buffers and one pipe can hold.
        let sent = pattern(32 << 20, 3);
        let data = sent.clone();
        let sender = tokio::spawn(async move {
            send(&mut client, &data).await;
            client
        });
        guard("the relay to find the receiver full", full.notified()).await;
        assert!(!sender.is_finished(), "the sender is blocked");
        assert_same(&receive(&mut server).await, &sent);
        let _client = guard("the sender", sender).await.unwrap();
        drop(server);
        relay.abort();
    }

    #[tokio::test]
    async fn a_half_closed_client_still_gets_the_reply() {
        let Relayed {
            mut client,
            mut server,
            relay,
        } = relayed(Params::default(), false).await;
        let (request, reply) = (pattern(1 << 20, 4), pattern(16 << 20, 5));
        let (_, got) = tokio::join!(send(&mut client, &request), receive(&mut server));
        assert_same(&got, &request);
        let (_, got) = tokio::join!(send(&mut server, &reply), receive(&mut client));
        assert_same(&got, &reply);
        let (ab, ba) = finished(relay).await.unwrap();
        assert!(ab.pipes > 0 && ba.pipes > 0);
    }

    #[tokio::test]
    async fn a_reset_from_one_side_ends_the_relay() {
        // Before any pipe, and once the direction splices.
        for len in [64, 1 << 20] {
            let Relayed {
                mut client,
                mut server,
                relay,
            } = relayed(Params::default(), false).await;
            let sent = pattern(len, 6);
            let mut got = vec![0; sent.len()];
            let (wrote, read) = guard("the first bytes", async {
                tokio::join!(client.write_all(&sent), server.read_exact(&mut got))
            })
            .await;
            wrote.unwrap();
            read.unwrap();
            client.set_zero_linger().unwrap();
            drop(client);
            // The server stays open and silent, so only the error can end the relay.
            let error = finished(relay).await.expect_err("a reset is an error");
            assert_eq!(error.kind(), io::ErrorKind::ConnectionReset);
            assert_eq!(receive(&mut server).await, b"");
        }
    }

    /// Send `len` bytes from the client and check the server gets them, both left open.
    async fn pass(client: &mut TcpStream, server: &mut TcpStream, len: usize, seed: u64) {
        let sent = pattern(len, seed);
        let mut got = vec![0; sent.len()];
        let (wrote, read) = guard("a transfer", async {
            tokio::join!(client.write_all(&sent), server.read_exact(&mut got))
        })
        .await;
        wrote.unwrap();
        read.unwrap();
        assert_same(&got, &sent);
    }

    #[tokio::test]
    async fn a_quiet_direction_closes_its_pipe_and_makes_another() {
        let params = Params {
            quiet: Duration::from_millis(100),
            ..Params::default()
        };
        let mut open = params.open.subscribe();
        let Relayed {
            mut client,
            mut server,
            relay,
        } = relayed(params, false).await;
        pass(&mut client, &mut server, 4 << 20, 8).await;
        guard("the quiet pipe to close", open.wait_for(|open| *open == 0))
            .await
            .unwrap();
        pass(&mut client, &mut server, 4 << 20, 9).await;
        drop((client, server));
        let (ab, _) = finished(relay).await.unwrap();
        assert!(ab.pipes >= 2, "made {} pipes", ab.pipes);
    }

    #[tokio::test]
    async fn a_direction_copies_while_no_pipe_is_free_and_splices_once_one_is() {
        let free_pipes: &'static Semaphore = Box::leak(Box::new(Semaphore::new(1)));
        let params = Params {
            free_pipes,
            ..Params::default()
        };
        let open = params.open.subscribe();
        let taken = free_pipes.try_acquire().unwrap();
        let Relayed {
            mut client,
            mut server,
            relay,
        } = relayed(params, false).await;
        pass(&mut client, &mut server, 4 << 20, 11).await;
        assert_eq!(*open.borrow(), 0, "a pipe beyond the limit");
        drop(taken);
        pass(&mut client, &mut server, 4 << 20, 12).await;
        assert_eq!(*open.borrow(), 1, "the free pipe is used");
        drop((client, server));
        finished(relay).await.unwrap();
        assert_eq!(free_pipes.available_permits(), 1, "the pipe is given back");
    }

    #[tokio::test]
    async fn dropping_the_relay_closes_its_pipes() {
        let params = Params::default();
        let mut open = params.open.subscribe();
        let Relayed {
            mut client,
            mut server,
            relay,
        } = relayed(params, false).await;
        pass(&mut client, &mut server, 1 << 20, 10).await;
        assert_eq!(*open.borrow(), 1);
        relay.abort();
        guard("the pipe to close", open.wait_for(|open| *open == 0))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn urgent_data_does_not_stall_a_spliced_direction() {
        let Relayed {
            mut client,
            mut server,
            relay,
        } = relayed(Params::default(), false).await;
        let bulk = pattern(1 << 20, 7);
        let mut got = vec![0; bulk.len()];
        let (wrote, read) = guard("the bulk", async {
            tokio::join!(client.write_all(&bulk), server.read_exact(&mut got))
        })
        .await;
        wrote.unwrap();
        read.unwrap();

        client.write_all(b"abc").await.unwrap();
        nix::sys::socket::send(client.as_raw_fd(), b"!", MsgFlags::MSG_OOB).unwrap();
        send(&mut client, b"defgh").await;
        // The urgent byte is out of band and is dropped, as copy_bidirectional drops it.
        assert_eq!(receive(&mut server).await, b"abcdefgh");
        drop(server);
        let (ab, _) = finished(relay).await.unwrap();
        assert!(ab.pipes > 0);
    }
}
