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
//! The channel ([`LaneChannel`]) hands a lane straight to one waiting worker, which parks on
//! its own thread, or queues it when every worker is busy. So a job wakes at most one worker,
//! no worker spins, and no two workers race for one lane. The convoy it replaces, one `Mutex`
//! and `Condvar` taken for every fault by every handler and every worker, cost 2.7 CPU-seconds
//! of the serve per clone in a burst of 512 clones, three quarters of it in futex calls.
//! crossbeam's channel, tried in its place, cost as much in user time: its 192 receivers race
//! with compare-and-swap on the channel's head for every lane and back off by spinning, so
//! they seldom park.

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
    /// The lane is in the pool's channel once, or held by one thread that is about to send it
    /// or take from it ([`WorkQueue`]).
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
    #[cfg(test)]
    fn sent_and_queued(&self) -> (bool, usize) {
        let queue = self.lock();
        (queue.sent, queue.jobs.len())
    }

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
    #[cfg(test)]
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

/// The channel a pool's threads wait on. `None` stops one thread. [`LaneChannel`] parks each
/// waiting thread on its own; the interleaving test gives it one it can read.
pub(crate) trait Channel<L> {
    fn send(&self, lane: Option<Arc<L>>);
    /// Blocks for the next message. `None` when nothing can send any more.
    fn recv(&self) -> Option<Option<Arc<L>>>;
}

pub(crate) struct LaneChannel<L> {
    state: std::sync::Mutex<ParkState<Option<Arc<L>>>>,
}

/// Messages no thread has taken yet, and the threads waiting with none. At most one of the
/// two is non-empty.
struct ParkState<T> {
    queued: VecDeque<T>,
    idle: Vec<Arc<Waiter<T>>>,
}

/// One waiting thread: a send hands it its message here and unparks it.
struct Waiter<T> {
    thread: std::thread::Thread,
    message: std::sync::Mutex<Option<T>>,
}

impl<L> Default for LaneChannel<L> {
    fn default() -> Self {
        Self {
            state: std::sync::Mutex::new(ParkState {
                queued: VecDeque::new(),
                idle: Vec::new(),
            }),
        }
    }
}

impl<L> LaneChannel<L> {
    fn lock(&self) -> std::sync::MutexGuard<'_, ParkState<Option<Arc<L>>>> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl<L> Channel<L> for LaneChannel<L> {
    /// Hands the message to the thread that waited last, or queues it when none waits. The
    /// last waiter is the one most likely still on a CPU, and the threads that wait longest
    /// stay asleep, so a pool larger than its load keeps its surplus parked.
    fn send(&self, lane: Option<Arc<L>>) {
        let mut state = self.lock();
        let Some(waiter) = state.idle.pop() else {
            state.queued.push_back(lane);
            return;
        };
        drop(state);
        *waiter.message.lock().unwrap_or_else(|e| e.into_inner()) = Some(lane);
        waiter.thread.unpark();
    }

    /// Takes a queued message, or waits on this thread's own park for one handed to it. No
    /// thread spins and no two contend for one message: a send picks its receiver under the
    /// channel's lock.
    fn recv(&self) -> Option<Option<Arc<L>>> {
        let mut state = self.lock();
        if let Some(lane) = state.queued.pop_front() {
            return Some(lane);
        }
        let waiter = Arc::new(Waiter {
            thread: std::thread::current(),
            message: std::sync::Mutex::new(None),
        });
        state.idle.push(Arc::clone(&waiter));
        drop(state);
        loop {
            if let Some(lane) = waiter
                .message
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
            {
                return Some(lane);
            }
            std::thread::park();
        }
    }
}

/// What a push decided under the lane's lock.
enum Pushed<J> {
    /// Queued; the lane was already in the channel or held by a worker.
    Queued,
    /// Queued on an empty lane, which the pusher now sends.
    Send,
    /// The lane holds its cap.
    Full(J),
}

