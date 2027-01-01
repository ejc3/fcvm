use super::*;
use futures_util::FutureExt;
use std::collections::{BTreeSet, HashSet};

fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}

/// Every state three coordinators and one object can reach, by breadth-first search over the
/// rules the code runs ([`Watch::step`], [`Timing::must_exit`]). A step is one read, one write
/// sent, stored or answered, one crash, one release, or one [`Scale::unit`] of time; any of them may come at
/// any moment, so a write may be stored long after its sender gave up on it or died.
mod every_order {
    use super::*;

    const NODES: usize = 3;
    /// "Now", so that every age is a time since boot.
    const NOW: u32 = 100;

    #[derive(Clone, Copy)]
    struct Scale {
        t: Timing,
        /// One step of time.
        unit: Duration,
        /// Coordinators that start; the rest never do.
        nodes: usize,
    }

    impl Scale {
        fn at(&self, age: u32) -> Duration {
            self.unit * (NOW - age)
        }
        /// The first age at which every rule has said all it will.
        fn old(&self) -> u32 {
            (self.t.lapse.as_millis() / self.unit.as_millis()) as u32 + 1
        }
    }

    #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
    enum Object {
        Nothing,
        /// Written by a coordinator that has ended and had no lease.
        NoLease,
        /// The term is left out: it only counts, and no rule reads it.
        Held {
            by: usize,
            released: bool,
        },
    }

    /// A write whose answer its sender waits for.
    #[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
    struct Put {
        body: Object,
        age: u32,
        /// It is stored; before, its condition holds (see [`World::store`]).
        stored: bool,
    }

    impl Put {
        fn new(body: Object) -> Put {
            Put {
                body,
                age: 0,
                stored: false,
            }
        }
    }

    #[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
    enum Node {
        /// Not started; `hold` is its flag.
        Off {
            hold: bool,
        },
        Waits {
            hold: bool,
            /// How long ago it first read the object as it is; `None` when it has not, or read
            /// an earlier one, which its next read treats alike.
            since: Option<u32>,
            take: Option<Put>,
        },
        Holds {
            /// Since its last stored write was sent.
            age: u32,
            put: Option<Put>,
            /// It has ended everything it started, and writes only `released`.
            ended: bool,
        },
        Dead,
    }

    #[derive(Clone, PartialEq, Eq, Hash, Debug)]
    struct World {
        object: Object,
        nodes: [Node; NODES],
        /// Writes whose senders no longer wait for them, and which can still be stored.
        strays: BTreeSet<Object>,
    }

    impl World {
        /// The coordinators that act, or may still have something running.
        fn actors(&self) -> usize {
            let acts = |n: &&Node| matches!(n, Node::Holds { ended: false, .. });
            self.nodes.iter().filter(acts).count()
        }

        fn store(&mut self, body: Object) {
            self.object = body;
            self.strays.clear(); // their condition no longer holds
                                 // A write still on its way is refused from here on, and its sender, which waited
                                 // for it, is as good as one that has sent none.
            let refuse = |p: &mut Option<Put>| {
                *p = p.filter(|p| p.stored);
            };
            for n in &mut self.nodes {
                match n {
                    Node::Waits { since, take, .. } => {
                        *since = None;
                        refuse(take);
                    }
                    Node::Holds { put, .. } => refuse(put),
                    _ => {}
                }
            }
        }
    }

    fn id(n: usize) -> String {
        format!("node-{n}")
    }

    fn found(o: Object) -> Found {
        match o {
            Object::Nothing => Found::Nothing,
            Object::NoLease => Found::NoLease,
            Object::Held { by, released } => Found::Lease(Lease {
                holder: id(by),
                term: 1,
                beat: 0,
                released,
                address: None,
            }),
        }
    }

