//! One task per slot. It alone starts, watches and stops the slot's fcvm child, so no two
//! actors can ever disagree about the slot's VM.
//!
//! The loop compares the desired generation with the running VM's. Below it: tear the old
//! VM down, wait until its process has exited and nothing holds the GPU, start a new one,
//! wait for the renderer, post the scene, report `running`. At it: post scene changes,
//! read the renderer's health once a second, and notice the VM dying. A newer generation
//! that arrives during a relaunch is picked up when the relaunch ends, so it runs once.

use super::inventory::{holders, vfio_node};
use super::vm::{wait_restored, Vm, VmSpec};
use fleet_core::protocol::{
    boot_id, AgentMsg, AssignPhone, BudgetBody, BudgetPlan, HealthReport, RendererScene,
    SharedScene, SlotReport,
};
use fleet_core::scene::Keyframe;
use fleet_core::tiling::Rect;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};

/// Agent-wide settings every slot task reads.
#[derive(Debug, Clone)]
pub struct AgentCfg {
    pub fcvm: PathBuf,
    pub image: String,
    pub extra_args: Vec<String>,
    pub publish_ip: String,
    pub frame_host: String,
    /// The host's public IPv6 prefix: each slot runs routed at its own address in it.
    pub ipv6_prefix: Option<super::addr::Prefix>,
    /// With a zone, a slot's frame URL is `wss://<slot id>.<zone>/frames` (its DNS name,
    /// TLS in the VM) instead of the publish address.
    pub frame_zone: Option<String>,
    /// Publish each slot's renderer TLS port (443 in the VM) on the publish address at this
    /// base plus the GPU index, for hosts whose VMs are not routed (a test box, a local run);
    /// the zone frame URL then names that port.
    pub tls_publish_base: Option<u16>,
    /// The host's public IPv4 address: a slot whose TLS port is published reports it with
    /// that port, its IPv4 path (one address per host, a port per slot).
    pub public_ipv4: Option<String>,
    /// Where the host runs, for its slots' reports (`protocol::place_label`).
    pub place: Option<String>,
    pub sysfs_root: PathBuf,
    pub start_timeout: Duration,
    pub stop_grace: Duration,
    pub gpu_free_timeout: Duration,
    pub health_interval: Duration,
    pub backoff_min: Duration,
    pub backoff_max: Duration,
    /// A VM that ran this long before dying resets the backoff.
    pub stable_after: Duration,
    /// Scrub a standby GPU (`<fcvm> gpu scrub <sbdf>`) before reporting it ready.
    pub scrub: bool,
    pub scrub_timeout: Duration,
    /// Consecutive failed relaunches after which a GPU is quarantined.
    pub quarantine_after: u32,
    /// How long its config space must read all ones for a quarantined GPU to count as gone.
    pub gone_for: Duration,
    /// Phones mode: what a phone slot runs (`None`: this host runs no phones).
    pub phone: Option<super::vm::PhoneCfg>,
    /// The bearer token of its scene and budget posts (fleet/PROTOCOL.md, "Access"), from the
    /// certificate secret its renderers read it from too.
    pub scene_token: crate::fleet::coord::scene_token::SceneToken,
}

impl AgentCfg {
    /// Where the agent reaches a renderer: the publish address, or loopback when the port
    /// is published on every address.
    pub fn health_host(&self) -> String {
        match self.publish_ip.as_str() {
            "0.0.0.0" => "127.0.0.1".into(),
            "::" | "[::]" => "[::1]".into(),
            ip if ip.contains(':') && !ip.starts_with('[') => format!("[{ip}]"),
            ip => ip.into(),
        }
    }
}

/// The renderer's frame WebSocket as a browser should open it. The one place the URL is
/// built, so the routed IPv6 name and TLS can replace it.
pub fn frame_url(frame_host: &str, port: u16) -> String {
    let host = if frame_host.contains(':') && !frame_host.starts_with('[') {
        format!("[{frame_host}]")
    } else {
        frame_host.to_string()
    };
    format!("ws://{host}:{port}/frames")
}

#[derive(Debug, Clone, PartialEq)]
pub struct Desired {
    pub generation: u64,
    pub rect: Option<Rect>,
    /// A private session (`claim_gpu`): draw the whole image with this camera.
    pub private_camera: Option<Vec<Keyframe>>,
    /// In the standby pool: no VM; the GPU reset, scrubbed and ready.
    pub standby: bool,
    /// Warming before it joins the wall: run the VM and draw the whole image with the shared
    /// camera.
    pub warm: bool,
    /// The layout generation of `rect`, the frame it takes effect at, and the rectangle
    /// before; passed to the renderer, which switches at that frame.
    pub layout_generation: u64,
    pub rect_from_frame: i64,
    pub previous_rect: Option<Rect>,
    /// A phone: its rectangle of the phones' image is `rect`, and the take-over actions to
    /// carry out come with it.
    pub phone: Option<AssignPhone>,
}

/// The whole image, which a private session draws.
pub const FULL_IMAGE: Rect = Rect {
    x: 0.0,
    y: 0.0,
    w: 1.0,
    h: 1.0,
};

pub struct SlotCtx {
    pub id: String,
    pub sbdf: String,
    pub port: u16,
    /// The slot's own IPv6 address, with `ipv6_prefix`.
    pub ipv6: Option<std::net::Ipv6Addr>,
    /// The host port its renderer's TLS port is published on, with `tls_publish_base`.
    pub tls_port: Option<u16>,
    pub cfg: Arc<AgentCfg>,
    pub out: mpsc::UnboundedSender<AgentMsg>,
    /// Held while the slot has a VM, so two slots can never run on one GPU.
    pub gpu_lock: Arc<tokio::sync::Mutex<()>>,
    pub http: reqwest::Client,
}

