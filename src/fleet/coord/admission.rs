//! Who receives direct streams and who receives the broadcast (docs/fleet/ARCHITECTURE.md,
//! "Broadcast mode", "Who gets the broadcast").
//!
//! - [`Seats`]: at most `--direct-capacity` viewers hold a seat (direct and aggregated
//!   streams). A seat is kept while its connection is open and for [`SEAT_GRACE`] after it
//!   closes or its page is hidden, for a page that comes back with its ticket. A viewer that
//!   arrives with every seat held, or whose client already holds its share
//!   ([`Seats::share`]), is late: broadcast only.
//! - [`Place`]: one connection's admission as it changes: given back while its page is hidden,
//!   moved to another tab of the same browser when that tab asks (`take_seat`), and taken again.
//! - With Turnstile on, a connection that has not passed it is [`Admitted::Unverified`]: the
//!   broadcast only, and no seat until it verifies. A seat ticket the coordinator still holds
//!   counts as verified: it was given to a connection that had passed.
//! - Direct tokens: `v1.<expiry unix s>.<viewer>.<mac>`, the mac an HMAC-SHA256 of the first
//!   three fields with the admission key, base64url without padding. Renderers and
//!   aggregators that hold the key refuse `GET /frames` without a valid one.
//! - Broadcast tokens: IVS playback authorization, an ES384 JWT signed with the channel's
//!   playback key pair.

use anyhow::{bail, Context, Result};
use fleet_core::protocol::ServerMsg;
use ring::signature::{EcdsaKeyPair, ECDSA_P384_SHA384_FIXED_SIGNING};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tokio::sync::watch;

/// How long a closed connection's seat waits for the page to come back with its ticket.
pub const SEAT_GRACE: Duration = Duration::from_secs(60);
/// One client key (`live::client_key`) may hold this fraction of the seats (1/10), so 50 of the
/// default 500: an office or a carrier's address is many people, and it still takes ten
/// addresses to fill the fleet. Each seat streams once from every tile, so 50 are 50 of the 500
/// viewers a tile was measured to serve (fleet/renderer/README.md, "Viewers per renderer").
pub const SHARE_DIVISOR: usize = 10;
/// The least a client's share may be, for a fleet with few seats.
pub const MIN_SHARE: usize = 2;
/// How long a direct token lasts, and how often a seated connection gets a new one.
pub const DIRECT_TOKEN_SECS: u64 = 600;
pub const DIRECT_REFRESH: Duration = Duration::from_secs(300);
/// How long a playback token lasts. IVS checks it only when a player starts playback (its
/// `exp` "does not indicate the length of time that the stream can be viewed"), and a token
/// carrying `aws:viewer-id` or `aws:single-use-uuid` may expire at most 10 minutes ahead
/// (Amazon IVS Low-Latency User Guide, "Generate and Sign IVS Playback Tokens"). The page loads
/// its player with the newest token, which is renewed every [`DIRECT_REFRESH`] (300 s, looked
/// at every `Gate::tick`), or asks for one (`playback`); 360 s covers that with a minute to
/// spare.
pub const PLAYBACK_TOKEN_SECS: u64 = 360;
/// The longest `aws:viewer-id` IVS accepts.
pub const IVS_VIEWER_ID_MAX: usize = 40;
/// How often one connection may ask for a fresh playback token (`playback`). The page's player
/// retries a failed load every 3 s (fleet/web Broadcast.tsx `RETRY_MS`).
pub const PLAYBACK_REQUEST_EVERY: Duration = Duration::from_secs(2);
/// The direct token's query parameter on a frame URL.
pub const ADMIT_PARAM: &str = "admit";

/// The frame streams one tile (a renderer, `MAX_FLEET_STREAMS` in fleet/renderer/src/access.h)
/// or an aggregator's public listener serves at once (fleet/PROTOCOL.md, "Stream limits").
pub const STREAMS_PER_TILE: usize = 512;
/// The streams of a tile that are not a seated viewer's: the aggregators that read it (the EC2
/// aggregator, a host's, the broadcast's, each twice while a new layout takes over).
pub const STREAM_RESERVE: usize = 12;
/// The most seats `--direct-capacity` may hold: every seated viewer streams once from each
/// tile, and the tile serves [`STREAMS_PER_TILE`] in all.
pub const MAX_SEATS: usize = STREAMS_PER_TILE - STREAM_RESERVE;

/// Refuses a seat count the tiles cannot all stream to.
pub fn check_direct_capacity(capacity: usize) -> Result<()> {
    if capacity > MAX_SEATS {
        bail!(
            "--direct-capacity {capacity} is more than the {MAX_SEATS} seats a tile streams to \
             ({STREAMS_PER_TILE} streams, {STREAM_RESERVE} kept for aggregators)"
        );
    }
    Ok(())
}

/// Base64url without padding (RFC 4648 section 5).
pub fn b64url(b: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(b.len().div_ceil(3) * 4);
    for c in b.chunks(3) {
        let n = (c[0] as u32) << 16
            | (*c.get(1).unwrap_or(&0) as u32) << 8
            | *c.get(2).unwrap_or(&0) as u32;
        let chars = c.len() + 1;
        for i in 0..chars {
            out.push(A[(n >> (18 - 6 * i) & 63) as usize] as char);
        }
    }
    out
}

/// The admission key: 32 random bytes made at start.
#[derive(Clone)]
pub struct AdmitKey(pub [u8; 32]);

impl AdmitKey {
    pub fn random() -> Self {
        use rand::TryRng;
        let mut k = [0u8; 32];
        rand::rngs::SysRng
            .try_fill_bytes(&mut k)
            .expect("the OS random source failed");
        AdmitKey(k)
    }

    pub fn hex(&self) -> String {
        hex::encode(self.0)
    }

    pub fn from_hex(h: &str) -> Option<Self> {
        let b = hex::decode(h).ok()?;
        Some(AdmitKey(b.try_into().ok()?))
    }

    /// Whether a list of keys (hex) has one that can be used.
    pub fn any_in(keys: &[String]) -> bool {
        keys.iter().any(|k| AdmitKey::from_hex(k).is_some())
    }

    fn mac(&self, signed: &str) -> String {
        let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, &self.0);
        b64url(ring::hmac::sign(&key, signed.as_bytes()).as_ref())
    }

    /// A direct token for `viewer` that lasts until `exp` (unix seconds).
    pub fn direct_token(&self, viewer: &str, exp: u64) -> String {
        let signed = format!("v1.{exp}.{viewer}");
        let mac = self.mac(&signed);
        format!("{signed}.{mac}")
    }

    /// The `aws:viewer-id` of a client key: a keyed hash, so IVS (whose guide says the field
    /// must not hold personally identifying information) never sees the address, while one
    /// client's sessions share an id the operator can revoke together. 32 characters, under
    /// [`IVS_VIEWER_ID_MAX`]; a domain prefix keeps it apart from direct tokens' macs.
    pub fn viewer_id(&self, client: &str) -> String {
        self.mac(&format!("ivs-viewer.{client}"))[..32].to_string()
    }
}

