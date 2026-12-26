//! What a browser is sent of the state: a whole snapshot, or a patch of the values that changed
//! since the version it holds (`fleet/PROTOCOL.md`, "`GET /live`").
//!
//! Every value down to [`DEPTH`] carries the version it last changed at, so a patch from any
//! older version is read off one tree. No reader's history is kept: one that skipped a hundred
//! versions gets one patch over all of them. An object whose keys changed, or an array whose
//! length did, is sent whole in its place, so nothing is ever removed by a patch; when the
//! state's own keys changed, the reader gets a whole snapshot.

use axum::extract::ws::Utf8Bytes;
use fleet_core::protocol::{PathPart, ServerMsg};
use serde_json::Value;
use std::sync::{Arc, Mutex, OnceLock};

/// How deep a patch looks: `tiles` / 3 / `gpu_stats` is three steps. A value below that is sent
/// with the one that holds it.
const DEPTH: usize = 3;
/// Patches kept per snapshot besides the one from the snapshot before it, which every reader that
/// keeps up shares. One for each version they start from; a patch from any other version is made
/// for its reader alone.
const PATCHES_KEPT: usize = 8;

/// When a value last changed. `kids` are an object's values or an array's elements in their
/// order, and empty for a value a patch does not look into.
#[derive(Debug)]
struct Stamp {
    /// The version this value, or anything in it, last changed at.
    changed: u64,
    /// The version since which its keys or its length are the same.
    whole: u64,
    kids: Vec<Arc<Stamp>>,
}

impl Stamp {
    fn new(v: &Value, version: u64, depth: usize) -> Arc<Stamp> {
        let kids = match v {
            _ if depth == 0 => Vec::new(),
            Value::Object(m) => m
                .values()
                .map(|v| Stamp::new(v, version, depth - 1))
                .collect(),
            Value::Array(a) => a
                .iter()
                .map(|v| Stamp::new(v, version, depth - 1))
                .collect(),
            _ => Vec::new(),
        };
        Arc::new(Stamp {
            changed: version,
            whole: version,
            kids,
        })
    }

    /// The stamp of `new`, which took the place of `old` (stamped `self`) at `version`.
    fn next(self: &Arc<Self>, old: &Value, new: &Value, version: u64, depth: usize) -> Arc<Stamp> {
        if old == new {
            return self.clone();
        }
        let pairs: Vec<(&Value, &Value)> = match (old, new) {
            _ if depth == 0 => Vec::new(),
            (Value::Object(a), Value::Object(b)) if a.len() == b.len() && a.keys().eq(b.keys()) => {
                a.values().zip(b.values()).collect()
            }
            (Value::Array(a), Value::Array(b)) if a.len() == b.len() => a.iter().zip(b).collect(),
            _ => Vec::new(),
        };
        if pairs.is_empty() {
            return Stamp::new(new, version, depth);
        }
        Arc::new(Stamp {
            changed: version,
            whole: self.whole,
            kids: self
                .kids
                .iter()
                .zip(pairs)
                .map(|(s, (a, b))| s.next(a, b, version, depth - 1))
                .collect(),
        })
    }

    /// Add what changed in `v` after `since` to `set`.
    fn patch(
        &self,
        v: &Value,
        since: u64,
        path: &mut Vec<PathPart>,
        set: &mut Vec<(Vec<PathPart>, Value)>,
    ) {
        if self.changed <= since {
            return;
        }
        if self.whole > since || self.kids.is_empty() {
            set.push((path.clone(), v.clone()));
            return;
        }
        let mut kid = |part: PathPart, stamp: &Stamp, v: &Value| {
            path.push(part);
            stamp.patch(v, since, path, set);
            path.pop();
        };
        match v {
            Value::Object(m) => {
                for (s, (k, v)) in self.kids.iter().zip(m) {
                    kid(PathPart::Key(k.clone()), s, v);
                }
            }
            Value::Array(a) => {
                for (i, (s, v)) in self.kids.iter().zip(a).enumerate() {
                    kid(PathPart::Index(i), s, v);
                }
            }
            _ => unreachable!("only objects and arrays have kids"),
        }
    }
}

/// The latest state for browsers. Its texts are made when a socket first needs one, once for
/// every socket.
#[derive(Debug)]
pub struct Snapshot {
    pub version: u64,
    state: Value,
    stamp: Arc<Stamp>,
    text: OnceLock<Utf8Bytes>,
    /// The version of the snapshot before this one, and the patch from it.
    prev: Option<u64>,
    from_prev: OnceLock<Utf8Bytes>,
    patches: Mutex<Vec<(u64, Utf8Bytes)>>,
}

impl Snapshot {
    /// Before the coordinator has a state: no socket is sent it.
    pub fn none() -> Snapshot {
        Snapshot::new(None, 0, Value::Null)
    }

