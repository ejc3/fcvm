//! The module's side of the frame socket: a latest-value [`Cell`] that the module's loop
//! writes each completed render and each report into without waiting, and [`supervise`], the
//! task that keeps the frame process (`fcvm fleet renders-frames`, [`super::frames`]) running
//! and writes the cell's changes to it.
//!
//! The cell keeps, per tile, the latest render, the number of renders the tile has completed
//! and when its oldest render still out started, and the latest report: nothing grows with the
//! renders. The task writes only
//! what changed since its last write, so a frame process that reads slowly delays the task
//! and nothing else, and still learns every tile's count, from which it says how many renders
//! a viewer was not sent.
//!
//! A frame process that exits (its certificate absent, its port taken, a crash) is started
//! again after 1 s, doubling to 30 s, and is given the roster and every tile's latest; the
//! module renders on meanwhile and counts the starts in its samples (`frames_restarts`).

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use fleet_core::renders::RendersPage;
use tokio::io::AsyncWriteExt;
use tokio::sync::{watch, Notify};

use super::frames::{Feed, FrameKeys, Render};
use crate::fleet::cpuset::Join;

#[derive(Default)]
struct Latest {
    /// Per tile: its completed renders, and the latest of them.
    tiles: Vec<(u64, Option<Render>)>,
    changed: Vec<bool>,
    /// Per tile: when its oldest render still out started (Unix ms), and whether that changed.
    rendering: Vec<(Option<u64>, bool)>,
    stats: Option<(u64, serde_json::Value)>,
    stats_changed: bool,
}

/// What the module publishes, latest value only.
pub struct Cell {
    latest: Mutex<Latest>,
    wake: Notify,
}

impl Cell {
    pub fn new(tiles: usize) -> Arc<Cell> {
        Arc::new(Cell {
            latest: Mutex::new(Latest {
                tiles: vec![(0, None); tiles],
                changed: vec![false; tiles],
                rendering: vec![(None, false); tiles],
                stats: None,
                stats_changed: false,
            }),
            wake: Notify::new(),
        })
    }

    /// One completed render of `tile`. Never waits: it replaces the tile's latest under the
    /// lock and wakes the task.
    pub fn render(&self, tile: usize, render: Render) {
        let mut l = self.latest.lock().unwrap_or_else(|e| e.into_inner());
        let (n, latest) = &mut l.tiles[tile];
        *n += 1;
        *latest = Some(render);
        l.changed[tile] = true;
        drop(l);
        self.wake.notify_one();
    }

    /// When the oldest render of `tile` still out started; `None` with none out.
    pub fn rendering(&self, tile: usize, since: Option<u64>) {
        let mut l = self.latest.lock().unwrap_or_else(|e| e.into_inner());
        if l.rendering[tile].0 == since {
            return;
        }
        l.rendering[tile] = (since, true);
        drop(l);
        self.wake.notify_one();
    }

    /// The module's latest report.
    pub fn stats(&self, at: u64, report: serde_json::Value) {
        let mut l = self.latest.lock().unwrap_or_else(|e| e.into_inner());
        l.stats = Some((at, report));
        l.stats_changed = true;
        drop(l);
        self.wake.notify_one();
    }

    /// The lines that bring a frame process up to date: what changed since the last call, or
    /// everything (`all`, a process just started).
    pub fn take(&self, all: bool) -> Vec<Feed> {
        let mut l = self.latest.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::new();
        let Latest {
            tiles,
            changed,
            rendering,
            stats,
            stats_changed,
        } = &mut *l;
        // First, so that the render that ends one finds its end already applied when it wakes the
        // viewers.
        for (tile, (since, changed)) in rendering.iter_mut().enumerate() {
            if *changed || (all && since.is_some()) {
                out.push(Feed::Rendering {
                    tile,
                    since: *since,
                });
            }
            *changed = false;
        }
        for ((n, latest), changed) in tiles.iter().zip(changed.iter_mut()) {
            if let Some(render) = latest.as_ref().filter(|_| all || *changed) {
                out.push(Feed::Render {
                    n: *n,
                    render: render.clone(),
                });
            }
            *changed = false;
        }
        if let Some((at, report)) = stats.as_ref().filter(|_| all || *stats_changed) {
            out.push(Feed::Stats {
                at: *at,
                report: report.clone(),
            });
        }
        *stats_changed = false;
        out
    }

