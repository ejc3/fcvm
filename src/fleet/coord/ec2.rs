//! The EC2 half: a driver trait (launch an instance from the tile's launch template,
//! wait for its renderer, terminate it) and the reconciler that drives it from the
//! coordinator's EC2 assignment. The AWS implementation is a follow-up; [`FakeEc2`]
//! stands in for it locally and in tests.
//!
//! A relaunch launches the replacement first and terminates the old instance once the
//! launch is accepted, so termination stays out of the measured time. The timings it
//! reports: `launch_ms` (request to accepted), `ready_ms` (accepted to the renderer's
//! health and its first scene), `total_ms`, and `capacity_wait_ms`: how long the tile's
//! generation waited for EC2 to have capacity before the launch that was accepted. The race
//! scoreboard leaves that wait out of the EC2 half's time and reports it on its own. A tile
//! whose instance was started from the driver's pool of stopped instances
//! ([`Ec2Driver::resume`], a wake a tile with no instance, never the relaunch of a running
//! one) also reports `resumed` = 1.
//!
//! A running tile whose renderer reports EC2's spot interruption notice ([`noticed`]) gets its
//! replacement while its instance still serves ([`replace`]): the tile stays running on the old
//! instance until the new one has its scene, and is then reported running on that one.

use super::Handle;
use anyhow::Result;
use async_trait::async_trait;
use fleet_core::protocol::{
    boot_id, AssignSlot, BudgetBody, BudgetPlan, HealthReport, RendererScene, SharedScene,
    SlotReport,
};
use fleet_core::Event;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::watch;

/// How long a tile waits before asking EC2 again after a capacity refusal.
const CAPACITY_RETRY: Duration = Duration::from_secs(10);

/// How often a running tile's instance is checked.
const LIVENESS_EVERY: Duration = Duration::from_secs(15);

/// How many checks in a row a running tile's renderer may leave unanswered before the tile
/// is launched again (45 s at [`LIVENESS_EVERY`]): one lost probe is not a crash.
const RENDERER_SILENT_LIMIT: u32 = 3;

/// How long an interrupted tile's old instance serves on after its replacement is reported, for
/// the viewers and aggregators to open the new one's stream.
const HANDOVER: Duration = Duration::from_secs(15);

/// How often the termination of an instance no tile runs on is asked for, every
/// [`CAPACITY_RETRY`]: 5 minutes.
const TERMINATE_TRIES: u32 = 30;

/// How long the EC2 side waits before trying a failed sweep again.
const SWEEP_RETRY: Duration = Duration::from_secs(10);

#[derive(Debug, Clone)]
pub struct Launched {
    pub instance: String,
    /// The renderer's frame URL, once the instance has an address.
    pub frame_url: Option<String>,
    /// Its public addresses, once known (for its DNS names).
    pub ipv6: Option<String>,
    pub ipv4: Option<String>,
}

/// What a liveness check found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Liveness {
    Alive,
    /// The instance is gone (a spot reclaim), or its renderer reports that it failed: the
    /// tile is launched again.
    Dead(String),
    /// The instance runs and its renderer did not answer: after
    /// [`RENDERER_SILENT_LIMIT`] such checks in a row the tile is launched again.
    Silent(String),
}

#[derive(Debug)]
pub enum LaunchError {
    /// EC2 has no spot capacity for the tile's types and zones right now.
    NoCapacity(String),
    Failed(anyhow::Error),
}

/// Which half's tiles a driver runs, so the reconciler reports them as that half's
/// (`Event::Ec2` or `Event::Lambda`, and their health events).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backing {
    Ec2,
    Lambda,
}

/// [`Ec2Driver::ready_after`] gave up on an instance that did not serve in time.
#[derive(Debug)]
pub struct NotServed {
    pub instance: String,
    pub waited: Duration,
}

impl std::fmt::Display for NotServed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} did not serve /health within {:?}",
            self.instance, self.waited
        )
    }
}

impl std::error::Error for NotServed {}

