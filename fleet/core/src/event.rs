//! Events (the only inputs to [`crate::apply`]) and the intents viewers send.

use crate::protocol::{AgentMsg, SlotReport};
use crate::scene::{MAX_COORD, MAX_WORD_CHARS};
use crate::state::TextCheck;
use serde::{Deserialize, Serialize};

/// Every state change is one of these. `at` is Unix milliseconds, stamped by the
/// coordinator when it accepts the event; `apply` reads no clock.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    /// A viewer's intent. `client` is the address the per-client limits are keyed by
    /// (the viewer id when absent). `check` is the text check's verdict for a `word`, made
    /// before the event was submitted; a `word` without one is refused. `secret` is a value
    /// the coordinator draws for an intent that needs one (a claim's session token).
    Intent {
        at: u64,
        viewer: String,
        #[serde(default)]
        client: Option<String>,
        id: String,
        name: String,
        #[serde(default)]
        args: serde_json::Value,
        #[serde(default)]
        check: Option<TextCheck>,
        #[serde(default)]
        secret: Option<String>,
    },
    /// A viewer connected. `returning`: the page had connected before (it presented a
    /// seat ticket, or said it is reconnecting), so this is not an arrival.
    ViewerJoined {
        at: u64,
        viewer: String,
        #[serde(default)]
        client: Option<String>,
        #[serde(default)]
        returning: bool,
    },
    ViewerLeft {
        at: u64,
        viewer: String,
    },
    /// Once a second; drives the race schedule, the director and claim expiry.
    Tick {
        at: u64,
    },
    /// A message from the agent on `host`.
    Agent {
        at: u64,
        host: String,
        msg: AgentMsg,
    },
    /// The agent on `host` disconnected or exited.
    AgentGone {
        at: u64,
        host: String,
    },
    /// The EC2 driver's report about one EC2 tile.
    Ec2 {
        at: u64,
        report: SlotReport,
    },
    /// The Lambda driver's report about one Lambda tile (`lam-<n>`). `vm` names the
    /// execution environment the tile runs in (none while it has none).
    Lambda {
        at: u64,
        report: SlotReport,
    },
    /// A coordinator component degraded (`reason`) or recovered (`None`).
    Degraded {
        at: u64,
        component: String,
        #[serde(default)]
        reason: Option<String>,
    },
    /// An operator returns a quarantined GPU to rotation.
    ReleaseQuarantine {
        at: u64,
        host: String,
        sbdf: String,
    },
    /// A viewer's page reported whether it is visible, and whether it shows Starts mode.
    Visibility {
        at: u64,
        viewer: String,
        visible: bool,
        #[serde(default)]
        starts: bool,
    },
    /// An EC2 tile's renderer health, read by the coordinator.
    Ec2Health {
        at: u64,
        report: crate::protocol::HealthReport,
    },
    /// A Lambda tile's renderer health, read by the coordinator over the tile's tunnel.
    LambdaHealth {
        at: u64,
        report: crate::protocol::HealthReport,
    },
    /// The GPU hosts' instances, listed while the fleet wakes.
    ScaleInstances {
        at: u64,
        instances: Vec<ScaleInstance>,
    },
    /// The spend meter's burn rate: USD per hour of the `instances` the fleet runs, each
    /// priced at its market's price (`crate::spend`).
    Burn {
        at: u64,
        usd_per_hour: f64,
        instances: u32,
        /// The same rate split by backing (`hosts`, `ec2`, `lambda`), when the meter splits
        /// it; the parts add up to `usd_per_hour`.
        #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
        by_backing: std::collections::BTreeMap<String, f64>,
    },
    /// UTC epoch day requested by the production budget drill, or `None` to restore the configured ceiling.
    BudgetDrill {
        at: u64,
        day: Option<u64>,
    },
    /// The GPU hosts the launcher keeps for the awake capacity (`--host-template`), by
    /// instance id (an agent's host name), when every region is listed and holds that many
    /// pending or running hosts; `None` while any region is unlisted or short, or when the
    /// coordinator launches no hosts.
    HostsExpected {
        at: u64,
        hosts: Option<Vec<String>>,
    },
    /// EC2 launched the host `id` (`Fleet::host_launches`); `class` is its `Purpose` tag.
    HostLaunched {
        at: u64,
        id: String,
        class: String,
        region: String,
        on_demand: bool,
        zone: Option<String>,
    },
    /// No host of `class` (its `Purpose` tag) is left in `region`, which no host group of the
    /// coordinator launches in any more (`Fleet::host_regions`).
    HostsRetired {
        at: u64,
        class: String,
        region: String,
    },
    /// EC2 refused the Starts host's last launch for want of capacity or for its price alone, with
    /// these codes; none: that is no longer so (`Fleet::starts_shortage`).
    StartsShortage {
        at: u64,
        codes: Vec<String>,
    },
    /// How far EC2 has got with the Starts host; none: there is none on its way
    /// (`Fleet::starts_boot`).
    StartsBoot {
        at: u64,
        step: Option<crate::state::StartsStep>,
        /// The instance that step is about.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        instance: Option<String>,
    },
    /// A launch's or an aggregator's DNS names were minted; the coordinator's subzone
    /// answers them from the state this event is applied to.
    Published {
        at: u64,
        /// The slot or tile id (`slot-<n>`, `ec2-<n>`, `lam-<n>`).
        slot: String,
        names: crate::state::Published,
    },
}