    /// Wait until something was published since the last [`Cell::take`].
    pub async fn changed(&self) {
        self.wake.notified().await
    }
}

/// How the frame process is started.
#[derive(Debug, Clone)]
pub struct Spec {
    /// The fcvm binary.
    pub exe: PathBuf,
    /// `renders-frames`' options (`--store`, the listeners).
    pub args: Vec<String>,
    /// Its cgroup, `renders-harness/frames` (none in tests).
    pub join: Option<Join>,
    pub log: PathBuf,
    pub pages: Vec<RendersPage>,
    /// The IPv4 front's token, given to the process in its environment
    /// ([`super::wire::FRONT_TOKEN_ENV`]) when it listens behind the front.
    pub front_token: Option<super::wire::FrontToken>,
    /// The coordinator's admission keys, given to the process on its standard input, now and at
    /// every change: never in its arguments, its environment or a log.
    pub keys: watch::Receiver<FrameKeys>,
}

impl Spec {
    /// The frame process runs under `SCHED_IDLE`: it shares the harness's CPUs with the replays
    /// and the drivers, which serve every measured render, and is given a CPU only when none of
    /// them wants it.
    fn command(&self) -> std::process::Command {
        use std::os::unix::process::CommandExt;
        let mut cmd = std::process::Command::new(&self.exe);
        cmd.args(["fleet", "renders-frames"]).args(&self.args);
        if let Some(token) = self.front_token {
            cmd.env(super::wire::FRONT_TOKEN_ENV, token.to_hex());
        }
        // SAFETY: one async-signal-safe syscall in the forked child.
        unsafe {
            cmd.pre_exec(|| {
                let param = libc::sched_param { sched_priority: 0 };
                if libc::sched_setscheduler(0, libc::SCHED_IDLE, &param) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        cmd
    }
}

/// The frame process's memory limit (`memory.max` of `renders-harness/frames`), which counts
/// the kernel's socket buffers too. A connection holds at most hyper's read buffer (16 KiB),
/// rustls's buffers (64 KiB of plaintext to send and two records, 34 KiB) and one piece of an
/// image (16 KiB): 130 KiB in the process, and its socket's buffers, fixed at accept (the
/// kernel doubles what is set: 2 x 128 KiB to send, 2 x 16 KiB to receive, 288 KiB; pipelined
/// requests wait there, hyper reads no further while it answers one). A WebSocket holds up to
/// 260 KiB more for its message buffers. 2048 connections, 256 of them WebSockets, hold at most
/// 2048 x 418 KiB + 256 x 260 KiB = 901 MiB, and their unused grants (16 times 28 tiles, under
/// 0.5 KiB each) 56 MiB; with the process itself and the store's pages that it reads,
/// 1280 MiB. At the limit the kernel kills the process and the feed starts it
/// again.
pub const MEMORY_MAX: u64 = 1280 << 20;

/// Write `bytes` to the cgroup at `dir`'s `memory.max`, and no swap where the cgroup has the
/// file.
pub fn limit_memory(dir: &std::path::Path, bytes: u64) -> Result<()> {
    std::fs::write(dir.join("memory.max"), bytes.to_string())
        .with_context(|| format!("writing {}/memory.max", dir.display()))?;
    let swap = dir.join("memory.swap.max");
    if swap.exists() {
        std::fs::write(&swap, "0").with_context(|| format!("writing {}", swap.display()))?;
    }
    Ok(())
}

/// Write `lines` to `to`, one JSON object a line.
pub async fn write_lines<W: tokio::io::AsyncWrite + Unpin>(
    to: &mut W,
    lines: &[Feed],
) -> Result<()> {
    let mut text = String::new();
    for line in lines {
        text.push_str(&serde_json::to_string(line)?);
        text.push('\n');
    }
    to.write_all(text.as_bytes()).await?;
    to.flush().await?;
    Ok(())
}

/// Feed `to` from `cell` and `keys` until a write fails or `ended` resolves: the roster, the
/// admission keys, everything the cell holds, then what changes.
pub async fn feed<W, E>(
    cell: &Cell,
    pages: &[RendersPage],
    mut keys: watch::Receiver<FrameKeys>,
    to: &mut W,
    ended: E,
) -> Result<()>
where
    W: tokio::io::AsyncWrite + Unpin,
    E: std::future::Future<Output = String>,
{
    tokio::pin!(ended);
    let roster = Feed::Roster {
        pages: pages.to_vec(),
    };
    let admit = |keys: &mut watch::Receiver<FrameKeys>| Feed::Admit {
        keys: keys.borrow_and_update().clone(),
    };
    let mut lines = vec![roster, admit(&mut keys)];
    lines.extend(cell.take(true));
    loop {
        if !lines.is_empty() {
            tokio::select! {
                why = &mut ended => bail!("{why}"),
                r = write_lines(to, &lines) => r?,
            }
        }
        tokio::select! {
            why = &mut ended => bail!("{why}"),
            _ = cell.changed() => lines = cell.take(false),
            // The last keys stay when nobody can change them any more.
            Ok(()) = keys.changed() => lines = vec![admit(&mut keys)],
        }
    }
}

/// Clears the serving flag when dropped: when [`run_once`] returns, and when it is aborted or
/// panics.
struct ServingUntilDropped<'a>(&'a AtomicBool);

impl Drop for ServingUntilDropped<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Relaxed);
    }
}