    /// Every world one step from `w`.
    fn next(w: &World, c: &Scale) -> Vec<World> {
        let (t, old) = (&c.t, c.old());
        let at = |age| c.at(age);
        let mut out = Vec::new();
        let mut add = |f: &dyn Fn(&mut World)| {
            let mut n = w.clone();
            f(&mut n);
            out.push(n);
        };
        // A stray write is stored, or never is: then the world goes on with it.
        for body in &w.strays {
            add(&|n| n.store(*body));
        }
        for i in 0..NODES {
            // The write node `i` waits for is stored, or answered, or given up on.
            let put = match &w.nodes[i] {
                Node::Waits { take, .. } => *take,
                Node::Holds { put, .. } => *put,
                _ => None,
            };
            let unstored = put.filter(|p| !p.stored).map(|p| p.body);
            let with_put = |n: &mut World, p: Option<Put>| match &mut n.nodes[i] {
                Node::Waits { take, .. } => *take = p,
                Node::Holds { put, .. } => *put = p,
                _ => unreachable!(),
            };
            if let Some(p) = put {
                if !p.stored {
                    add(&|n| {
                        n.store(p.body);
                        let stored = Put { stored: true, ..p };
                        with_put(n, Some(stored));
                    });
                }
                // Its answer is lost, or late: the sender goes on without it.
                add(&|n| {
                    with_put(n, None);
                    n.strays.extend(unstored);
                });
            }
            // A crash at any moment.
            if !matches!(w.nodes[i], Node::Dead | Node::Off { .. }) {
                add(&|n| {
                    n.nodes[i] = Node::Dead;
                    n.strays.extend(unstored);
                });
            }
            match w.nodes[i] {
                Node::Off { hold } => {
                    // `hold` is for a start with no other coordinator running; so is one that
                    // finds no object.
                    let alone = w
                        .nodes
                        .iter()
                        .all(|n| matches!(n, Node::Off { .. } | Node::Dead));
                    if !hold || alone {
                        add(&|n| {
                            n.nodes[i] = Node::Waits {
                                hold,
                                since: None,
                                take: None,
                            }
                        });
                    }
                }
                Node::Waits {
                    hold,
                    since,
                    take: None,
                } => {
                    let mut watch = Watch {
                        me: id(i),
                        adopt: hold,
                        lapse: t.lapse,
                        since: since.map(|age| ("now".to_string(), at(age))),
                    };
                    // Its clock may have run one step ahead of the holder's, which makes the wait
                    // shorter; a longer wait is another order of the same steps.
                    let now = at(0) + c.unit;
                    let step = watch.step(Some("now"), &found(w.object), now);
                    let since = match (since, watch.since) {
                        (None, Some(_)) => Some(0),
                        (s, _) => s,
                    };
                    let take = match step {
                        Step::Take(_) => Some(Put::new(Object::Held {
                            by: i,
                            released: false,
                        })),
                        _ => None,
                    };
                    add(&|n| {
                        n.nodes[i] = match step {
                            Step::Refuse => Node::Dead,
                            _ => Node::Waits { hold, since, take },
                        }
                    });
                }
                Node::Waits {
                    hold,
                    since,
                    take: Some(p),
                } if p.stored => add(&|n| {
                    // An answer that comes when the lease is no longer fresh is not used.
                    n.nodes[i] = if t.may_begin(at(0), at(p.age)) {
                        Node::Holds {
                            age: p.age,
                            put: None,
                            ended: false,
                        }
                    } else {
                        Node::Waits {
                            hold,
                            since,
                            take: None,
                        }
                    }
                }),
                Node::Holds {
                    age,
                    put: None,
                    ended,
                } => {
                    // It ends all it started, whenever it is told to stop. How old its lease
                    // is matters no more.
                    if !ended {
                        add(&|n| {
                            n.nodes[i] = Node::Holds {
                                age: 0,
                                put: None,
                                ended: true,
                            }
                        });
                    }
                    // It writes on its own object, also on a write whose answer was lost
                    // (`S3Object::put`). On another's it is refused and ends, at the latest
                    // when its lease has run out.
                    if matches!(w.object, Object::Held { by, .. } if by == i) {
                        add(&|n| {
                            n.nodes[i] = Node::Holds {
                                age,
                                put: Some(Put::new(Object::Held {
                                    by: i,
                                    released: ended,
                                })),
                                ended,
                            };
                        });
                    }
                }
                Node::Holds {
                    age,
                    put: Some(p),
                    ended,
                } if p.stored => add(&|n| {
                    n.nodes[i] = Node::Holds {
                        age: age.min(p.age),
                        put: None,
                        ended,
                    }
                }),
                _ => {}
            }
        }
        // Time passes for everyone. An answer too old to use gets no older.
        let fresh = (t.act.as_millis() / c.unit.as_millis()) as u32;
        add(&|n| {
            let older = |a: &mut u32| *a = (*a + 1).min(old);
            for node in &mut n.nodes {
                match node {
                    Node::Waits { since, take, .. } => {
                        if let Some(s) = since {
                            older(s);
                        }
                        if let Some(p) = take {
                            older(&mut p.age);
                            p.age = p.age.min(fresh);
                        }
                    }
                    // Its lease running out is a crash, which can come at any moment.
                    Node::Holds { ended: true, .. } => {}
                    Node::Holds { age, put, .. } => {
                        older(age);
                        if let Some(p) = put {
                            older(&mut p.age);
                        }
                        // The holder's watchdog may be one step late, no more.
                        if t.must_exit(at(0), at(*age - 1)) {
                            let sent = put.filter(|p| !p.stored);
                            n.strays.extend(sent.map(|p| p.body));
                            *node = Node::Dead;
                        }
                    }
                    _ => {}
                }
            }
        });
        out
    }