/// One GPU host instance.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScaleInstance {
    pub id: String,
    /// Its lifecycle state: `Pending`, `InService` (EC2 `running`), `Terminating`, ...
    pub lifecycle: String,
}

impl Event {
    pub fn at(&self) -> u64 {
        match self {
            Event::Intent { at, .. }
            | Event::ViewerJoined { at, .. }
            | Event::ViewerLeft { at, .. }
            | Event::Tick { at }
            | Event::Agent { at, .. }
            | Event::AgentGone { at, .. }
            | Event::Ec2 { at, .. }
            | Event::Lambda { at, .. }
            | Event::Degraded { at, .. }
            | Event::ReleaseQuarantine { at, .. }
            | Event::Visibility { at, .. }
            | Event::Ec2Health { at, .. }
            | Event::LambdaHealth { at, .. }
            | Event::ScaleInstances { at, .. }
            | Event::Burn { at, .. }
            | Event::BudgetDrill { at, .. }
            | Event::HostsExpected { at, .. }
            | Event::HostLaunched { at, .. }
            | Event::HostsRetired { at, .. }
            | Event::StartsShortage { at, .. }
            | Event::StartsBoot { at, .. }
            | Event::Published { at, .. } => *at,
        }
    }
}

/// A parsed intent.
#[derive(Debug, Clone, PartialEq)]
pub enum Intent {
    Relaunch {
        tile: String,
    },
    /// Start a race now, outside the global cooldown.
    RestartNow,
    /// A vote for the next hold of the directed camera.
    Nudge {
        target: String,
    },
    Word {
        text: String,
        text_style: crate::scene::TextStyle,
    },
    Light {
        pos: [f64; 3],
        color: [f64; 3],
    },
    /// Take a standby GPU for a private session.
    ClaimGpu,
    /// End the viewer's claim; `claim`, when given, must name it.
    ReleaseGpu {
        claim: Option<String>,
    },
    /// Take back a claim a coordinator restart carried over: `token` is the claim's session
    /// token, which only the claiming page was given.
    ResumeClaim {
        token: String,
    },
    /// Turn and move the private session's camera.
    ClaimCamera {
        yaw_deg: f64,
        pitch_deg: f64,
        dive: f64,
    },
    /// Fly the private session's camera on its autopilot (`on`), or stop it where it is.
    ClaimAutopilot {
        on: bool,
    },
    /// Borrow a phone (phones mode): `phone` names one (`phone-2`), or none takes any free one.
    ClaimPhone {
        phone: Option<String>,
    },
    /// Give the viewer's phone back; `claim`, when given, must name its session.
    ReleasePhone {
        claim: Option<String>,
    },
    /// Zoom every viewer's phones out (each phone shows its app's bars) or back in.
    PhonesZoom {
        out: bool,
    },
    /// One of the fixed take-over actions, on the viewer's borrowed phone; `point` for a tap
    /// and only for one.
    PhoneAction {
        claim: Option<String>,
        action: crate::phone::PhoneAction,
        point: Option<crate::phone::TapPoint>,
    },
    /// Restore a Windows sandbox from its host's gold snapshot (`slot`), or every sandbox.
    WindowsReset {
        slot: Option<String>,
    },
    /// Borrow a Windows sandbox: `slot` names one (`win-2`), or none takes any free one.
    ClaimWindows {
        slot: Option<String>,
    },
    /// Give the viewer's sandbox back; `claim`, when given, must name its session.
    ReleaseWindows {
        claim: Option<String>,
    },
    /// One of the fixed take-over actions, on the viewer's borrowed sandbox.
    WindowsAction {
        claim: Option<String>,
        action: crate::windows::WindowsAction,
    },
    /// Restore a Minecraft server from its host's gold snapshot (`slot`), or every server.
    MinecraftReset {
        slot: Option<String>,
    },
    /// Copy a Minecraft server's running world into the next server on its host.
    MinecraftFork {
        slot: String,
    },
    /// Borrow a Minecraft server to drive its first bot: `slot` names one (`mc-2`), or none
    /// takes any free one.
    ClaimMinecraft {
        slot: Option<String>,
    },
    /// Give the viewer's server back; `claim`, when given, must name its session.
    ReleaseMinecraft {
        claim: Option<String>,
    },
    /// A connected page asks for the GPUs: an arrival, which wakes a sleeping fleet.
    Wake,
    /// Potato mode: shorten the hold the ball carries by a fifth.
    PotatoFaster,
    /// Potato mode: start the current size again.
    PotatoRestart,
    /// Pages mode: put a short text on every page. Needs the text check's verdict.
    RendersOverlay {
        text: String,
    },
    /// Pages mode: apply one of the named transforms to every page.
    RendersTransform {
        name: String,
    },
    /// Pages mode: take the text and the transform away.
    RendersClear,
}

