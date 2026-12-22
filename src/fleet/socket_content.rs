//! Admission to a public listener's sockets, and the HTTP content that belongs to an admitted
//! socket (fleet/PROTOCOL.md, "Content of an admitted socket").
//!
//! - [`Gate`]: the coordinator's admission keys as one listener holds them. Before it has one it
//!   admits nobody.
//! - [`Grants`]: what the sockets it admitted may fetch over HTTP. A socket opens a [`Session`],
//!   which gives grants over the socket; each opens one thing, once, until it expires or the
//!   socket ends. A grant is a direct token (`coord::admission`) made with a key of this
//!   [`Grants`] alone, naming the socket and the grant, so the same check verifies both and
//!   neither serves as the other: an admission is no grant, and a grant is worth nothing to
//!   another path, process or host. It is presented as `Authorization: Bearer <grant>`, never in
//!   the URL, which logs and caches keep.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use sha2::{Digest, Sha256};

use super::coord::admission::{direct_token_valid, direct_token_viewer, AdmitKey};
use super::now_ms;

/// How long a grant lasts unused.
pub const GRANT_SECS: u64 = 60;

/// A viewer the coordinator admitted: the name in its token and a digest of the key that made it. A
/// coordinator that starts again has a new key and names its viewers from the first again, so
/// neither alone says who it is.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Admitted {
    key: [u8; 32],
    pub viewer: String,
}

/// A public listener's admission keys.
#[derive(Default)]
pub struct Gate(RwLock<Vec<AdmitKey>>);

impl Gate {
    /// Take the coordinator's keys (hex), which replace those before. One that is not a key is
    /// left out, and a list of none (`false`) changes nothing: the viewers of the keys held
    /// have good tokens, and nobody is given more of them.
    pub fn set(&self, keys: &[String]) -> bool {
        let keys: Vec<AdmitKey> = keys.iter().filter_map(|k| AdmitKey::from_hex(k)).collect();
        let usable = !keys.is_empty();
        if usable {
            *self.0.write().unwrap() = keys;
        }
        usable
    }

    /// Whether there is a key to admit anyone with.
    pub fn ready(&self) -> bool {
        !self.0.read().unwrap().is_empty()
    }

    /// The viewer a socket's first message (`{"admit": "<direct token>"}`) admits, if it does.
    pub fn admit(&self, first: &str) -> Option<Admitted> {
        let token = super::aggregate::admit_message(first)?;
        let keys = self.0.read().unwrap();
        let now = now_ms() / 1000;
        let key = keys
            .iter()
            .find(|k| direct_token_valid(std::slice::from_ref(k), &token, now))?;
        Some(Admitted {
            key: Sha256::digest(key.0).into(),
            viewer: direct_token_viewer(&token)?.to_string(),
        })
    }
}

/// What the admitted sockets of one path may fetch, by socket.
pub struct Grants<T> {
    /// What the grants are for, in each of them.
    what: &'static str,
    key: AdmitKey,
    /// The most grants a socket has unused; one more drops its oldest.
    most: usize,
    next: AtomicU64,
    open: Mutex<HashMap<u64, VecDeque<(u64, T)>>>,
}

impl<T> Grants<T> {
    pub fn new(what: &'static str, most: usize) -> Arc<Self> {
        Arc::new(Grants {
            what,
            key: AdmitKey::random(),
            most,
            next: AtomicU64::new(1),
            open: Mutex::default(),
        })
    }

    /// An admitted socket's session: held for as long as the socket is open.
    pub fn open(self: &Arc<Self>) -> Session<T> {
        let socket = self.next.fetch_add(1, Ordering::Relaxed);
        self.open.lock().unwrap().insert(socket, VecDeque::new());
        Session {
            grants: self.clone(),
            socket,
        }
    }

    /// What the request's grant opens, which it then no longer does; else the refusal.
    #[allow(clippy::result_large_err)]
    pub fn redeem(&self, headers: &HeaderMap) -> Result<T, Response> {
        self.take(headers)
            .ok_or_else(|| answer(StatusCode::UNAUTHORIZED))
    }

    fn take(&self, headers: &HeaderMap) -> Option<T> {
        let grant = headers
            .get(header::AUTHORIZATION)?
            .to_str()
            .ok()?
            .strip_prefix("Bearer ")?;
        if !direct_token_valid(std::slice::from_ref(&self.key), grant, now_ms() / 1000) {
            return None;
        }
        let name = direct_token_viewer(grant)?.strip_prefix(self.what)?;
        let (socket, n) = name.strip_prefix('.')?.split_once('.')?;
        let (socket, n): (u64, u64) = (socket.parse().ok()?, n.parse().ok()?);
        let mut open = self.open.lock().unwrap();
        let unused = open.get_mut(&socket)?;
        let at = unused.iter().position(|(m, _)| *m == n)?;
        unused.remove(at).map(|(_, what)| what)
    }
}

/// One admitted socket's right to grants; dropping it ends every one it gave.
pub struct Session<T> {
    grants: Arc<Grants<T>>,
    socket: u64,
}

impl<T> Session<T> {
    /// A grant for `what`, to send over the socket.
    pub fn grant(&self, what: T) -> String {
        let g = &self.grants;
        let n = g.next.fetch_add(1, Ordering::Relaxed);
        if let Some(unused) = g.open.lock().unwrap().get_mut(&self.socket) {
            if unused.len() >= g.most {
                unused.pop_front();
            }
            unused.push_back((n, what));
        }
        g.key.direct_token(
            &format!("{}.{}.{n}", g.what, self.socket),
            now_ms() / 1000 + GRANT_SECS,
        )
    }
}