    struct Searched {
        worlds: usize,
        two_actors: Option<World>,
        by_release: bool,
        by_lapse: bool,
    }

    fn search(c: &Scale) -> Searched {
        let standby = Node::Off { hold: false };
        let mut open = Vec::new();
        for object in [Object::Nothing, Object::NoLease] {
            // On no object a first coordinator and its standby may both write it.
            let first = Node::Off {
                hold: object == Object::NoLease,
            };
            open.push(World {
                object,
                nodes: std::array::from_fn(|i| match i {
                    0 => first,
                    i if i < c.nodes => standby,
                    _ => Node::Dead,
                }),
                strays: BTreeSet::new(),
            });
        }
        let mut seen: HashSet<World> = open.iter().cloned().collect();
        let mut r = Searched {
            worlds: 0,
            two_actors: None,
            by_release: false,
            by_lapse: false,
        };
        while let Some(w) = open.pop() {
            if w.actors() > 1 {
                r.two_actors = Some(w);
                break;
            }
            for n in next(&w, c) {
                if let (Object::Held { by, released, .. }, Object::Held { by: to, .. }) =
                    (w.object, n.object)
                {
                    r.by_release |= by != to && released;
                    r.by_lapse |= by != to && !released;
                }
                if seen.insert(n.clone()) {
                    open.push(n);
                }
            }
        }
        r.worlds = seen.len();
        r
    }

    const UNIT: Duration = Duration::from_millis(2500);

    /// Two coordinators with the times the code uses.
    const TWO: Scale = Scale {
        t: TIMING,
        unit: UNIT,
        nodes: 2,
    };

    /// Three, with the times cut short but for the margin between the exit and the lapse, which
    /// is what the rule rests on: whole, they only add more orders of the same steps.
    fn three() -> Scale {
        let exit = UNIT * 3;
        Scale {
            t: Timing {
                act: UNIT,
                exit,
                lapse: exit + (TIMING.lapse - TIMING.exit),
                ..TIMING
            },
            unit: UNIT,
            nodes: 3,
        }
    }

    /// In no order of reads, writes, lost answers, late writes, crashes, releases and clock
    /// steps do two coordinators act; and both ways of taking the lease are among them.
    #[test]
    fn no_order_of_events_has_two_actors() {
        for c in [TWO, three()] {
            let r = search(&c);
            println!("{} coordinators: {} worlds", c.nodes, r.worlds);
            assert!(r.two_actors.is_none(), "two act: {:#?}", r.two_actors);
            assert!(r.by_release && r.by_lapse, "a takeover was not reached");
        }
    }

    /// The same search finds two actors when the margin is one step shorter.
    #[test]
    fn a_shorter_margin_has_two_actors() {
        let mut c = TWO;
        c.t.lapse -= c.unit;
        assert!(search(&c).two_actors.is_some());
    }
}

/// A request begun at the last moment the gate allows is over before the holder's process must
/// have ended, and a renewal that takes as long as it may is stored before the gate shuts.
#[test]
fn a_request_ends_before_the_lease_can_be_taken() {
    let t = TIMING;
    assert!(t.act + t.request <= t.exit);
    assert!(t.exit < t.lapse);
    assert!(t.renew + WRITE_LIMIT <= t.act);
    let sent = secs(100);
    assert!(t.may_begin(secs(109), sent) && !t.may_begin(secs(110), sent));
    assert!(!t.must_exit(secs(139), sent) && t.must_exit(secs(140), sent));
}