struct Running {
    vm: Vm,
    generation: u64,
    started: Instant,
    posted: Option<RendererScene>,
    /// The budget posted since the last scene post (a scene post clears the renderer's).
    budget_posted: Option<BudgetBody>,
    /// The renderer's `boot_id` in the last `/health` read. A different one means the
    /// renderer restarted inside the VM and lost its scene.
    boot: Option<String>,
    /// A phone: the last take-over action carried out (its `seq`).
    actions_done: u64,
    /// A phone: reads of its Firecracker process for `vm_stats`.
    sampler: super::vmstats::Sampler,
}

enum Failure {
    /// The slot was unassigned; stop without reporting.
    Removed,
    /// `attach`: it failed before fcvm's restored record, where the GPU is reset and
    /// attached, or while the GPU was still held.
    Failed { error: String, attach: bool },
}

impl SlotCtx {
    fn vm_name(&self) -> String {
        format!("fleet-{}", self.id)
    }

    fn report(
        &self,
        phase: &str,
        generation: u64,
        timings: &BTreeMap<String, u64>,
        error: Option<String>,
        retry_in: Option<Duration>,
    ) {
        let _ = self.out.send(AgentMsg::Slot(SlotReport {
            id: self.id.clone(),
            phase: phase.into(),
            generation,
            vm: Some(self.vm_name()),
            frame_url: Some(self.frame_url()),
            timings: timings.clone(),
            error,
            retry_in_ms: retry_in.map(ms),
            ipv6: self.ipv6.map(|a| a.to_string()),
            ipv4: self.tls_port.and(self.cfg.public_ipv4.clone()),
            v4_port: self.cfg.public_ipv4.as_ref().and(self.tls_port),
            place: self.cfg.place.clone(),
            desktop_at: None,
            first_chunk_at: None,
        }));
    }

    /// The renderer's frame WebSocket as a browser opens it.
    fn frame_url(&self) -> String {
        match &self.cfg.frame_zone {
            // A routed slot is reached at its own address on 443; its published port is
            // the IPv4 path, which the coordinator names separately.
            Some(zone) => match self.tls_port.filter(|_| self.ipv6.is_none()) {
                Some(p) => format!("wss://{}.{zone}:{p}/frames", self.id),
                None => format!("wss://{}.{zone}/frames", self.id),
            },
            None => frame_url(&self.cfg.frame_host, self.port),
        }
    }

    /// Take the GPU out of rotation; the coordinator re-tiles around it, and replaces the host
    /// when the GPU is gone.
    async fn quarantine(&self, error: &str) {
        tracing::warn!(slot = %self.id, sbdf = %self.sbdf, %error, "quarantining the GPU");
        let _ = self.out.send(AgentMsg::Quarantine {
            slot: self.id.clone(),
            sbdf: self.sbdf.clone(),
            error: error.to_string(),
            report: Some(uuid::Uuid::new_v4().simple().to_string()),
            gone: left_the_link(&self.cfg.sysfs_root, &self.sbdf, self.cfg.gone_for).await,
        });
    }

    /// `<fcvm> gpu scrub <sbdf>`: Ok when it exits 0, else its last output lines.
    async fn scrub(&self) -> Result<(), String> {
        let run = tokio::process::Command::new(&self.cfg.fcvm)
            .args(["gpu", "scrub", &self.sbdf])
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output();
        let out = match tokio::time::timeout(self.cfg.scrub_timeout, run).await {
            Err(_) => return Err(format!("scrub of {} timed out", self.sbdf)),
            Ok(Err(e)) => return Err(format!("scrub of {} did not start: {e}", self.sbdf)),
            Ok(Ok(o)) => o,
        };
        let ok = out.status.success();
        let _ = self.out.send(AgentMsg::Scrub {
            slot: self.id.clone(),
            sbdf: self.sbdf.clone(),
            ok,
            error: (!ok).then(|| tail(&out.stderr)),
        });
        if ok {
            Ok(())
        } else {
            Err(format!(
                "scrub of {} failed ({}): {}",
                self.sbdf,
                out.status,
                tail(&out.stderr)
            ))
        }
    }

    fn health_url(&self, path: &str) -> String {
        format!("http://{}{path}", self.health_addr())
    }

    /// The host and port the renderer's `/health` is reached at.
    fn health_addr(&self) -> String {
        format!("{}:{}", self.cfg.health_host(), self.port)
    }

    async fn health(&self) -> Option<serde_json::Value> {
        self.health_within(HEALTH_TIMEOUT).await
    }

    async fn health_within(&self, timeout: Duration) -> Option<serde_json::Value> {
        let r = self
            .http
            .get(self.health_url("/health"))
            .timeout(timeout)
            .send()
            .await
            .ok()?;
        if !r.status().is_success() {
            return None;
        }
        r.json().await.ok()
    }

    async fn post_scene(&self, body: &RendererScene) -> Result<(), String> {
        let r = self
            .cfg
            .scene_token
            .authorize(self.http.post(self.health_url("/scene")))
            .timeout(Duration::from_secs(5))
            .json(body)
            .send()
            .await
            .map_err(|e| format!("POST /scene: {e}"))?;
        if !r.status().is_success() {
            return Err(format!("POST /scene answered {}", r.status()));
        }
        Ok(())
    }

