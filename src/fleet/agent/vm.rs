//! One fcvm child process running one slot's GPU VM.
//!
//! The agent starts `fcvm podman run ...` and owns the child: it reads both pipes to the
//! end (an unread pipe stalls fcvm once 64 KiB are buffered), takes the restore timings
//! from fcvm's one-line `restored` record on stdout, and is the only one to signal or reap
//! it. The child is armed with `PR_SET_PDEATHSIG`, so if the agent dies the kernel sends
//! fcvm SIGTERM and fcvm tears its VM down.

use anyhow::{Context, Result};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::watch;

/// How one slot's VM is started.
#[derive(Debug, Clone)]
pub struct VmSpec {
    pub fcvm: PathBuf,
    pub name: String,
    /// The kernel profile: `gpu` for a renderer, `phone` for a phone.
    pub profile: String,
    pub sbdf: String,
    /// `<ip>:<port>:8080`
    pub publish: String,
    pub extra_args: Vec<String>,
    pub image: String,
    /// The container's command, after the image (none: the image's own).
    pub command: Vec<String>,
    /// Restore a clone of this snapshot (`fcvm snapshot run`) instead of `podman run`.
    pub clone_of: Option<String>,
}

/// A `--publish` mapping of the VM's port `guest`. fcvm takes an IPv6 host address in brackets.
pub fn publish_mapping(publish_ip: &str, port: u16, guest: u16) -> String {
    format!("{}:{port}:{guest}", super::bracket(publish_ip))
}

/// A place's TLS port (443 in the VM) published on the host's `port`, with fcvm's per-source
/// cap on its relay (`--publish-limit-per-source`). IPv4 viewers reach this port through the
/// agent's IPv4 front, from the host's own address, which fcvm does not count. A client that
/// connects to the port directly (the security group admits the per-place range until no host
/// runs an image without the front) reaches the renderer as the relay's address, which the
/// renderer does not count by source, so fcvm gives it the cap the front gives a source on
/// one place.
pub fn tls_publish_args(publish_ip: &str, port: u16) -> [String; 4] {
    [
        "--publish".into(),
        publish_mapping(publish_ip, port, super::tls::PORT),
        "--publish-limit-per-source".into(),
        super::sni::MAX_RELAYED_PER_SOURCE_PLACE.to_string(),
    ]
}

impl VmSpec {
    /// A slot's VM: its renderer published on `port` (HTTP, guest 8080) and `tls_port` (TLS,
    /// guest 443) at `publish_ip`, routed at `ipv6` when the host has a prefix.
    /// fleet/ami/host/warm-root.sh launches the AMI's warm-up VM the same way, so a woken
    /// host's first restores find its pre-start snapshot
    /// (`the_ami_warm_up_launches_its_vm_as_a_slot_is_launched`).
    #[allow(clippy::too_many_arguments)]
    pub fn for_slot(
        fcvm: PathBuf,
        name: String,
        sbdf: String,
        publish_ip: &str,
        port: u16,
        tls_port: Option<u16>,
        ipv6: Option<(&super::addr::Prefix, std::net::Ipv6Addr)>,
        extra: &[String],
        image: String,
    ) -> VmSpec {
        let mut extra_args = match ipv6 {
            Some((p, a)) => super::addr::vm_args(p, a),
            None => Vec::new(),
        };
        if let Some(p) = tls_port {
            extra_args.extend(tls_publish_args(publish_ip, p));
        }
        extra_args.extend(extra.iter().cloned());
        VmSpec {
            fcvm,
            name,
            profile: "gpu".into(),
            sbdf,
            publish: publish_mapping(publish_ip, port, 8080),
            extra_args,
            image,
            command: Vec::new(),
            clone_of: None,
        }
    }