impl<T> Drop for Session<T> {
    fn drop(&mut self) {
        self.grants.open.lock().unwrap().remove(&self.socket);
    }
}

/// An empty answer a page of any origin may read and nothing keeps.
fn answer(code: StatusCode) -> Response {
    let mut r = code.into_response();
    let h = r.headers_mut();
    h.insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}

/// The answer to a browser's preflight of a fetch that carries a grant: the content's path is
/// constant, so a page asks once and keeps the answer.
pub async fn preflight() -> Response {
    let mut r = answer(StatusCode::NO_CONTENT);
    let h = r.headers_mut();
    for (name, value) in [
        (header::ACCESS_CONTROL_ALLOW_METHODS, "GET"),
        (header::ACCESS_CONTROL_ALLOW_HEADERS, "authorization"),
        (header::ACCESS_CONTROL_MAX_AGE, "86400"),
    ] {
        h.insert(name, HeaderValue::from_static(value));
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bearer(grant: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(
            header::AUTHORIZATION,
            format!("Bearer {grant}").parse().unwrap(),
        );
        h
    }

    #[test]
    fn a_grant_opens_its_thing_once_while_its_socket_is_open() {
        let grants = Grants::new("test", 2);
        let (a, b) = (grants.open(), grants.open());
        let (of_a, of_b) = (a.grant("a"), b.grant("b"));
        assert_eq!(grants.take(&bearer(&of_a)), Some("a"));
        assert_eq!(grants.take(&bearer(&of_a)), None, "used");
        // The mac's text has spare bits: another spelling of a used grant is that grant.
        let last = of_a.chars().last().unwrap();
        for c in ('A'..='Z')
            .chain('a'..='z')
            .chain('0'..='9')
            .chain(['-', '_'])
        {
            if c != last {
                let respelled = format!("{}{c}", &of_a[..of_a.len() - 1]);
                assert_eq!(grants.take(&bearer(&respelled)), None, "{respelled}");
            }
        }
        drop(b);
        assert_eq!(grants.take(&bearer(&of_b)), None, "its socket ended");
        // Over the cap the oldest unused one goes.
        let three = [a.grant("1"), a.grant("2"), a.grant("3")];
        assert_eq!(
            three.map(|g| grants.take(&bearer(&g))),
            [None, Some("2"), Some("3")]
        );
        assert_eq!(grants.open.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_grant_is_nothing_elsewhere_and_an_admission_is_no_grant() {
        let (images, audits) = (Grants::new("image", 8), Grants::new("audit", 8));
        let (s, t) = (images.open(), audits.open());
        let (image, _audit) = (s.grant(1), t.grant(2));
        assert_eq!(audits.take(&bearer(&image)), None);
        let key = AdmitKey([7; 32]);
        let soon = now_ms() / 1000 + 60;
        for forged in [
            key.direct_token("v-1", soon),
            key.direct_token("image.1.2", soon),
            images.key.direct_token("audit.1.2", soon),
            images.key.direct_token("image.1", soon),
            images.key.direct_token("image.1.2", now_ms() / 1000 - 1),
            String::new(),
        ] {
            assert_eq!(images.take(&bearer(&forged)), None, "{forged}");
        }
        assert_eq!(images.take(&HeaderMap::new()), None);
        let gate = Gate::default();
        gate.set(&[key.hex()]);
        let first = |t: &str| super::super::aggregate::admit_first_message(t);
        assert!(gate.admit(&first(&image)).is_none());
        assert_eq!(images.take(&bearer(&image)), Some(1), "still unused");
    }

    #[test]
    fn a_gate_admits_only_with_the_keys_it_has_now() {
        let gate = Gate::default();
        let (old, new) = (AdmitKey([1; 32]), AdmitKey([2; 32]));
        let soon = now_ms() / 1000 + 60;
        let by = |k: &AdmitKey, exp| {
            super::super::aggregate::admit_first_message(&k.direct_token("v-1", exp))
        };
        let admit = |first: &str| gate.admit(first).map(|a| a.viewer);
        assert!(!gate.ready() && admit(&by(&old, soon)).is_none());
        let unusable = [vec![], vec!["zz".to_string()]];
        for none in &unusable {
            gate.set(none);
            assert!(!gate.ready() && admit(&by(&old, soon)).is_none());
        }
        gate.set(&[old.hex()]);
        for none in &unusable {
            gate.set(none);
            assert!(admit(&by(&old, soon)).is_some(), "held through {none:?}");
        }
        assert_eq!(admit(&by(&old, soon)).as_deref(), Some("v-1"));
        assert_eq!(admit(&by(&old, now_ms() / 1000 - 1)), None, "expired");
        assert_eq!(admit("{}"), None);
        let held = gate.admit(&by(&old, soon)).unwrap();
        assert_ne!(held.key, old.0, "what a socket is known by holds no key");
        gate.set(&[new.hex()]);
        assert_eq!(admit(&by(&old, soon)), None, "rotated out");
        assert_eq!(admit(&by(&new, soon)).as_deref(), Some("v-1"));
    }
}