/// Whether `token` is a direct token made with one of `keys` that has not expired at `now`
/// (unix seconds). What renderers and aggregators check.
pub fn direct_token_valid(keys: &[AdmitKey], token: &str, now: u64) -> bool {
    let Some((signed, mac)) = token.rsplit_once('.') else {
        return false;
    };
    let mut parts = signed.splitn(3, '.');
    let (Some("v1"), Some(exp), Some(viewer)) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    let Ok(exp) = exp.parse::<u64>() else {
        return false;
    };
    if exp < now || viewer.is_empty() {
        return false;
    }
    keys.iter().any(|k| {
        let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, &k.0);
        let Some(mac) = b64url_decode(mac) else {
            return false;
        };
        ring::hmac::verify(&key, signed.as_bytes(), &mac).is_ok()
    })
}

/// The viewer a direct token names, without checking its mac or expiry: call it on a token
/// [`direct_token_valid`] accepted.
pub fn direct_token_viewer(token: &str) -> Option<&str> {
    let (signed, _) = token.rsplit_once('.')?;
    let mut parts = signed.splitn(3, '.');
    let (Some("v1"), Some(_), Some(viewer)) = (parts.next(), parts.next(), parts.next()) else {
        return None;
    };
    (!viewer.is_empty()).then_some(viewer)
}

pub(super) fn b64url_decode(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let mut acc = 0u32;
    let mut bits = 0;
    for c in s.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'-' => 62,
            b'_' => 63,
            _ => return None,
        } as u32;
        acc = acc << 6 | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

/// What a connection was admitted to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Admitted {
    /// A seat: direct streams, and the broadcast if the viewer switches to it.
    Seat { ticket: String },
    /// Every seat was held, or its client held its share: the broadcast only.
    Late,
    /// Another tab of the same browser took its seat (`take_seat`): the broadcast only.
    Moved,
    /// Turnstile is on and the connection has not passed it: the broadcast only, until it
    /// verifies and is admitted again.
    Unverified,
}

impl Admitted {
    /// Whether the connection watches the broadcast only.
    pub fn late(&self) -> bool {
        !matches!(self, Admitted::Seat { .. })
    }
}

/// Who asks for a seat.
#[derive(Debug, Clone, Copy)]
pub struct Who<'a> {
    /// The client key its share is counted by.
    pub client: &'a str,
    /// The random id the page keeps in its browser's own storage, the same in every tab. It
    /// alone says that two tabs are one person's: an address does not.
    pub browser: Option<&'a str>,
}

impl<'a> From<&'a str> for Who<'a> {
    fn from(client: &'a str) -> Self {
        Who {
            client,
            browser: None,
        }
    }
}

/// `id` when it can be a browser's id (a UUID as the page makes it, or any 16 to 64 letters,
/// digits and dashes). Anything else is no id: a short one could be guessed.
pub fn browser_id(id: Option<String>) -> Option<String> {
    id.filter(|b| {
        (16..=64).contains(&b.len()) && b.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
    })
}

/// A seat held by [`Seats::reserve`].
pub struct Reserved<'a> {
    seats: &'a Seats,
    ticket: Option<String>,
    /// When it was given back, as the reservation found it.
    closed_at: Option<Instant>,
}

impl Reserved<'_> {
    /// The connection takes the seat.
    pub fn keep(mut self) -> Admitted {
        match self.ticket.take() {
            Some(ticket) => Admitted::Seat { ticket },
            None => unreachable!("a reservation is kept once"),
        }
    }
}

impl Drop for Reserved<'_> {
    fn drop(&mut self) {
        let Some(ticket) = self.ticket.take() else {
            return;
        };
        let mut held = self.seats.held.lock().unwrap();
        let Some(s) = held.seats.get_mut(&ticket) else {
            return;
        };
        s.open = s.open.saturating_sub(1);
        if s.open > 0 {
            return;
        }
        // With no time of its own it was open elsewhere then, and that connection has closed
        // since: its grace starts now.
        s.closed_at = self.closed_at.or_else(|| Some(Instant::now()));
        if self.closed_at.is_none() {
            let browser = s.browser.clone();
            held.ring(browser.as_deref());
        }
    }
}

struct Seat {
    /// Open connections holding it (a page has one; two with the same ticket share it).
    open: usize,
    /// The client key it was given to.
    client: String,
    /// The browser it was given to.
    browser: Option<String>,
    since: Instant,
    /// When the last connection closed or its page was hidden.
    closed_at: Option<Instant>,
}

#[derive(Default)]
struct Held {
    seats: HashMap<String, Seat>,
    /// Per browser with an open connection: rung when a seat of that browser is given back or
    /// moved, so its other tabs look at once.
    bells: HashMap<String, watch::Sender<()>>,
}

impl Held {
    fn ring(&self, browser: Option<&str>) {
        if let Some(b) = browser.and_then(|b| self.bells.get(b)) {
            b.send_replace(());
        }
    }

    /// The ticket of a seat of `browser` that no open, visible page holds.
    fn own_idle(&self, browser: Option<&str>) -> Option<String> {
        let browser = browser?;
        self.seats
            .iter()
            .find(|(_, s)| s.open == 0 && s.browser.as_deref() == Some(browser))
            .map(|(t, _)| t.clone())
    }

    fn seat(&mut self, who: Who, now: Instant) -> Admitted {
        let ticket = uuid::Uuid::new_v4().simple().to_string();
        self.seats.insert(
            ticket.clone(),
            Seat {
                open: 1,
                client: who.client.to_string(),
                browser: who.browser.map(str::to_string),
                since: now,
                closed_at: None,
            },
        );
        Admitted::Seat { ticket }
    }
}

/// The seats. `capacity` `None` seats everyone.
pub struct Seats {
    capacity: Option<usize>,
    grace: Duration,
    held: Mutex<Held>,
}

impl Seats {
    pub fn new(capacity: Option<usize>) -> Self {
        Seats {
            capacity,
            grace: SEAT_GRACE,
            held: Mutex::default(),
        }
    }

    pub fn with_grace(mut self, grace: Duration) -> Self {
        self.grace = grace;
        self
    }