    /// A phone slot's VM: the slot's networking as for a renderer, the phone profile (KVM
    /// inside, the Firecracker that keeps nested state across a snapshot), and the phone
    /// container running `phone.sh serve` with the AOSP build, the emulator and the app
    /// mapped (portable volumes, so a warm snapshot of it restores on any host with the
    /// same files). Nothing in it names the slot or the GPU, so every phone restores from
    /// one pre-start snapshot, and fleet/ami/host/warm-phone.sh launches the phone its warm
    /// snapshot is taken of the same way.
    #[allow(clippy::too_many_arguments)]
    pub fn for_phone(
        fcvm: PathBuf,
        name: String,
        sbdf: String,
        publish_ip: &str,
        port: u16,
        tls_port: Option<u16>,
        ipv6: Option<(&super::addr::Prefix, std::net::Ipv6Addr)>,
        extra: &[String],
        phone: &PhoneCfg,
    ) -> VmSpec {
        let apk = phone
            .apk
            .file_name()
            .map(|f| f.to_string_lossy().into_owned())
            .unwrap_or_default();
        let work = phone
            .apk
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| ".".into());
        let mut own: Vec<String> = vec![
            "--privileged".into(),
            "--cpu".into(),
            PHONE_CPUS.into(),
            "--mem".into(),
            PHONE_MEM_MIB.into(),
            "--portable-volumes".into(),
            "--map".into(),
            format!("{}:/android:ro", phone.aosp.display()),
            "--map".into(),
            format!("{}:/emu:ro", phone.emulator.display()),
            "--map".into(),
            format!("{work}:/work:ro"),
            "--env".into(),
            format!("PHONE_APK=/work/{apk}"),
        ];
        // The browser (webproxy.rs): its APK beside the app's, and the proxy's port forwarded
        // to the host's loopback, where the agent serves it.
        if let Some(b) = phone.browser_apk.as_ref().and_then(|b| b.file_name()) {
            own.extend([
                "--forward-localhost".into(),
                super::webproxy::PORT.to_string(),
                "--env".into(),
                format!("PHONE_BROWSER_APK=/work/{}", b.to_string_lossy()),
            ]);
        }
        own.extend(extra.iter().cloned());
        let mut spec = VmSpec::for_slot(
            fcvm,
            name,
            sbdf,
            publish_ip,
            port,
            tls_port,
            ipv6,
            &own,
            phone.image.clone(),
        );
        spec.profile = "phone".into();
        spec.command = vec!["/usr/local/bin/phone.sh".into(), "serve".into()];
        spec
    }

    /// A phone slot's VM as a clone of the warm snapshot of a running phone (flow B):
    /// `fcvm snapshot run` onto this slot's GPU, with its own ports, address and this host's
    /// certificate directory (the read-only maps of `extra`); the rest is the snapshot's.
    #[allow(clippy::too_many_arguments)]
    pub fn for_phone_clone(
        fcvm: PathBuf,
        name: String,
        sbdf: String,
        publish_ip: &str,
        port: u16,
        tls_port: Option<u16>,
        ipv6: Option<(&super::addr::Prefix, std::net::Ipv6Addr)>,
        extra: &[String],
        snapshot: &str,
    ) -> VmSpec {
        let mut extra_args = Vec::new();
        if let Some((p, a)) = ipv6 {
            extra_args.extend([
                "--ipv6-prefix".into(),
                p.to_string(),
                "--ipv6-address".into(),
                a.to_string(),
            ]);
        }
        if let Some(p) = tls_port {
            extra_args.extend(tls_publish_args(publish_ip, p));
        }
        // a clone takes this host's read-only maps (the certificate); everything else, the
        // environment included, is the snapshot's
        let mut it = extra.iter();
        while let Some(a) = it.next() {
            if a == "--map" {
                if let Some(m) = it.next().filter(|m| m.ends_with(":ro")) {
                    extra_args.push("--map".into());
                    extra_args.push(m.clone());
                }
            }
        }
        VmSpec {
            fcvm,
            name,
            profile: "phone".into(),
            sbdf,
            publish: publish_mapping(publish_ip, port, 8080),
            extra_args,
            image: String::new(),
            command: Vec::new(),
            clone_of: Some(snapshot.to_string()),
        }
    }

    pub fn args(&self) -> Vec<String> {
        if let Some(snapshot) = &self.clone_of {
            let mut a: Vec<String> = [
                "snapshot",
                "run",
                "--snapshot",
                snapshot,
                "--name",
                &self.name,
                "--gpu",
                &self.sbdf,
                "--publish",
                &self.publish,
            ]
            .iter()
            .map(|s| s.to_string())
            .collect();
            a.extend(self.extra_args.iter().cloned());
            return a;
        }
        let mut a: Vec<String> = [
            "podman",
            "run",
            "--name",
            &self.name,
            "--kernel-profile",
            &self.profile,
            "--gpu",
            &self.sbdf,
            "--publish",
            &self.publish,
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        a.extend(self.extra_args.iter().cloned());
        a.push(self.image.clone());
        a.extend(self.command.iter().cloned());
        a
    }
}

/// A phone VM's size: the spike's (docs/fleet/ARCHITECTURE.md, "The phone"), a 6 GiB VM for a
/// 2 GiB phone with 4 cores, which keeps the VFIO pin at restore short.
pub const PHONE_CPUS: &str = "6";
pub const PHONE_MEM_MIB: &str = "6144";

/// What a phone slot runs.
#[derive(Debug, Clone, PartialEq)]
pub struct PhoneCfg {
    pub image: String,
    /// scripts/phone/aosp.sh --root-path: the system image and adb, at /android
    pub aosp: PathBuf,
    /// scripts/phone/emulator.sh --path: the emulator, at /emu
    pub emulator: PathBuf,
    /// Robot Park (scripts/phone/app.sh); its directory at /work
    pub apk: PathBuf,
    /// The warm snapshot of a running phone every phone is a clone of (flow B); none: each
    /// phone boots cold
    pub snapshot: Option<String>,
    /// The phones' web browser (scripts/phone/browser.sh), in `apk`'s directory; none: the
    /// phones have no browser
    pub browser_apk: Option<PathBuf>,
}