    pub fn is_none(&self) -> bool {
        self.state.is_null()
    }

    /// The fleet's power state (`asleep`, `waking`, `awake`), or null before there is a state.
    pub fn power(&self) -> &Value {
        &self.state["fleet"]["power"]["state"]
    }

    /// `state` at `version`, after `prev`; None for the first, which every reader gets whole.
    pub fn new(prev: Option<&Snapshot>, version: u64, state: Value) -> Snapshot {
        let stamp = match prev {
            // Stamps only compare within versions that rise.
            Some(p) if p.version < version => p.stamp.next(&p.state, &state, version, DEPTH),
            _ => Stamp::new(&state, version, DEPTH),
        };
        Snapshot {
            version,
            state,
            stamp,
            text: OnceLock::new(),
            prev: prev.map(|p| p.version),
            from_prev: OnceLock::new(),
            patches: Mutex::default(),
        }
    }

    /// The whole snapshot message.
    pub fn text(&self) -> &Utf8Bytes {
        self.text.get_or_init(|| {
            text(&ServerMsg::Snapshot {
                version: self.version,
                state: self.state.clone(),
            })
        })
    }

    /// The message that brings a reader which holds version `since` to this one.
    pub fn after(&self, since: u64) -> Utf8Bytes {
        if self.stamp.whole > since || since > self.version {
            return self.text().clone();
        }
        if Some(since) == self.prev {
            return self.from_prev.get_or_init(|| self.patch(since)).clone();
        }
        let kept =
            |p: &[(u64, Utf8Bytes)]| p.iter().find(|(v, _)| *v == since).map(|p| p.1.clone());
        if let Some(t) = kept(&self.patches.lock().unwrap()) {
            return t;
        }
        // Made outside the lock: two readers may both make it, and none waits for another's.
        let t = self.patch(since);
        let mut patches = self.patches.lock().unwrap();
        if patches.len() < PATCHES_KEPT && kept(&patches).is_none() {
            patches.push((since, t.clone()));
        }
        t
    }

    fn patch(&self, since: u64) -> Utf8Bytes {
        let mut set = Vec::new();
        self.stamp
            .patch(&self.state, since, &mut Vec::new(), &mut set);
        text(&ServerMsg::Patch {
            version: self.version,
            since,
            set,
        })
    }
}