    async fn post_budget(&self, body: &BudgetBody) -> Result<(), String> {
        let r = self
            .cfg
            .scene_token
            .authorize(self.http.post(self.health_url("/budget")))
            .timeout(Duration::from_secs(5))
            .json(body)
            .send()
            .await
            .map_err(|e| format!("POST /budget: {e}"))?;
        if !r.status().is_success() {
            return Err(format!("POST /budget answered {}", r.status()));
        }
        Ok(())
    }
}

/// Has the renderer drawn a frame since `baseline`, the frame counter in the `/health` reply
/// read just before the scene was posted? A reply with `ready: false` has not. A renderer
/// without a frame counter has drawn once its reply carries a scene time `t`.
pub fn has_frame(health: &serde_json::Value, baseline: Option<u64>) -> bool {
    has_frame_of(health, baseline, false)
}

/// `has_frame` for a renderer or, with `phone`, a phone streamer, whose frames are the app's
/// stamped scene (`phone.scene_frames`) and, while the phones are zoomed out or the phone is
/// taken over, its screen with the app's bars (`phone.screen_frames`). Either is the app: the
/// streamer sends nothing until the app renders on the VM's GPU, so a boot screen is never one.
pub fn has_frame_of(health: &serde_json::Value, baseline: Option<u64>, phone: bool) -> bool {
    if health.get("ready").and_then(|r| r.as_bool()) == Some(false) {
        return false;
    }
    match (frame_counter_of(health, phone), baseline) {
        (Some(f), Some(b)) => f > b,
        (Some(_), None) => false,
        (None, _) => health.get("t").is_some_and(|t| t.is_number()),
    }
}

fn frame_counter_of(health: &serde_json::Value, phone: bool) -> Option<u64> {
    if phone {
        let scene = health
            .pointer("/phone/scene_frames")
            .and_then(|f| f.as_u64());
        let screen = health
            .pointer("/phone/screen_frames")
            .and_then(|f| f.as_u64());
        match (scene, screen) {
            (None, None) => None,
            (a, b) => Some(a.unwrap_or(0) + b.unwrap_or(0)),
        }
    } else {
        health.get("frame").and_then(|f| f.as_u64())
    }
}

/// The body to post for what the slot should draw, marking the scene read: its tile of
/// the shared scene, or for a private session the whole image with that session's camera.
fn renderer_body(
    scene: &mut watch::Receiver<Option<SharedScene>>,
    want: &Desired,
) -> Option<RendererScene> {
    let s = scene.borrow_and_update();
    let s = s.as_ref()?;
    // A phone draws its rectangle of the phones' image, on the wall's clock, with Robot Park's
    // own camera: the shared keyframes are the wall's, in kilometres of its terrain, and frame no
    // part of the park in any unit (`a_phone_is_given_no_wall_camera`).
    if let Some(p) = &want.phone {
        return want.rect.map(|r| RendererScene {
            camera: Vec::new(),
            image_aspect: p.image_aspect,
            chrome: p.chrome.clone(),
            mirror_viewer: p.mirror_viewer.clone(),
            mirror_keys: s.mirror_keys.clone(),
            ..s.for_renderer(r)
        });
    }
    match &want.private_camera {
        Some(camera) => Some(RendererScene {
            camera: camera.clone(),
            ..s.for_renderer(FULL_IMAGE)
        }),
        None if want.rect.is_none() && want.warm => Some(s.for_renderer(FULL_IMAGE)),
        None => want.rect.map(|r| RendererScene {
            layout_generation: want.layout_generation,
            rect_from_frame: want.rect_from_frame,
            previous_rect: want.previous_rect,
            ..s.for_renderer(r)
        }),
    }
}

/// The agent's `AgentCfg::gone_for`. A GPU that is being reset reads all ones too, for up to
/// the second PCI Express gives it to come back.
pub const GONE_FOR: Duration = Duration::from_secs(5);