/// The browser's APK is mapped with the app's directory (/work), so it must be in it.
pub fn check_browser_apk(p: &PhoneCfg) -> anyhow::Result<()> {
    if let Some(b) = &p.browser_apk {
        anyhow::ensure!(
            b.parent() == p.apk.parent() && b.file_name().is_some(),
            "--phone-browser-apk {} is not in the directory of --phone-apk {}",
            b.display(),
            p.apk.display()
        );
    }
    Ok(())
}

/// The take-over actions this agent's phones carry out, for its hello: every action of this
/// build, less the browser's when the phones have no browser; none without phones.
pub fn phone_actions(phone: Option<&PhoneCfg>) -> Vec<String> {
    use fleet_core::phone::PhoneAction;
    let Some(p) = phone else {
        return Vec::new();
    };
    PhoneAction::ALL
        .into_iter()
        .filter(|a| {
            p.browser_apk.is_some() || !matches!(a, PhoneAction::OpenBrowser | PhoneAction::OpenApp)
        })
        .map(|a| a.as_str().to_string())
        .collect()
}

/// The command that carries out a take-over action in a running phone: `phone.sh action
/// <name>` in its container, through `fcvm exec`. Each action is one of the enumerated
/// names, never text from a viewer; a tap adds its point as two decimals with four places
/// (`0.2500 0.9375`), the only numbers that reach the phone. `None` for `reboot_phone`,
/// which the coordinator turns into a relaunch of the VM, for a tap without its point, and
/// for an action this build does not know.
pub fn phone_action_argv(
    vm_pid: u32,
    action: fleet_core::phone::PhoneAction,
    point: Option<fleet_core::phone::TapPoint>,
) -> Option<Vec<String>> {
    use fleet_core::phone::PhoneAction;
    if matches!(action, PhoneAction::RebootPhone | PhoneAction::Unknown) {
        return None;
    }
    let mut argv: Vec<String> = [
        "exec",
        "--pid",
        &vm_pid.to_string(),
        "--",
        "/usr/local/bin/phone.sh",
        "action",
        action.as_str(),
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    if action == PhoneAction::Tap {
        // the coordinator checked the point; clamped again so the phone gets [0, 1] whatever
        let p = point?;
        for v in [p.x, p.y] {
            if !v.is_finite() {
                return None;
            }
            argv.push(format!("{:.4}", v.clamp(0.0, 1.0)));
        }
    }
    Some(argv)
}

/// The command that tells a running phone's Robot Park where it runs, for its info tab
/// (PROTOCOL.md, "Phone app", `place`): `phone.sh place`, which keeps it and sends it again
/// after each restart of the app, with the VM, the slot, the place a viewer may see
/// (`EC2 in <region>`, never the host's own name) and the restore's time, from the launch to
/// the app's first frame.
pub fn phone_place_argv(
    vm_pid: u32,
    vm: &str,
    slot: &str,
    place: Option<&str>,
    restored_in_ms: Option<u64>,
) -> Vec<String> {
    let mut req = serde_json::json!({"type": "place", "vm": vm, "slot": slot});
    if let Some(p) = place {
        req["region"] = p.into();
    }
    if let Some(ms) = restored_in_ms {
        req["restored_in_ms"] = ms.into();
    }
    [
        "exec",
        "--pid",
        &vm_pid.to_string(),
        "--",
        "/usr/local/bin/phone.sh",
        "place",
        &req.to_string(),
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

/// What fcvm's `restored` record says about the restore.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Restored {
    pub at: Instant,
    pub ack_ms: Option<u64>,
    pub gpu_ms: Option<u64>,
}

/// Parse a stdout line; `Some` for fcvm's `{"status":"restored",...}` record.
pub fn parse_restored(line: &str, at: Instant) -> Option<Restored> {
    let v: serde_json::Value = serde_json::from_str(line.trim()).ok()?;
    if v.get("status")?.as_str()? != "restored" {
        return None;
    }
    let ms = |v: Option<&serde_json::Value>| v.and_then(|x| x.as_f64()).map(|x| x.round() as u64);
    Some(Restored {
        at,
        ack_ms: ms(v.get("ack_ms")),
        gpu_ms: ms(v.pointer("/guest_phases/gpu_ms")),
    })
}

const TAIL_LINES: usize = 20;

/// Resolves when fcvm prints its restore record; pending forever if it never does.
pub async fn wait_restored(rx: &mut watch::Receiver<Option<Restored>>) -> Restored {
    loop {
        if let Some(r) = *rx.borrow_and_update() {
            return r;
        }
        if rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

pub struct Vm {
    child: Child,
    pub pid: u32,
    pub started: Instant,
    restored: watch::Receiver<Option<Restored>>,
    tail: Arc<Mutex<VecDeque<String>>>,
    exit: Option<ExitStatus>,
}

impl Vm {
    pub fn spawn(spec: &VmSpec, slot: &str) -> Result<Vm> {
        Self::spawn_args(&spec.fcvm, &spec.args(), slot)
    }

    /// `fcvm <args>` as a supervised VM process, `slot` naming it in the logs.
    pub fn spawn_args(fcvm: &std::path::Path, args: &[String], slot: &str) -> Result<Vm> {
        Self::spawn_args_in(fcvm, args, slot, |_| {})
    }

    /// As [`Vm::spawn_args`], with `prepare` given the command before it starts (the potato
    /// ring puts its VMs in a cgroup that way).
    pub fn spawn_args_in(
        fcvm: &std::path::Path,
        args: &[String],
        slot: &str,
        prepare: impl FnOnce(&mut std::process::Command),
    ) -> Result<Vm> {
        let mut cmd = Command::new(fcvm);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        arm_pdeathsig(cmd.as_std_mut());
        prepare(cmd.as_std_mut());
        let mut child = cmd
            .spawn()
            .with_context(|| format!("starting {}", fcvm.display()))?;
        let pid = child.id().context("fcvm exited before its pid was read")?;
        let (tx, restored) = watch::channel(None);
        let tail = Arc::new(Mutex::new(VecDeque::new()));
        let stdout = child.stdout.take().context("fcvm stdout")?;
        let stderr = child.stderr.take().context("fcvm stderr")?;
        let slot_out = slot.to_string();
        let tail_out = tail.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if let Some(r) = parse_restored(&line, Instant::now()) {
                    let _ = tx.send(Some(r));
                }
                tracing::debug!(target: "fcvm::fleet::vm", slot = %slot_out, "stdout: {line}");
                push_tail(&tail_out, line);
            }
        });
        let slot_err = slot.to_string();
        let tail_err = tail.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                tracing::debug!(target: "fcvm::fleet::vm", slot = %slot_err, "{line}");
                push_tail(&tail_err, line);
            }
        });
        Ok(Vm {
            child,
            pid,
            started: Instant::now(),
            restored,
            tail,
            exit: None,
        })
    }

    /// The restore record, once fcvm has printed it.
    pub fn restored(&self) -> Option<Restored> {
        *self.restored.borrow()
    }

    /// A receiver of the restore record, for [`wait_restored`].
    pub fn restored_watch(&self) -> watch::Receiver<Option<Restored>> {
        self.restored.clone()
    }

    /// Resolves when the fcvm process exits. Cancel safe.
    pub async fn exited(&mut self) -> ExitStatus {
        if let Some(s) = self.exit {
            return s;
        }
        let s = match self.child.wait().await {
            Ok(s) => s,
            Err(e) => {
                tracing::error!(pid = self.pid, error = %e, "waiting for fcvm failed");
                std::future::pending().await
            }
        };
        self.exit = Some(s);
        s
    }

    /// Whether fcvm has printed anything yet.
    pub fn has_tail(&self) -> bool {
        !self.tail.lock().unwrap().is_empty()
    }

    /// The last lines fcvm printed, for a failure report.
    pub fn tail(&self) -> String {
        let t = self.tail.lock().unwrap();
        t.iter().cloned().collect::<Vec<_>>().join("\n")
    }

    /// SIGTERM, wait up to `grace`, then SIGKILL; returns once the process has exited and
    /// been reaped.
    pub async fn stop(&mut self, grace: Duration) -> ExitStatus {
        if let Some(s) = self.exit {
            return s;
        }
        let _ = nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(self.pid as i32),
            nix::sys::signal::Signal::SIGTERM,
        );
        match tokio::time::timeout(grace, self.exited()).await {
            Ok(s) => s,
            Err(_) => {
                tracing::warn!(
                    pid = self.pid,
                    "fcvm ignored SIGTERM for {grace:?}; killing it"
                );
                let _ = self.child.start_kill();
                self.exited().await
            }
        }
    }
}