fn text(msg: &ServerMsg) -> Utf8Bytes {
    serde_json::to_string(msg)
        .expect("a snapshot serializes")
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// What the page does with a message (`applyPatch`, fleet/web/core/protocol.ts).
    fn apply(held: &mut Option<(u64, Value)>, msg: &str) {
        match serde_json::from_str(msg).unwrap() {
            ServerMsg::Snapshot { version, state } => *held = Some((version, state)),
            ServerMsg::Patch {
                version,
                since,
                set,
            } => {
                let (at, state) = held.as_mut().expect("a patch follows a snapshot");
                assert_eq!(*at, since);
                for (path, value) in set {
                    let mut v = &mut *state;
                    for p in &path {
                        v = match p {
                            PathPart::Key(k) => v.get_mut(k),
                            PathPart::Index(i) => v.get_mut(i),
                        }
                        .expect("the path is there");
                    }
                    *v = value;
                }
                *at = version;
            }
            m => panic!("{m:?}"),
        }
    }

    /// A small deterministic generator (xorshift64).
    struct Rng(u64);
    impl Rng {
        fn below(&mut self, n: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % n
        }
    }

    fn random_value(r: &mut Rng, depth: u64) -> Value {
        match r.below(if depth == 0 { 4 } else { 6 }) {
            0 => Value::Null,
            1 => json!(r.below(4)),
            2 => json!(format!("s{}", r.below(4))),
            3 => json!([-0.0, 0.0, 0.5, 1.0][r.below(4) as usize]),
            4 => (0..r.below(4))
                .map(|_| random_value(r, depth - 1))
                .collect(),
            _ => Value::Object(
                (0..r.below(4))
                    .map(|_| (format!("k{}", r.below(5)), random_value(r, depth - 1)))
                    .collect(),
            ),
        }
    }

    /// Change one thing somewhere: a value, an added or removed key or element.
    fn mutate(r: &mut Rng, v: &mut Value, depth: u64) {
        let into = depth > 0 && r.below(4) > 0;
        match v {
            Value::Object(m) if into && !m.is_empty() => {
                let k = m
                    .keys()
                    .nth(r.below(m.len() as u64) as usize)
                    .unwrap()
                    .clone();
                mutate(r, &mut m[&k], depth - 1);
            }
            Value::Array(a) if into && !a.is_empty() => {
                let i = r.below(a.len() as u64) as usize;
                mutate(r, &mut a[i], depth - 1);
            }
            Value::Object(m) if r.below(2) == 0 => {
                let k = format!("k{}", r.below(5));
                if m.remove(&k).is_none() {
                    m.insert(k, random_value(r, depth.min(2)));
                }
            }
            Value::Array(a) if r.below(2) == 0 => {
                if r.below(2) == 0 {
                    a.pop();
                } else {
                    a.push(random_value(r, depth.min(2)));
                }
            }
            v => *v = random_value(r, depth.min(3)),
        }
    }

    #[test]
    fn random_changes_applied_as_patches_equal_the_whole_state_at_every_step() {
        let (mut patched, mut whole, mut parts_gone) = (0, 0, 0);
        for seed in 1..=200u64 {
            let mut r = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
            let mut state =
                json!({"tiles": [{"id": "a", "gpu": {"w": 1}}, {"id": "b"}], "k0": {}, "k1": 1});
            let mut snap = Snapshot::new(None, 1, state.clone());
            // One reader takes every version, the others skip some, as a slow one does.
            let mut readers: Vec<Option<(u64, Value)>> = vec![None; 4];
            for version in 2..60 {
                for (i, held) in readers.iter_mut().enumerate() {
                    if i > 0 && r.below(1 + 3 * i as u64) > 0 {
                        continue;
                    }
                    let msg = match held {
                        None => snap.text().clone(),
                        Some((at, _)) => snap.after(*at),
                    };
                    if msg.contains(r#""type":"patch""#) {
                        patched += 1;
                    } else if held.is_some() {
                        whole += 1;
                    }
                    apply(held, &msg);
                    assert_eq!(
                        held.as_ref().unwrap(),
                        &(snap.version, state.clone()),
                        "seed {seed}"
                    );
                }
                let keys = state.as_object().unwrap().len();
                for _ in 0..r.below(3) {
                    mutate_state(&mut r, &mut state);
                }
                parts_gone += usize::from(state.as_object().unwrap().len() < keys);
                snap = Snapshot::new(Some(&snap), version, state.clone());
            }
        }
        // The run covered what it is for.
        assert!(
            patched > 1000 && whole > 100 && parts_gone > 50,
            "{patched} {whole} {parts_gone}"
        );
    }

    /// The state itself stays an object, as the view is.
    fn mutate_state(r: &mut Rng, state: &mut Value) {
        let before = state.clone();
        mutate(r, state, 5);
        if !state.is_object() {
            *state = before;
        }
    }

    #[test]
    fn a_patch_names_only_what_changed() {
        let state = |w: u64, seq: u64| {
            json!({"races": ["long"], "potato": {"round": {"seq": seq}, "players": [1, 2]},
                   "tiles": [{"id": "a", "gpu_stats": {"power_w": w}}, {"id": "b", "gpu_stats": null}]})
        };
        let one = Snapshot::new(None, 1, state(1, 1));
        let two = Snapshot::new(Some(&one), 5, state(2, 1));
        let three = Snapshot::new(Some(&two), 6, state(2, 9));
        let v = |t: Utf8Bytes| serde_json::from_str::<Value>(&t).unwrap();
        assert_eq!(
            v(three.after(5)),
            json!({"type": "patch", "version": 6, "since": 5, "set": [[["potato", "round", "seq"], 9]]})
        );
        assert_eq!(
            v(three.after(1))["set"],
            json!([[["potato", "round", "seq"], 9], [["tiles", 0, "gpu_stats"], {"power_w": 2}]])
        );
        // Nothing changed but the version, which receipts wait for.
        let four = Snapshot::new(Some(&three), 7, state(2, 9));
        assert_eq!(
            v(four.after(6)),
            json!({"type": "patch", "version": 7, "since": 6, "set": []})
        );
        // A coordinator that counts from less than the reader holds, and a part that appeared.
        assert_eq!(v(four.after(8))["type"], "snapshot");
        let mut more = state(2, 9);
        more["windows"] = json!({});
        let five = Snapshot::new(Some(&four), 8, more);
        assert_eq!(v(five.after(7))["type"], "snapshot");
    }
    /// Readers behind by many different amounts do not take the place of the patch that every
    /// reader which keeps up is sent.
    #[test]
    fn the_patch_from_the_snapshot_before_is_made_once() {
        let mut snap = Snapshot::new(None, 1, json!({"n": 1}));
        for version in 2..30 {
            snap = Snapshot::new(Some(&snap), version * 3, json!({"n": version}));
        }
        for since in 1..20 {
            snap.after(since);
        }
        assert_eq!(snap.after(84).as_ptr(), snap.after(84).as_ptr());
        // One of the others that has a place is shared too.
        assert_eq!(snap.after(3).as_ptr(), snap.after(3).as_ptr());
    }
}