/// A fence on a clock the test moves.
fn fence() -> (Arc<Fence>, Arc<Mutex<Duration>>) {
    let now = Arc::new(Mutex::new(secs(1000)));
    let c = now.clone();
    (
        Fence::new(Arc::new(move || *c.lock().unwrap()), TIMING),
        now,
    )
}

#[test]
fn a_request_waits_until_the_lease_is_held_and_fresh() {
    let (f, now) = fence();
    let mut waiting = Box::pin(f.pass());
    assert!((&mut waiting).now_or_never().is_none(), "no lease yet");
    f.stored(secs(1000));
    let permit = waiting.now_or_never().expect("held").unwrap();
    drop(permit);
    *now.lock().unwrap() = secs(1010);
    let mut waiting = Box::pin(f.pass());
    assert!(
        (&mut waiting).now_or_never().is_none(),
        "10 s with no write"
    );
    // An answer to an earlier write does not make the lease older.
    f.stored(secs(1008));
    f.stored(secs(1001));
    assert!(waiting.now_or_never().expect("renewed").is_ok());
}

#[tokio::test]
async fn a_handover_begins_no_request_but_its_own() {
    let (f, _now) = fence();
    f.stored(secs(1000));
    let running = f.pass().await.unwrap();
    f.hand_over();
    assert!(f.pass().await.is_err(), "a new request");
    let own = f.handing_over(f.pass()).await.expect("the sweep's request");
    drop(own);
    let mut drained = Box::pin(f.drained());
    assert!((&mut drained).now_or_never().is_none(), "one runs");
    drop(running);
    assert!(drained.now_or_never().is_some());
    f.close();
    assert!(f.handing_over(f.pass()).await.is_err(), "lost to another");
    // A coordinator that lost the object does not open again.
    f.hand_over();
    assert!(f.handing_over(f.pass()).await.is_err());
}

/// A standby past its cap drops every connection, its health check among them, so the holder's
/// cap on viewers comes first.
#[test]
fn a_standby_passes_on_more_connections_than_the_holder_admits() {
    let holder = crate::fleet::coord::live::SocketCaps::default();
    assert!(FORWARDED > holder.total, "{FORWARDED} of {}", holder.total);
}

/// The lease is beside the state's own fields: a release that knows no lease reads the same
/// state, and one that does reads both.
#[test]
fn a_state_with_a_lease_reads_as_the_same_state() {
    let mut state = State::new(fleet_core::Config::default(), 1000);
    state.version = 41;
    let lease = Lease {
        holder: "a".into(),
        term: 3,
        beat: 9,
        released: false,
        address: Some("[::1]:8080".parse().unwrap()),
    };
    let plain = serde_json::to_vec(&state).unwrap();
    let held = with_lease(&plain, &lease);
    assert_eq!(serde_json::from_slice::<State>(&held).unwrap(), state);
    assert_eq!(Found::of(&held), Found::Lease(lease));
    assert_eq!(Found::of(&plain), Found::NoLease);
    assert_eq!(Found::of(&held[..held.len() - 1]), Found::Unreadable);
}

/// An older image ignores a variable it does not know and refuses an argument, so the lease is
/// an argument alone; and it means nothing without the state object.
#[test]
fn the_lease_is_an_argument_with_no_variable() {
    use clap::{CommandFactory, Parser};
    #[derive(Parser)]
    struct C {
        #[command(flatten)]
        coord: crate::cli::FleetCoordArgs,
    }
    let parse = |extra: &[&str]| {
        let base = ["c", "--listen", "127.0.0.1:0"];
        C::try_parse_from(base.iter().chain(extra)).map(|c| c.coord.lease)
    };
    assert_eq!(parse(&[]).unwrap(), None);
    assert!(parse(&["--lease", "standby"]).is_err(), "no state object");
    let bucket = ["--state-bucket", "b", "--lease", "standby"];
    assert!(parse(&bucket).is_err(), "each viewer would be the standby");
    let bucket = [&bucket[..], &["--trust-cf-connecting-ip"]].concat();
    assert_eq!(
        parse(&bucket).unwrap(),
        Some(crate::cli::FleetLease::Standby)
    );
    let command = C::command();
    let arg = command.get_arguments().find(|a| a.get_id() == "lease");
    assert!(arg.unwrap().get_env().is_none());
}