/// A Vm dropped while fcvm runs (the agent returning, a slot task ending) sends it
/// SIGTERM, which tears the VM down, and does not wait. Not SIGKILL (tokio's
/// `kill_on_drop`): a SIGKILLed fcvm leaves a routed VM's namespace, veth and host route
/// behind, and the next VM given that address is refused.
impl Drop for Vm {
    fn drop(&mut self) {
        // try_wait reaps an exited child, so the pid signalled below is still fcvm's.
        if self.exit.is_none() && matches!(self.child.try_wait(), Ok(None)) {
            let _ = nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(self.pid as i32),
                nix::sys::signal::Signal::SIGTERM,
            );
        }
    }
}

fn push_tail(tail: &Mutex<VecDeque<String>>, line: String) {
    let mut t = tail.lock().unwrap();
    t.push_back(line);
    while t.len() > TAIL_LINES {
        t.pop_front();
    }
}

/// The kernel sends the child SIGTERM when the agent thread that spawned it dies. The
/// spawning threads are the runtime's workers, which live as long as the agent.
pub(super) fn arm_pdeathsig(command: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;
    let agent = std::process::id() as libc::pid_t;
    // SAFETY: runs in the forked child before exec and makes two async-signal-safe calls;
    // both error paths build an errno-only io::Error, which does not allocate.
    unsafe {
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM, 0, 0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            // The agent died between the fork and the prctl: start nothing unsupervised.
            if libc::getppid() != agent {
                return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
            }
            Ok(())
        });
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn every_phone_action_maps_to_its_fixed_command_and_reboot_to_none() {
        use fleet_core::phone::PhoneAction;
        // The container's controller must handle every name the agent sends.
        let script = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fleet/phone/phone.sh"),
        )
        .unwrap();
        let controller = script
            .split("\naction)\n")
            .nth(1)
            .and_then(|s| s.split("\n  ;;\n").next())
            .expect("phone.sh has an action command");
        assert_eq!(
            super::phone_action_argv(42, PhoneAction::Unknown, None),
            None
        );
        let point = fleet_core::phone::TapPoint { x: 0.25, y: 0.9375 };
        for a in PhoneAction::ALL {
            match super::phone_action_argv(42, a, Some(point)) {
                None => assert_eq!(a, PhoneAction::RebootPhone),
                Some(argv) => {
                    let mut want = vec![
                        "exec",
                        "--pid",
                        "42",
                        "--",
                        "/usr/local/bin/phone.sh",
                        "action",
                        a.as_str(),
                    ];
                    if a == PhoneAction::Tap {
                        want.extend(["0.2500", "0.9375"]);
                    }
                    assert_eq!(argv, want);
                    assert!(
                        controller.lines().any(|l| l
                            .trim_start()
                            .split(')')
                            .next()
                            .is_some_and(|labels| labels.split('|').any(|x| x == a.as_str()))),
                        "phone.sh action has no case for {}",
                        a.as_str()
                    );
                }
            }
        }
    }

    fn phone() -> super::PhoneCfg {
        super::PhoneCfg {
            image: "localhost/fcvm-phone:fleet".into(),
            aosp: "/store/android-aosp/abc".into(),
            emulator: "/store/android-emulator/def/emulator".into(),
            apk: "/store/android-aosp/abc/phone-work/robotpark-1.apk".into(),
            snapshot: None,
            browser_apk: Some("/store/android-aosp/abc/phone-work/cromite-1-x64.apk".into()),
        }
    }
    const TLS: [&str; 4] = [
        "--map",
        "/etc/fleet-tls:/run/fleet-tls:ro",
        "--env",
        "TLS_CERT_FILE=/run/fleet-tls/tls.json",
    ];

    #[test]
    fn every_phone_slot_launches_the_same_vm_but_for_its_name_gpu_and_ports() {
        let tls: Vec<String> = TLS.iter().map(|s| s.to_string()).collect();
        let spec = |name: &str, sbdf: &str, port: u16| {
            super::VmSpec::for_phone(
                "/usr/local/bin/fcvm".into(),
                name.into(),
                sbdf.into(),
                "127.0.0.1",
                port,
                Some(port + 100),
                None,
                &tls,
                &phone(),
            )
            .args()
        };
        // fcvm keys the pre-start snapshot on everything but these, so one snapshot serves
        // every phone slot of every host
        let keyed = |a: Vec<String>| {
            let mut out = Vec::new();
            let mut it = a.into_iter();
            while let Some(x) = it.next() {
                if x == "--name" || x == "--gpu" || x == "--publish" {
                    it.next();
                    continue;
                }
                out.push(x);
            }
            out
        };
        let a = spec("fleet-phone-1", "0000:02:00.0", 20101);
        let b = spec("fleet-phone-3", "0000:04:00.0", 20103);
        assert_ne!(a, b);
        assert_eq!(keyed(a.clone()), keyed(b));
        let has = |pair: [&str; 2]| a.windows(2).any(|w| w == pair);
        assert!(has(["--kernel-profile", "phone"]), "{a:?}");
        assert!(
            has(["--map", "/store/android-aosp/abc:/android:ro"]),
            "{a:?}"
        );
        assert!(
            has(["--map", "/store/android-emulator/def/emulator:/emu:ro"]),
            "{a:?}"
        );
        assert!(
            has(["--map", "/store/android-aosp/abc/phone-work:/work:ro"]),
            "{a:?}"
        );
        assert!(has(["--env", "PHONE_APK=/work/robotpark-1.apk"]), "{a:?}");
        // the browser beside the app, and its only way out the agent's web proxy
        assert!(
            has(["--env", "PHONE_BROWSER_APK=/work/cromite-1-x64.apk"]),
            "{a:?}"
        );
        assert!(has(["--forward-localhost", "3128"]), "{a:?}");
        assert_eq!(super::super::webproxy::PORT, 3128);
        assert!(
            a.contains(&"--portable-volumes".to_string())
                && a.contains(&"--privileged".to_string())
        );
        assert_eq!(
            a[a.len() - 3..],
            [
                "localhost/fcvm-phone:fleet",
                "/usr/local/bin/phone.sh",
                "serve"
            ]
        );
    }

    /// Robot Park's info tab learns where it runs: the VM, the slot, the viewer-safe place and
    /// the restore's time, as one `place` request; no host name.
    #[test]
    fn a_running_phone_is_told_where_it_runs() {
        let argv = super::phone_place_argv(
            42,
            "fleet-phone-2",
            "phone-2",
            Some("EC2 in us-east-1"),
            Some(23_400),
        );
        assert_eq!(
            &argv[..6],
            [
                "exec",
                "--pid",
                "42",
                "--",
                "/usr/local/bin/phone.sh",
                "place"
            ]
        );
        let req: serde_json::Value = serde_json::from_str(&argv[6]).unwrap();
        assert_eq!(
            req,
            serde_json::json!({"type": "place", "vm": "fleet-phone-2", "slot": "phone-2", "region": "EC2 in us-east-1", "restored_in_ms": 23400})
        );
        let bare: serde_json::Value =
            serde_json::from_str(&super::phone_place_argv(1, "v", "s", None, None)[6]).unwrap();
        assert_eq!(
            bare,
            serde_json::json!({"type": "place", "vm": "v", "slot": "s"})
        );
    }

    /// A tap reaches the phone only with its point, as two decimals in [0, 1].
    #[test]
    fn a_tap_carries_its_point_and_nothing_else_does() {
        use fleet_core::phone::{PhoneAction, TapPoint};
        assert_eq!(super::phone_action_argv(42, PhoneAction::Tap, None), None);
        let argv = |x: f64, y: f64| {
            super::phone_action_argv(42, PhoneAction::Tap, Some(TapPoint { x, y }))
                .map(|a| a[7..].to_vec())
        };
        assert_eq!(
            argv(0.0, 1.0),
            Some(vec!["0.0000".to_string(), "1.0000".to_string()])
        );
        assert_eq!(
            argv(1.5, -0.25),
            Some(vec!["1.0000".to_string(), "0.0000".to_string()])
        );
        assert_eq!(argv(f64::NAN, 0.5), None);
        assert_eq!(argv(0.5, f64::INFINITY), None);
        let other =
            super::phone_action_argv(42, PhoneAction::Dance, Some(TapPoint { x: 0.5, y: 0.5 }))
                .unwrap();
        assert_eq!(other.last().map(String::as_str), Some("dance"));
    }

    /// The hello lists what the phones carry out, so the coordinator offers a viewer nothing
    /// else: the browser's actions only with a browser, and nothing without phones.
    #[test]
    fn the_hello_lists_the_browser_actions_only_for_phones_with_a_browser() {
        use fleet_core::phone::PhoneAction;
        assert!(super::phone_actions(None).is_empty());
        let all: Vec<String> = PhoneAction::ALL
            .iter()
            .map(|a| a.as_str().to_string())
            .collect();
        assert_eq!(super::phone_actions(Some(&phone())), all);
        let mut p = phone();
        p.browser_apk = None;
        let l = super::phone_actions(Some(&p));
        assert!(
            !l.iter().any(|a| a == "open_browser" || a == "open_app"),
            "{l:?}"
        );
        assert!(l.iter().any(|a| a == "dance"));
    }

    #[test]
    fn a_browser_outside_the_apps_directory_is_refused_and_no_browser_forwards_nothing() {
        let mut p = phone();
        assert!(super::check_browser_apk(&p).is_ok());
        p.browser_apk = Some("/elsewhere/cromite.apk".into());
        assert!(super::check_browser_apk(&p).is_err());
        p.browser_apk = None;
        assert!(super::check_browser_apk(&p).is_ok());
        let a = super::VmSpec::for_phone(
            "fcvm".into(),
            "fleet-phone-1".into(),
            "0000:02:00.0".into(),
            "127.0.0.1",
            20101,
            None,
            None,
            &[],
            &p,
        )
        .args();
        assert!(
            !a.iter()
                .any(|w| w == "--forward-localhost" || w.starts_with("PHONE_BROWSER_APK=")),
            "{a:?}"
        );
    }

    #[test]
    fn a_phone_clone_restores_the_warm_snapshot_with_its_own_gpu_ports_address_and_certificate() {
        let tls: Vec<String> = TLS.iter().map(|s| s.to_string()).collect();
        let prefix = crate::fleet::agent::addr::Prefix::parse("2001:db8:1:2::/64").unwrap();
        let addr: std::net::Ipv6Addr = "2001:db8:1:2::5".parse().unwrap();
        let a = super::VmSpec::for_phone_clone(
            "/usr/local/bin/fcvm".into(),
            "fleet-phone-2".into(),
            "0000:03:00.0".into(),
            "127.0.0.1",
            20102,
            Some(20202),
            Some((&prefix, addr)),
            &tls,
            "phone-warm",
        )
        .args();
        let p = prefix.to_string();
        assert_eq!(
            a,
            [
                "snapshot",
                "run",
                "--snapshot",
                "phone-warm",
                "--name",
                "fleet-phone-2",
                "--gpu",
                "0000:03:00.0",
                "--publish",
                "127.0.0.1:20102:8080",
                "--ipv6-prefix",
                p.as_str(),
                "--ipv6-address",
                "2001:db8:1:2::5",
                "--publish",
                "127.0.0.1:20202:443",
                "--publish-limit-per-source",
                "32",
                "--map",
                "/etc/fleet-tls:/run/fleet-tls:ro",
            ]
        );
    }

    use super::*;

    #[test]
    fn restored_record_gives_ack_and_gpu_times() {
        let now = Instant::now();
        let r = parse_restored(
            r#"{"status":"restored","name":"fleet-slot-1","ack_ms":4157,"guest_phases":{"gpu_ms":3337.4,"total_ms":4100}}"#,
            now,
        )
        .unwrap();
        assert_eq!((r.ack_ms, r.gpu_ms), (Some(4157), Some(3337)));
        let bare = parse_restored(
            r#"{"status":"restored","ack_ms":10,"guest_phases":null}"#,
            now,
        )
        .unwrap();
        assert_eq!((bare.ack_ms, bare.gpu_ms), (Some(10), None));
        assert!(parse_restored("✓ VM 'x' cloned from snapshot 'y'", now).is_none());
        assert!(parse_restored(r#"{"status":"ready"}"#, now).is_none());
    }

    /// A Vm dropped without `stop` (the agent returning, a slot task ending) must give
    /// fcvm SIGTERM, which tears the VM down, not SIGKILL: a SIGKILLed routed fcvm leaves
    /// its namespace, veth and host route, and the next VM at that address is refused.
    #[tokio::test]
    async fn dropping_a_vm_gives_fcvm_sigterm() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let mark = dir.path().join("term");
        let script = dir.path().join("fake-fcvm");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\ntrap 'echo term > {}; exit 0' TERM\necho ready\nwhile :; do sleep 0.05; done\n",
                mark.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let spec = VmSpec {
            command: Vec::new(),
            clone_of: None,
            profile: "gpu".into(),
            fcvm: script,
            name: "fleet-slot-1".into(),
            sbdf: "0000:02:00.0".into(),
            publish: "127.0.0.1:20001:8080".into(),
            extra_args: vec![],
            image: "renderer:1".into(),
        };
        let vm = Vm::spawn(&spec, "slot-1").unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !vm.tail().contains("ready") {
            assert!(Instant::now() < deadline, "the fake fcvm never started");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        drop(vm);
        while !mark.exists() {
            assert!(
                Instant::now() < deadline,
                "fcvm got no SIGTERM when its Vm was dropped"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// The shape of a `podman run` command: each flag and its value, except that a publish
    /// is its guest port and a name, GPU or address is `v` (those differ per VM and are in
    /// no snapshot key).
    fn shape(words: &[String]) -> Vec<String> {
        let mut out = Vec::new();
        let mut i = 0;
        while i < words.len() {
            let w = &words[i];
            if w.starts_with("--") && i + 1 < words.len() {
                out.push(w.clone());
                let v = &words[i + 1];
                out.push(match w.as_str() {
                    "--publish" => format!("guest:{}", v.rsplit(':').next().unwrap()),
                    "--name" | "--gpu" | "--ipv6-prefix" | "--ipv6-address" => "v".into(),
                    _ => v.clone(),
                });
                i += 2;
            } else {
                out.push(w.clone());
                i += 1;
            }
        }
        out
    }

    /// fleet/ami/host/warm-root.sh's VM leaves the pre-start snapshot a woken host's slots
    /// restore, so it must be launched as a slot is: the same flags in the same order, the
    /// same guest ports, the agent's image. The AMI's only warm-up used to be warm.sh, a
    /// rootless VM published on one port, whose snapshot key no slot ever had: every slot of
    /// every woken host cold-booted and took a snapshot before its first restore.
    #[test]
    fn the_ami_warm_up_launches_its_vm_as_a_slot_is_launched() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/fleet/ami/host/warm-root.sh");
        let script = std::fs::read_to_string(path).unwrap();
        // The script's constants (`NAME=value` with no expansion), substituted into the command.
        let mut joined = script.replace("\\\n", " ");
        for (name, value) in script.lines().filter_map(|l| l.split_once('=')) {
            if name.chars().all(|c| c.is_ascii_uppercase() || c == '_') && !value.contains('$') {
                joined = joined
                    .replace(&format!("\"${name}\""), value)
                    .replace(&format!("${name}"), value);
            }
        }
        assert!(
            joined.contains("localhost/fcvm-renderer:fleet"),
            "warm-root.sh sets IMG"
        );
        let line = joined
            .lines()
            .find(|l| l.contains("fcvm podman run"))
            .expect("warm-root.sh runs fcvm podman run");
        let words: Vec<String> = line[line.find("podman run").unwrap()..]
            .split_whitespace()
            .take_while(|w| !w.starts_with('>'))
            .map(str::to_string)
            .collect();
        let prefix = super::super::addr::Prefix::parse("2001:db8:1:2:3::/80").unwrap();
        let slot = VmSpec::for_slot(
            "fcvm".into(),
            "fleet-slot-3".into(),
            "0000:18:00.0".into(),
            "0.0.0.0",
            20103,
            Some(20203),
            Some((&prefix, "2001:db8:1:2:3::5".parse().unwrap())),
            // What --tls-secret adds to every slot's command, at the default --tls-dir.
            &super::super::tls::vm_args(std::path::Path::new(super::super::tls::HOST_DIR)),
            // The agent's --image on the fleet's hosts (ejc3/aws fcvm-fleet.tf).
            "localhost/fcvm-renderer:fleet".into(),
        );
        assert_eq!(shape(&words), shape(&slot.args()), "warm-root.sh: {line}");
    }

    /// The host image's acceptance restore of the warm phone fails the image when the clone's
    /// guest memory did not load as prefilled hugepages: a snapshot made by an older
    /// Firecracker restores on the File backend, seconds slower for the phone, and otherwise
    /// works.
    #[test]
    fn the_ami_warm_phone_fails_a_clone_without_prefilled_memory() {
        let script = include_str!("../../../fleet/ami/host/warm-phone.sh");
        let check = script
            .find(r#"jq -e '.backend == "hugepage-prefilled"'"#)
            .expect("warm-phone.sh does not check the clone's memory backend");
        let clone = script
            .find("fcvm snapshot run --snapshot")
            .expect("no clone restore");
        assert!(
            clone < check,
            "the backend is checked before the clone restores"
        );
        let line = script[check..].lines().next().unwrap();
        assert!(
            line.contains("ok=0"),
            "a clone without prefilled memory does not fail the image"
        );
        let fail = script
            .rfind(r#"[ $ok = 1 ] || { tail -30 "$LOG"; exit 1; }"#)
            .unwrap();
        assert!(
            check < fail,
            "the backend check comes after the line that fails the image"
        );
    }

    /// fleet/ami/host/warm-phone.sh takes the warm snapshot every phone is a clone of, of a
    /// phone launched as the agent launches a phone slot that boots cold: the same flags in
    /// the same order, the same guest ports and maps, the agent's certificate, `phone.sh serve`.
    /// A phone launched otherwise would have another pre-start snapshot key, and its warm
    /// snapshot another environment than the agent's own cold phones.
    #[test]
    fn the_ami_warm_phone_is_launched_as_a_phone_slot_is() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/fleet/ami/host/warm-phone.sh");
        let script = std::fs::read_to_string(path).unwrap();
        let mut joined = script.replace("\\\n", " ");
        for (name, value) in script.lines().filter_map(|l| l.split_once('=')) {
            if name.chars().all(|c| c.is_ascii_uppercase() || c == '_') && !value.contains('$') {
                joined = joined
                    .replace(&format!("\"${name}\""), value)
                    .replace(&format!("${name}"), value);
            }
        }
        let line = joined
            .lines()
            .find(|l| l.contains("fcvm podman run"))
            .expect("warm-phone.sh runs fcvm podman run");
        let words: Vec<String> = line[line.find("podman run").unwrap()..]
            .split_whitespace()
            .take_while(|w| !w.starts_with('>'))
            .map(str::to_string)
            .collect();
        // a map's host side and the app's file name are this host's; the rest must match
        let normal = |w: &[String]| -> Vec<String> {
            shape(w)
                .into_iter()
                .map(|x| match x.split_once(':') {
                    Some((host, guest)) if host.contains('/') || host.contains('$') => {
                        format!("<host>:{guest}")
                    }
                    _ if x.starts_with("PHONE_APK=") => "PHONE_APK=<app>".into(),
                    _ if x.starts_with("PHONE_BROWSER_APK=") => {
                        "PHONE_BROWSER_APK=<browser>".into()
                    }
                    _ => x,
                })
                .collect()
        };
        let prefix = super::super::addr::Prefix::parse("2001:db8:1:2:3::/80").unwrap();
        let phone = VmSpec::for_phone(
            "fcvm".into(),
            "fleet-phone-3".into(),
            "0000:18:00.0".into(),
            "0.0.0.0",
            20103,
            Some(20203),
            Some((&prefix, "2001:db8:1:2:3::5".parse().unwrap())),
            &super::super::tls::vm_args(std::path::Path::new(super::super::tls::HOST_DIR)),
            &PhoneCfg {
                image: "localhost/fcvm-phone:fleet".into(),
                aosp: "/mnt/fcvm-btrfs/android-aosp/x".into(),
                emulator: "/mnt/fcvm-btrfs/android-emulator/y/emulator".into(),
                apk: "/mnt/fcvm-btrfs/android-aosp/x/phone-work/robotpark-z.apk".into(),
                snapshot: None,
                browser_apk: Some("/mnt/fcvm-btrfs/android-aosp/x/phone-work/cromite-z.apk".into()),
            },
        );
        assert_eq!(
            normal(&words),
            normal(&phone.args()),
            "warm-phone.sh: {line}"
        );
    }

    #[test]
    fn spec_builds_the_documented_command() {
        let s = VmSpec {
            command: Vec::new(),
            clone_of: None,
            profile: "gpu".into(),
            fcvm: "fcvm".into(),
            name: "fleet-slot-2".into(),
            sbdf: "0000:02:00.0".into(),
            publish: "127.0.0.1:20001:8080".into(),
            extra_args: vec!["--cpu".into(), "4".into()],
            image: "renderer:1".into(),
        };
        assert_eq!(
            s.args().join(" "),
            "podman run --name fleet-slot-2 --kernel-profile gpu --gpu 0000:02:00.0 --publish 127.0.0.1:20001:8080 --cpu 4 renderer:1"
        );
    }
}