/// Whether the GPU has left the PCIe link: its config space reads all ones for `gone_for`. No
/// answer from sysfs is no evidence. BOOT_0 would not do: a GPU in low power reads all ones
/// there and still answers in its config space.
async fn left_the_link(sysfs: &std::path::Path, sbdf: &str, gone_for: Duration) -> bool {
    let config = sysfs.join("bus/pci/devices").join(sbdf).join("config");
    let until = tokio::time::Instant::now() + gone_for;
    loop {
        let config = config.clone();
        let ids = tokio::task::spawn_blocking(move || {
            let mut ids = [0u8; 4];
            std::io::Read::read_exact(&mut std::fs::File::open(config)?, &mut ids)?;
            std::io::Result::Ok(ids)
        });
        if !matches!(ids.await, Ok(Ok([0xff, 0xff, 0xff, 0xff]))) {
            return false;
        }
        if tokio::time::Instant::now() >= until {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// The last lines of a process's output, for an error message.
/// Does a relaunch failure blame the GPU? Its reason names the GPU's address (it is still
/// held, it did not come back), or one of fcvm's error lines does. fcvm's other lines name
/// the GPU on every run (the device it attaches), so they say nothing about the failure.
pub fn names_gpu(error: &str, sbdf: &str) -> bool {
    let (why, said) = error.split_once("; fcvm said: ").unwrap_or((error, ""));
    why.contains(sbdf)
        || said
            .lines()
            .filter(|l| l.contains(" ERROR ") || l.contains("Error:"))
            .any(|l| l.contains(sbdf))
}

fn tail(b: &[u8]) -> String {
    let s = String::from_utf8_lossy(b);
    let lines: Vec<&str> = s.lines().rev().take(5).collect();
    lines.into_iter().rev().collect::<Vec<_>>().join(" | ")
}

/// Resolves when the slot's desired-state sender is dropped (the slot was unassigned).
async fn removed(desired: &mut watch::Receiver<Desired>) {
    while desired.changed().await.is_ok() {}
}

struct Backoff {
    next: Duration,
    min: Duration,
    max: Duration,
}

impl Backoff {
    fn take(&mut self) -> Duration {
        let d = self.next;
        self.next = (self.next * 2).min(self.max);
        d
    }
    fn reset(&mut self) {
        self.next = self.min;
    }
}

/// How long one `/health` request to a renderer may take.
const HEALTH_TIMEOUT: Duration = Duration::from_secs(2);

/// How a starting VM's renderer is probed (see [`super::probe`]): every 100 ms, with 100 ms
/// for a connect in the first second, under the kernel's 1 s SYN retransmit, so no lost
/// connect completes on a retransmit there. An attempt that connected has [`HEALTH_TIMEOUT`]
/// for its answer, as before, and no other starts while it waits. Where the port is a host
/// forwarder's, the connect completes at once whatever the guest does, and the wait is the
/// one-at-a-time wait it was.
pub(crate) const START_PACE: super::probe::Pace = super::probe::Pace {
    every: Duration::from_millis(100),
    fast_connect: Duration::from_millis(100),
    answer: HEALTH_TIMEOUT,
};

pub async fn supervise(
    ctx: SlotCtx,
    mut desired: watch::Receiver<Desired>,
    mut scene: watch::Receiver<Option<SharedScene>>,
    mut budget: watch::Receiver<Option<BudgetPlan>>,
) {
    let _gpu = ctx.gpu_lock.clone().lock_owned().await;
    let mut running: Option<Running> = None;
    let mut backoff = Backoff {
        next: ctx.cfg.backoff_min,
        min: ctx.cfg.backoff_min,
        max: ctx.cfg.backoff_max,
    };
    let mut retry_after: Option<Duration> = None;
    let mut health_tick = tokio::time::interval(ctx.cfg.health_interval);
    health_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Relaunches that failed in a row, and whether the GPU is out of rotation.
    let mut fails: u32 = 0;
    let mut quarantined = false;
    let mut ready: Option<u64> = None;
    loop {
        let want = desired.borrow_and_update().clone();
        if quarantined {
            // Nothing runs on it again; the coordinator drops the slot.
            removed(&mut desired).await;
            break;
        }
        if want.standby {
            if let Some(mut r) = running.take() {
                ctx.report("stopping", want.generation, &BTreeMap::new(), None, None);
                r.vm.stop(ctx.cfg.stop_grace).await;
            }
            if ready != Some(want.generation) {
                let readied = match wait_gpu_free(&ctx).await {
                    Err(e) => Err(e),
                    Ok(()) if ctx.cfg.scrub => ctx.scrub().await,
                    Ok(()) => Ok(()),
                };
                if let Err(e) = readied {
                    ctx.report(
                        "failed",
                        want.generation,
                        &BTreeMap::new(),
                        Some(e.clone()),
                        None,
                    );
                    ctx.quarantine(&e).await;
                    quarantined = true;
                    continue;
                }
                ctx.report("standby", want.generation, &BTreeMap::new(), None, None);
                ready = Some(want.generation);
            }
            if desired.changed().await.is_err() {
                break;
            }
            continue;
        }
        ready = None;
        let behind = running
            .as_ref()
            .is_none_or(|r| r.generation < want.generation);
        if behind {
            if let Some(delay) = retry_after.take() {
                tokio::select! {
                    _ = tokio::time::sleep(delay) => {}
                    _ = removed(&mut desired) => break,
                }
            }
            match relaunch(
                &ctx,
                &mut running,
                want.generation,
                &mut desired,
                &mut scene,
            )
            .await
            {
                // Holds a test between the `running` report and the next pass, the window
                // where a rect change used to be read and dropped.
                Ok(()) => {
                    fails = 0;
                    failpoint::hit_async("fleet.agent.slot_running").await
                }
                Err(Failure::Removed) => break,
                Err(Failure::Failed { error: e, attach }) => {
                    tracing::warn!(slot = %ctx.id, generation = want.generation, error = %e, attach, "relaunch failed");
                    if attach {
                        fails += 1;
                    }
                    // A failure that names the GPU, or attaches failing several times in a
                    // row, takes it out.
                    if names_gpu(&e, &ctx.sbdf) || fails >= ctx.cfg.quarantine_after {
                        ctx.report(
                            "failed",
                            want.generation,
                            &BTreeMap::new(),
                            Some(e.clone()),
                            None,
                        );
                        ctx.quarantine(&e).await;
                        quarantined = true;
                        continue;
                    }
                    let delay = backoff.take();
                    ctx.report(
                        "failed",
                        want.generation,
                        &BTreeMap::new(),
                        Some(e),
                        Some(delay),
                    );
                    retry_after = Some(delay);
                }
            }
            continue;
        }
        let r = running.as_mut().expect("not behind, so a VM runs");
        // A rect or scene that changed while the relaunch ran (its notification already
        // consumed above), or a post that failed, is posted here.
        post_if_changed(&ctx, r, &desired, &mut scene, &mut budget).await;
        tokio::select! {
            changed = desired.changed() => {
                if changed.is_err() {
                    break;
                }
                post_if_changed(&ctx, r, &desired, &mut scene, &mut budget).await;
            }
            changed = scene.changed() => {
                if changed.is_err() {
                    break;
                }
                post_if_changed(&ctx, r, &desired, &mut scene, &mut budget).await;
            }
            changed = budget.changed() => {
                if changed.is_err() {
                    break;
                }
                post_if_changed(&ctx, r, &desired, &mut scene, &mut budget).await;
            }
            status = r.vm.exited() => {
                let ran = r.started.elapsed();
                let error = format!("fcvm exited ({status}) after {} s: {}", ran.as_secs(), r.vm.tail());
                tracing::warn!(slot = %ctx.id, %error, "VM died");
                if ran >= ctx.cfg.stable_after {
                    backoff.reset();
                }
                let delay = backoff.take();
                ctx.report("failed", r.generation, &BTreeMap::new(), Some(error), Some(delay));
                retry_after = Some(delay);
                // With no VM the next pass relaunches at the desired generation.
                running = None;
            }
            _ = health_tick.tick() => {
                if let Some(h) = ctx.health().await {
                    let boot = boot_id(&h);
                    if boot != r.boot {
                        tracing::info!(slot = %ctx.id, ?boot, "the renderer restarted; posting its scene again");
                        r.boot = boot;
                        r.posted = None;
                        r.budget_posted = None;
                        post_if_changed(&ctx, r, &desired, &mut scene, &mut budget).await;
                    }
                    let mut report = HealthReport::from_renderer(&ctx.id, &h);
                    if desired.borrow().phone.is_some() {
                        report.vm_stats = r.sampler.poll(r.vm.pid);
                    }
                    let _ = ctx.out.send(AgentMsg::Health(report));
                }
            }
        }
    }
    if let Some(mut r) = running.take() {
        r.vm.stop(ctx.cfg.stop_grace).await;
    }
}

async fn post_if_changed(
    ctx: &SlotCtx,
    r: &mut Running,
    desired: &watch::Receiver<Desired>,
    scene: &mut watch::Receiver<Option<SharedScene>>,
    budget: &mut watch::Receiver<Option<BudgetPlan>>,
) {
    let want = desired.borrow().clone();
    if let Some(p) = &want.phone {
        run_phone_actions(ctx, r, p).await;
    }
    let body = renderer_body(scene, &want);
    if let Some(body) = body.filter(|b| Some(b) != r.posted.as_ref()) {
        match ctx.post_scene(&body).await {
            Ok(()) => {
                r.posted = Some(body);
                r.budget_posted = None;
            }
            Err(e) => tracing::warn!(slot = %ctx.id, error = %e, "scene not posted"),
        }
    }
    // The grid budget is for wall tiles; a renderer drawing the whole image (a claimed
    // GPU) chooses its own.
    if r.posted.is_none()
        || want.rect.is_none()
        || want.private_camera.is_some()
        || want.phone.is_some()
    {
        return;
    }
    // This tile's body: the grid's budget, with its every-pixel grant.
    let Some(b) = budget
        .borrow_and_update()
        .as_ref()
        .map(|p| p.for_tile(&ctx.id, r.boot.as_deref()))
    else {
        return;
    };
    if r.budget_posted == Some(b) {
        return;
    }
    match ctx.post_budget(&b).await {
        Ok(()) => r.budget_posted = Some(b),
        Err(e) => tracing::warn!(slot = %ctx.id, error = %e, "budget not posted"),
    }
}

/// Carry out the phone's take-over actions of this launch not yet carried out, oldest first,
/// each once. A failed one is logged and not tried again. A tap reached after the batch has run
/// for `TAP_KEEP_MS` (behind a slow action) is dropped, as the coordinator drops one it kept
/// that long: it would land on a screen the viewer no longer sees.
async fn run_phone_actions(ctx: &SlotCtx, r: &mut Running, p: &AssignPhone) {
    let batch = Instant::now();
    let tap_keep = Duration::from_millis(fleet_core::phone::TAP_KEEP_MS);
    for a in &p.actions {
        if a.seq <= r.actions_done || a.generation != r.generation {
            continue;
        }
        r.actions_done = a.seq;
        if a.action == fleet_core::phone::PhoneAction::Tap && batch.elapsed() >= tap_keep {
            tracing::debug!(slot = %ctx.id, seq = a.seq, "a tap waited past its time behind slower actions; dropped");
            continue;
        }
        let Some(argv) = super::vm::phone_action_argv(r.vm.pid, a.action, a.point) else {
            continue;
        };
        let run = tokio::process::Command::new(&ctx.cfg.fcvm)
            .args(&argv)
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output();
        match tokio::time::timeout(PHONE_ACTION_TIMEOUT, run).await {
            // taps come up to five a second: their successes are not worth a line each
            Ok(Ok(o)) if o.status.success() && a.action == fleet_core::phone::PhoneAction::Tap => {
                tracing::debug!(slot = %ctx.id, seq = a.seq, out = %tail(&o.stdout), "phone tap done")
            }
            Ok(Ok(o)) if o.status.success() => {
                // the action's own line: open_browser's says how long the browser took to show
                tracing::info!(slot = %ctx.id, action = a.action.as_str(), seq = a.seq, out = %tail(&o.stdout), "phone action done")
            }
            Ok(Ok(o)) => {
                tracing::warn!(slot = %ctx.id, action = a.action.as_str(), status = %o.status, out = %tail(&o.stderr), "phone action failed")
            }
            Ok(Err(e)) => {
                tracing::warn!(slot = %ctx.id, action = a.action.as_str(), error = %e, "phone action did not start")
            }
            Err(_) => {
                tracing::warn!(slot = %ctx.id, action = a.action.as_str(), "phone action timed out")
            }
        }
    }
}

/// How long one take-over action may run in the phone (`restart_app` waits for the app).
const PHONE_ACTION_TIMEOUT: Duration = Duration::from_secs(20);

fn ms(d: Duration) -> u64 {
    d.as_millis() as u64
}

async fn wait_gpu_free(ctx: &SlotCtx) -> Result<(), String> {
    let Some(node) = vfio_node(&ctx.cfg.sysfs_root, &ctx.sbdf) else {
        return Ok(());
    };
    let deadline = Instant::now() + ctx.cfg.gpu_free_timeout;
    loop {
        let n = node.clone();
        let held = tokio::task::spawn_blocking(move || holders(&n))
            .await
            .unwrap_or_default();
        if held.is_empty() {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "GPU {} ({}) is still held by pid {:?} after {:?}",
                ctx.sbdf,
                node.display(),
                held,
                ctx.cfg.gpu_free_timeout
            ));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn relaunch(
    ctx: &SlotCtx,
    running: &mut Option<Running>,
    generation: u64,
    desired: &mut watch::Receiver<Desired>,
    scene: &mut watch::Receiver<Option<SharedScene>>,
) -> Result<(), Failure> {
    let t0 = Instant::now();
    let mut timings = BTreeMap::new();
    if let Some(mut old) = running.take() {
        ctx.report("stopping", generation, &timings, None, None);
        old.vm.stop(ctx.cfg.stop_grace).await;
    }
    wait_gpu_free(ctx).await.map_err(|error| Failure::Failed {
        error,
        attach: true,
    })?;
    timings.insert("teardown_ms".to_string(), ms(t0.elapsed()));

    ctx.report("restoring", generation, &timings, None, None);
    let phone = desired.borrow().phone.is_some();
    let spec = match (&ctx.cfg.phone, phone) {
        (Some(p), true) => match &p.snapshot {
            Some(tag) => VmSpec::for_phone_clone(
                ctx.cfg.fcvm.clone(),
                ctx.vm_name(),
                ctx.sbdf.clone(),
                &ctx.cfg.publish_ip,
                ctx.port,
                ctx.tls_port,
                ctx.cfg.ipv6_prefix.as_ref().zip(ctx.ipv6),
                &ctx.cfg.extra_args,
                tag,
            ),
            None => VmSpec::for_phone(
                ctx.cfg.fcvm.clone(),
                ctx.vm_name(),
                ctx.sbdf.clone(),
                &ctx.cfg.publish_ip,
                ctx.port,
                ctx.tls_port,
                ctx.cfg.ipv6_prefix.as_ref().zip(ctx.ipv6),
                &ctx.cfg.extra_args,
                p,
            ),
        },
        (None, true) => {
            return Err(Failure::Failed {
                error: "assigned a phone, but this agent runs none (--phones)".into(),
                attach: false,
            })
        }
        (_, false) => VmSpec::for_slot(
            ctx.cfg.fcvm.clone(),
            ctx.vm_name(),
            ctx.sbdf.clone(),
            &ctx.cfg.publish_ip,
            ctx.port,
            ctx.tls_port,
            ctx.cfg.ipv6_prefix.as_ref().zip(ctx.ipv6),
            &ctx.cfg.extra_args,
            ctx.cfg.image.clone(),
        ),
    };
    let mut vm = Vm::spawn(&spec, &ctx.id).map_err(|e| Failure::Failed {
        error: format!("{e:#}"),
        attach: false,
    })?;
    let spawned = Instant::now();
    let mut restored = vm.restored_watch();
    let deadline = tokio::time::sleep(ctx.cfg.start_timeout);
    tokio::pin!(deadline);
    let mut probes = super::probe::Probes::new(START_PACE, |budget, connected| async move {
        if !super::probe::reach(ctx.health_addr(), budget, &connected).await {
            return None;
        }
        ctx.health_within(budget.answer).await
    });
    let mut starting_at: Option<Instant> = None;
    let mut health_at: Option<Instant> = None;
    let mut baseline: Option<u64> = None;
    let mut posted: Option<RendererScene> = None;
    let mut boot: Option<String> = None;
    let fail = |vm: &Vm, why: String, attach: bool| Failure::Failed {
        error: format!("{why}; fcvm said: {}", vm.tail()),
        attach,
    };

    let first_frame = loop {
        tokio::select! {
            r = wait_restored(&mut restored), if starting_at.is_none() => {
                timings.insert("restore_ms".into(), ms(r.at - spawned));
                if let Some(a) = r.ack_ms { timings.insert("ack_ms".into(), a); }
                if let Some(g) = r.gpu_ms { timings.insert("gpu_ms".into(), g); }
                starting_at = Some(r.at);
                ctx.report("starting", generation, &timings, None, None);
            }
            status = vm.exited() => {
                let e = fail(&vm, format!("fcvm exited ({status}) before the renderer's first frame"), starting_at.is_none());
                return Err(e);
            }
            h = probes.next() => {
                let Some(h) = h else { continue };
                // A renderer that restarted after the scene was posted lost it: post it
                // again and count frames from there.
                let b = boot_id(&h);
                if posted.is_some() && b != boot {
                    posted = None;
                    baseline = None;
                }
                boot = b;
                if let Some(e) = h.get("error").and_then(|e| e.as_str()) {
                    let e = fail(&vm, format!("the renderer failed: {e}"), false);
                    vm.stop(ctx.cfg.stop_grace).await;
                    return Err(e);
                }
                if health_at.is_none() {
                    let now = Instant::now();
                    health_at = Some(now);
                    // Without a restore record (an fcvm path that prints none), the
                    // renderer answering is where `starting` begins.
                    let from = *starting_at.get_or_insert_with(|| {
                        ctx.report("starting", generation, &timings, None, None);
                        now
                    });
                    timings.insert("container_ms".into(), ms(now - from));
                }
                let want = desired.borrow().clone();
                let want = renderer_body(scene, &want);
                if let Some(body) = want.filter(|w| Some(w) != posted.as_ref()) {
                    if let Err(e) = ctx.post_scene(&body).await {
                        tracing::debug!(slot = %ctx.id, error = %e, "scene not posted yet");
                        continue;
                    }
                    posted = Some(body);
                    // Frames counted from here were drawn with this scene. An answer sent
                    // before the post describes the renderer without it.
                    baseline = frame_counter_of(&h, phone);
                    probes.forget_in_flight();
                    continue;
                }
                if baseline.is_none() {
                    baseline = frame_counter_of(&h, phone);
                    if baseline.is_some() {
                        continue;
                    }
                }
                if has_frame_of(&h, baseline, phone) {
                    let startup = |k: &str| h.pointer(&format!("/startup_ms/{k}")).and_then(|v| v.as_f64()).filter(|v| *v >= 0.0);
                    if let Some(v) = startup("gpu_ready") {
                        timings.insert("renderer_gpu_ready_ms".into(), v as u64);
                    }
                    if let Some(v) = startup("first_frame_drawn") {
                        timings.insert("renderer_first_frame_ms".into(), v as u64);
                    }
                    break Instant::now();
                }
            }
            _ = &mut deadline => {
                let e = fail(&vm, format!("no first frame {} s after fcvm started", ctx.cfg.start_timeout.as_secs()), starting_at.is_none());
                vm.stop(ctx.cfg.stop_grace).await;
                return Err(e);
            }
            _ = removed(desired) => {
                vm.stop(ctx.cfg.stop_grace).await;
                return Err(Failure::Removed);
            }
        }
    };
    let health_at = health_at.expect("a frame was read from /health");
    timings.insert("first_frame_ms".into(), ms(first_frame - health_at));
    timings.insert("total_ms".into(), ms(t0.elapsed()));
    ctx.report("running", generation, &timings, None, None);
    if phone {
        // Robot Park's info tab shows where it runs; a phone restored from the warm snapshot
        // has only the snapshot's empty place. Its failure costs the tab a card, nothing more.
        let argv = super::vm::phone_place_argv(
            vm.pid,
            &ctx.vm_name(),
            &ctx.id,
            ctx.cfg.place.as_deref(),
            timings.get("total_ms").copied(),
        );
        let (fcvm, id) = (ctx.cfg.fcvm.clone(), ctx.id.clone());
        tokio::spawn(async move {
            let run = tokio::process::Command::new(&fcvm)
                .args(&argv)
                .stdin(std::process::Stdio::null())
                .kill_on_drop(true)
                .output();
            match tokio::time::timeout(PHONE_ACTION_TIMEOUT, run).await {
                Ok(Ok(o)) if o.status.success() => {
                    tracing::debug!(slot = %id, "the phone was told its place")
                }
                Ok(Ok(o)) => {
                    tracing::warn!(slot = %id, status = %o.status, out = %tail(&o.stderr), "the phone was not told its place")
                }
                Ok(Err(e)) => {
                    tracing::warn!(slot = %id, error = %e, "the phone was not told its place")
                }
                Err(_) => tracing::warn!(slot = %id, "telling the phone its place timed out"),
            }
        });
    }
    *running = Some(Running {
        vm,
        generation,
        started: spawned,
        posted,
        budget_posted: None,
        boot,
        actions_done: 0,
        sampler: Default::default(),
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A GPU is gone when its config space reads all ones for the whole of `GONE_FOR`, and
    /// only then: not when it answers, not when it comes back from a reset meanwhile, and not
    /// when nothing can be read, which is no evidence.
    #[tokio::test(start_paused = true)]
    async fn only_a_config_space_that_stays_all_ones_is_a_gone_gpu() {
        let root = tempfile::tempdir().unwrap();
        let sbdf = "0000:05:00.0";
        let dev = root.path().join("bus/pci/devices").join(sbdf);
        std::fs::create_dir_all(&dev).unwrap();
        let config = dev.join("config");
        let gone = || left_the_link(root.path(), sbdf, GONE_FOR);

        assert!(!gone().await, "there is no config to read");
        std::fs::write(&config, []).unwrap();
        assert!(!gone().await, "an empty read");
        std::fs::write(&config, [0xde, 0x10, 0xb8, 0x1e]).unwrap();
        assert!(!gone().await, "the GPU answers");
        std::fs::write(&config, [0xff; 64]).unwrap();
        let t0 = tokio::time::Instant::now();
        assert!(gone().await);
        assert!(t0.elapsed() >= GONE_FOR);
        let back = async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            std::fs::write(&config, [0xde, 0x10, 0xb8, 0x1e]).unwrap();
        };
        let (was_gone, ()) = tokio::join!(gone(), back);
        assert!(!was_gone, "it was only being reset");
    }

    /// A phone is given no camera: the shared scene's keyframes are the wall director's, in
    /// kilometres of the wall's terrain (eye at z = -60 to -140 looking further down -z), and
    /// Robot Park would read them as metres of its park, whose robots walk between z = -46 and
    /// 16, so every phone showed lawn and trees and no robot. Kilometres converted to metres
    /// put the eye 100 km from the park, past its 900 m far plane, so no conversion frames the
    /// robots either. With no keyframes Robot Park uses its own camera over the park
    /// (PROTOCOL.md "Phone app", `camera`). A wall tile keeps the shared camera.
    #[test]
    fn a_phone_is_given_no_wall_camera() {
        let shared: SharedScene = serde_json::from_value(serde_json::json!({
            "epoch_unix_ms": 1761100000000u64, "image_aspect": 3.375,
            "camera": [{"t": 0.0, "pos": [-47.0, 2.6, -101.0], "look": [-56.0, 2.75, -114.75], "fov_deg": 55.0}],
            "time_of_day": 0.3, "words": [{"text": "HELLO", "t": 1.0}], "lights": []
        }))
        .unwrap();
        let (_tx, mut rx) = watch::channel(Some(shared.clone()));
        let rect = Rect {
            x: 5.0 / 6.0,
            y: 0.0,
            w: 1.0 / 6.0,
            h: 1.0,
        };
        let wall = Desired {
            generation: 1,
            rect: Some(rect),
            private_camera: None,
            standby: false,
            warm: false,
            layout_generation: 0,
            rect_from_frame: 0,
            previous_rect: None,
            phone: None,
        };
        let phone = Desired {
            phone: Some(AssignPhone {
                image_aspect: 3.375,
                actions: Vec::new(),
                chrome: Vec::new(),
                mirror_viewer: None,
            }),
            ..wall.clone()
        };
        let p = renderer_body(&mut rx, &phone).unwrap();
        assert!(
            p.camera.is_empty(),
            "a phone was given the wall's camera: {:?}",
            p.camera
        );
        assert_eq!(p.words, shared.words, "a phone keeps the scene's words");
        assert_eq!(renderer_body(&mut rx, &wall).unwrap().camera, shared.camera);
    }

    #[test]
    fn only_an_error_line_or_the_reason_blames_the_gpu() {
        let info = "fcvm exited (exit status: 1) before the renderer's first frame; fcvm said: \
            2026-10-23T09:49:15Z  INFO fcvm::commands::podman: attaching GPU 0000:e8:00.0\n\
            2026-10-23T09:49:15Z ERROR fcvm: Error: Bridged/routed networking requires root";
        assert!(
            !names_gpu(info, "0000:e8:00.0"),
            "a config error is not the GPU's"
        );
        let gpu = "fcvm exited; fcvm said: 2026-10-23T09:49:15Z ERROR fcvm: Error: GPU 0000:e8:00.0 did not come back from its reset";
        assert!(names_gpu(gpu, "0000:e8:00.0"));
        assert!(names_gpu(
            "GPU 0000:e8:00.0 (/dev/vfio/88) is still held by pid [7]",
            "0000:e8:00.0"
        ));
    }

    #[test]
    fn frame_url_brackets_ipv6_literals() {
        assert_eq!(frame_url("gpu-host", 20001), "ws://gpu-host:20001/frames");
        assert_eq!(
            frame_url("2001:db8::1", 20001),
            "ws://[2001:db8::1]:20001/frames"
        );
        assert_eq!(
            frame_url("[2001:db8::1]", 443),
            "ws://[2001:db8::1]:443/frames"
        );
    }

    #[test]
    fn a_frame_is_a_counter_past_the_baseline_or_a_scene_time() {
        use serde_json::json;
        // The fleet renderer: a frame counter that moved past the baseline, and ready.
        assert!(has_frame(
            &json!({"t": 1.0, "frame": 8, "ready": true}),
            Some(7)
        ));
        assert!(!has_frame(
            &json!({"t": 1.0, "frame": 7, "ready": true}),
            Some(7)
        ));
        assert!(!has_frame(
            &json!({"t": 0.0, "frame": 9, "ready": false}),
            Some(7)
        ));
        assert!(!has_frame(&json!({"t": 1.0, "frame": 9}), None));
        // A renderer without a counter: a scene time is a frame.
        assert!(has_frame(&json!({"fps": 30, "t": 12.5}), None));
        assert!(!has_frame(&json!({"fps": 0, "t": null}), None));
        assert!(!has_frame(&json!({"fps": 0}), None));
    }

    #[test]
    fn a_phone_zoomed_out_at_its_start_has_a_frame_from_its_screen() {
        use serde_json::json;
        // Zoomed out, the app shows its bars over the stamp: only screen frames move.
        let h = json!({"ready": true, "t": 3.0, "frame": 90, "phone": {"scene_frames": 0, "screen_frames": 12}});
        assert!(has_frame_of(&h, Some(0), true));
        let h = json!({"ready": true, "phone": {"scene_frames": 4, "screen_frames": 0}});
        assert!(has_frame_of(&h, Some(0), true));
        let h = json!({"ready": true, "phone": {"scene_frames": 0, "screen_frames": 0}});
        assert!(!has_frame_of(&h, Some(0), true));
        let h = json!({"ready": false, "phone": {"scene_frames": 0, "screen_frames": 12}});
        assert!(!has_frame_of(&h, Some(0), true));
    }

    #[test]
    fn backoff_doubles_to_the_cap_and_resets() {
        let mut b = Backoff {
            next: Duration::from_secs(1),
            min: Duration::from_secs(1),
            max: Duration::from_secs(30),
        };
        let got: Vec<u64> = (0..7).map(|_| b.take().as_secs()).collect();
        assert_eq!(got, vec![1, 2, 4, 8, 16, 30, 30]);
        b.reset();
        assert_eq!(b.take().as_secs(), 1);
    }
}