#[async_trait]
pub trait Ec2Driver: Send + Sync {
    /// Which tiles these are. EC2 unless the driver says otherwise.
    fn backing(&self) -> Backing {
        Backing::Ec2
    }
    /// Launch one instance for `tile` from its launch template.
    async fn launch(&self, tile: &str) -> Result<Launched, LaunchError>;
    /// Launch `tile` for `generation`. A driver whose launch does not depend on the
    /// generation (EC2: every launch is a new instance) launches as [`Ec2Driver::launch`].
    async fn launch_generation(
        &self,
        tile: &str,
        _generation: u64,
    ) -> Result<Launched, LaunchError> {
        self.launch(tile).await
    }
    /// A tile task `owner` starts for `tile`: from now on the tile is that task's. A driver
    /// whose tiles reuse one resource across tasks (a Lambda tile's function name) refuses
    /// the launches and the cleanup of any earlier task for the same tile; one where every
    /// launch is a resource of its own (an EC2 instance) has nothing to do.
    async fn claim(&self, _tile: &str, _owner: u64) {}
    /// Launch `tile` for `generation` on behalf of the tile task `owner` ([`Ec2Driver::claim`]).
    async fn launch_owned(
        &self,
        tile: &str,
        generation: u64,
        _owner: u64,
    ) -> Result<Launched, LaunchError> {
        self.launch_generation(tile, generation).await
    }
    /// The tile task `owner` ends (the tile left the assignment): clean up what it holds.
    /// `current` is its running launch, if it has one; a task can also end holding a launch
    /// that never served (it left while that launch started, or during the backoff after one
    /// failed), which a driver that reuses one resource per tile must remove too. The EC2
    /// driver releases `current` and has nothing else left (every failed instance was
    /// terminated when it failed).
    async fn retire(&self, _tile: &str, _owner: u64, current: Option<&str>) -> Result<()> {
        match current {
            Some(instance) => self.release(instance).await,
            None => Ok(()),
        }
    }
    /// [`Ec2Driver::sweep`] at the coordinator's shutdown: also refuse every later launch.
    async fn sweep_at_shutdown(&self) -> Result<usize> {
        self.sweep().await
    }
    /// Timings the driver measured for a launch once it is ready (a Lambda tile's
    /// `new_instance` and the capacity wait it names), added to the tile's report.
    fn launch_timings(&self, _tile: &str, _launched: &Launched) -> BTreeMap<String, u64> {
        BTreeMap::new()
    }
    /// Start a stopped instance kept from an earlier wake for `tile`, if the driver keeps a
    /// pool of them and one starts. A tile with no instance (a wake) asks for one before
    /// launching; the relaunch of a running tile (a race) always launches.
    async fn resume(&self, _tile: &str) -> Option<Launched> {
        None
    }
    /// The tile left the assignment (the fleet sleeps): keep its instance stopped for the
    /// next wake, or terminate it.
    async fn release(&self, instance: &str) -> Result<()> {
        self.terminate(instance).await
    }
    /// Resolves when the instance's renderer answers its health check, with what is known
    /// of the instance by then (its addresses and frame URL).
    async fn ready(&self, tile: &str, launched: &Launched) -> Result<Launched>;
    /// [`Ec2Driver::ready`] for a tile whose last `timed_out` instances in a row were given up
    /// with [`NotServed`]: a driver may wait longer for this one.
    async fn ready_after(
        &self,
        tile: &str,
        launched: &Launched,
        _timed_out: u32,
    ) -> Result<Launched> {
        self.ready(tile, launched).await
    }
    async fn terminate(&self, instance: &str) -> Result<()>;
    /// Post the renderer's scene body (its rectangle and the shared scene) to the tile.
    async fn post_scene(&self, tile: &str, launched: &Launched, body: &RendererScene)
        -> Result<()>;
    /// Post the grid budget to the tile's renderer (`POST /budget`).
    async fn post_budget(&self, tile: &str, launched: &Launched, body: &BudgetBody) -> Result<()>;
    /// The renderer's `/health` reply.
    async fn health(&self, tile: &str, launched: &Launched) -> Result<serde_json::Value>;
    /// How long a tile waits before asking again after a capacity refusal.
    fn capacity_retry(&self) -> Duration {
        CAPACITY_RETRY
    }
    /// Terminate every tile instance of this fleet, whoever launched it, and return how many
    /// there were. The coordinator is the only owner of tiles and keeps no instance ids
    /// across a restart, so it runs this before its first launch and again at shutdown:
    /// an instance an earlier coordinator left running is billed and nothing manages it.
    async fn sweep(&self) -> Result<usize> {
        Ok(0)
    }
    /// Whether the instance still exists (not shutting down, terminated, stopping or
    /// stopped) and its renderer still serves. A running tile is checked every
    /// [`Ec2Driver::liveness_every`]; one that is gone (a spot reclaim) or whose renderer
    /// stopped is launched again. An error is taken as unknown.
    async fn alive(&self, _tile: &str, _launched: &Launched) -> Result<Liveness> {
        Ok(Liveness::Alive)
    }
    fn liveness_every(&self) -> Duration {
        LIVENESS_EVERY
    }
    /// How long an interrupted instance serves on beside its running replacement.
    fn handover(&self) -> Duration {
        HANDOVER
    }
}

/// Instances that exist only in memory: a launch is accepted after `launch_delay` and
/// ready after `ready_delay`. They have no renderer, so their tiles stay dark.
pub struct FakeEc2 {
    launch_delay: Duration,
    ready_delay: Duration,
    next: AtomicU64,
}

impl FakeEc2 {
    pub fn new(launch_delay: Duration, ready_delay: Duration) -> Self {
        FakeEc2 {
            launch_delay,
            ready_delay,
            next: AtomicU64::new(1),
        }
    }
}

#[async_trait]
impl Ec2Driver for FakeEc2 {
    async fn launch(&self, _tile: &str) -> Result<Launched, LaunchError> {
        tokio::time::sleep(self.launch_delay).await;
        Ok(Launched {
            instance: format!("fake-{}", self.next.fetch_add(1, Ordering::Relaxed)),
            frame_url: None,
            ipv6: None,
            ipv4: None,
        })
    }
    async fn ready(&self, _tile: &str, launched: &Launched) -> Result<Launched> {
        tokio::time::sleep(self.ready_delay).await;
        Ok(launched.clone())
    }
    async fn terminate(&self, _instance: &str) -> Result<()> {
        Ok(())
    }
    async fn post_scene(&self, _tile: &str, _l: &Launched, _body: &RendererScene) -> Result<()> {
        Ok(())
    }
    async fn post_budget(&self, _tile: &str, _l: &Launched, _body: &BudgetBody) -> Result<()> {
        Ok(())
    }
    async fn health(&self, _tile: &str, _l: &Launched) -> Result<serde_json::Value> {
        anyhow::bail!("a fake instance has no renderer")
    }
}

/// The running instance of each tile, with the token of the tile task that put it there
/// and what that task gave its renderer. A tile that leaves the assignment and rejoins gets
/// a new task while the old one can still be waiting in `launch` or `ready`; the token keeps
/// the old task from overwriting or removing the new one's entry.
type Running = Arc<std::sync::Mutex<HashMap<String, (u64, Launched, Option<Given>)>>>;

/// What a tile task gave a new instance's renderer before it reported the tile running:
/// the boot id `/health` named just before, and the scene body it posted. The scene poster
/// starts from it instead of posting the same scene again.
#[derive(Debug, Clone)]
struct Given {
    boot: Option<String>,
    body: RendererScene,
}

/// How many times a tile task tries to post a new instance's scene, a second apart,
/// before it counts the instance as one that never served.
const SCENE_POST_ATTEMPTS: u32 = 10;

/// The renderer body of an assigned tile: its rectangle and layout over the shared scene.
/// None for a tile with no rectangle, which no viewer streams.
fn renderer_body(a: &AssignSlot, shared: &SharedScene) -> Option<RendererScene> {
    let rect = a.rect?;
    Some(RendererScene {
        layout_generation: a.layout_generation,
        rect_from_frame: a.rect_from_frame,
        previous_rect: a.previous_rect,
        ..shared.for_renderer(rect)
    })
}