/// What a take decided under the lane's lock.
enum Taken<J> {
    /// The lane was cleared after it was sent; the worker waits for the next lane.
    Empty,
    /// The lane's last job.
    Last(J),
    /// A job of a lane that holds more, which the worker sends again.
    More(J),
}

/// The pool's channel of lanes, and the rule that keeps each lane with jobs in it once:
/// a lane that holds a job is either in the channel exactly once or held by exactly one
/// thread that is about to send it or take from it, and a lane is never in the channel
/// twice. [`Self::push`] and [`Self::next`] are each two steps, a decision under the lane's
/// lock and a send outside it; the interleaving test runs the steps one at a time.
pub(crate) struct WorkQueue<L, C = LaneChannel<L>> {
    channel: C,
    lane: std::marker::PhantomData<L>,
}

impl<L> Default for WorkQueue<L> {
    fn default() -> Self {
        Self::with_channel(LaneChannel::default())
    }
}

impl<L, C: Channel<L>> WorkQueue<L, C> {
    fn with_channel(channel: C) -> Self {
        Self {
            channel,
            lane: std::marker::PhantomData,
        }
    }

    /// Queue `job` on `lane`. `Err(job)` when the lane already holds `cap` jobs.
    pub(crate) fn push<J>(&self, lane: &Arc<L>, job: J, cap: Option<usize>) -> Result<(), J>
    where
        L: HasWorkLane<J>,
    {
        self.after_push(lane, Self::push_step(lane, job, cap))
    }

    /// Under the lane's lock: queue the job, and claim the send if the lane was out of the
    /// channel.
    fn push_step<J>(lane: &Arc<L>, job: J, cap: Option<usize>) -> Pushed<J>
    where
        L: HasWorkLane<J>,
    {
        let mut queue = lane.work_lane().lock();
        if cap.is_some_and(|cap| queue.jobs.len() >= cap) {
            return Pushed::Full(job);
        }
        queue.jobs.push_back(job);
        if queue.sent {
            return Pushed::Queued;
        }
        queue.sent = true;
        Pushed::Send
    }

    fn after_push<J>(&self, lane: &Arc<L>, pushed: Pushed<J>) -> Result<(), J> {
        match pushed {
            Pushed::Queued => Ok(()),
            Pushed::Send => {
                self.channel.send(Some(Arc::clone(lane)));
                Ok(())
            }
            Pushed::Full(job) => Err(job),
        }
    }

    /// The next job and its lane, counted busy on the lane; the caller calls
    /// [`WorkLane::done`] when it has finished it. `None` once [`Self::stop`] has stopped this
    /// thread.
    pub(crate) fn next<J>(&self) -> Option<(Arc<L>, J)>
    where
        L: HasWorkLane<J>,
    {
        loop {
            let lane = self.channel.recv()??;
            let taken = Self::take_step(&lane);
            if let Some(job) = self.after_take(&lane, taken) {
                return Some((lane, job));
            }
        }
    }

    /// Under the lane's lock: take its next job, counted busy, and keep the lane's send if it
    /// holds more.
    fn take_step<J>(lane: &Arc<L>) -> Taken<J>
    where
        L: HasWorkLane<J>,
    {
        let work = lane.work_lane();
        let mut queue = work.lock();
        let Some(job) = queue.jobs.pop_front() else {
            queue.sent = false;
            return Taken::Empty;
        };
        work.busy.fetch_add(1, Ordering::AcqRel);
        if queue.jobs.is_empty() {
            queue.sent = false;
            Taken::Last(job)
        } else {
            Taken::More(job)
        }
    }

    fn after_take<J>(&self, lane: &Arc<L>, taken: Taken<J>) -> Option<J> {
        match taken {
            Taken::Empty => None,
            Taken::Last(job) => Some(job),
            Taken::More(job) => {
                self.channel.send(Some(Arc::clone(lane)));
                Some(job)
            }
        }
    }