fn opt_str(args: &serde_json::Value, key: &str, what: &str) -> Result<Option<String>, String> {
    match args.get(key) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(v) => Ok(Some(
            v.as_str()
                .ok_or_else(|| format!("args.{key} must be {what}"))?
                .to_string(),
        )),
    }
}

/// Fail closed: refuse any argument but `keys`, so nothing else can ride along.
fn only(args: &serde_json::Value, keys: &[&str]) -> Result<(), String> {
    if !(args.is_object() || args.is_null()) {
        return Err("args must be an object".into());
    }
    match args
        .as_object()
        .and_then(|o| o.keys().find(|k| !keys.contains(&k.as_str())))
    {
        Some(k) => Err(format!("args.{k} is not accepted")),
        None => Ok(()),
    }
}

fn num(args: &serde_json::Value, key: &str) -> Result<f64, String> {
    let v = args
        .get(key)
        .and_then(|v| v.as_f64())
        .ok_or_else(|| format!("args.{key} must be a number"))?;
    if !v.is_finite() {
        return Err(format!("args.{key} must be finite"));
    }
    Ok(v)
}

fn vec3(v: &serde_json::Value, what: &str) -> Result<[f64; 3], String> {
    let a = v
        .as_array()
        .filter(|a| a.len() == 3)
        .ok_or_else(|| format!("{what} must be an array of 3 numbers"))?;
    let mut out = [0.0; 3];
    for (o, x) in out.iter_mut().zip(a) {
        *o = x
            .as_f64()
            .filter(|x| x.is_finite())
            .ok_or_else(|| format!("{what} must hold finite numbers"))?;
    }
    Ok(out)
}

/// Light colour as given, each component clamped to [0, 1], then scaled down so the three
/// add up to at most `MAX_LIGHT_SUM`: no light outshines the scene.
pub const MAX_LIGHT_SUM: f64 = 2.0;

pub fn clamp_color(c: [f64; 3]) -> [f64; 3] {
    let c = c.map(|v| v.clamp(0.0, 1.0));
    let sum: f64 = c.iter().sum();
    if sum > MAX_LIGHT_SUM {
        c.map(|v| v * MAX_LIGHT_SUM / sum)
    } else {
        c
    }
}

/// A viewer's word as it is kept: trimmed, each run of whitespace one space, 1 to
/// [`MAX_WORD_CHARS`] characters, under the rule of [`crate::text`].
pub fn normalise_word(text: &str) -> Result<String, String> {
    crate::text::normalise(text, MAX_WORD_CHARS)
}