/// Post the tile's scene to a new instance's renderer, before the tile is reported
/// running. A viewer starts streaming a tile as soon as it is running, and a renderer that
/// has no scene draws against its default one, whose epoch is 0: its frames are stamped
/// with scene times about 1.8e9 s past the wall's, and the page cannot place them. `/health`
/// is read first, so the poster sees a restart that comes after this post. Returns None
/// when there is nothing to post (no scene yet, or no rectangle) or the tile was removed.
async fn give_scene(
    driver: &dyn Ec2Driver,
    id: &str,
    l: &Launched,
    want: &watch::Receiver<u64>,
    assign: &watch::Receiver<Vec<AssignSlot>>,
    scene: &watch::Receiver<Option<SharedScene>>,
) -> Result<Option<Given>> {
    let mut last = None;
    for attempt in 0..SCENE_POST_ATTEMPTS {
        if attempt > 0 {
            // Not `wait_or_removed`: it would mark a new generation seen, and the running
            // tile would then miss the relaunch it asks for.
            tokio::time::sleep(Duration::from_secs(1)).await;
            if want.has_changed().is_err() {
                return Ok(None);
            }
        }
        let body = {
            let shared = scene.borrow().clone();
            let list = assign.borrow();
            match (shared, list.iter().find(|a| a.id == id)) {
                (Some(shared), Some(a)) => renderer_body(a, &shared),
                _ => None,
            }
        };
        let Some(body) = body else { return Ok(None) };
        let boot = driver.health(id, l).await.ok().and_then(|h| boot_id(&h));
        match driver.post_scene(id, l, &body).await {
            Ok(()) => return Ok(Some(Given { boot, body })),
            Err(e) => {
                tracing::debug!(tile = %id, error = %format!("{e:#}"), "scene not posted yet");
                last = Some(e);
            }
        }
    }
    Err(last
        .unwrap_or_else(|| anyhow::anyhow!("no attempt"))
        .context(format!(
            "the renderer on {} did not take its scene in {SCENE_POST_ATTEMPTS} attempts",
            l.instance
        )))
}

/// The instances whose renderer reported a spot interruption notice: written by the posters,
/// which read every tile's `/health` once a second, and awaited by the tile tasks. An entry
/// goes when a tile takes the instance up: a pooled one is started again under its id.
type Notices = Arc<watch::Sender<HashSet<String>>>;

/// Whether a renderer's `/health` says that EC2 has scheduled its instance's interruption
/// (fleet/ami/tile/spot-notice.py reads the notice on the instance).
fn interrupted(health: &serde_json::Value) -> bool {
    health["spot_interruption"] == serde_json::Value::Bool(true)
}

/// Resolves once `instance` has reported its notice; never without an instance.
async fn noticed(notices: &mut watch::Receiver<HashSet<String>>, instance: Option<&str>) {
    if let Some(i) = instance {
        if notices.wait_for(|n| n.contains(i)).await.is_ok() {
            return;
        }
    }
    std::future::pending().await
}

/// A replacement that serves and has its scene.
struct Replacement {
    launched: Launched,
    given: Option<Given>,
    timings: BTreeMap<String, u64>,
}

/// Bring up another instance for a tile whose own was given an interruption notice, reporting
/// nothing: the tile still runs on the old one. One that does not serve is terminated here, and
/// so is one the tile no longer needs (`want` changed: it left, or was relaunched), at once.
async fn replace(
    driver: Arc<dyn Ec2Driver>,
    id: String,
    generation: u64,
    token: u64,
    mut want: watch::Receiver<u64>,
    assign: watch::Receiver<Vec<AssignSlot>>,
    scene: watch::Receiver<Option<SharedScene>>,
) -> Result<Replacement> {
    // Asked again after the pool's answer, and for as long as the instance starts.
    let unneeded = || anyhow::anyhow!("the tile needs no replacement any more");
    if !still(&want) {
        return Err(unneeded());
    }
    let t0 = Instant::now();
    let mut timings = BTreeMap::new();
    let l = match driver.resume(&id).await {
        Some(l) => {
            timings.insert("resumed".into(), 1);
            l
        }
        None if !still(&want) => return Err(unneeded()),
        None => match driver.launch_owned(&id, generation, token).await {
            Ok(l) => l,
            Err(LaunchError::NoCapacity(why)) => anyhow::bail!("no capacity: {why}"),
            Err(LaunchError::Failed(e)) => return Err(e),
        },
    };
    timings.insert("launch_ms".into(), t0.elapsed().as_millis() as u64);
    let accepted = Instant::now();
    let needed = want.clone();
    let serve = async {
        let up = driver.ready(&id, &l).await?;
        let given = give_scene(&*driver, &id, &up, &needed, &assign, &scene).await?;
        anyhow::Ok((up, given))
    };
    let up = tokio::select! {
        up = serve => up,
        _ = want.changed() => Err(unneeded()),
    };
    match up {
        Ok((launched, given)) => {
            timings.insert("ready_ms".into(), accepted.elapsed().as_millis() as u64);
            timings.insert("total_ms".into(), t0.elapsed().as_millis() as u64);
            Ok(Replacement {
                launched,
                given,
                timings,
            })
        }
        Err(e) => {
            give_up(driver, l.instance);
            Err(e)
        }
    }
}

/// Whether the tile still wants the generation last read from `want`.
fn still(want: &watch::Receiver<u64>) -> bool {
    matches!(want.has_changed(), Ok(false))
}

/// Terminate an instance that no tile runs on, on its own: asked again while EC2 refuses, since
/// it may not know a new instance's id yet and nothing else ends this one before a sweep.
fn give_up(driver: Arc<dyn Ec2Driver>, instance: String) {
    tokio::spawn(async move {
        for _ in 0..TERMINATE_TRIES {
            match driver.terminate(&instance).await {
                Ok(()) => return,
                Err(e) => {
                    tracing::warn!(%instance, error = %e, "terminate failed; trying again")
                }
            }
            tokio::time::sleep(driver.capacity_retry()).await;
        }
        tracing::error!(%instance, "an instance no tile runs on was not terminated");
    });
}

/// A replacement under way. It runs on its own, so a tile that needs it no longer can leave it
/// to be terminated once its launch has named an instance.
type Replacing = tokio::task::JoinHandle<Result<Replacement>>;

/// Terminate what `task` launches, whenever that is done.
fn discard(driver: &Arc<dyn Ec2Driver>, task: Option<Replacing>) {
    if let Some(task) = task {
        let d = driver.clone();
        tokio::spawn(async move {
            if let Ok(Ok(r)) = task.await {
                give_up(d, r.launched.instance);
            }
        });
    }
}

async fn terminate(driver: &dyn Ec2Driver, instance: &str) {
    if let Err(e) = driver.terminate(instance).await {
        tracing::warn!(%instance, error = %e, "terminate failed");
    }
}

/// A distinct token for every tile task.
fn task_token() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// Remove `id`'s entry if this task (`token`) put it there.
fn remove_own(running: &Running, id: &str, token: u64) {
    let mut r = running.lock().unwrap();
    if r.get(id).is_some_and(|(t, _, _)| *t == token) {
        r.remove(id);
    }
}