/// Start the frame process and feed it. `serving` is true from when it says it serves (a
/// `renders frames serving on` line on its standard output) until it exits, or until this
/// future ends however it ends.
async fn run_once(spec: &Spec, cell: &Cell, serving: &AtomicBool) -> Result<()> {
    let _serving = ServingUntilDropped(serving);
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&spec.log)
        .with_context(|| format!("opening {}", spec.log.display()))?;
    let mut cmd = spec.command();
    cmd.stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(log);
    if let Some(join) = &spec.join {
        join.confine(&mut cmd);
    }
    let mut child = tokio::process::Command::from(cmd)
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("starting the frame process ({})", spec.exe.display()))?;
    let mut stdin = child.stdin.take().context("the frame process's stdin")?;
    let stdout = child.stdout.take().context("the frame process's stdout")?;
    let said = async {
        use tokio::io::AsyncBufReadExt;
        let mut lines = tokio::io::BufReader::new(stdout).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if line.starts_with(SERVING) {
                serving.store(true, Ordering::Relaxed);
            }
            tracing::info!(target: "renders", "{line}");
        }
        std::future::pending::<()>().await
    };
    let exited = async {
        tokio::select! {
            _ = said => unreachable!("the reader never ends"),
            status = child.wait() => match status {
                Ok(status) => format!("the frame process exited ({status})"),
                Err(e) => format!("waiting for the frame process: {e}"),
            },
        }
    };
    feed(cell, &spec.pages, spec.keys.clone(), &mut stdin, exited).await
}

/// What the frame process prints on its standard output once a listener is bound.
pub const SERVING: &str = "renders frames serving on";

/// How much of the end of the frame process's log [`last_line`] reads.
const LAST_LINE_BYTES: u64 = 4096;

