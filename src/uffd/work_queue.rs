//! Hands jobs from each clone's handler to a memory server's pool threads.
//!
//! Both of a server's pools, the fault workers and the replay workers, queue on it. Each clone
//! has a lane ([`WorkLane`]) with its own queue and its own lock, so a job's way from a handler
//! to a worker takes no lock another clone's jobs take. The pool's threads wait on one channel
//! of lanes ([`WorkQueue`]): a lane is sent when it goes from empty to holding a job, and a
//! worker that takes a job from a lane that still holds more sends the lane again. So workers
//! take jobs round-robin between lanes, and a clone that queues one job behind another clone's
//! four waits behind one of them.
//!
//! The channel is `crossbeam_channel`'s. A send wakes a waiting worker only when one is
//! waiting (its waker keeps an `is_empty` flag and takes its own lock only when it is clear),
//! and a worker blocked on it parks on its own thread. So a job wakes at most one worker,
//! and none when every worker is busy. The convoy this replaces, one `Mutex` and `Condvar`
//! taken for every fault by every handler and every worker, cost 2.7 CPU-seconds of the serve
//! per clone in a burst of 512 clones, three quarters of it in futex calls.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

/// One clone's queue of jobs.
pub(crate) struct WorkLane<J> {
    queue: std::sync::Mutex<LaneJobs<J>>,
    /// Jobs of this lane a worker has taken and not finished ([`Self::done`]). Counted under
    /// the lane's lock when the job is taken, so a caller that sets its own stop flag and then
    /// takes the lane's lock ([`Self::clear`]) sees every job taken before the stop.
    busy: AtomicUsize,
}

struct LaneJobs<J> {
    jobs: VecDeque<J>,
    /// The lane is in the pool's channel (or held by a worker that is about to send it again).
    sent: bool,
}

impl<J> Default for WorkLane<J> {
    fn default() -> Self {
        Self {
            queue: std::sync::Mutex::new(LaneJobs {
                jobs: VecDeque::new(),
                sent: false,
            }),
            busy: AtomicUsize::new(0),
        }
    }
}

impl<J> WorkLane<J> {
    fn lock(&self) -> std::sync::MutexGuard<'_, LaneJobs<J>> {
        self.queue.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A worker finished a job it took from this lane.
    pub(crate) fn done(&self) {
        self.busy.fetch_sub(1, Ordering::AcqRel);
    }

    /// Jobs of this lane a worker holds.
    pub(crate) fn busy(&self) -> usize {
        self.busy.load(Ordering::Acquire)
    }

    /// Jobs queued and not taken.
    pub(crate) fn queued(&self) -> usize {
        self.lock().jobs.len()
    }

    /// Drop the jobs still queued. Once it returns, every job a worker took before it is
    /// counted in [`Self::busy`].
    pub(crate) fn clear(&self) {
        let dropped = std::mem::take(&mut self.lock().jobs);
        drop(dropped);
    }
}

/// What a pool lane carries: its [`WorkLane`].
pub(crate) trait HasWorkLane<J> {
    fn work_lane(&self) -> &WorkLane<J>;
}

/// The channel a pool's threads wait on. `None` stops one thread.
pub(crate) struct WorkQueue<L> {
    tx: crossbeam_channel::Sender<Option<Arc<L>>>,
    rx: crossbeam_channel::Receiver<Option<Arc<L>>>,
}

impl<L> Default for WorkQueue<L> {
    fn default() -> Self {
        let (tx, rx) = crossbeam_channel::unbounded();
        Self { tx, rx }
    }
}

impl<L> WorkQueue<L> {
    /// Queue `job` on `lane`. `Err(job)` when the lane already holds `cap` jobs.
    pub(crate) fn push<J>(&self, lane: &Arc<L>, job: J, cap: Option<usize>) -> Result<(), J>
    where
        L: HasWorkLane<J>,
    {
        let mut queue = lane.work_lane().lock();
        if cap.is_some_and(|cap| queue.jobs.len() >= cap) {
            return Err(job);
        }
        queue.jobs.push_back(job);
        if !queue.sent {
            queue.sent = true;
            drop(queue);
            // The receiver lives as long as the queue, so the send cannot fail.
            let _ = self.tx.send(Some(Arc::clone(lane)));
        }
        Ok(())
    }

    /// The next job and its lane, counted busy on the lane; the caller calls
    /// [`WorkLane::done`] when it has finished it. `None` once [`Self::stop`] has stopped this
    /// thread.
    pub(crate) fn next<J>(&self) -> Option<(Arc<L>, J)>
    where
        L: HasWorkLane<J>,
    {
        loop {
            let lane = self.rx.recv().ok()??;
            let work = lane.work_lane();
            let mut queue = work.lock();
            let Some(job) = queue.jobs.pop_front() else {
                // Cleared since it was sent.
                queue.sent = false;
                continue;
            };
            work.busy.fetch_add(1, Ordering::AcqRel);
            let more = !queue.jobs.is_empty();
            if !more {
                queue.sent = false;
            }
            drop(queue);
            if more {
                let _ = self.tx.send(Some(Arc::clone(&lane)));
            }
            return Some((lane, job));
        }
    }