    /// The held seats, those past their grace gone.
    fn held_now(&self, now: Instant) -> std::sync::MutexGuard<'_, Held> {
        let mut held = self.held.lock().unwrap();
        held.seats.retain(|_, s| {
            s.open > 0
                || s.closed_at
                    .is_none_or(|c| now.duration_since(c) < self.grace)
        });
        held
    }

    /// The seats one client may hold; `None` when everyone is seated.
    pub fn share(&self) -> Option<usize> {
        self.capacity.map(|c| (c / SHARE_DIVISOR).max(MIN_SHARE))
    }

    fn client_full(&self, held: &Held, client: &str) -> bool {
        self.share()
            .is_some_and(|n| held.seats.values().filter(|s| s.client == client).count() >= n)
    }

    fn room(&self, held: &Held, client: &str) -> bool {
        self.capacity.is_none_or(|c| held.seats.len() < c) && !self.client_full(held, client)
    }

    fn admit_new(&self, held: &mut Held, who: Who, now: Instant) -> Admitted {
        if self.room(held, who.client) {
            return held.seat(who, now);
        }
        // Nobody watches it: the tab that held it is hidden or closed.
        if let Some(t) = held.own_idle(who.browser) {
            held.seats.remove(&t);
            held.ring(who.browser);
            return held.seat(who, now);
        }
        Admitted::Late
    }

    /// Admit a new connection. A ticket the page kept from a seat it still holds (open, or given
    /// back within the grace) gets that seat back; otherwise a free seat, unless the client
    /// already holds its share; otherwise a seat of the same browser that no visible page holds;
    /// else late.
    pub fn admit<'a>(
        &self,
        ticket: Option<&str>,
        who: impl Into<Who<'a>>,
        now: Instant,
    ) -> Admitted {
        let mut held = self.held_now(now);
        if let Some(a) = ticket.and_then(|t| Self::reopen(&mut held, t)) {
            return a;
        }
        self.admit_new(&mut held, who.into(), now)
    }

    fn reopen(held: &mut Held, ticket: &str) -> Option<Admitted> {
        let s = held.seats.get_mut(ticket)?;
        s.open += 1;
        s.closed_at = None;
        Some(Admitted::Seat {
            ticket: ticket.to_string(),
        })
    }

    /// The seat `ticket` names, when this coordinator still holds it (open, or given back within
    /// the grace), kept from every other tab while the connection's join is settled. It is the
    /// connection's once [`Reserved::keep`] is called; dropped before that, it is as it was.
    pub fn reserve(&self, ticket: &str, now: Instant) -> Option<Reserved<'_>> {
        let mut held = self.held_now(now);
        let closed_at = held.seats.get(ticket)?.closed_at;
        Self::reopen(&mut held, ticket)?;
        Some(Reserved {
            seats: self,
            ticket: Some(ticket.to_string()),
            closed_at,
        })
    }

    /// The viewer asked for the live video in this tab: a seat as [`Seats::admit`] gives one,
    /// otherwise the one its browser has held longest in another tab, which loses it. Never a
    /// seat of another browser, whatever its address.
    pub fn take(&self, who: Who, now: Instant) -> Admitted {
        let mut held = self.held_now(now);
        let a = self.admit_new(&mut held, who, now);
        if !a.late() {
            return a;
        }
        let Some(browser) = who.browser else {
            return a;
        };
        let own = held
            .seats
            .iter()
            .filter(|(_, s)| s.browser.as_deref() == Some(browser))
            .min_by_key(|(_, s)| s.since)
            .map(|(t, _)| t.clone());
        let Some(own) = own else {
            return a;
        };
        held.seats.remove(&own);
        let a = held.seat(who, now);
        held.ring(who.browser);
        a
    }

    /// A seated connection closed, or its page was hidden.
    pub fn release(&self, ticket: &str, now: Instant) {
        let mut held = self.held_now(now);
        let Some(s) = held.seats.get_mut(ticket) else {
            return;
        };
        s.open = s.open.saturating_sub(1);
        if s.open == 0 {
            s.closed_at = Some(now);
            let browser = s.browser.clone();
            held.ring(browser.as_deref());
        }
    }

    /// Whether `ticket` still names a seat: not once another tab took it.
    pub fn holds(&self, ticket: &str, now: Instant) -> bool {
        self.held_now(now).seats.contains_key(ticket)
    }

    /// Rung when a seat of `browser` is given back or moved.
    pub fn bell(&self, browser: &str) -> watch::Receiver<()> {
        let mut held = self.held.lock().unwrap();
        held.bells.retain(|_, b| b.receiver_count() > 0);
        held.bells
            .entry(browser.to_string())
            .or_insert_with(|| watch::channel(()).0)
            .subscribe()
    }

    /// Whether [`Seats::admit`] would seat a new connection of `who` now.
    pub fn free<'a>(&self, who: impl Into<Who<'a>>, now: Instant) -> bool {
        let who = who.into();
        let held = self.held_now(now);
        self.room(&held, who.client) || held.own_idle(who.browser).is_some()
    }

    fn own_idle(&self, browser: Option<&str>, now: Instant) -> bool {
        self.held_now(now).own_idle(browser).is_some()
    }

    /// Whether another tab of `browser` holds a seat, which [`Seats::take`] would move.
    pub fn movable(&self, browser: Option<&str>, now: Instant) -> bool {
        browser.is_some()
            && self
                .held_now(now)
                .seats
                .values()
                .any(|s| s.browser.as_deref() == browser)
    }

    /// Why `client` gets no seat, in words for the viewer. Its own limit first: a seat that
    /// frees elsewhere is none for it.
    pub fn why_late(&self, client: &str, now: Instant) -> String {
        let held = self.held_now(now);
        match self.share() {
            Some(n) if self.client_full(&held, client) => format!(
                "{n} pages on your network are showing live video, the most one network may have."
            ),
            _ => match self.capacity {
                Some(n) => format!("All {n} places for live video are taken."),
                None => "There is no live video for this page.".into(),
            },
        }
    }

    pub fn capacity(&self) -> Option<usize> {
        self.capacity
    }

    /// Seats held now (open or within their grace).
    pub fn held(&self, now: Instant) -> usize {
        self.held_now(now).seats.len()
    }
}

/// One connection's admission, and what its page was last told of it.
pub struct Place {
    pub admitted: Admitted,
    visible: bool,
    /// When its page was hidden and its seat given back: held for the grace, then anyone's.
    resting: Option<Instant>,
    /// The hidden page was told to close its streams: another tab has the seat.
    paused: bool,
    /// Its page has no broadcast to show instead: it is seated as soon as there is room.
    waits: bool,
    told_at: Instant,
    told: Option<(Option<String>, bool, bool)>,
}

/// What happened to a [`Place`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    /// Nothing the page did: time passed, or a tab of the same browser gave a seat back or took one.
    Look,
    /// The page asked for a fresh admission (`playback`).
    Asked,
    /// The page passed its check.
    Verified,
    Visible(bool),
    /// The viewer asked for the live video here (`take_seat`).
    Take,
}

impl Place {
    pub fn new(admitted: Admitted, waits: bool, now: Instant) -> Self {
        Place {
            admitted,
            visible: true,
            resting: None,
            paused: false,
            waits,
            told_at: now,
            told: None,
        }
    }