    /// Stop `threads` threads: each takes one stop, behind the lanes queued before it.
    pub(crate) fn stop(&self, threads: usize) {
        for _ in 0..threads {
            self.channel.send(None);
        }
    }
}

impl<L> WorkQueue<L> {
    /// Lanes in the channel.
    #[cfg(test)]
    pub(crate) fn sent(&self) -> usize {
        self.channel.lock().queued.len()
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

    /// Every message reaches exactly one receiver, whether it was queued or handed to a
    /// waiting thread, with more receivers than messages in flight.
    #[test]
    fn each_message_reaches_one_receiver() {
        const RECEIVERS: usize = 16;
        const SENDERS: u32 = 4;
        const PER_SENDER: u32 = 20_000;
        let channel = Arc::new(LaneChannel::<TestLane>::default());
        let lanes: Vec<_> = (0..SENDERS * PER_SENDER).map(|_| lane("m")).collect();
        let receivers: Vec<_> = (0..RECEIVERS)
            .map(|_| {
                let channel = Arc::clone(&channel);
                std::thread::spawn(move || {
                    let mut got = Vec::new();
                    while let Some(Some(lane)) = channel.recv() {
                        got.push(Arc::as_ptr(&lane) as usize);
                    }
                    got
                })
            })
            .collect();
        let senders: Vec<_> = (0..SENDERS as usize)
            .map(|s| {
                let channel = Arc::clone(&channel);
                let mine: Vec<_> =
                    lanes[s * PER_SENDER as usize..(s + 1) * PER_SENDER as usize].to_vec();
                std::thread::spawn(move || {
                    for lane in mine {
                        channel.send(Some(lane));
                    }
                })
            })
            .collect();
        for sender in senders {
            sender.join().unwrap();
        }
        for _ in 0..RECEIVERS {
            channel.send(None);
        }
        let mut got: Vec<usize> = receivers
            .into_iter()
            .flat_map(|r| r.join().unwrap())
            .collect();
        got.sort_unstable();
        let mut want: Vec<usize> = lanes.iter().map(|l| Arc::as_ptr(l) as usize).collect();
        want.sort_unstable();
        assert_eq!(got, want);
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

    /// The channel the interleaving test reads: the lanes in it, in order.
    #[derive(Default)]
    struct SeenChannel {
        queue: std::sync::Mutex<VecDeque<Option<Arc<TestLane>>>>,
    }

    impl Channel<TestLane> for SeenChannel {
        fn send(&self, lane: Option<Arc<TestLane>>) {
            self.queue.lock().unwrap().push_back(lane);
        }

        fn recv(&self) -> Option<Option<Arc<TestLane>>> {
            Some(
                self.queue
                    .lock()
                    .unwrap()
                    .pop_front()
                    .expect("recv only when not empty"),
            )
        }
    }

    impl SeenChannel {
        fn len(&self) -> usize {
            self.queue.lock().unwrap().len()
        }

        fn lanes(&self) -> usize {
            self.queue
                .lock()
                .unwrap()
                .iter()
                .filter(|m| m.is_some())
                .count()
        }
    }

    type Seen = WorkQueue<TestLane, SeenChannel>;

    enum Producer {
        Next(usize),
        Pushed(usize, Pushed<u32>),
        Done,
    }

    enum Worker {
        Wait,
        Holding(Arc<TestLane>),
        Took(Arc<TestLane>, Taken<u32>),
        Stopped,
    }

    enum Actor {
        Producer(Vec<u32>, Producer),
        Worker(Worker),
        Clear(bool),
        Stop(usize),
    }

    struct World {
        queue: Seen,
        lane: Arc<TestLane>,
        actors: Vec<Actor>,
        pushed: usize,
        taken: usize,
        cleared: usize,
    }

    impl World {
        fn new(producers: &[&[u32]], workers: usize, clear: bool, stop: bool) -> Self {
            let mut actors: Vec<Actor> = producers
                .iter()
                .map(|jobs| Actor::Producer(jobs.to_vec(), Producer::Next(0)))
                .collect();
            actors.extend((0..workers).map(|_| Actor::Worker(Worker::Wait)));
            if clear {
                actors.push(Actor::Clear(false));
            }
            if stop {
                actors.push(Actor::Stop(workers));
            }
            Self {
                queue: Seen::with_channel(SeenChannel::default()),
                lane: lane("only"),
                actors,
                pushed: 0,
                taken: 0,
                cleared: 0,
            }
        }

        fn enabled(&self) -> Vec<usize> {
            let waiting = self.queue.channel.len() > 0;
            (0..self.actors.len())
                .filter(|&i| match &self.actors[i] {
                    Actor::Producer(_, Producer::Done) => false,
                    Actor::Producer(..) => true,
                    Actor::Worker(Worker::Wait) => waiting,
                    Actor::Worker(Worker::Stopped) => false,
                    Actor::Worker(_) => true,
                    Actor::Clear(done) => !done,
                    Actor::Stop(left) => *left > 0,
                })
                .collect()
        }

        /// One step of actor `i`: a decision under the lane's lock, or a channel operation.
        fn step(&mut self, i: usize) {
            let actor = std::mem::replace(&mut self.actors[i], Actor::Clear(true));
            self.actors[i] = match actor {
                Actor::Producer(jobs, Producer::Next(at)) => {
                    self.pushed += 1;
                    let pushed = Seen::push_step(&self.lane, jobs[at], None);
                    Actor::Producer(jobs, Producer::Pushed(at, pushed))
                }
                Actor::Producer(jobs, Producer::Pushed(at, pushed)) => {
                    self.queue.after_push(&self.lane, pushed).expect("no cap");
                    let next = if at + 1 < jobs.len() {
                        Producer::Next(at + 1)
                    } else {
                        Producer::Done
                    };
                    Actor::Producer(jobs, next)
                }
                Actor::Producer(jobs, Producer::Done) => Actor::Producer(jobs, Producer::Done),
                Actor::Worker(Worker::Wait) => match self.queue.channel.recv().unwrap() {
                    Some(lane) => Actor::Worker(Worker::Holding(lane)),
                    None => Actor::Worker(Worker::Stopped),
                },
                Actor::Worker(Worker::Holding(lane)) => {
                    let taken = Seen::take_step(&lane);
                    Actor::Worker(Worker::Took(lane, taken))
                }
                Actor::Worker(Worker::Took(lane, taken)) => {
                    if self.queue.after_take(&lane, taken).is_some() {
                        self.taken += 1;
                        lane.work.done();
                    }
                    Actor::Worker(Worker::Wait)
                }
                Actor::Worker(Worker::Stopped) => Actor::Worker(Worker::Stopped),
                Actor::Clear(_) => {
                    self.cleared += self.lane.work.queued();
                    self.lane.work.clear();
                    Actor::Clear(true)
                }
                Actor::Stop(left) => {
                    self.queue.stop(1);
                    Actor::Stop(left - 1)
                }
            };
        }

        /// Everything the next steps depend on, so a state reached by two schedules is
        /// explored once.
        fn key(&self) -> String {
            let (sent, _) = self.lane.work.sent_and_queued();
            let jobs: Vec<u32> = self.lane.work.lock().jobs.iter().copied().collect();
            let channel: Vec<bool> = self
                .queue
                .channel
                .queue
                .lock()
                .unwrap()
                .iter()
                .map(Option::is_some)
                .collect();
            let actors: Vec<String> = self
                .actors
                .iter()
                .map(|actor| match actor {
                    Actor::Producer(_, Producer::Next(at)) => format!("p{at}"),
                    Actor::Producer(_, Producer::Pushed(at, Pushed::Queued)) => format!("q{at}"),
                    Actor::Producer(_, Producer::Pushed(at, Pushed::Send)) => format!("s{at}"),
                    Actor::Producer(_, Producer::Pushed(at, Pushed::Full(_))) => format!("f{at}"),
                    Actor::Producer(_, Producer::Done) => "pd".into(),
                    Actor::Worker(Worker::Wait) => "w".into(),
                    Actor::Worker(Worker::Holding(_)) => "h".into(),
                    Actor::Worker(Worker::Took(_, Taken::Empty)) => "te".into(),
                    Actor::Worker(Worker::Took(_, Taken::Last(job))) => format!("tl{job}"),
                    Actor::Worker(Worker::Took(_, Taken::More(job))) => format!("tm{job}"),
                    Actor::Worker(Worker::Stopped) => "x".into(),
                    Actor::Clear(done) => format!("c{done}"),
                    Actor::Stop(left) => format!("st{left}"),
                })
                .collect();
            format!(
                "{sent} {jobs:?} {} {channel:?} {actors:?} {} {} {}",
                self.lane.work.busy(),
                self.pushed,
                self.taken,
                self.cleared
            )
        }

        /// The lane is in the channel once, or held by one thread, exactly when it is marked
        /// sent, and it is marked sent whenever it holds a job.
        fn check(&self, schedule: &[usize]) {
            let (sent, queued) = self.lane.work.sent_and_queued();
            let held = self
                .actors
                .iter()
                .filter(|actor| {
                    matches!(
                        actor,
                        Actor::Producer(_, Producer::Pushed(_, Pushed::Send))
                            | Actor::Worker(Worker::Holding(_))
                            | Actor::Worker(Worker::Took(_, Taken::More(_)))
                    )
                })
                .count();
            let copies = self.queue.channel.lanes() + held;
            assert_eq!(
                copies,
                usize::from(sent),
                "schedule {schedule:?}: the lane is in the channel or held {copies} times, \
                 marked sent {sent}, holding {queued} jobs"
            );
            assert!(
                queued == 0 || sent,
                "schedule {schedule:?}: the lane holds {queued} jobs and is not sent: stranded"
            );
        }
    }

    /// Every interleaving of the steps of `producers`, `workers` workers, and optionally a
    /// clear and a stop of every worker, on one lane, each state checked once. Returns the
    /// states explored.
    fn explore(producers: &[&[u32]], workers: usize, clear: bool, stop: bool) -> usize {
        let mut seen = std::collections::HashSet::new();
        let mut pending = vec![Vec::new()];
        while let Some(schedule) = pending.pop() {
            let mut world = World::new(producers, workers, clear, stop);
            for &i in &schedule {
                world.step(i);
            }
            if !seen.insert(world.key()) {
                continue;
            }
            world.check(&schedule);
            let enabled = world.enabled();
            if enabled.is_empty() {
                if !stop {
                    assert_eq!(
                        world.taken + world.cleared,
                        world.pushed,
                        "schedule {schedule:?}: every worker waits and a job is left"
                    );
                }
                continue;
            }
            for i in enabled {
                let mut next = schedule.clone();
                next.push(i);
                pending.push(next);
            }
        }
        seen.len()
    }

    /// The lane protocol under every interleaving of two producers, two workers, a clear and
    /// a stop: each step is a decision under the lane's lock or one channel operation, which
    /// is the granularity at which threads can interleave in it.
    #[test]
    fn every_interleaving_keeps_a_lane_with_jobs_in_the_channel_once() {
        for (producers, clear, stop) in [
            (&[&[1u32][..], &[2]][..], false, false),
            (&[&[1u32, 2][..], &[3]][..], false, false),
            (&[&[1u32][..], &[2]][..], true, false),
            (&[&[1u32][..], &[2]][..], false, true),
            (&[&[1u32, 2][..], &[3]][..], true, true),
        ] {
            let states = explore(producers, 2, clear, stop);
            assert!(
                states > 20,
                "{states} states for {producers:?} clear={clear} stop={stop}"
            );
        }
    }
}