/// The last line of the frame process's log, its standard error, from its last
/// [`LAST_LINE_BYTES`] (the log grows for as long as the module runs).
fn last_line(log: &std::path::Path) -> String {
    use std::io::{Read, Seek, SeekFrom};
    let tail = || -> std::io::Result<Vec<u8>> {
        let mut f = std::fs::File::open(log)?;
        let len = f.metadata()?.len();
        f.seek(SeekFrom::Start(len.saturating_sub(LAST_LINE_BYTES)))?;
        let mut tail = Vec::new();
        f.take(LAST_LINE_BYTES).read_to_end(&mut tail)?;
        Ok(tail)
    };
    tail()
        .ok()
        .and_then(|t| {
            String::from_utf8_lossy(&t)
                .lines()
                .rev()
                .find(|l| !l.trim().is_empty())
                .map(str::to_string)
        })
        .unwrap_or_default()
}

/// Keep the frame process running and fed, for as long as the task runs. The module aborts it
/// (and so kills the process) before it lets its reaper go.
pub async fn supervise(
    spec: Spec,
    cell: Arc<Cell>,
    restarts: Arc<AtomicU64>,
    serving: Arc<AtomicBool>,
) {
    let mut backoff = Duration::from_secs(1);
    loop {
        let started = Instant::now();
        if let Err(e) = run_once(&spec, &cell, &serving).await {
            tracing::warn!(target: "renders", error = %format!("{e:#}"), last_line = %last_line(&spec.log), retry_in = ?backoff, "the frame socket is not serving; starting it again");
        }
        restarts.fetch_add(1, Ordering::Relaxed);
        if started.elapsed() >= Duration::from_secs(60) {
            backoff = Duration::from_secs(1);
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(Duration::from_secs(30));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet::renders::frames::tests::{connect, next, pages, piped_viewer, render, serve};
    use crate::fleet::renders::frames::{Frames, LIMITS};
    use futures_util::StreamExt;
    use tokio::io::AsyncBufReadExt;

    /// Admission keys that never change.
    fn some_keys() -> watch::Receiver<FrameKeys> {
        watch::channel(FrameKeys(vec!["5a".repeat(32)])).1
    }

    /// The lines a reader of the feed gets, as they are written.
    fn lines<R: tokio::io::AsyncRead + Unpin + Send + 'static>(
        from: R,
    ) -> tokio::sync::mpsc::UnboundedReceiver<Feed> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            let mut lines = tokio::io::BufReader::new(from).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let _ = tx.send(serde_json::from_str(&line).unwrap());
            }
        });
        rx
    }

    /// The cell keeps one render a tile with the tile's count, and the latest report: a
    /// process just started gets the roster and all of it, a running one what changed.
    #[tokio::test]
    async fn the_feed_carries_each_tiles_latest_and_its_count() {
        let p = pages(2);
        let cell = Cell::new(4);
        for seq in 1..=5 {
            cell.render(1, render(0, &p[1], seq, true));
        }
        cell.stats(7, serde_json::json!({"at": 7}));
        let (mut to, from) = tokio::io::duplex(1 << 16);
        let mut got = lines(from);
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let (rotate, keys) = watch::channel(FrameKeys(vec!["old".into()]));
        let feeding = {
            let (cell, p) = (cell.clone(), p.clone());
            tokio::spawn(async move {
                feed(&cell, &p, keys, &mut to, async move {
                    let _ = stopped.await;
                    "stopped".to_string()
                })
                .await
            })
        };
        let roster = got.recv().await.unwrap();
        assert_eq!(roster, Feed::Roster { pages: p.clone() });
        let admit = |k: &str| Feed::Admit {
            keys: FrameKeys(vec![k.into()]),
        };
        assert_eq!(got.recv().await.unwrap(), admit("old"));
        assert!(
            matches!(got.recv().await.unwrap(), Feed::Render { n: 5, render } if render.seq == 5)
        );
        assert!(matches!(
            got.recv().await.unwrap(),
            Feed::Stats { at: 7, .. }
        ));
        cell.render(2, render(1, &p[0], 9, false));
        match got.recv().await.unwrap() {
            Feed::Render { n, render } => assert_eq!((n, render.seq, render.ok), (1, 9, false)),
            other => panic!("{other:?}"),
        }
        // New keys go at once, and the feed goes on when nobody can send more.
        rotate.send_replace(FrameKeys(vec!["new".into()]));
        assert_eq!(got.recv().await.unwrap(), admit("new"));
        drop(rotate);
        cell.render(2, render(1, &p[0], 10, true));
        assert!(matches!(
            got.recv().await.unwrap(),
            Feed::Render { n: 2, .. }
        ));
        let _ = stop.send(());
        assert!(feeding.await.unwrap().is_err());
        // a process started again gets everything once more
        let again = cell.take(true);
        assert_eq!(again.len(), 3, "{again:?}");
        // a tile's render under way goes with what changed, and to a process started again only
        // while it is out
        cell.rendering(3, Some(41));
        let out = Feed::Rendering {
            tile: 3,
            since: Some(41),
        };
        assert_eq!(cell.take(false), std::slice::from_ref(&out));
        cell.rendering(3, Some(41));
        assert!(cell.take(false).is_empty());
        assert!(cell.take(true).contains(&out));
        cell.render(3, render(1, &p[1], 9, true));
        cell.rendering(3, None);
        let out = cell.take(false);
        assert_eq!(out.len(), 2, "{out:?}");
        let over = Feed::Rendering {
            tile: 3,
            since: None,
        };
        assert_eq!(
            out[0], over,
            "the end after the render that wakes the viewers"
        );
        assert_eq!(cell.take(true).len(), 4);
        assert!(cell.take(false).is_empty());
    }

    /// Neither a frame process that stops reading its feed nor a viewer that stops reading its
    /// socket delays a render's publication, and neither holds more than a render a tile. The
    /// publisher yields as the module's loop does, so the feeder and the viewers run between
    /// its publications.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_viewer_that_stops_reading_does_not_delay_a_render() {
        let p = pages(14);
        let tiles = 2 * p.len();
        let total = 20_000u64;
        // The module's hop: a feed whose reader does not read. The roster alone fills the pipe.
        let cell = Cell::new(tiles);
        let (mut to, from) = tokio::io::duplex(256);
        {
            let (cell, p) = (cell.clone(), p.clone());
            tokio::spawn(async move {
                feed(
                    &cell,
                    &p,
                    some_keys(),
                    &mut to,
                    std::future::pending::<String>(),
                )
                .await
            });
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        let started = Instant::now();
        for k in 0..total {
            let tile = (k as usize) % tiles;
            cell.render(
                tile,
                render(tile / p.len(), &p[tile % p.len()], k + 1, true),
            );
            if k % 64 == 0 {
                tokio::task::yield_now().await;
            }
        }
        let took = started.elapsed();
        assert!(
            took < Duration::from_secs(2),
            "{total} publications took {took:?}"
        );
        // Read now: what was pending, then each tile's latest once, its count exact.
        let mut got = lines(from);
        let mut latest = vec![0u64; tiles];
        let mut render_lines = 0;
        while latest.iter().any(|n| *n < total / tiles as u64) {
            let line = tokio::time::timeout(Duration::from_secs(10), got.recv())
                .await
                .expect("the feed caught up")
                .unwrap();
            if let Feed::Render { n, render } = line {
                let page = p.iter().position(|x| x.id == render.page).unwrap();
                let side = usize::from(render.side == "kitesurf");
                latest[side * p.len() + page] = n;
                render_lines += 1;
            }
        }
        // the roster's write was the one under way; then one line a tile
        assert!(
            render_lines <= tiles,
            "{render_lines} render lines for {total} renders: the feed queued them"
        );

        // The frame process's hop: a viewer whose pipe holds 2 KiB and is not read, so its
        // sends block at once (the hello alone is about 1 KiB).
        let store = tempfile::tempdir().unwrap();
        let frames = Frames::new(p.clone(), store.path().to_path_buf(), LIMITS);
        let (blocked, pipe) = piped_viewer(&frames, 2048).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        let started = Instant::now();
        for k in 0..2 * total {
            let tile = (k as usize) % tiles;
            frames.apply(Feed::Render {
                n: k / tiles as u64 + 1,
                render: render(tile / p.len(), &p[tile % p.len()], k + 1, true),
            });
            if k % 64 == 0 {
                tokio::task::yield_now().await;
            }
        }
        let took = started.elapsed();
        assert!(
            took < Duration::from_secs(2),
            "{} applications took {took:?}",
            2 * total
        );
        assert!(
            !blocked.is_finished(),
            "the viewer's send is blocked, not ended"
        );
        // Another viewer is served at once: every tile's latest.
        let addr = serve(&frames).await;
        let mut other = connect(addr, None, None).await.unwrap();
        assert_eq!(next(&mut other).await["type"], "hello");
        for _ in 0..tiles {
            let r = next(&mut other).await;
            assert!(r["seq"].as_u64().unwrap() > 2 * total - tiles as u64, "{r}");
        }
        // The blocked one, read now: what was in its pipe, then each tile's latest once, with
        // what it was not sent counted; nothing queued behind the block.
        let mut client = tokio_tungstenite::WebSocketStream::from_raw_socket(
            pipe,
            tokio_tungstenite::tungstenite::protocol::Role::Client,
            None,
        )
        .await;
        let mut renders = Vec::new();
        // longer than a tile's least time between two renders (500 ms)
        while let Ok(Some(Ok(m))) =
            tokio::time::timeout(Duration::from_millis(800), client.next()).await
        {
            if let tokio_tungstenite::tungstenite::Message::Text(t) = m {
                let v: serde_json::Value = serde_json::from_str(&t).unwrap();
                if v["type"] == "render" {
                    renders.push(v);
                }
            }
        }
        assert!(
            renders.len() <= 2 * tiles,
            "{} renders sent to a viewer that was blocked ({} published)",
            renders.len(),
            2 * total
        );
        let latest = renders
            .iter()
            .filter(|r| r["seq"].as_u64().unwrap() > 2 * total - tiles as u64)
            .count();
        assert_eq!(latest, tiles, "each tile's latest once: {renders:?}");
        assert!(
            renders
                .iter()
                .any(|r| r["skipped"].as_u64().unwrap() > 1000),
            "the renders it was not sent are counted"
        );
    }

    /// The frame process's memory limit is the stated number, and swap is off where the
    /// cgroup has it.
    #[test]
    fn the_frame_process_is_given_its_memory_limit() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("memory.max"), "max").unwrap();
        std::fs::write(dir.path().join("memory.swap.max"), "max").unwrap();
        limit_memory(dir.path(), MEMORY_MAX).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("memory.max")).unwrap(),
            "1342177280"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("memory.swap.max")).unwrap(),
            "0"
        );
        let none = tempfile::tempdir().unwrap();
        std::fs::write(none.path().join("memory.max"), "max").unwrap();
        limit_memory(none.path(), MEMORY_MAX).unwrap();
        assert!(!none.path().join("memory.swap.max").exists());
    }

    /// A frame process that exits is started again (its feed with it) and counted. It runs
    /// under SCHED_IDLE.
    #[tokio::test]
    async fn a_frame_process_that_exits_is_started_again() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("frames.sh");
        let seen = dir.path().join("seen");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\ngrep -m1 '^policy' /proc/$$/sched >> {seen}\necho \"token $FCVM_FRAMES_FRONT_TOKEN\" >> {seen}\nhead -n 1 >> {seen}\nexit 3\n",
                seen = seen.display()
            ),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let spec = Spec {
            exe: script,
            args: vec![],
            join: None,
            log: dir.path().join("frames.log"),
            pages: pages(1),
            front_token: Some(crate::fleet::renders::wire::TEST_TOKEN),
            keys: some_keys(),
        };
        let restarts = Arc::new(AtomicU64::new(0));
        let serving = Arc::new(AtomicBool::new(false));
        let task = tokio::spawn(supervise(
            spec,
            Cell::new(2),
            restarts.clone(),
            serving.clone(),
        ));
        let until = Instant::now() + Duration::from_secs(10);
        while restarts.load(Ordering::Relaxed) < 2 {
            assert!(Instant::now() < until, "not started again");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        task.abort();
        let _ = task.await;
        let text = std::fs::read_to_string(&seen).unwrap();
        let (tokens, text_rest): (Vec<&str>, Vec<&str>) =
            text.lines().partition(|l| l.starts_with("token"));
        // the front's token is in the process's environment, never in its arguments
        let want = format!("token {}", crate::fleet::renders::wire::TEST_TOKEN.to_hex());
        assert!(
            !tokens.is_empty() && tokens.iter().all(|l| *l == want),
            "{text}"
        );
        let (policies, rosters): (Vec<&str>, Vec<&str>) =
            text_rest.into_iter().partition(|l| l.starts_with("policy"));
        assert!(rosters.len() >= 2, "{text}");
        assert!(rosters.iter().all(|l| l.contains("\"roster\"")), "{text}");
        // SCHED_IDLE is policy 5
        assert!(!policies.is_empty(), "no policy recorded: {text}");
        assert!(
            policies.iter().all(|l| l.trim_end().ends_with(" 5")),
            "{text}"
        );
    }

    /// The frame socket serves from its ready line until it exits; a failed one's warning
    /// carries its log's last line.
    #[tokio::test]
    async fn the_frame_socket_serves_from_its_ready_line_until_it_exits() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("frames.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\necho 'an earlier line' >&2\nhead -n 1 > /dev/null\necho 'renders frames serving on 127.0.0.1:1'\nsleep 1\necho 'listening on [2001:db8::1]:443: address not available' >&2\nexit 1\n",
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let log = dir.path().join("frames.log");
        let spec = Spec {
            exe: script,
            args: vec![],
            join: None,
            log: log.clone(),
            pages: pages(1),
            front_token: None,
            keys: some_keys(),
        };
        let serving = Arc::new(AtomicBool::new(false));
        let task = {
            let serving = serving.clone();
            tokio::spawn(async move { run_once(&spec, &Cell::new(2), &serving).await })
        };
        let until = Instant::now() + Duration::from_secs(5);
        while !serving.load(Ordering::Relaxed) {
            assert!(Instant::now() < until, "never serving");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(task.await.unwrap().is_err());
        assert!(!serving.load(Ordering::Relaxed), "serving after it exited");
        assert_eq!(
            last_line(&log),
            "listening on [2001:db8::1]:443: address not available"
        );
    }

    /// The flag is cleared when `run_once` is aborted while the process serves.
    #[tokio::test]
    async fn an_aborted_feed_clears_the_serving_flag() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("frames.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\nhead -n 1 > /dev/null\necho 'renders frames serving on 127.0.0.1:1'\nexec sleep 30\n",
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let spec = Spec {
            exe: script,
            args: vec![],
            join: None,
            log: dir.path().join("frames.log"),
            pages: pages(1),
            front_token: None,
            keys: some_keys(),
        };
        let serving = Arc::new(AtomicBool::new(false));
        let task = {
            let serving = serving.clone();
            tokio::spawn(async move { run_once(&spec, &Cell::new(2), &serving).await })
        };
        let until = Instant::now() + Duration::from_secs(5);
        while !serving.load(Ordering::Relaxed) {
            assert!(Instant::now() < until, "never serving");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(
            !serving.load(Ordering::Relaxed),
            "serving after the feed was aborted"
        );
    }

    /// The warning's line is read from the end of a log of any size: here 1 MiB of bytes that
    /// are not text before it.
    #[test]
    fn the_last_line_is_read_from_the_end_of_a_large_log() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("frames.log");
        let mut text = vec![0xffu8; 1 << 20];
        text.extend_from_slice(b"\nthe frame process's last line\n\n");
        std::fs::write(&log, &text).unwrap();
        assert_eq!(last_line(&log), "the frame process's last line");
        assert_eq!(LAST_LINE_BYTES, 4096);
    }
}