    fn rest(&mut self, seats: &Seats, now: Instant) {
        if let (Admitted::Seat { ticket }, None) = (&self.admitted, self.resting) {
            seats.release(ticket, now);
            self.resting = Some(now);
        }
    }

    /// The hidden page may still stream (it stops within the grace), and its seat is another
    /// tab's already.
    fn seat_taken_while_hidden(&self, seats: &Seats, now: Instant) -> bool {
        match (&self.admitted, self.resting) {
            (Admitted::Seat { ticket }, Some(since)) => {
                !self.paused && now.duration_since(since) < seats.grace && !seats.holds(ticket, now)
            }
            _ => false,
        }
    }

    /// The last message could not be queued: the next change sends it again.
    pub fn unsent(&mut self) {
        self.told = None;
        self.paused = false;
    }

    fn apply(&mut self, seats: &Seats, who: Who, change: Change, now: Instant) {
        if let Change::Visible(v) = change {
            self.visible = v;
        }
        match (&self.admitted, change) {
            (Admitted::Unverified, Change::Verified) => {
                self.admitted = seats.admit(None, who, now);
            }
            (Admitted::Unverified, _) => {}
            (Admitted::Seat { ticket }, _) if self.resting.is_some() => {
                if self.visible {
                    self.admitted = seats.admit(Some(ticket), who, now);
                    self.resting = None;
                    self.paused = false;
                }
            }
            (Admitted::Seat { ticket }, _) => {
                if !seats.holds(ticket, now) {
                    self.admitted = Admitted::Moved;
                }
            }
            (Admitted::Late | Admitted::Moved, Change::Take) => {
                let a = seats.take(who, now);
                if !a.late() {
                    self.admitted = a;
                }
            }
            (Admitted::Late | Admitted::Moved, _) => {
                if self.visible && (self.waits || seats.own_idle(who.browser, now)) {
                    let a = seats.admit(None, who, now);
                    if !a.late() {
                        self.admitted = a;
                    }
                }
            }
        }
        if !self.visible {
            self.rest(seats, now);
        }
    }

    /// The connection ended: its seat waits out the grace.
    pub fn leave(&mut self, seats: &Seats, now: Instant) {
        self.rest(seats, now);
    }
}

/// Signs IVS playback tokens for one private channel.
pub struct PlaybackSigner {
    pub channel_arn: String,
    pub playback_url: String,
    key: EcdsaKeyPair,
}

impl PlaybackSigner {
    /// `key_pem`: the playback key pair's private key, PKCS#8 PEM (`BEGIN PRIVATE KEY`), P-384.
    pub fn new(channel_arn: String, playback_url: String, key_pem: &str) -> Result<Self> {
        let der = pem_body(key_pem, "PRIVATE KEY").context("the playback key is not PKCS#8 PEM")?;
        let key = EcdsaKeyPair::from_pkcs8(
            &ECDSA_P384_SHA384_FIXED_SIGNING,
            &der,
            &ring::rand::SystemRandom::new(),
        )
        .map_err(|e| anyhow::anyhow!("the playback key is not a P-384 key: {e}"))?;
        Ok(PlaybackSigner {
            channel_arn,
            playback_url,
            key,
        })
    }

    /// A token for pages served from `origin`, for the viewer `viewer_id` (at most
    /// [`IVS_VIEWER_ID_MAX`] characters), valid until `exp` (unix seconds, at most 10 minutes
    /// ahead) and for one playback: `aws:single-use-uuid` makes IVS invalidate it once it has
    /// fetched the multivariant playlist, so a URL copied from a page plays nowhere else.
    pub fn token(&self, origin: Option<&str>, viewer_id: &str, exp: u64) -> Result<String> {
        if viewer_id.is_empty() || viewer_id.len() > IVS_VIEWER_ID_MAX {
            bail!("an IVS viewer id is 1 to {IVS_VIEWER_ID_MAX} characters");
        }
        let header = b64url(br#"{"alg":"ES384","typ":"JWT"}"#);
        let mut claims = serde_json::json!({
            "aws:channel-arn": self.channel_arn,
            "aws:viewer-id": viewer_id,
            "aws:single-use-uuid": uuid::Uuid::new_v4().to_string(),
            "exp": exp,
        });
        if let Some(o) = origin {
            claims["aws:access-control-allow-origin"] = o.into();
        }
        let payload = b64url(claims.to_string().as_bytes());
        let signing_input = format!("{header}.{payload}");
        let sig = self
            .key
            .sign(&ring::rand::SystemRandom::new(), signing_input.as_bytes())
            .map_err(|e| anyhow::anyhow!("signing a playback token: {e}"))?;
        Ok(format!("{signing_input}.{}", b64url(sig.as_ref())))
    }

    /// The playback URL with a token.
    pub fn url(&self, origin: Option<&str>, viewer_id: &str, exp: u64) -> Result<String> {
        let sep = if self.playback_url.contains('?') {
            '&'
        } else {
            '?'
        };
        Ok(format!(
            "{}{sep}token={}",
            self.playback_url,
            self.token(origin, viewer_id, exp)?
        ))
    }
}

/// Where the broadcast plays: a private channel's URL signed per viewer, or an open one.
pub enum Playback {
    Signed(Box<PlaybackSigner>),
    Open(String),
}

/// What a viewer whose other tab took the live video is told. No reason names a broadcast: one
/// connection admits every mode, the Phones, Windows and Minecraft pages have none, and the
/// coordinator may run without one, so each page says what it shows instead.
pub const MOVED_REASON: &str = "You moved the live video to another tab.";
/// Added for a viewer who could move the live video here from a tab of the same browser.
pub const OWN_TAB_REASON: &str = "One of them is another tab of yours.";
/// What a connection that has not passed Turnstile is told.
pub const UNVERIFIED_REASON: &str = "One check first, then the live video.";

/// The admission policy of one coordinator: its seats, the key direct tokens are made with,
/// and the broadcast's playback.
pub struct Gate {
    pub seats: Seats,
    pub key: AdmitKey,
    pub playback: Option<Playback>,
    /// How often a connection's admission is looked at again (a late viewer learns of a
    /// free seat this soon).
    pub tick: Duration,
}

impl Gate {
    /// Everyone seated, no broadcast: the coordinator without `--broadcast-listen`.
    pub fn open() -> Self {
        Gate {
            seats: Seats::new(None),
            key: AdmitKey::random(),
            playback: None,
            tick: Duration::from_secs(10),
        }
    }

