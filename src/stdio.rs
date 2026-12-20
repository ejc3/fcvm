//! fcvm's standard output and standard error, each written by a thread of its own.
//!
//! A write to either can wait: on a pipe for its reader, and on a file for the disk. An append
//! to a file whose last page is being written out waits until that page is on the disk, so a log
//! line can wait behind gigabytes that other processes wrote. `fcvm snapshot run` has one
//! runtime thread (`cli::VM_COMMAND_WORKERS`), which also carries the VM's network, so a
//! log line written on it stopped the VM's network for as long as the disk was busy.
//!
//! Lines are queued here and written in order by the stream's thread, one `write` each. fcvm's
//! own log lines never wait: past [`LOG_LIMIT`] queued bytes they are dropped, counted, and the
//! count is logged once there is room. Container output and records wait for room
//! ([`print`]), as an `await`. Both are written before the process ends
//! ([`write_out_at_exit`]). Only the output of `--non-blocking-output` may be lost there: its
//! reader may never read again.

use std::cell::Cell;
use std::io::Write;
use std::sync::{Condvar, Mutex, MutexGuard, OnceLock};
use tokio::sync::Notify;

use crate::utils::whole_line;

/// The most bytes of queued lines a log line is still added to.
const LOG_LIMIT: usize = 4 << 20;

/// The same for lines that wait for room ([`print`]). Far below [`LOG_LIMIT`], so a container
/// that writes more than its reader takes cannot push fcvm's own lines out.
const PRINT_LIMIT: usize = 256 << 10;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Stream {
    Out,
    Err,
}

struct Queue {
    lines: Vec<Vec<u8>>,
    bytes: usize,
    /// Lines dropped since the thread last took the queue.
    dropped: u64,
    /// The thread is writing lines it took.
    writing: bool,
    /// A line the process may not end without is queued, or among those being written.
    owed: bool,
    writing_owed: bool,
}

impl Queue {
    /// Add `line` unless `limit` bytes are queued or lines are being dropped; otherwise give
    /// it back. One line always fits an empty queue.
    fn add(&mut self, line: Vec<u8>, limit: usize, owed: bool) -> Result<(), Vec<u8>> {
        if self.dropped > 0 || (self.bytes > 0 && self.bytes + line.len() > limit) {
            return Err(line);
        }
        self.bytes += line.len();
        self.lines.push(line);
        self.owed |= owed;
        Ok(())
    }

    fn is_written(&self) -> bool {
        !self.writing && self.lines.is_empty() && self.dropped == 0
    }
}

struct Writer {
    stream: Stream,
    queue: Mutex<Queue>,
    /// Wakes the thread: a line was queued or dropped.
    work: Condvar,
    /// Wakes [`write_out_at_exit`]: the thread has written what it took.
    wrote: Condvar,
    /// Wakes tasks: the queue was taken, or what was taken is written.
    room: Notify,
    /// Whether the thread runs. Where the system refuses one, owed lines are written in place
    /// and the others are dropped.
    thread: OnceLock<bool>,
}

static OUT: Writer = Writer::new(Stream::Out);
static ERR: Writer = Writer::new(Stream::Err);

impl Stream {
    fn writer(self) -> &'static Writer {
        match self {
            Stream::Out => &OUT,
            Stream::Err => &ERR,
        }
    }

    fn write(self, line: &[u8]) -> std::io::Result<()> {
        match self {
            Stream::Out => {
                let mut out = std::io::stdout().lock();
                out.write_all(line)?;
                out.flush()
            }
            Stream::Err => std::io::stderr().write_all(line),
        }
    }
}