/// A task that ends with the handle that owns it.
struct Owned(tokio::task::JoinHandle<()>);

impl Drop for Owned {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Run one [`post_tile`] per tile in the assignment, so a tile whose renderer is slow or
/// gone holds up nobody else's scene. There are never more of them than tiles, and one tile
/// has one, which posts one request at a time: its posts arrive in order. A tile that leaves
/// the assignment has its poster ended.
async fn post_scenes(
    driver: Arc<dyn Ec2Driver>,
    mut assign: watch::Receiver<Vec<AssignSlot>>,
    scene: watch::Receiver<Option<SharedScene>>,
    budget: watch::Receiver<Option<BudgetPlan>>,
    running: Running,
    notices: Notices,
    handle: Handle,
) {
    let mut posters: HashMap<String, Owned> = HashMap::new();
    loop {
        let ids: Vec<String> = assign
            .borrow_and_update()
            .iter()
            .map(|a| a.id.clone())
            .collect();
        posters.retain(|id, _| ids.contains(id));
        for id in ids {
            posters.entry(id.clone()).or_insert_with(|| {
                Owned(tokio::spawn(post_tile(
                    driver.clone(),
                    id,
                    assign.clone(),
                    scene.clone(),
                    budget.clone(),
                    running.clone(),
                    notices.clone(),
                    handle.clone(),
                )))
            });
        }
        if assign.changed().await.is_err() {
            return;
        }
    }
}

/// Post tile `id` its renderer body whenever its rectangle, the layout or the scene
/// changes, and the grid budget after every scene and whenever it changes (retrying a
/// failed post once a second). A change that comes while a post is under way is posted when
/// that one ends, and only the latest. Once a second it also reads the tile's health for the
/// budget (`Event::Ec2Health`). A `/health` whose `boot_id` differs from the one read
/// before means the renderer restarted on the same instance (its service restarts it) and
/// has lost its scene: the scene and the budget are posted again. A new instance's first
/// scene is posted by its tile task ([`give_scene`]), which read `/health` first, so a
/// restart between that read and any later one is seen.
#[allow(clippy::too_many_arguments)]
async fn post_tile(
    driver: Arc<dyn Ec2Driver>,
    id: String,
    mut assign: watch::Receiver<Vec<AssignSlot>>,
    mut scene: watch::Receiver<Option<SharedScene>>,
    mut budget: watch::Receiver<Option<BudgetPlan>>,
    running: Running,
    notices: Notices,
    handle: Handle,
) {
    let mut has = Has::default();
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    // A tile that took 5 s to answer is not asked five times at once for it.
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut read_health = false;
    loop {
        let slot = assign
            .borrow_and_update()
            .iter()
            .find(|a| a.id == id)
            .cloned();
        let shared = scene.borrow_and_update().clone();
        let grid = budget.borrow_and_update().clone();
        let now = running.lock().unwrap().get(&id).cloned();
        if let (Some(a), Some(shared), Some(now)) = (slot, shared, now) {
            has.bring_up_to_date(
                &*driver,
                &a,
                &shared,
                grid.as_ref(),
                now,
                read_health,
                &notices,
                &handle,
            )
            .await;
        }
        read_health = false;
        tokio::select! {
            r = assign.changed() => if r.is_err() { return },
            r = scene.changed() => if r.is_err() { return },
            r = budget.changed() => if r.is_err() { return },
            _ = tick.tick() => read_health = true,
        }
    }
}

/// What a tile's renderer has, each with the instance it was given to or read from.
#[derive(Default)]
struct Has {
    scene: Option<(String, RendererScene)>,
    budget: Option<(String, BudgetBody)>,
    /// The renderer's boot id last read from its `/health`.
    boot: Option<(String, Option<String>)>,
    /// The running entry (task token and instance) whose `Given` was taken.
    taken: Option<(u64, String)>,
}

impl Has {
    /// One pass over the tile: its health if asked for, then the scene and the budget if
    /// the renderer does not have them.
    #[allow(clippy::too_many_arguments)]
    async fn bring_up_to_date(
        &mut self,
        driver: &dyn Ec2Driver,
        a: &AssignSlot,
        shared: &SharedScene,
        grid: Option<&BudgetPlan>,
        (token, l, given): (u64, Launched, Option<Given>),
        read_health: bool,
        notices: &Notices,
        handle: &Handle,
    ) {
        // What the tile task gave this instance is what it has: start from it.
        let entry = (token, l.instance.clone());
        if self.taken.as_ref() != Some(&entry) {
            if let Some(g) = given {
                self.boot = Some((l.instance.clone(), g.boot));
                self.scene = Some((l.instance.clone(), g.body));
                self.budget = None;
            }
            self.taken = Some(entry);
        }
        let Some(body) = renderer_body(a, shared) else {
            return;
        };
        let known = self
            .boot
            .as_ref()
            .filter(|(i, _)| *i == l.instance)
            .map(|(_, b)| b.clone());
        if read_health || known.is_none() {
            match driver.health(&a.id, &l).await {
                Ok(h) => {
                    if driver.backing() == Backing::Ec2 && interrupted(&h) {
                        notices.send_if_modified(|n| n.insert(l.instance.clone()));
                    }
                    let boot = boot_id(&h);
                    if known.is_some_and(|b| b != boot) {
                        tracing::info!(tile = %a.id, instance = %l.instance, boot = ?boot, "the tile's renderer restarted; posting its scene again");
                        self.scene = None;
                        self.budget = None;
                    }
                    self.boot = Some((l.instance.clone(), boot));
                    if read_health {
                        let report = HealthReport::from_renderer(&a.id, &h);
                        let event = match driver.backing() {
                            Backing::Ec2 => Event::Ec2Health { at: 0, report },
                            Backing::Lambda => Event::LambdaHealth { at: 0, report },
                        };
                        handle.send(event).await;
                    }
                }
                // Unknown until a read succeeds: that read then counts as a
                // restart, and the scene is posted again.
                Err(_) if known.is_none() => self.boot = Some((l.instance.clone(), None)),
                Err(_) => {}
            }
        }
        let scene = (l.instance.clone(), body);
        if self.scene.as_ref() != Some(&scene) {
            match driver.post_scene(&a.id, &l, &scene.1).await {
                Ok(()) => {
                    self.scene = Some(scene);
                    // A new scene clears the renderer's budget schedule.
                    self.budget = None;
                }
                Err(e) => {
                    tracing::debug!(tile = %a.id, error = %format!("{e:#}"), "scene not posted yet");
                    return;
                }
            }
        }
        // This tile's body: the grid's budget, with its every-pixel grant.
        // posted only to the renderer process the grant names: its boot id, last read
        // from this instance's `/health`
        let boot = self
            .boot
            .as_ref()
            .filter(|(i, _)| *i == l.instance)
            .and_then(|(_, b)| b.as_deref());
        let Some(b) = grid.map(|p| p.for_tile(&a.id, boot)) else {
            return;
        };
        let budget = (l.instance.clone(), b);
        if self.budget.as_ref() != Some(&budget) {
            match driver.post_budget(&a.id, &l, &budget.1).await {
                Ok(()) => self.budget = Some(budget),
                Err(e) => {
                    tracing::debug!(tile = %a.id, error = %format!("{e:#}"), "budget not posted yet")
                }
            }
        }
    }
}

/// Run one task per EC2 tile in the assignment; a tile that leaves the assignment has its
/// instance terminated.
pub async fn run(
    driver: Arc<dyn Ec2Driver>,
    mut assign: watch::Receiver<Vec<AssignSlot>>,
    scene: watch::Receiver<Option<SharedScene>>,
    budget: watch::Receiver<Option<BudgetPlan>>,
    handle: Handle,
) {
    // No tile launches before the instances an earlier coordinator left are gone.
    loop {
        match driver.sweep().await {
            Ok(0) => break,
            Ok(n) => {
                tracing::info!(
                    instances = n,
                    "terminated tile instances left by an earlier coordinator"
                );
                break;
            }
            Err(e) => {
                tracing::warn!(error = %format!("{e:#}"), "cannot sweep earlier tile instances; retrying");
                tokio::time::sleep(SWEEP_RETRY).await;
            }
        }
    }
    let running: Running = Arc::default();
    let notices: Notices = Arc::new(watch::channel(HashSet::new()).0);
    tokio::spawn(post_scenes(
        driver.clone(),
        assign.clone(),
        scene.clone(),
        budget,
        running.clone(),
        notices.clone(),
        handle.clone(),
    ));
    let mut tiles: HashMap<String, watch::Sender<u64>> = HashMap::new();
    loop {
        let list = assign.borrow_and_update().clone();
        let want: BTreeMap<String, u64> = list.into_iter().map(|a| (a.id, a.generation)).collect();
        tiles.retain(|id, _| want.contains_key(id));
        for (id, generation) in want {
            match tiles.get(&id) {
                Some(tx) => {
                    tx.send_if_modified(|g| {
                        let changed = generation > *g;
                        *g = (*g).max(generation);
                        changed
                    });
                }
                None => {
                    let (tx, rx) = watch::channel(generation);
                    tokio::spawn(tile(
                        driver.clone(),
                        id.clone(),
                        rx,
                        handle.clone(),
                        running.clone(),
                        notices.clone(),
                        (assign.clone(), scene.clone()),
                    ));
                    tiles.insert(id, tx);
                }
            }
        }
        if assign.changed().await.is_err() {
            return;
        }
    }
}

/// The public label of where an instance runs. A driver names an instance `<region>/<id>`
/// (see `ec2_aws::split`); the region is the only part a viewer is told, never the id.
fn place_of(instance: &str) -> Option<String> {
    let (region, _) = instance.split_once('/')?;
    fleet_core::protocol::place_label(region)
}

/// Report the tile's phase, unless its task is retired: once the tile has left the
/// assignment (its sender is gone) a task for its return may already report on the same
/// slot, and this task's report would overwrite it.
#[allow(clippy::too_many_arguments)]
async fn report(
    backing: Backing,
    handle: &Handle,
    want: &watch::Receiver<u64>,
    id: &str,
    phase: &str,
    generation: u64,
    l: Option<&Launched>,
    timings: &BTreeMap<String, u64>,
    // What went wrong, and when the tile tries again.
    problem: Option<(String, Option<Duration>)>,
) {
    if want.has_changed().is_err() {
        return;
    }
    let (error, retry_in) = match problem {
        Some((e, r)) => (Some(e), r),
        None => (None, None),
    };
    let report = SlotReport {
        id: id.to_string(),
        phase: phase.into(),
        generation,
        vm: l.map(|l| l.instance.clone()),
        frame_url: l.and_then(|l| l.frame_url.clone()),
        timings: timings.clone(),
        error,
        retry_in_ms: retry_in.map(|d| d.as_millis() as u64),
        ipv6: l.and_then(|l| l.ipv6.clone()),
        ipv4: l.and_then(|l| l.ipv4.clone()),
        // A tile serves TLS on 443 at its own IPv4 address.
        v4_port: None,
        place: l.and_then(|l| place_of(&l.instance)),
        desktop_at: None,
        first_chunk_at: None,
    };
    let event = match backing {
        Backing::Ec2 => Event::Ec2 { at: 0, report },
        Backing::Lambda => Event::Lambda { at: 0, report },
    };
    handle.send(event).await;
}

async fn tile(
    driver: Arc<dyn Ec2Driver>,
    id: String,
    mut want: watch::Receiver<u64>,
    handle: Handle,
    running: Running,
    notices: Notices,
    // The assignment and the shared scene, for a new instance's first scene.
    (assign, scene): (
        watch::Receiver<Vec<AssignSlot>>,
        watch::Receiver<Option<SharedScene>>,
    ),
) {
    let token = task_token();
    let mut told = notices.subscribe();
    // Before any launch: the tile is this task's, and an earlier task's cleanup no longer
    // touches it.
    driver.claim(&id, token).await;
    let mut current: Option<(Launched, u64)> = None;
    let mut retry = Duration::from_secs(1);
    // This tile's instances in a row that did not serve in time.
    let mut timed_out: u32 = 0;
    // The generation that is waiting for capacity, and since when.
    let mut waiting: Option<(u64, Instant)> = None;
    // Take up a replacement: the tile runs on it from here on.
    let take_up = async |r: Replacement, generation: u64, want: &watch::Receiver<u64>| {
        notices.send_if_modified(|n| n.remove(&r.launched.instance));
        running
            .lock()
            .unwrap()
            .insert(id.clone(), (token, r.launched.clone(), r.given));
        report(
            driver.backing(),
            &handle,
            want,
            &id,
            "running",
            generation,
            Some(&r.launched),
            &r.timings,
            None,
        )
        .await;
        (r.launched, generation)
    };
    loop {
        let generation = *want.borrow_and_update();
        if current.as_ref().is_none_or(|(_, g)| *g < generation) {
            remove_own(&running, &id, token);
            let t0 = Instant::now();
            let mut timings = BTreeMap::new();
            if waiting.is_some_and(|(g, _)| g != generation) {
                waiting = None;
            }
            if let Some((_, since)) = waiting {
                timings.insert(
                    "capacity_wait_ms".into(),
                    t0.duration_since(since).as_millis() as u64,
                );
            }
            report(
                driver.backing(),
                &handle,
                &want,
                &id,
                "launching",
                generation,
                current.as_ref().map(|c| &c.0),
                &timings,
                None,
            )
            .await;
            // A tile with no instance (it joined the assignment at a wake, or its instance
            // failed or was reclaimed) may start a pooled one; a relaunch of a running tile
            // (a race) launches.
            let resumed = if current.is_none() {
                driver.resume(&id).await
            } else {
                None
            };
            if resumed.is_some() {
                timings.insert("resumed".into(), 1);
            }
            let launched = match resumed {
                Some(l) => Ok(l),
                None => driver.launch_owned(&id, generation, token).await,
            };
            match launched {
                Ok(l) => {
                    waiting = None;
                    timings.insert("launch_ms".into(), t0.elapsed().as_millis() as u64);
                    if let Some((old, _)) = current.take() {
                        let d = driver.clone();
                        tokio::spawn(async move {
                            if let Err(e) = d.terminate(&old.instance).await {
                                tracing::warn!(instance = %old.instance, error = %e, "terminate failed");
                            }
                        });
                    }
                    report(
                        driver.backing(),
                        &handle,
                        &want,
                        &id,
                        "starting",
                        generation,
                        Some(&l),
                        &timings,
                        None,
                    )
                    .await;
                    let accepted = Instant::now();
                    // Ready means the renderer answers and has its scene: a viewer streams
                    // a running tile at once.
                    let up = match driver.ready_after(&id, &l, timed_out).await {
                        Ok(up) if want.has_changed().is_ok() => {
                            give_scene(&*driver, &id, &up, &want, &assign, &scene)
                                .await
                                .map(|given| (up, given))
                        }
                        Ok(up) => Ok((up, None)),
                        Err(e) => Err(e),
                    };
                    let l = match up {
                        // The tile left the assignment while its instance started (its
                        // sender is gone), and a task for its return may already own the
                        // entry: this instance is only terminated, below.
                        Ok((l, _)) if want.has_changed().is_err() => l,
                        Ok((l, given)) => {
                            notices.send_if_modified(|n| n.remove(&l.instance));
                            running
                                .lock()
                                .unwrap()
                                .insert(id.clone(), (token, l.clone(), given));
                            timings
                                .insert("ready_ms".into(), accepted.elapsed().as_millis() as u64);
                            // The driver's own timings: a capacity wait it measured adds to
                            // the one this task counted from refusals.
                            for (k, v) in driver.launch_timings(&id, &l) {
                                if k == "capacity_wait_ms" {
                                    *timings.entry(k).or_insert(0) += v;
                                } else {
                                    timings.insert(k, v);
                                }
                            }
                            timings.insert("total_ms".into(), t0.elapsed().as_millis() as u64);
                            report(
                                driver.backing(),
                                &handle,
                                &want,
                                &id,
                                "running",
                                generation,
                                Some(&l),
                                &timings,
                                None,
                            )
                            .await;
                            retry = Duration::from_secs(1);
                            timed_out = 0;
                            l
                        }
                        // The tile left while its instance started: only terminate it. A
                        // task for the tile's return may already run on the same slot.
                        Err(_) if want.has_changed().is_err() => {
                            if let Err(e) = driver.terminate(&l.instance).await {
                                tracing::warn!(instance = %l.instance, error = %e, "terminate failed");
                            }
                            break;
                        }
                        Err(e) => {
                            // The instance never served: terminate it and launch the
                            // generation again after the backoff.
                            if e.is::<NotServed>() {
                                timed_out = timed_out.saturating_add(1);
                            }
                            let wait = retry;
                            retry = (retry * 2).min(Duration::from_secs(30));
                            report(
                                driver.backing(),
                                &handle,
                                &want,
                                &id,
                                "failed",
                                generation,
                                Some(&l),
                                &timings,
                                Some((format!("{e:#}"), Some(wait))),
                            )
                            .await;
                            if let Err(e) = driver.terminate(&l.instance).await {
                                tracing::warn!(instance = %l.instance, error = %e, "terminate failed");
                            }
                            if wait_or_removed(&mut want, wait).await {
                                break;
                            }
                            continue;
                        }
                    };
                    current = Some((l, generation));
                }
                Err(LaunchError::NoCapacity(why)) => {
                    let since = waiting.get_or_insert((generation, t0)).1;
                    timings.insert(
                        "capacity_wait_ms".into(),
                        since.elapsed().as_millis() as u64,
                    );
                    report(
                        driver.backing(),
                        &handle,
                        &want,
                        &id,
                        "waiting_capacity",
                        generation,
                        current.as_ref().map(|c| &c.0),
                        &timings,
                        Some((why, Some(driver.capacity_retry()))),
                    )
                    .await;
                    if wait_or_removed(&mut want, driver.capacity_retry()).await {
                        break;
                    }
                    continue;
                }
                Err(LaunchError::Failed(e)) => {
                    let wait = retry;
                    retry = (retry * 2).min(Duration::from_secs(30));
                    report(
                        driver.backing(),
                        &handle,
                        &want,
                        &id,
                        "failed",
                        generation,
                        current.as_ref().map(|c| &c.0),
                        &timings,
                        Some((format!("{e:#}"), Some(wait))),
                    )
                    .await;
                    if wait_or_removed(&mut want, wait).await {
                        break;
                    }
                    continue;
                }
            }
        }
        // Renderer checks left unanswered in a row.
        let mut silent = 0;
        let mut next_check = tokio::time::Instant::now() + driver.liveness_every();
        // The instance was given a notice: its replacement, or when to try for one again.
        let mut interrupted = false;
        let mut replacing: Option<Replacing> = None;
        let mut replace_at: Option<tokio::time::Instant> = None;
        let gone = loop {
            let instance = current.as_ref().map(|(l, _)| l.instance.clone());
            tokio::select! {
                // A tile that left or was relaunched takes up no replacement that is ready too.
                biased;
                r = want.changed() => {
                    if r.is_err() {
                        break None;
                    }
                    break Some(None);
                }
                _ = noticed(&mut told, instance.as_deref()), if !interrupted => {
                    tracing::info!(tile = %id, ?instance, "a tile's instance has a spot interruption notice; launching its replacement");
                    interrupted = true;
                    replace_at = Some(tokio::time::Instant::now());
                }
                _ = async { tokio::time::sleep_until(replace_at.expect("a time")).await }, if replace_at.is_some() => {
                    replace_at = None;
                    let Some((_, generation)) = &current else { continue };
                    replacing = Some(tokio::spawn(replace(
                        driver.clone(),
                        id.clone(),
                        *generation,
                        token,
                        want.clone(),
                        assign.clone(),
                        scene.clone(),
                    )));
                }
                r = async { replacing.as_mut().expect("a replacement").await }, if replacing.is_some() => {
                    replacing = None;
                    match r.map_err(anyhow::Error::from).and_then(|r| r) {
                        Ok(r) if !still(&want) => give_up(driver.clone(), r.launched.instance),
                        Ok(r) => {
                            let (old, generation) = current.take().expect("checked a current instance");
                            tracing::info!(
                                tile = %id, old = %old.instance, new = %r.launched.instance,
                                "an interrupted tile's replacement runs"
                            );
                            current = Some(take_up(r, generation, &want).await);
                            interrupted = false;
                            silent = 0;
                            let d = driver.clone();
                            tokio::spawn(async move {
                                tokio::time::sleep(d.handover()).await;
                                give_up(d, old.instance);
                            });
                        }
                        Err(e) => {
                            tracing::warn!(tile = %id, error = %format!("{e:#}"), "an interrupted tile's replacement did not start; trying again");
                            replace_at = Some(tokio::time::Instant::now() + driver.capacity_retry());
                        }
                    }
                }
                _ = tokio::time::sleep_until(next_check) => {
                    let Some((l, _)) = &current else { continue };
                    match driver.alive(&id, l).await {
                        Ok(Liveness::Alive) => silent = 0,
                        Ok(Liveness::Dead(why)) => break Some(Some(why)),
                        Ok(Liveness::Silent(why)) => {
                            silent += 1;
                            tracing::debug!(tile = %id, silent, error = %why, "tile renderer did not answer");
                            if silent >= RENDERER_SILENT_LIMIT {
                                break Some(Some(format!(
                                    "the renderer on {} did not answer {silent} checks in a row: {why}",
                                    l.instance
                                )));
                            }
                        }
                        Err(e) => tracing::debug!(tile = %id, error = %format!("{e:#}"), "tile liveness unknown"),
                    }
                    next_check = tokio::time::Instant::now() + driver.liveness_every();
                }
            }
        };
        match gone {
            None => {
                discard(&driver, replacing);
                break;
            }
            Some(None) => discard(&driver, replacing),
            Some(Some(why)) => {
                // The instance went away under a running tile (a spot reclaim), or its
                // renderer stopped: report it, terminate the instance, and launch the same
                // generation again after the backoff.
                let (l, generation) = current.take().expect("checked a current instance");
                // The report's reason reaches /live only until the next launch: the log keeps
                // it, so a viewer refused by the tile just before this can be explained later.
                tracing::info!(
                    tile = %id, instance = %l.instance, reason = %why,
                    "a running tile stopped serving; launching it again"
                );
                remove_own(&running, &id, token);
                let wait = retry;
                retry = (retry * 2).min(Duration::from_secs(30));
                report(
                    driver.backing(),
                    &handle,
                    &want,
                    &id,
                    "failed",
                    generation,
                    Some(&l),
                    &BTreeMap::new(),
                    Some((why, replacing.is_none().then_some(wait))),
                )
                .await;
                // A replacement its notice started is waited for, not launched beside.
                if let Some(mut task) = replacing {
                    give_up(driver.clone(), l.instance);
                    let done = tokio::select! {
                        biased;
                        _ = want.changed() => None,
                        r = &mut task => Some(r),
                    };
                    match done {
                        Some(Ok(Ok(r))) if !still(&want) => {
                            give_up(driver.clone(), r.launched.instance);
                            if want.has_changed().is_err() {
                                break;
                            }
                            continue;
                        }
                        Some(Ok(Ok(r))) => {
                            current = Some(take_up(r, generation, &want).await);
                            continue;
                        }
                        Some(Ok(Err(e))) => {
                            tracing::warn!(tile = %id, error = %format!("{e:#}"), "an interrupted tile's replacement did not start")
                        }
                        Some(Err(e)) => {
                            tracing::warn!(tile = %id, error = %e, "an interrupted tile's replacement did not start")
                        }
                        // Relaunched, or it left the assignment.
                        None => {
                            discard(&driver, Some(task));
                            if want.has_changed().is_err() {
                                break;
                            }
                            continue;
                        }
                    }
                } else {
                    terminate(&*driver, &l.instance).await;
                }
                if wait_or_removed(&mut want, wait).await {
                    break;
                }
            }
        }
    }
    remove_own(&running, &id, token);
    let current = current.map(|(l, _)| l.instance);
    if let Err(e) = driver.retire(&id, token, current.as_deref()).await {
        tracing::warn!(tile = %id, instance = ?current, error = %e, "releasing the tile's instance failed");
    }
}

/// Sleep for `d`; true if the tile was removed meanwhile.
async fn wait_or_removed(want: &mut watch::Receiver<u64>, d: Duration) -> bool {
    let sleep = tokio::time::sleep(d);
    tokio::pin!(sleep);
    loop {
        tokio::select! {
            _ = &mut sleep => return false,
            r = want.changed() => if r.is_err() { return true },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet::coord::lambda::tests::quiet_handle;
    use tokio::sync::{mpsc, Semaphore};

    /// A wait that takes this long is a hang (the test runner ends a test at 120 s).
    const HANG: Duration = Duration::from_secs(60);

    /// A post of a scene, named by its time of day: begun, or answered by the renderer.
    #[derive(Debug, Clone, PartialEq)]
    enum Post {
        Begun(String, f64),
        Taken(String, f64),
    }

    /// Renderers that take a scene at once, but for one tile's, which takes one only for
    /// each permit of `gate`.
    struct OneSlow {
        slow: &'static str,
        gate: Semaphore,
        posts: mpsc::UnboundedSender<Post>,
    }

    #[async_trait]
    impl Ec2Driver for OneSlow {
        async fn launch(&self, _tile: &str) -> Result<Launched, LaunchError> {
            unreachable!("the poster launches nothing")
        }
        async fn ready(&self, _tile: &str, _l: &Launched) -> Result<Launched> {
            unreachable!("the poster launches nothing")
        }
        async fn terminate(&self, _instance: &str) -> Result<()> {
            Ok(())
        }
        async fn post_scene(&self, tile: &str, _l: &Launched, body: &RendererScene) -> Result<()> {
            let _ = self.posts.send(Post::Begun(tile.into(), body.time_of_day));
            if tile == self.slow {
                self.gate.acquire().await?.forget();
            }
            let _ = self.posts.send(Post::Taken(tile.into(), body.time_of_day));
            Ok(())
        }
        async fn post_budget(&self, _tile: &str, _l: &Launched, _b: &BudgetBody) -> Result<()> {
            Ok(())
        }
        async fn health(&self, _tile: &str, _l: &Launched) -> Result<serde_json::Value> {
            anyhow::bail!("no health here")
        }
    }

    fn scene_at(time_of_day: f64) -> Option<SharedScene> {
        let mut s = fleet_core::scene::Scene::new(1_000);
        s.time_of_day = time_of_day;
        Some(SharedScene::new(&s, 16.0 / 9.0))
    }

    /// Read posts into `seen` until it holds `want`.
    async fn until(rx: &mut mpsc::UnboundedReceiver<Post>, seen: &mut Vec<Post>, want: Post) {
        while !seen.contains(&want) {
            match tokio::time::timeout(HANG, rx.recv()).await {
                Ok(Some(p)) => seen.push(p),
                _ => panic!("waited for {want:?}; the posts were {seen:?}"),
            }
        }
    }

    /// The tiles went dark one after another because each tile's scene waited for the
    /// answers of the tiles before it (#3154). A tile that does not answer must hold up only
    /// itself, and its own posts must stay one at a time and in order.
    #[tokio::test]
    async fn a_tile_that_does_not_answer_holds_up_no_other_tiles_scene() {
        let (posts, mut rx) = mpsc::unbounded_channel();
        let driver = Arc::new(OneSlow {
            slow: "ec2-1",
            gate: Semaphore::new(0),
            posts,
        });
        let tiles = ["ec2-1", "ec2-2", "ec2-3"];
        let assigned: Vec<AssignSlot> = tiles
            .iter()
            .map(|id| {
                serde_json::from_value(serde_json::json!({
                    "id": id, "sbdf": "", "generation": 1,
                    "rect": {"x": 0.5, "y": 0.0, "w": 0.5, "h": 1.0}
                }))
                .unwrap()
            })
            .collect();
        let running: Running = Arc::default();
        for id in tiles {
            let l = Launched {
                instance: format!("i-{id}"),
                frame_url: None,
                ipv6: None,
                ipv4: None,
            };
            running.lock().unwrap().insert(id.into(), (1, l, None));
        }
        let (_assign, assign) = watch::channel(assigned);
        let (scene, scene_rx) = watch::channel(scene_at(0.7));
        let (_budget, budget) = watch::channel(None);
        let poster = tokio::spawn(post_scenes(
            driver.clone(),
            assign,
            scene_rx,
            budget,
            running,
            Arc::new(watch::channel(HashSet::new()).0),
            quiet_handle(),
        ));
        let mut seen = Vec::new();
        until(&mut rx, &mut seen, Post::Begun("ec2-1".into(), 0.7)).await;
        // ec2-1 answers nothing from here on; the others take three scenes meanwhile.
        for t in [0.7, 0.8, 0.9] {
            scene.send(scene_at(t)).unwrap();
            for id in ["ec2-2", "ec2-3"] {
                until(&mut rx, &mut seen, Post::Taken(id.into(), t)).await;
            }
        }
        let of = |seen: &[Post], id: &str| -> Vec<Post> {
            seen.iter()
                .filter(|p| matches!(p, Post::Begun(i, _) | Post::Taken(i, _) if i == id))
                .cloned()
                .collect()
        };
        assert_eq!(
            of(&seen, "ec2-1"),
            [Post::Begun("ec2-1".into(), 0.7)],
            "one post at a time to one tile"
        );
        // It answers again: the scene in force is posted next, not the one it missed.
        driver.gate.add_permits(2);
        until(&mut rx, &mut seen, Post::Taken("ec2-1".into(), 0.9)).await;
        assert_eq!(
            of(&seen, "ec2-1"),
            [
                Post::Begun("ec2-1".into(), 0.7),
                Post::Taken("ec2-1".into(), 0.7),
                Post::Begun("ec2-1".into(), 0.9),
                Post::Taken("ec2-1".into(), 0.9),
            ]
        );
        poster.abort();
    }

    /// A tile that leaves the assignment has its poster ended, so posters never outnumber
    /// the tiles.
    #[tokio::test]
    async fn a_tile_that_leaves_ends_its_poster() {
        let (posts, mut rx) = mpsc::unbounded_channel();
        let driver = Arc::new(OneSlow {
            slow: "none",
            gate: Semaphore::new(0),
            posts,
        });
        let l = Launched {
            instance: "i-1".into(),
            frame_url: None,
            ipv6: None,
            ipv4: None,
        };
        let running: Running = Arc::default();
        running.lock().unwrap().insert("ec2-1".into(), (1, l, None));
        let slot: AssignSlot = serde_json::from_value(serde_json::json!({
            "id": "ec2-1", "sbdf": "", "generation": 1,
            "rect": {"x": 0.5, "y": 0.0, "w": 0.5, "h": 1.0}
        }))
        .unwrap();
        let (assign, assign_rx) = watch::channel(vec![slot]);
        let (scene, scene_rx) = watch::channel(scene_at(0.7));
        let (_budget, budget) = watch::channel(None);
        let poster = tokio::spawn(post_scenes(
            driver,
            assign_rx,
            scene_rx,
            budget,
            running,
            Arc::new(watch::channel(HashSet::new()).0),
            quiet_handle(),
        ));
        let mut seen = Vec::new();
        until(&mut rx, &mut seen, Post::Taken("ec2-1".into(), 0.7)).await;
        // The manager and the poster each hold a scene receiver.
        assert_eq!(scene.receiver_count(), 2);
        assign.send(Vec::new()).unwrap();
        tokio::time::timeout(HANG, async {
            while scene.receiver_count() > 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the poster of a tile that left goes on");
        poster.abort();
    }
}