    /// Bring `place` up to date with `change`: the message its page must get now, if any. A
    /// hidden page that gave its seat back hears nothing until it is shown, except to close its
    /// streams when another tab of its browser has the seat before they would have closed.
    #[allow(clippy::too_many_arguments)]
    pub fn update(
        &self,
        place: &mut Place,
        change: Change,
        viewer: &str,
        who: Who,
        origin: Option<&str>,
        now_ms: u64,
        now: Instant,
    ) -> Option<ServerMsg> {
        let before = place.admitted.clone();
        place.apply(&self.seats, who, change, now);
        let asked = matches!(change, Change::Asked | Change::Take | Change::Verified);
        if place.resting.is_some() && !asked {
            let taken = place.seat_taken_while_hidden(&self.seats, now);
            place.paused |= taken;
            return taken.then_some(ServerMsg::Pause {});
        }
        let due = now.duration_since(place.told_at) >= DIRECT_REFRESH;
        let news = asked
            || place.told.is_none()
            || place.admitted != before
            || (place.admitted.late() && place.told != Some(self.says(&place.admitted, who, now)));
        (due || news)
            .then(|| ServerMsg::Admission(self.tell(place, viewer, who, origin, now_ms, now)))
    }

    /// The admission message for `place` as it is, noted as told.
    pub fn tell(
        &self,
        place: &mut Place,
        viewer: &str,
        who: Who,
        origin: Option<&str>,
        now_ms: u64,
        now: Instant,
    ) -> fleet_core::protocol::Admission {
        let m = self.message(&place.admitted, viewer, who, origin, now_ms, now);
        let told = (m.reason.clone(), m.seat_free, m.movable);
        if m.locked && !m.verify && place.told.as_ref().is_none_or(|t| t.0 != told.0) {
            tracing::info!(
                %viewer,
                client = %who.client,
                reason = m.reason.as_deref(),
                held = self.seats.held(now),
                movable = m.movable,
                "a page gets no live video"
            );
        }
        place.told = Some(told);
        place.told_at = now;
        m
    }

    /// Why a page has no seat, whether a new connection would get one, and whether another tab
    /// of its browser holds one it can move here.
    fn says(&self, admitted: &Admitted, who: Who, now: Instant) -> (Option<String>, bool, bool) {
        let movable = self.seats.movable(who.browser, now);
        let reason = match admitted {
            Admitted::Seat { .. } => return (None, false, false),
            Admitted::Unverified => return (Some(UNVERIFIED_REASON.into()), false, false),
            Admitted::Moved => MOVED_REASON.into(),
            Admitted::Late => {
                let why = self.seats.why_late(who.client, now);
                if movable {
                    format!("{why} {OWN_TAB_REASON}")
                } else {
                    why
                }
            }
        };
        (Some(reason), self.seats.free(who, now), movable)
    }

    /// The admission message for a connection admitted as `admitted`, acting as `viewer`
    /// for `who` from a page at `origin`, at `now_ms` (unix ms).
    pub fn message<'a>(
        &self,
        admitted: &Admitted,
        viewer: &str,
        who: impl Into<Who<'a>>,
        origin: Option<&str>,
        now_ms: u64,
        now: Instant,
    ) -> fleet_core::protocol::Admission {
        use fleet_core::protocol::{Admission, Token};
        let who = who.into();
        let now_s = now_ms / 1000;
        let broadcast = match &self.playback {
            None => None,
            Some(Playback::Open(url)) => Some(Token {
                value: url.clone(),
                expires_at: u64::MAX,
            }),
            // A signed token is bound to the page's origin: a connection that names none (not a
            // browser) gets none, rather than a token any origin could play.
            Some(Playback::Signed(_)) if origin.is_none() => None,
            Some(Playback::Signed(s)) => {
                let exp = now_s + PLAYBACK_TOKEN_SECS;
                match s.url(origin, &self.key.viewer_id(who.client), exp) {
                    Ok(value) => Some(Token {
                        value,
                        expires_at: exp * 1000,
                    }),
                    Err(e) => {
                        tracing::warn!(error = %format!("{e:#}"), "cannot sign a playback token");
                        None
                    }
                }
            }
        };
        let (reason, seat_free, movable) = self.says(admitted, who, now);
        let (seat, direct) = match admitted {
            Admitted::Seat { ticket } => {
                let exp = now_s + DIRECT_TOKEN_SECS;
                let direct = Token {
                    value: self.key.direct_token(viewer, exp),
                    expires_at: exp * 1000,
                };
                (Some(ticket.clone()), Some(direct))
            }
            _ => (None, None),
        };
        Admission {
            locked: seat.is_none(),
            seat,
            reason,
            direct,
            broadcast,
            seat_free,
            movable,
            capacity: self.seats.capacity(),
            verify: *admitted == Admitted::Unverified,
        }
    }
}