    /// Stop `threads` threads: each takes one stop, behind the lanes queued before it.
    pub(crate) fn stop(&self, threads: usize) {
        for _ in 0..threads {
            let _ = self.tx.send(None);
        }
    }

    /// Lanes in the channel.
    #[cfg(test)]
    pub(crate) fn sent(&self) -> usize {
        self.rx.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestLane {
        name: &'static str,
        work: WorkLane<u32>,
    }

    impl HasWorkLane<u32> for TestLane {
        fn work_lane(&self) -> &WorkLane<u32> {
            &self.work
        }
    }

    fn lane(name: &'static str) -> Arc<TestLane> {
        Arc::new(TestLane {
            name,
            work: WorkLane::default(),
        })
    }

    /// A lane is in the channel once however many jobs it holds, so the channel never holds
    /// more lanes than there are lanes with jobs, and a send per job wakes nobody once the lane
    /// is in the channel.
    #[test]
    fn a_lane_is_sent_once_while_it_holds_jobs() {
        let queue = WorkQueue::default();
        let first = lane("first");
        for job in 0..4 {
            queue.push(&first, job, None).expect("no cap");
        }
        assert_eq!(queue.sent(), 1);
        let (_, job) = queue.next().expect("a job");
        assert_eq!(job, 0);
        assert_eq!(queue.sent(), 1, "a lane with jobs left goes back once");
        for _ in 1..4 {
            let (lane, _) = queue.next::<u32>().expect("a job");
            lane.work.done();
        }
        assert_eq!(queue.sent(), 0, "an empty lane is not sent again");
        queue.push(&first, 9, None).expect("no cap");
        assert_eq!(
            queue.sent(),
            1,
            "a lane that empties is sent again by its next job"
        );
    }

    /// Workers take jobs round-robin between lanes: a lane that queues one job behind another
    /// lane's four waits behind one of them.
    #[test]
    fn jobs_are_taken_round_robin_between_lanes() {
        let queue = WorkQueue::default();
        let (first, second) = (lane("first"), lane("second"));
        for job in 0..4 {
            queue.push(&first, job, None).expect("no cap");
        }
        queue.push(&second, 0, None).expect("no cap");
        let order: Vec<&str> = (0..5)
            .map(|_| queue.next::<u32>().expect("a job").0.name)
            .collect();
        assert_eq!(order, ["first", "second", "first", "first", "first"]);
    }

    #[test]
    fn a_full_lane_refuses_the_job() {
        let queue = WorkQueue::default();
        let first = lane("first");
        queue.push(&first, 1, Some(2)).expect("room");
        queue.push(&first, 2, Some(2)).expect("room");
        assert_eq!(queue.push(&first, 3, Some(2)), Err(3));
        queue.next::<u32>().expect("a job");
        queue
            .push(&first, 3, Some(2))
            .expect("room after a job was taken");
    }

    /// A job taken is busy until done, and a cleared lane gives no job: the worker that gets
    /// its lane from the channel goes on to the next lane.
    #[test]
    fn a_cleared_lane_gives_no_job_and_a_taken_job_stays_busy() {
        let queue = WorkQueue::default();
        let (first, second) = (lane("first"), lane("second"));
        queue.push(&first, 1, None).expect("no cap");
        queue.push(&first, 2, None).expect("no cap");
        let (taken, _) = queue.next::<u32>().expect("a job");
        queue.push(&second, 7, None).expect("no cap");
        first.work.clear();
        assert_eq!((first.work.busy(), first.work.queued()), (1, 0));
        let (next, job) = queue.next::<u32>().expect("the second lane's job");
        assert_eq!((next.name, job), ("second", 7));
        taken.work.done();
        assert_eq!(first.work.busy(), 0);
    }

    /// Each stop ends one thread, whatever is still queued: a pool stops only once every
    /// clone's lane is gone.
    #[test]
    fn each_stop_ends_one_thread() {
        let queue = Arc::new(WorkQueue::default());
        let first = lane("first");
        for job in 0..64 {
            queue.push(&first, job, None).expect("no cap");
        }
        let threads: Vec<_> = (0..4)
            .map(|_| {
                let queue = Arc::clone(&queue);
                std::thread::spawn(move || {
                    while let Some((lane, _)) = queue.next::<u32>() {
                        lane.work.done();
                    }
                })
            })
            .collect();
        queue.stop(4);
        for thread in threads {
            thread.join().expect("a worker panicked");
        }
        assert_eq!(first.work.busy(), 0);
    }
}
