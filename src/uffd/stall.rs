//! Says in the log when a call of the memory server takes over a second while a page fault of
//! the guest can be waiting for it.
//!
//! A fault is answered with the bytes of the memory file. When the read of them, or the copy
//! into the guest, does not return, the guest stands still and nothing else says why: the
//! thread is inside the kernel and logs nothing. So each such call is marked where it is made
//! ([`enter`]), and a thread of the server looks at the marks four times a second ([`watch`]).

use std::cell::Cell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};

use tracing::{info, warn};

/// How long a call may take before the log says so. The next lines come after twice the time
/// of the one before.
const LIMIT: Duration = Duration::from_secs(1);
const TICK: Duration = Duration::from_millis(250);

/// What a thread of the memory server is doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u64)]
pub(super) enum Call {
    /// Reading a fault's page out of the memory file.
    Read = 1,
    /// Filling pages of the guest, which reads what is not in the page cache.
    Fill = 2,
    /// The handler waiting for the copies in flight, to read the guest's next faults.
    Gate = 3,
    /// Listing the holes of the memory file. No fault waits for the list, but on some
    /// filesystems the reads of the file wait for the walk.
    Holes = 4,
}

impl Call {
    fn of(turn: u64) -> Option<Self> {
        [Self::Read, Self::Fill, Self::Gate, Self::Holes]
            .into_iter()
            .find(|call| *call as u64 == turn & KIND)
    }

    fn text(self) -> &'static str {
        match self {
            Self::Read => "reading a page of the memory file",
            Self::Fill => "copying pages of the memory file into the guest",
            Self::Gate => "waiting for the copies in flight before the next faults are read",
            Self::Holes => "listing the holes of the memory file",
        }
    }
}

/// The bits of a mark that say which call; the rest count the calls.
const KIND: u64 = 7;

/// One thread's mark: the number of its calls, and the [`Call`] it is in, 0 for none.
#[derive(Default)]
struct Mark {
    thread: String,
    turn: AtomicU64,
}

static MARKS: Mutex<Vec<Weak<Mark>>> = Mutex::new(Vec::new());

thread_local! {
    static MARK: Arc<Mark> = {
        let mark = Arc::new(Mark {
            thread: std::thread::current().name().unwrap_or("unnamed").to_string(),
            turn: AtomicU64::new(0),
        });
        let mut marks = MARKS.lock().unwrap_or_else(PoisonError::into_inner);
        marks.retain(|mark| mark.strong_count() > 0);
        marks.push(Arc::downgrade(&mark));
        mark
    };
    static INSIDE: Cell<bool> = const { Cell::new(false) };
}

/// The calling thread is in a call until this is dropped.
#[must_use]
pub(super) struct Entered {
    outer: bool,
    _on_this_thread: std::marker::PhantomData<*const ()>,
}

/// Mark the calling thread as in `call`. A call inside another one is part of it.
pub(super) fn enter(call: Call) -> Entered {
    let outer = !INSIDE.replace(true);
    if outer {
        MARK.with(|mark| {
            let turn = mark.turn.load(Ordering::Relaxed);
            mark.turn
                .store((turn | KIND) + 1 + call as u64, Ordering::Relaxed);
        });
    }
    Entered {
        outer,
        _on_this_thread: std::marker::PhantomData,
    }
}

impl Drop for Entered {
    fn drop(&mut self) {
        if self.outer {
            MARK.with(|mark| {
                let turn = mark.turn.load(Ordering::Relaxed);
                mark.turn.store(turn & !KIND, Ordering::Relaxed);
            });
            INSIDE.set(false);
        }
    }
}

/// A call that is over the limit, or was.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Stall {
    thread: String,
    call: Call,
    /// At least this long: the mark was first seen this long ago.
    lasted: Duration,
    ended: bool,
}

/// What the watching thread knows of one mark.
struct Seen {
    mark: Weak<Mark>,
    thread: String,
    turn: u64,
    since: Instant,
    /// The next line comes when the call has lasted this long.
    next: Duration,
}

#[derive(Default)]
struct Watcher(HashMap<usize, Seen>);

impl Watcher {
    /// Look at every mark once, at `now`: what there is to say.
    fn look(&mut self, marks: &[Arc<Mark>], now: Instant) -> Vec<Stall> {
        let mut stalls = Vec::new();
        self.0.retain(|_, seen| {
            let alive = seen.mark.strong_count() > 0;
            if let Some(call) = Call::of(seen.turn).filter(|_| !alive && seen.next > LIMIT) {
                // The thread ended with the call.
                stalls.push(Stall {
                    thread: seen.thread.clone(),
                    call,
                    lasted: now - seen.since,
                    ended: true,
                });
            }
            alive
        });
        for mark in marks {
            let turn = mark.turn.load(Ordering::Relaxed);
            let seen = self
                .0
                .entry(Arc::as_ptr(mark) as usize)
                .or_insert_with(|| Seen {
                    mark: Arc::downgrade(mark),
                    thread: mark.thread.clone(),
                    turn,
                    since: now,
                    next: LIMIT,
                });
            let lasted = now - seen.since;
            let stall = |call, ended| Stall {
                thread: mark.thread.clone(),
                call,
                lasted,
                ended,
            };
            if seen.turn != turn {
                if let Some(call) = Call::of(seen.turn).filter(|_| seen.next > LIMIT) {
                    stalls.push(stall(call, true));
                }
                (seen.turn, seen.since, seen.next) = (turn, now, LIMIT);
            } else if let Some(call) = Call::of(turn).filter(|_| lasted >= seen.next) {
                stalls.push(stall(call, false));
                seen.next = lasted * 2;
            }
        }
        stalls
    }
}