/// The DER bytes of the first PEM block labelled `label`.
fn pem_body(pem: &str, label: &str) -> Result<Vec<u8>> {
    let begin = format!("-----BEGIN {label}-----");
    let end = format!("-----END {label}-----");
    let start = pem.find(&begin).context("no PEM begin line")? + begin.len();
    let stop = pem[start..].find(&end).context("no PEM end line")? + start;
    let b64: String = pem[start..stop]
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    let std_to_url: String = b64
        .trim_end_matches('=')
        .chars()
        .map(|c| match c {
            '+' => '-',
            '/' => '_',
            c => c,
        })
        .collect();
    match b64url_decode(&std_to_url) {
        Some(d) if !d.is_empty() => Ok(d),
        _ => bail!("the PEM body is not base64"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Between finding a kept ticket and the join that decides the connection, another tab
    /// of the browser must not take the seat, and a refused join must leave it as it was.
    #[test]
    fn a_reserved_seat_is_not_taken_and_a_dropped_reservation_leaves_it() {
        let seats = Seats::new(Some(1));
        let t0 = Instant::now();
        let tab = Who {
            client: "c",
            browser: Some("browser"),
        };
        let Admitted::Seat { ticket } = seats.admit(None, tab, t0) else {
            panic!("no seat");
        };
        seats.release(&ticket, t0);

        let reserved = seats.reserve(&ticket, t0).expect("a held seat");
        assert!(
            seats.admit(None, tab, t0).late(),
            "the reserved seat was taken"
        );
        drop(reserved);
        // Idle again, so another tab of the same browser is given it.
        assert!(!seats.admit(None, tab, t0).late());
    }

    /// The reservation is what closes that window, so it comes before the join.
    #[test]
    fn a_connection_reserves_its_seat_before_it_joins() {
        let live = include_str!("live.rs");
        let reserve = live.find(".seats.reserve(").expect("no reservation");
        let join = live.find("join(&app.handle").expect("no join");
        assert!(reserve < join, "the join comes before the reservation");
    }

    #[test]
    fn base64url_matches_rfc4648() {
        assert_eq!(b64url(b""), "");
        assert_eq!(b64url(b"f"), "Zg");
        assert_eq!(b64url(b"fo"), "Zm8");
        assert_eq!(b64url(b"foo"), "Zm9v");
        assert_eq!(b64url(b"foob"), "Zm9vYg");
        assert_eq!(b64url(&[0xfb, 0xff]), "-_8");
        assert_eq!(b64url_decode("-_8").unwrap(), vec![0xfb, 0xff]);
        assert_eq!(b64url_decode("Zm9vYg").unwrap(), b"foob");
    }

    #[test]
    fn a_direct_token_is_valid_until_it_expires_and_only_under_its_key() {
        let k = AdmitKey([7; 32]);
        let other = AdmitKey([8; 32]);
        let t = k.direct_token("v-3", 1000);
        assert!(direct_token_valid(std::slice::from_ref(&k), &t, 999));
        assert!(direct_token_valid(std::slice::from_ref(&k), &t, 1000));
        assert!(!direct_token_valid(std::slice::from_ref(&k), &t, 1001));
        assert!(!direct_token_valid(std::slice::from_ref(&other), &t, 999));
        // The previous key still admits a token made with it.
        assert!(direct_token_valid(&[other.clone(), k.clone()], &t, 999));
        // Any change to a signed field breaks the mac.
        let forged = t.replacen("1000", "9999", 1);
        assert!(!direct_token_valid(std::slice::from_ref(&k), &forged, 999));
        for bad in [
            "",
            "v1",
            "v1.1000.v-3",
            "v2.1000.v-3.x",
            "v1.x.v-3.y",
            "v1.1000..x",
        ] {
            assert!(
                !direct_token_valid(std::slice::from_ref(&k), bad, 0),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn seats_admit_up_to_capacity_then_viewers_are_late() {
        let s = Seats::new(Some(2));
        let now = Instant::now();
        let a = s.admit(None, "a", now);
        let b = s.admit(None, "b", now);
        assert!(matches!(a, Admitted::Seat { .. }));
        assert!(matches!(b, Admitted::Seat { .. }));
        assert_eq!(s.admit(None, "c", now), Admitted::Late);
        assert!(!s.free("c", now));
        // A forged or stale ticket is not a seat.
        assert_eq!(s.admit(Some("not-a-ticket"), "c", now), Admitted::Late);
    }

    #[test]
    fn a_closed_seat_waits_for_its_ticket_then_frees() {
        let s = Seats::new(Some(1)).with_grace(Duration::from_secs(60));
        let t0 = Instant::now();
        let Admitted::Seat { ticket } = s.admit(None, "c", t0) else {
            panic!("no seat")
        };
        s.release(&ticket, t0);
        // Within the grace: held for the ticket, not free for anyone else.
        let t1 = t0 + Duration::from_secs(30);
        assert!(!s.free("c", t1));
        assert_eq!(s.admit(None, "c", t1), Admitted::Late);
        assert_eq!(
            s.admit(Some(&ticket), "c", t1),
            Admitted::Seat {
                ticket: ticket.clone()
            }
        );
        s.release(&ticket, t1);
        // Past the grace: free, and the old ticket is just another arrival.
        let t2 = t1 + Duration::from_secs(61);
        assert!(s.free("c", t2));
        assert!(
            matches!(s.admit(Some(&ticket), "c", t2), Admitted::Seat { ticket: n } if n != ticket)
        );
    }

    /// `reserve` gives back only a seat the coordinator holds: it never makes one, so a
    /// connection that has not verified gets no seat from a ticket it made up.
    #[test]
    fn reserve_returns_only_a_held_seat() {
        let s = Seats::new(Some(3)).with_grace(Duration::from_secs(60));
        let t0 = Instant::now();
        assert_eq!(s.reserve("not-a-ticket", t0).map(Reserved::keep), None);
        assert_eq!(s.held(t0), 0, "no seat made");
        let Admitted::Seat { ticket } = s.admit(None, "c", t0) else {
            panic!("no seat")
        };
        s.release(&ticket, t0);
        let t1 = t0 + Duration::from_secs(30);
        assert_eq!(
            s.reserve(&ticket, t1).map(Reserved::keep),
            Some(Admitted::Seat {
                ticket: ticket.clone()
            })
        );
        s.release(&ticket, t1);
        assert_eq!(
            s.reserve(&ticket, t1 + Duration::from_secs(61))
                .map(Reserved::keep),
            None
        );
    }

    /// An unverified connection is told to verify and gets the broadcast but no seat and no
    /// direct token.
    #[test]
    fn an_unverified_admission_holds_no_direct_token() {
        let gate = Gate {
            seats: Seats::new(Some(10)),
            key: AdmitKey([1; 32]),
            playback: Some(Playback::Open("https://playback.example/c.m3u8".into())),
            tick: Duration::from_secs(10),
        };
        let a = gate.message(
            &Admitted::Unverified,
            "v-1",
            "c",
            Some("https://wall.example"),
            1_000_000,
            Instant::now(),
        );
        assert!(a.verify);
        assert_eq!(a.seat, None);
        assert_eq!(a.direct, None);
        assert!(a.locked);
        assert_eq!(a.reason.as_deref(), Some(UNVERIFIED_REASON));
        assert_eq!(
            a.broadcast.map(|b| b.value).as_deref(),
            Some("https://playback.example/c.m3u8")
        );
        assert!(Admitted::Unverified.late());
        let seated = gate.message(
            &Admitted::Seat { ticket: "t".into() },
            "v-1",
            "c",
            None,
            1_000_000,
            Instant::now(),
        );
        assert!(!seated.verify);
    }

    #[test]
    fn without_a_capacity_everyone_is_seated() {
        let s = Seats::new(None);
        let now = Instant::now();
        for _ in 0..1000 {
            assert!(matches!(s.admit(None, "c", now), Admitted::Seat { .. }));
        }
        assert!(s.free("c", now));
    }

    /// One client cannot take every seat: past its share its connections are late while other
    /// clients are still seated, and its own ticket still brings a page back to its seat.
    #[test]
    fn one_client_holds_at_most_its_share_of_seats() {
        assert_eq!(Seats::new(Some(500)).share(), Some(50));
        assert_eq!(Seats::new(Some(3)).share(), Some(MIN_SHARE));
        assert_eq!(Seats::new(None).share(), None);
        let s = Seats::new(Some(40));
        let share = s.share().unwrap();
        assert_eq!(share, 4);
        let now = Instant::now();
        let mut tickets = Vec::new();
        for _ in 0..share {
            let Admitted::Seat { ticket } = s.admit(None, "a", now) else {
                panic!("no seat")
            };
            tickets.push(ticket);
        }
        assert_eq!(s.admit(None, "a", now), Admitted::Late);
        assert_eq!(
            s.why_late("a", now),
            "4 pages on your network are showing live video, the most one network may have."
        );
        assert!(matches!(s.admit(None, "b", now), Admitted::Seat { .. }));
        assert_eq!(s.held(now), share + 1);
        // A page reconnecting with its ticket takes its own seat back.
        s.release(&tickets[0], now);
        assert_eq!(
            s.admit(Some(&tickets[0]), "a", now),
            Admitted::Seat {
                ticket: tickets[0].clone()
            }
        );
    }

    const ANN: &str = "ann-0123456789abcdef";
    const BOB: &str = "bob-0123456789abcdef";

    fn at<'a>(client: &'a str, browser: &'a str) -> Who<'a> {
        Who {
            client,
            browser: Some(browser),
        }
    }

    /// Two people behind one address: `take` moves only the asker's own seat, the one held
    /// longest, and the other person's stays. A browser with no seat, or no id, takes none.
    #[test]
    fn take_moves_only_a_seat_of_the_same_browser() {
        let s = Seats::new(Some(2));
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_secs(1);
        let Admitted::Seat { ticket: bob } = s.admit(None, at("office", BOB), t0) else {
            panic!("no seat")
        };
        let Admitted::Seat { ticket: ann } = s.admit(None, at("office", ANN), t1) else {
            panic!("no seat")
        };
        let stranger = at("office", "eve-0123456789abcdef");
        assert!(!s.movable(stranger.browser, t1));
        assert_eq!(s.take(stranger, t1), Admitted::Late);
        assert_eq!(s.take("office".into(), t1), Admitted::Late);
        assert!(s.holds(&ann, t1) && s.holds(&bob, t1));
        assert!(s.movable(Some(ANN), t1));
        let Admitted::Seat { ticket: moved } = s.take(at("office", ANN), t1) else {
            panic!("ann's own seat did not move")
        };
        assert_ne!(
            moved, ann,
            "the tab that lost it cannot come back with its ticket"
        );
        assert!(!s.holds(&ann, t1));
        assert!(s.holds(&bob, t1), "another person's seat was taken");
        assert_eq!(s.held(t1), 2);
    }

    /// A page of the same browser gets the seat its hidden tab gave back without waiting for the
    /// grace, and nobody else does.
    #[test]
    fn a_seat_no_visible_tab_holds_goes_to_the_same_browser_at_once() {
        let s = Seats::new(Some(1));
        let now = Instant::now();
        let Admitted::Seat { ticket } = s.admit(None, at("c", ANN), now) else {
            panic!("no seat")
        };
        assert_eq!(s.admit(None, at("c", ANN), now), Admitted::Late, "in use");
        s.release(&ticket, now);
        assert_eq!(s.admit(None, at("c", BOB), now), Admitted::Late);
        assert!(matches!(
            s.admit(None, at("c", ANN), now),
            Admitted::Seat { .. }
        ));
        assert_eq!(s.held(now), 1);
    }

    #[test]
    fn a_browser_id_is_long_and_plain() {
        let ok = "3f0e8a52-7a7c-4a57-9d8e-6f3f1f6f0a11";
        assert_eq!(browser_id(Some(ok.into())).as_deref(), Some(ok));
        for bad in ["", "short", "0123456789abcde\n", &"x".repeat(65)] {
            assert_eq!(browser_id(Some(bad.into())), None, "{bad:?}");
        }
        assert_eq!(browser_id(None), None);
    }

    /// The reasons reach the pages of modes that have no broadcast, so none may promise one:
    /// "so this page watches the broadcast" sat over the dark phones and desktops.
    #[test]
    fn no_admission_reason_promises_a_broadcast_or_says_seat() {
        let full = Seats::new(Some(9));
        for _ in 0..MIN_SHARE {
            full.admit(None, "c", Instant::now());
        }
        for reason in [
            &Seats::new(Some(0)).why_late("c", Instant::now()),
            &full.why_late("c", Instant::now()),
            MOVED_REASON,
            OWN_TAB_REASON,
            UNVERIFIED_REASON,
            crate::fleet::coord::live::LATE_CLAIM,
        ] {
            assert!(
                !reason.to_lowercase().contains("broadcast"),
                "{reason:?} names the broadcast"
            );
            assert!(
                !reason.to_lowercase().contains("seat"),
                "{reason:?} says seat, which means nothing to a viewer"
            );
        }
    }

    /// A client at its share is told so even when every seat is held, and is never offered a
    /// reload when a seat frees: a reload would only meet its own limit.
    #[test]
    fn a_client_at_its_share_is_never_offered_a_free_seat() {
        let s = Seats::new(Some(3)).with_grace(Duration::from_secs(60));
        let t0 = Instant::now();
        for c in ["a", "a", "b"] {
            assert!(matches!(s.admit(None, c, t0), Admitted::Seat { .. }));
        }
        // Every seat held, and "a" at its share: its limit, not the capacity, is the reason.
        assert_eq!(s.admit(None, "a", t0), Admitted::Late);
        assert!(s.why_late("a", t0).contains("your network"));
        assert_eq!(
            s.why_late("c", t0),
            "All 3 places for live video are taken."
        );
        // "c" arrives late; then "b"'s seat frees.
        assert_eq!(s.admit(None, "c", t0), Admitted::Late);
        let b_ticket = s
            .held
            .lock()
            .unwrap()
            .seats
            .iter()
            .find(|(_, seat)| seat.client == "b")
            .map(|(t, _)| t.clone())
            .expect("a seat for b");
        s.release(&b_ticket, t0);
        let t1 = t0 + Duration::from_secs(61);
        assert!(s.free("c", t1), "a free seat for a client below its share");
        assert!(!s.free("a", t1), "no free seat for a client at its share");
        let gate = Gate {
            seats: s,
            key: AdmitKey([1; 32]),
            playback: None,
            tick: Duration::from_secs(10),
        };
        let late = |client: &str| {
            gate.message(&Admitted::Late, "v-1", client, None, 1_000_000, t1)
                .seat_free
        };
        assert!(late("c"));
        assert!(
            !late("a"),
            "a late viewer of a client at its share is not offered a reload"
        );
    }

    fn test_key_pem() -> String {
        let rng = ring::rand::SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P384_SHA384_FIXED_SIGNING, &rng).unwrap();
        let b64 = {
            // Standard base64 with padding, as PEM has it.
            let u = b64url(pkcs8.as_ref());
            let mut s: String = u
                .chars()
                .map(|c| match c {
                    '-' => '+',
                    '_' => '/',
                    c => c,
                })
                .collect();
            while !s.len().is_multiple_of(4) {
                s.push('=');
            }
            s
        };
        let lines: Vec<&str> = b64
            .as_bytes()
            .chunks(64)
            .map(|c| std::str::from_utf8(c).unwrap())
            .collect();
        format!(
            "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
            lines.join("\n")
        )
    }

    #[test]
    fn a_playback_token_is_an_es384_jwt_over_the_channel() {
        let pem = test_key_pem();
        let s = PlaybackSigner::new(
            "arn:aws:ivs:us-east-1:000000000000:channel/example".into(),
            "https://example.playback.live-video.net/api/video/v1/x.m3u8".into(),
            &pem,
        )
        .unwrap();
        let url = s
            .url(Some("https://stage.example"), "viewer-1", 2_000_000_000)
            .unwrap();
        let token = url.split_once("?token=").unwrap().1;
        let parts: Vec<&str> = token.split('.').collect();
        assert_eq!(parts.len(), 3);
        let header: serde_json::Value =
            serde_json::from_slice(&b64url_decode(parts[0]).unwrap()).unwrap();
        assert_eq!(header["alg"], "ES384");
        let claims: serde_json::Value =
            serde_json::from_slice(&b64url_decode(parts[1]).unwrap()).unwrap();
        assert_eq!(
            claims["aws:channel-arn"],
            "arn:aws:ivs:us-east-1:000000000000:channel/example"
        );
        assert_eq!(
            claims["aws:access-control-allow-origin"],
            "https://stage.example"
        );
        assert_eq!(claims["exp"], 2_000_000_000u64);
        // The signature verifies under the key pair's public key.
        let der = pem_body(&pem, "PRIVATE KEY").unwrap();
        let kp = EcdsaKeyPair::from_pkcs8(
            &ECDSA_P384_SHA384_FIXED_SIGNING,
            &der,
            &ring::rand::SystemRandom::new(),
        )
        .unwrap();
        use ring::signature::KeyPair;
        let public = ring::signature::UnparsedPublicKey::new(
            &ring::signature::ECDSA_P384_SHA384_FIXED,
            kp.public_key().as_ref().to_vec(),
        );
        let sig = b64url_decode(parts[2]).unwrap();
        assert_eq!(sig.len(), 96);
        public
            .verify(format!("{}.{}", parts[0], parts[1]).as_bytes(), &sig)
            .expect("the signature verifies");
    }

    /// A private channel's token is bound to the page's origin; a connection that names no
    /// origin (not a browser) gets no playback URL rather than one any origin could use.
    #[test]
    fn a_connection_without_an_origin_gets_no_signed_playback() {
        let gate = Gate {
            seats: Seats::new(Some(1)),
            key: AdmitKey([1; 32]),
            playback: Some(Playback::Signed(Box::new(
                PlaybackSigner::new(
                    "arn:aws:ivs:us-east-1:000000000000:channel/example".into(),
                    "https://playback.example/x.m3u8".into(),
                    &test_key_pem(),
                )
                .unwrap(),
            ))),
            tick: Duration::from_secs(10),
        };
        let seat = Admitted::Seat { ticket: "t".into() };
        let now = Instant::now();
        let with = gate.message(
            &seat,
            "v-1",
            "c",
            Some("https://stage.example"),
            1_000_000,
            now,
        );
        assert!(with.broadcast.is_some());
        let without = gate.message(&seat, "v-1", "c", None, 1_000_000, now);
        assert!(without.broadcast.is_none(), "an unbound playback token");
    }

    /// Every seated viewer streams once from each tile, so the seats fit in what a tile streams
    /// to, and the renderer's cap is the one this file names.
    #[test]
    fn the_tile_stream_cap_covers_every_seat() {
        assert!(check_direct_capacity(500).is_ok(), "the default seats");
        assert!(check_direct_capacity(MAX_SEATS).is_ok());
        assert!(check_direct_capacity(MAX_SEATS + 1).is_err());
        let access_h = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/fleet/renderer/src/access.h"
        ))
        .expect("reading fleet/renderer/src/access.h");
        let want = format!("constexpr size_t MAX_FLEET_STREAMS = {STREAMS_PER_TILE};");
        assert!(
            access_h.lines().any(|l| l.trim() == want),
            "fleet/renderer/src/access.h does not say `{want}`"
        );
    }

    fn claims_of(url: &str) -> serde_json::Value {
        let token = url.split_once("?token=").unwrap().1;
        let payload = token.split('.').nth(1).unwrap();
        serde_json::from_slice(&b64url_decode(payload).unwrap()).unwrap()
    }

    /// A playback token plays once (`aws:single-use-uuid`, new in every token), names its
    /// client by a keyed hash (`aws:viewer-id`, never the address, at most 40 characters) and
    /// expires within IVS's 10-minute limit for such tokens, not an hour later.
    #[test]
    fn a_playback_token_is_single_use_names_its_client_and_expires_within_ten_minutes() {
        let gate = Gate {
            seats: Seats::new(Some(1)),
            key: AdmitKey([1; 32]),
            playback: Some(Playback::Signed(Box::new(
                PlaybackSigner::new(
                    "arn:aws:ivs:us-east-1:000000000000:channel/example".into(),
                    "https://playback.example/x.m3u8".into(),
                    &test_key_pem(),
                )
                .unwrap(),
            ))),
            tick: Duration::from_secs(10),
        };
        let seat = Admitted::Seat { ticket: "t".into() };
        let now = Instant::now();
        let origin = Some("https://stage.example");
        let token = |client: &str| {
            let a = gate.message(&seat, "v-1", client, origin, 1_000_000_000, now);
            let b = a.broadcast.unwrap();
            (claims_of(&b.value), b.expires_at)
        };
        let (a, a_expires) = token("198.51.100.1");
        let (a2, _) = token("198.51.100.1");
        let (b, _) = token("2001:db8:1:2::/64");
        let id = a["aws:viewer-id"].as_str().unwrap();
        assert!(!id.is_empty() && id.len() <= IVS_VIEWER_ID_MAX, "{id}");
        assert!(!id.contains("198.51.100"), "the address is not sent to IVS");
        assert_eq!(
            a2["aws:viewer-id"], a["aws:viewer-id"],
            "one client, one id"
        );
        assert_ne!(b["aws:viewer-id"], a["aws:viewer-id"]);
        let uuid = a["aws:single-use-uuid"].as_str().unwrap();
        assert!(uuid::Uuid::parse_str(uuid).is_ok(), "{uuid}");
        assert_ne!(a2["aws:single-use-uuid"], a["aws:single-use-uuid"]);
        let exp = a["exp"].as_u64().unwrap();
        assert!(exp > 1_000_000 && exp <= 1_000_000 + 600, "exp {exp}");
        assert_eq!(a_expires, exp * 1000);
        // A viewer id IVS would refuse is not signed.
        let s = PlaybackSigner::new(
            "a".into(),
            "https://p.example/x.m3u8".into(),
            &test_key_pem(),
        )
        .unwrap();
        assert!(s.token(None, "", 1).is_err());
        assert!(s
            .token(None, &"x".repeat(IVS_VIEWER_ID_MAX + 1), 1)
            .is_err());
    }

    #[test]
    fn a_key_that_is_not_p384_pkcs8_is_refused() {
        assert!(PlaybackSigner::new("a".into(), "b".into(), "not pem").is_err());
        let wrong = "-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----\n";
        assert!(PlaybackSigner::new("a".into(), "b".into(), wrong).is_err());
    }
}