impl Writer {
    const fn new(stream: Stream) -> Self {
        Self {
            stream,
            queue: Mutex::new(Queue {
                lines: Vec::new(),
                bytes: 0,
                dropped: 0,
                writing: false,
                owed: false,
                writing_owed: false,
            }),
            work: Condvar::new(),
            wrote: Condvar::new(),
            room: Notify::const_new(),
            thread: OnceLock::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn started(&'static self) -> bool {
        *self.thread.get_or_init(|| {
            static AT_EXIT: OnceLock<bool> = OnceLock::new();
            // SAFETY: atexit only records the function, which lives as long as the process.
            let written_at_exit =
                *AT_EXIT.get_or_init(|| unsafe { libc::atexit(write_out_at_exit) } == 0);
            let name = match self.stream {
                Stream::Out => "stdout-writer",
                Stream::Err => "stderr-writer",
            };
            written_at_exit
                && std::thread::Builder::new()
                    .name(name.into())
                    .spawn(move || self.run())
                    .is_ok()
        })
    }

    /// [`Queue::add`], with the thread started and woken.
    fn push(&'static self, line: Vec<u8>, limit: usize) -> Result<(), Vec<u8>> {
        if !self.started() {
            let _ = self.stream.write(&line);
            return Ok(());
        }
        self.lock().add(line, limit, true)?;
        self.work.notify_one();
        Ok(())
    }

    fn push_or_drop(&'static self, line: Vec<u8>, owed: bool) {
        if !self.started() {
            if owed {
                let _ = self.stream.write(&line);
            }
            return;
        }
        let mut queue = self.lock();
        if queue.add(line, LOG_LIMIT, owed).is_err() {
            queue.dropped += 1;
            queue.owed |= owed;
        }
        self.work.notify_one();
    }

    fn run(&self) {
        let mut failed = false;
        loop {
            let (lines, dropped) = {
                let mut queue = self.lock();
                queue.writing = false;
                queue.writing_owed = false;
                self.wrote.notify_all();
                self.room.notify_waiters();
                while queue.lines.is_empty() && queue.dropped == 0 {
                    queue = self.work.wait(queue).unwrap_or_else(|e| e.into_inner());
                }
                queue.writing = true;
                queue.writing_owed = std::mem::take(&mut queue.owed);
                OWED.set(queue.writing_owed);
                queue.bytes = 0;
                (
                    std::mem::take(&mut queue.lines),
                    std::mem::take(&mut queue.dropped),
                )
            };
            self.room.notify_waiters();
            for line in lines {
                if let Err(error) = self.stream.write(&line) {
                    // A failed stderr has nowhere to be reported.
                    if self.stream == Stream::Out && !std::mem::replace(&mut failed, true) {
                        tracing::warn!(%error, "could not write to stdout");
                    }
                }
            }
            if dropped > 0 {
                tracing::warn!(
                    dropped,
                    stream = ?self.stream,
                    "lines were dropped: the stream took them too slowly"
                );
            }
        }
    }
}

/// Runs in `exit`, so for `std::process::exit` and for a return from `main` alike: wait until
/// every line that is owed is written. As long as the write itself would have taken, without a
/// bound.
extern "C" fn write_out_at_exit() {
    for writer in [&OUT, &ERR] {
        if writer.thread.get() != Some(&true) {
            continue;
        }
        let mut queue = writer.lock();
        while queue.owed || queue.writing_owed {
            queue = writer.wrote.wait(queue).unwrap_or_else(|e| e.into_inner());
        }
    }
}

/// Queue `text` and a newline for `stream`, waiting for room. Other tasks run meanwhile.
pub async fn print(stream: Stream, text: &str) {
    let writer = stream.writer();
    let mut line = whole_line(text);
    loop {
        // Listening before the attempt, so room made between the two is not missed.
        let mut room = std::pin::pin!(writer.room.notified());
        room.as_mut().enable();
        match writer.push(line, PRINT_LIMIT) {
            Ok(()) => return,
            Err(back) => line = back,
        }
        room.await;
    }
}

/// Queue `text` and a newline for `stream`, or drop it when the queue is full or the process ends.
pub fn print_or_drop(stream: Stream, text: &str) {
    stream.writer().push_or_drop(whole_line(text), false);
}

/// Wait until everything queued for `stream` is written.
pub async fn written(stream: Stream) {
    let writer = stream.writer();
    if writer.thread.get() != Some(&true) {
        return;
    }
    loop {
        let mut wrote = std::pin::pin!(writer.room.notified());
        wrote.as_mut().enable();
        if writer.lock().is_written() {
            return;
        }
        wrote.await;
    }
}

thread_local! {
    /// Whether the process may not end without the log lines of this thread. What a stream's
    /// thread reports about lines that may be lost may be lost too.
    static OWED: Cell<bool> = const { Cell::new(true) };
}

/// The log's writer: stderr, through its queue. tracing-subscriber writes one event per call.
struct Log;

impl Write for Log {
    fn write(&mut self, event: &[u8]) -> std::io::Result<usize> {
        ERR.push_or_drop(event.to_vec(), OWED.get());
        Ok(event.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Log to stderr what `filter` lets through. `sub_process` leaves out the time and the level,
/// which the parent that captures the lines adds; the targets stay, to show the nesting.
pub fn init_logging(filter: tracing_subscriber::EnvFilter, sub_process: bool) {
    use std::io::IsTerminal;
    // `log_internal_errors(false)`: tracing-subscriber would report a failed write with
    // eprintln!, which panics when stderr's reader is gone.
    let log = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(|| Log)
        .with_target(true)
        .log_internal_errors(false);
    if sub_process {
        log.without_time()
            .with_level(false)
            .with_ansi(false)
            .try_init()
            .ok();
    } else {
        log.with_ansi(std::io::stderr().is_terminal())
            .try_init()
            .ok();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_child::{die_with_the_spawning_thread, TestChild};
    use std::io::{BufRead, BufReader, Read};
    use std::process::{Command, Stdio};

    const LINES_ENV: &str = "FCVM_TEST_STDERR_LINES";

    const STUCK_ENV: &str = "FCVM_TEST_STUCK_STREAM";

    /// A pipe nobody reads yet as the process's `stream`, filled to its last byte.
    fn fill_a_pipe_as(stream: Stream) -> BufReader<std::io::PipeReader> {
        use std::os::fd::AsRawFd;
        let (reader, writer) = std::io::pipe().unwrap();
        let nonblocking = |on: libc::c_int| {
            // SAFETY: FIONBIO reads the int it is given.
            assert_eq!(
                unsafe { libc::ioctl(writer.as_raw_fd(), libc::FIONBIO, &on) },
                0
            );
        };
        nonblocking(1);
        while (&writer).write(b"\n").is_ok() {}
        nonblocking(0);
        let fd = match stream {
            Stream::Out => 1,
            Stream::Err => 2,
        };
        // SAFETY: both are open descriptors of this process.
        assert_eq!(unsafe { libc::dup2(writer.as_raw_fd(), fd) }, fd);
        BufReader::new(reader)
    }

    /// Prints lines that may be dropped to a stream that is stuck when the process ends, and
    /// exits with status 4.
    #[test]
    fn child_prints_what_may_be_dropped() {
        let Ok(case) = std::env::var(STUCK_ENV) else {
            return;
        };
        let line = "x".repeat(1000);
        match case.as_str() {
            "queued" => {
                let _pipe = fill_a_pipe_as(Stream::Out);
                print_or_drop(Stream::Out, &line);
                std::process::exit(4);
            }
            "no thread" => {
                let _pipe = fill_a_pipe_as(Stream::Out);
                OUT.thread.set(false).unwrap();
                print_or_drop(Stream::Out, &line);
                std::process::exit(4);
            }
            "drops reported" => {}
            other => panic!("no case {other}"),
        }

        init_logging(tracing_subscriber::EnvFilter::new("info"), true);
        let mut pipe = fill_a_pipe_as(Stream::Err);
        let mut read_to = |last: &[u8]| {
            let mut read = Vec::new();
            while read != last {
                read.clear();
                assert!(pipe.read_until(b'\n', &mut read).unwrap() > 0);
            }
        };
        let mut n = 0;
        let mut drop_some = || {
            let stuck = || {
                let queue = ERR.lock();
                queue.writing && queue.dropped > 0
            };
            while !stuck() {
                n += 1;
                print_or_drop(Stream::Err, &format!("{n} {line}"));
            }
        };
        // The thread is stuck in the first lines, and the queue holds those from `first` to
        // `last` and has dropped some.
        drop_some();
        let (first, last) = {
            let queue = ERR.lock();
            (queue.lines[0].clone(), queue.lines.last().unwrap().clone())
        };
        // Then it is stuck in those, with a full queue behind them.
        read_to(&first);
        drop_some();
        // Then it has reported the drops, and is stuck in the lines after them.
        read_to(&last);
        while ERR.lock().dropped > 0 {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        std::process::exit(4);
    }

    /// A reader that has stopped for good does not keep a process that may drop its output
    /// from ending.
    fn exits_with_a_stuck_stream(case: &str) {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", "stdio::tests::child_prints_what_may_be_dropped"])
            .arg("--nocapture")
            .env(STUCK_ENV, case);
        die_with_the_spawning_thread(&mut command);
        let mut child = TestChild::new(command.spawn().unwrap());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "{case}: the process waits for a reader that has stopped"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        assert_eq!(status.code(), Some(4), "{case}: {status}");
    }

    #[test]
    fn an_exit_does_not_wait_for_lines_that_may_be_dropped() {
        exits_with_a_stuck_stream("queued");
    }

    #[test]
    fn an_exit_does_not_wait_for_the_report_of_such_lines() {
        exits_with_a_stuck_stream("drops reported");
    }

    #[test]
    fn lines_that_may_be_dropped_are_not_written_in_place() {
        exits_with_a_stuck_stream("no thread");
    }

    /// Logs as many lines of 1 KiB as LINES_ENV says to a stderr nobody reads yet, says so on
    /// stdout, and exits with status 3.
    #[test]
    fn child_logs_and_exits() {
        let Ok(lines) = std::env::var(LINES_ENV) else {
            return;
        };
        init_logging(tracing_subscriber::EnvFilter::new("info"), true);
        for n in 0..lines.parse().unwrap() {
            tracing::info!("line {n} {}", "x".repeat(1000));
        }
        println!("\nall logged");
        std::process::exit(3);
    }

    /// The numbers of the lines `child_logs_and_exits` wrote, and how many it says it dropped.
    /// Its stderr is a pipe that is read only after it has logged them all.
    fn logged(lines: usize) -> (Vec<usize>, usize) {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "stdio::tests::child_logs_and_exits",
                "--nocapture",
            ])
            .env(LINES_ENV, lines.to_string())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        die_with_the_spawning_thread(&mut command);
        let mut child = TestChild::new(command.spawn().unwrap());
        let (said, all_logged) = std::sync::mpsc::channel();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        std::thread::spawn(move || {
            for line in stdout.lines().map_while(Result::ok) {
                if line == "all logged" {
                    let _ = said.send(());
                }
            }
        });
        let waited = all_logged.recv_timeout(std::time::Duration::from_secs(20));
        if waited.is_err() {
            let _ = child.kill();
        }
        let mut log = String::new();
        child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut log)
            .unwrap();
        let status = child.wait().unwrap();
        waited.expect("logging waited for the reader of stderr");
        assert_eq!(status.code(), Some(3), "{status}");
        let number = |line: &str, after: &str| -> Option<usize> {
            let rest = line.split_once(after)?.1;
            rest.split(' ').next()?.parse().ok()
        };
        (
            log.lines().filter_map(|l| number(l, ": line ")).collect(),
            log.lines().filter_map(|l| number(l, " dropped=")).sum(),
        )
    }

    #[test]
    fn an_exit_writes_the_lines_still_queued() {
        let (written, dropped) = logged(1000);
        assert_eq!(written, (0..1000).collect::<Vec<_>>());
        assert_eq!(dropped, 0);
    }

    #[test]
    fn lines_past_the_limit_are_counted_not_waited_for() {
        let (written, dropped) = logged(10_000);
        assert!(dropped > 0, "10 MB fitted a queue of {LOG_LIMIT} bytes");
        assert_eq!(written.len() + dropped, 10_000);
        assert!(written.is_sorted(), "the lines are out of order");
    }
}