impl Stall {
    fn log(&self, snapshot: &str) {
        let Self {
            thread,
            call,
            lasted,
            ended,
        } = self;
        let ms = lasted.as_millis() as u64;
        let doing = call.text();
        match (call, ended) {
            (_, true) => info!(
                target: "uffd", snapshot, thread, ms,
                "the memory server is done {doing}"
            ),
            (Call::Holes, false) => info!(
                target: "uffd", snapshot, thread, ms,
                "the memory server is still {doing}; faults on them are answered from the file"
            ),
            (_, false) => warn!(
                target: "uffd", snapshot, thread, ms,
                "the memory server is still {doing}, and page faults of the guest wait for it"
            ),
        }
    }
}

/// Keeps the thread that looks at the marks. It ends within a [`TICK`] of the drop of this.
pub(super) struct Watch(#[allow(dead_code)] Arc<()>);

/// Start the thread that says which calls of this process's memory server take too long.
pub(super) fn watch(snapshot: &str) -> std::io::Result<Watch> {
    let alive = Arc::new(());
    let kept = Arc::downgrade(&alive);
    let snapshot = snapshot.to_string();
    std::thread::Builder::new()
        .name("fcvm-stalls".to_string())
        .spawn(move || {
            let mut watcher = Watcher::default();
            while kept.strong_count() > 0 {
                std::thread::sleep(TICK);
                let marks: Vec<Arc<Mark>> = {
                    let marks = MARKS.lock().unwrap_or_else(PoisonError::into_inner);
                    marks.iter().filter_map(Weak::upgrade).collect()
                };
                for stall in watcher.look(&marks, Instant::now()) {
                    stall.log(&snapshot);
                }
            }
        })?;
    Ok(Watch(alive))
}

/// Run `call` on a thread, which stands still in a `kind` until `release` lets it go on, and
/// check that a watcher says so after [`LIMIT`], again after twice that, and when it is over.
#[cfg(test)]
pub(super) fn assert_seen(kind: Call, call: impl FnOnce() + Send, release: impl FnOnce()) {
    std::thread::scope(|scope| {
        let (give, take) = std::sync::mpsc::channel();
        let thread = scope.spawn(move || {
            give.send(MARK.with(Arc::clone)).unwrap();
            call();
        });
        let mark = take.recv().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while mark.turn.load(Ordering::Relaxed) & KIND == 0 {
            if Instant::now() > deadline {
                // The scope waits for the thread before the panic goes on.
                release();
                panic!("{kind:?} was never marked");
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        let marks = [mark];
        let mut watcher = Watcher::default();
        let start = Instant::now();
        let mut look = |after| watcher.look(&marks, start + after);
        let stall = |lasted, ended| Stall {
            thread: "unnamed".into(),
            call: kind,
            lasted,
            ended,
        };
        assert_eq!(look(Duration::ZERO), []);
        assert_eq!(look(LIMIT - TICK), []);
        assert_eq!(look(LIMIT), [stall(LIMIT, false)]);
        assert_eq!(look(LIMIT + TICK), []);
        assert_eq!(look(LIMIT * 2), [stall(LIMIT * 2, false)]);
        release();
        thread.join().unwrap();
        assert_eq!(look(LIMIT * 3), [stall(LIMIT * 3, true)]);
        assert_eq!(look(LIMIT * 9), []);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The end of a call is said when its thread ends with it.
    #[test]
    fn the_end_of_a_stall_is_seen_when_its_thread_is_gone() {
        let mark = Arc::new(Mark {
            thread: "gone".into(),
            turn: AtomicU64::new(Call::Read as u64),
        });
        let mut watcher = Watcher::default();
        let start = Instant::now();
        let marks = [mark];
        assert_eq!(watcher.look(&marks, start), []);
        assert_eq!(watcher.look(&marks, start + LIMIT).len(), 1);
        drop(marks);
        let stall = Stall {
            thread: "gone".into(),
            call: Call::Read,
            lasted: LIMIT * 2,
            ended: true,
        };
        assert_eq!(watcher.look(&[], start + LIMIT * 2), [stall]);
        assert_eq!(watcher.look(&[], start + LIMIT * 3), []);
    }

    /// Many short calls are not one long one, and one inside another is part of it.
    #[test]
    fn short_calls_one_after_another_are_not_a_stall() {
        let turn = || MARK.with(|mark| mark.turn.load(Ordering::Relaxed));
        let mut watcher = Watcher::default();
        let start = Instant::now();
        for second in 0..5u32 {
            let _call = enter(Call::Read);
            let before = turn();
            drop(enter(Call::Fill));
            assert_eq!(turn(), before, "the inner call ended the outer one");
            let marks = [MARK.with(Arc::clone)];
            assert_eq!(watcher.look(&marks, start + LIMIT * second), []);
        }
        assert_eq!(turn() & KIND, 0);
    }
}