impl Intent {
    /// The keys an intent of this name reads from its args, or `None` for a name that is
    /// not an intent. The recent-actions list shows only these, and only for a committed
    /// intent.
    pub fn arg_keys(name: &str) -> Option<&'static [&'static str]> {
        Some(match name {
            "restart_now" | "wake" | "claim_gpu" | "potato_faster" | "potato_restart"
            | "renders_clear" => &[],
            "relaunch" => &["tile"],
            "nudge" => &["target"],
            "word" => &["text", "text_style"],
            "light" => &["pos", "color"],
            "resume_claim" => &["token"],
            "release_gpu" | "release_phone" | "release_windows" | "release_minecraft" => &["claim"],
            "claim_camera" => &["drag"],
            "claim_autopilot" => &["on"],
            "claim_phone" => &["phone"],
            "renders_overlay" => &["text"],
            "renders_transform" => &["name"],
            "phones_zoom" => &["out"],
            "phone_action" => &["action", "claim", "x", "y"],
            "windows_reset" | "minecraft_reset" => &["slot", "all"],
            "claim_windows" | "claim_minecraft" | "minecraft_fork" => &["slot"],
            "windows_action" => &["action", "claim"],
            _ => return None,
        })
    }

    pub fn parse(name: &str, args: &serde_json::Value) -> Result<Intent, String> {
        match name {
            "relaunch" => {
                let tile = args
                    .get("tile")
                    .and_then(|v| v.as_str())
                    .ok_or("args.tile must be a string")?;
                Ok(Intent::Relaunch {
                    tile: tile.to_string(),
                })
            }
            "restart_now" => Ok(Intent::RestartNow),
            "wake" => Ok(Intent::Wake),
            "nudge" => {
                let target = args
                    .get("target")
                    .and_then(|v| v.as_str())
                    .ok_or("args.target must be a viewpoint name")?;
                Ok(Intent::Nudge {
                    target: target.to_string(),
                })
            }
            "word" => {
                let text = args
                    .get("text")
                    .and_then(|v| v.as_str())
                    .ok_or("args.text must be a string")?;
                let text_style = match args.get("text_style") {
                    None | Some(serde_json::Value::Null) => crate::scene::TextStyle::default(),
                    Some(v) => v
                        .as_str()
                        .and_then(crate::scene::TextStyle::parse)
                        .ok_or_else(|| {
                            format!(
                                "args.text_style must be one of {}",
                                crate::scene::TextStyle::NAMES
                            )
                        })?,
                };
                Ok(Intent::Word {
                    text: normalise_word(text)?,
                    text_style,
                })
            }
            "light" => {
                let pos = vec3(args.get("pos").unwrap_or(&serde_json::Value::Null), "pos")?;
                if pos.iter().any(|v| v.abs() > MAX_COORD) {
                    return Err(format!("pos must be within {MAX_COORD}"));
                }
                let color = vec3(
                    args.get("color").unwrap_or(&serde_json::Value::Null),
                    "color",
                )?;
                Ok(Intent::Light {
                    pos,
                    color: clamp_color(color),
                })
            }
            "claim_gpu" => Ok(Intent::ClaimGpu),
            "resume_claim" => Ok(Intent::ResumeClaim {
                token: args
                    .get("token")
                    .and_then(|v| v.as_str())
                    .filter(|t| !t.is_empty())
                    .ok_or("args.token must be the claim's token")?
                    .to_string(),
            }),
            "release_gpu" => Ok(Intent::ReleaseGpu {
                claim: match args.get("claim") {
                    None | Some(serde_json::Value::Null) => None,
                    Some(v) => Some(
                        v.as_str()
                            .ok_or("args.claim must be a claim id")?
                            .to_string(),
                    ),
                },
            }),
            "claim_camera" => {
                let d = args.get("drag").ok_or("claim_camera needs args.drag")?;
                let yaw_deg = num(d, "yaw_deg")?;
                let pitch_deg = num(d, "pitch_deg")?;
                let dive = d
                    .get("dive")
                    .map(|_| num(d, "dive"))
                    .transpose()?
                    .unwrap_or(0.0);
                if yaw_deg.abs() > 360.0 || pitch_deg.abs() > 180.0 || dive.abs() > 50.0 {
                    return Err("drag is out of range".into());
                }
                Ok(Intent::ClaimCamera {
                    yaw_deg,
                    pitch_deg,
                    dive,
                })
            }
            "claim_autopilot" => Ok(Intent::ClaimAutopilot {
                on: args
                    .get("on")
                    .and_then(|v| v.as_bool())
                    .ok_or("args.on must be true or false")?,
            }),
            "claim_phone" => Ok(Intent::ClaimPhone {
                phone: opt_str(args, "phone", "a phone id")?,
            }),
            "potato_faster" => Ok(Intent::PotatoFaster),
            "potato_restart" => Ok(Intent::PotatoRestart),
            "renders_overlay" => Ok(Intent::RendersOverlay {
                text: crate::renders::normalise_overlay(
                    args.get("text")
                        .and_then(|v| v.as_str())
                        .ok_or("args.text must be a string")?,
                )?,
            }),
            "renders_transform" => {
                let name = args
                    .get("name")
                    .and_then(|v| v.as_str())
                    .ok_or("args.name must be a string")?;
                if crate::renders::chromium_only(name).is_none() {
                    return Err(format!(
                        "args.name must be one of {}",
                        crate::renders::TRANSFORMS_BOTH
                            .iter()
                            .chain(crate::renders::TRANSFORMS_CHROMIUM_ONLY.iter())
                            .copied()
                            .collect::<Vec<_>>()
                            .join(", ")
                    ));
                }
                Ok(Intent::RendersTransform {
                    name: name.to_string(),
                })
            }
            "renders_clear" => Ok(Intent::RendersClear),
            "phones_zoom" => Ok(Intent::PhonesZoom {
                out: args
                    .get("out")
                    .and_then(|v| v.as_bool())
                    .ok_or("args.out must be true or false")?,
            }),
            "release_phone" => Ok(Intent::ReleasePhone {
                claim: opt_str(args, "claim", "a claim id")?,
            }),
            "phone_action" => {
                // Fail closed: only the enumerated names, never anything passed through.
                let action = args
                    .get("action")
                    .and_then(|v| v.as_str())
                    .and_then(crate::phone::PhoneAction::parse)
                    .ok_or_else(|| {
                        format!(
                            "args.action must be one of {}",
                            crate::phone::PhoneAction::NAMES
                        )
                    })?;
                // a tap's point, fractions of the screen; no other action takes one
                let point = if action == crate::phone::PhoneAction::Tap {
                    Some(crate::phone::TapPoint::new(
                        num(args, "x")?,
                        num(args, "y")?,
                    )?)
                } else {
                    for k in ["x", "y"] {
                        if args.get(k).is_some() {
                            return Err(format!("args.{k} is only for tap"));
                        }
                    }
                    None
                };
                Ok(Intent::PhoneAction {
                    claim: opt_str(args, "claim", "a claim id")?,
                    action,
                    point,
                })
            }
            "windows_reset" => {
                let slot = opt_str(args, "slot", "a sandbox id")?;
                let all = match args.get("all") {
                    None | Some(serde_json::Value::Null) => false,
                    Some(v) => v.as_bool().ok_or("args.all must be true or false")?,
                };
                match (slot, all) {
                    (Some(slot), false) => Ok(Intent::WindowsReset { slot: Some(slot) }),
                    (None, true) => Ok(Intent::WindowsReset { slot: None }),
                    _ => Err("args must name a slot or say all".into()),
                }
            }
            "claim_windows" => Ok(Intent::ClaimWindows {
                slot: opt_str(args, "slot", "a sandbox id")?,
            }),
            "release_windows" => Ok(Intent::ReleaseWindows {
                claim: opt_str(args, "claim", "a claim id")?,
            }),
            "windows_action" => {
                // Fail closed: only the enumerated names, and no other argument, so no point,
                // key or text can ride along.
                let action = args
                    .get("action")
                    .and_then(|v| v.as_str())
                    .and_then(crate::windows::WindowsAction::parse)
                    .ok_or_else(|| {
                        format!(
                            "args.action must be one of {}",
                            crate::windows::WindowsAction::NAMES
                        )
                    })?;
                if let Some(k) = args
                    .as_object()
                    .and_then(|o| o.keys().find(|k| *k != "action" && *k != "claim"))
                {
                    return Err(format!("args.{k} is not accepted"));
                }
                Ok(Intent::WindowsAction {
                    claim: opt_str(args, "claim", "a claim id")?,
                    action,
                })
            }
            "minecraft_reset" => {
                only(args, &["slot", "all"])?;
                let slot = opt_str(args, "slot", "a server id")?;
                let all = match args.get("all") {
                    None | Some(serde_json::Value::Null) => false,
                    Some(v) => v.as_bool().ok_or("args.all must be true or false")?,
                };
                match (slot, all) {
                    (Some(slot), false) => Ok(Intent::MinecraftReset { slot: Some(slot) }),
                    (None, true) => Ok(Intent::MinecraftReset { slot: None }),
                    _ => Err("args must name a slot or say all".into()),
                }
            }
            "minecraft_fork" => {
                only(args, &["slot"])?;
                Ok(Intent::MinecraftFork {
                    slot: opt_str(args, "slot", "a server id")?
                        .ok_or("args.slot must be a server id")?,
                })
            }
            "claim_minecraft" => {
                only(args, &["slot"])?;
                Ok(Intent::ClaimMinecraft {
                    slot: opt_str(args, "slot", "a server id")?,
                })
            }
            "release_minecraft" => {
                only(args, &["claim"])?;
                Ok(Intent::ReleaseMinecraft {
                    claim: opt_str(args, "claim", "a claim id")?,
                })
            }
            other => Err(format!("unknown intent {other:?}")),
        }
    }
}
