//! What this host is and how busy it is (fleet/PROTOCOL.md, "Machine reports"). The facts are
//! read once; the readings every [`REPORT_EVERY_MS`], from `/proc` only, with no process
//! started. The `/proc` parsers here are the ones Minecraft mode's status rows use too.

use fleet_core::machine::{MachineReport, REPORT_EVERY_MS, REPORT_ID};
use fleet_core::protocol::{AgentMsg, HealthReport};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

/// The time the CPUs were busy and the time there was, from `/proc/stat`'s first line, in
/// ticks. Idle and iowait are the time nothing ran.
pub(crate) fn cpu_ticks(stat: &str) -> Option<(u64, u64)> {
    let mut f = stat.lines().next()?.split_ascii_whitespace();
    if f.next()? != "cpu" {
        return None;
    }
    let v: Vec<u64> = f.take(8).filter_map(|x| x.parse().ok()).collect();
    if v.len() < 5 {
        return None;
    }
    let all: u64 = v.iter().sum();
    Some((all - v[3] - v[4], all))
}

/// The CPUs online: `/proc/stat` has a line for each. A process's own affinity or cpuset does
/// not change it.
fn cpu_count(stat: &str) -> Option<u32> {
    let n = stat
        .lines()
        .filter(|l| {
            l.strip_prefix("cpu")
                .is_some_and(|r| r.starts_with(|c: char| c.is_ascii_digit()))
        })
        .count();
    u32::try_from(n).ok().filter(|n| *n > 0)
}

/// `MemTotal` and what is in use (`MemTotal` less `MemAvailable` and the free huge pages, which
/// are not counted as available) from `/proc/meminfo`, in MiB.
pub(crate) fn mem_mib(meminfo: &str) -> Option<(u64, u64)> {
    let kb = |key: &str| {
        meminfo.lines().find_map(|l| {
            l.strip_prefix(key)?
                .split_ascii_whitespace()
                .next()?
                .parse::<u64>()
                .ok()
        })
    };
    let (total, available) = (kb("MemTotal:")?, kb("MemAvailable:")?);
    let pooled = kb("HugePages_Free:")
        .zip(kb("Hugepagesize:"))
        .map_or(0, |(pages, size)| pages.saturating_mul(size));
    let used = total.saturating_sub(available).saturating_sub(pooled);
    Some((total / 1024, used / 1024))
}

/// The interface of the default route with the lowest metric: IPv4's from
/// `/proc/net/route`, or on an IPv6-only host IPv6's from `/proc/net/ipv6_route`.
fn default_interface(route: &str, route6: &str) -> Option<String> {
    let v4 = route
        .lines()
        .skip(1)
        .filter_map(|l| {
            let f: Vec<&str> = l.split_ascii_whitespace().collect();
            let default = f.get(1) == Some(&"00000000") && f.get(7) == Some(&"00000000");
            default.then(|| Some((f.get(6)?.parse::<u64>().ok()?, f[0])))?
        })
        .min_by_key(|(metric, _)| *metric);
    let v6 = || {
        route6
            .lines()
            .filter_map(|l| {
                let f: Vec<&str> = l.split_ascii_whitespace().collect();
                let [dest, len, _, _, _, metric, _, _, _, name] = f.as_slice() else {
                    return None;
                };
                let default = dest.bytes().all(|b| b == b'0') && *len == "00" && *name != "lo";
                default.then(|| Some((u64::from_str_radix(metric, 16).ok()?, *name)))?
            })
            .min_by_key(|(metric, _)| *metric)
    };
    v4.or_else(v6).map(|(_, name)| name.to_string())
}

/// The bytes `iface` has received and sent, from `/proc/net/dev`.
fn net_bytes(dev: &str, iface: &str) -> Option<(u64, u64)> {
    let counters = dev.lines().find_map(|l| {
        let (name, rest) = l.split_once(':')?;
        (name.trim() == iface).then_some(rest)
    })?;
    let f: Vec<&str> = counters.split_ascii_whitespace().collect();
    Some((f.first()?.parse().ok()?, f.get(8)?.parse().ok()?))
}

/// The Graviton generation an EC2 instance type runs on. `/proc/cpuinfo` names no model on
/// arm64, so a family that is not listed here has none.
fn graviton(instance_type: &str) -> Option<&'static str> {
    Some(match instance_type.split('.').next()? {
        "a1" => "AWS Graviton",
        "t4g" | "m6g" | "m6gd" | "c6g" | "c6gd" | "c6gn" | "r6g" | "r6gd" | "x2gd" | "im4gn"
        | "is4gen" | "g5g" => "AWS Graviton2",
        "c7g" | "c7gd" | "m7g" | "m7gd" | "r7g" | "r7gd" => "AWS Graviton3",
        "c7gn" | "hpc7g" => "AWS Graviton3E",
        "c8g" | "c8gd" | "c8gn" | "m8g" | "m8gd" | "r8g" | "r8gd" | "x8g" | "i8g" | "i8ge" => {
            "AWS Graviton4"
        }
        _ => return None,
    })
}

fn cpu_model(cpuinfo: &str, instance_type: Option<&str>) -> Option<String> {
    cpuinfo
        .lines()
        .find_map(|l| {
            let (key, value) = l.split_once(':')?;
            (key.trim() == "model name").then(|| value.trim().to_string())
        })
        .filter(|m| !m.is_empty())
        .or_else(|| instance_type.and_then(graviton).map(str::to_string))
}

/// What the agent knows of its host before it reads `/proc`.
#[derive(Debug, Clone)]
pub struct MachineCfg {
    /// The EC2 instance type; none off EC2, or when the metadata service did not say.
    pub instance_type: Option<String>,
    /// Where `proc` is: `/`, or a tree of fixtures.
    pub root: PathBuf,
}

impl MachineCfg {
    pub fn host(instance_type: Option<String>) -> MachineCfg {
        MachineCfg {
            instance_type,
            root: PathBuf::from("/"),
        }
    }
}

fn read(root: &Path, file: &str) -> Option<String> {
    std::fs::read_to_string(root.join(file)).ok()
}

/// The facts, read once, and the counters the next reading is measured from.
pub(crate) struct Sampler {
    root: PathBuf,
    facts: MachineReport,
    cpu: Option<(u64, u64)>,
    net: Option<(String, u64, u64, Instant)>,
}

impl Sampler {
    /// `gpus` is the host's GPUs' names, as its hello lists them.
    pub(crate) fn new(cfg: &MachineCfg, gpus: &[String]) -> Sampler {
        let root = cfg.root.clone();
        let stat = read(&root, "proc/stat").unwrap_or_default();
        let facts = MachineReport {
            instance_type: cfg.instance_type.clone(),
            cpu_model: cpu_model(
                &read(&root, "proc/cpuinfo").unwrap_or_default(),
                cfg.instance_type.as_deref(),
            ),
            cpus: cpu_count(&stat),
            mem_total_mib: read(&root, "proc/meminfo")
                .and_then(|m| mem_mib(&m))
                .map(|m| m.0),
            arch: Some(std::env::consts::ARCH.to_string()),
            gpus: u32::try_from(gpus.len()).ok(),
            // A GPU the inventory does not know is named by its PCI id, and a page is told no
            // text with a colon.
            gpu_name: gpus.first().map(|g| g.replacen("10de:", "device ", 1)),
            kernel: read(&root, "proc/sys/kernel/osrelease").map(|k| k.trim().to_string()),
            ..MachineReport::default()
        };
        Sampler {
            root,
            facts,
            cpu: None,
            net: None,
        }
    }

    /// The facts and a reading at `now`. The rates are over the time since the last call,
    /// and so absent from the first.
    pub(crate) fn sample(&mut self, now: Instant) -> MachineReport {
        let mut r = self.facts.clone();
        let cpu = read(&self.root, "proc/stat").and_then(|s| cpu_ticks(&s));
        if let (Some((b0, t0)), Some((b1, t1))) = (self.cpu, cpu) {
            if t1 > t0 {
                let pct = b1.saturating_sub(b0) as f64 / (t1 - t0) as f64 * 100.0;
                r.cpu_pct = Some((pct.min(100.0) * 10.0).round() / 10.0);
            }
        }
        self.cpu = cpu;
        r.mem_used_mib = read(&self.root, "proc/meminfo")
            .and_then(|m| mem_mib(&m))
            .map(|m| m.1);
        r.load1 = read(&self.root, "proc/loadavg")
            .and_then(|l| l.split_ascii_whitespace().next()?.parse().ok());
        let net = default_interface(
            &read(&self.root, "proc/net/route").unwrap_or_default(),
            &read(&self.root, "proc/net/ipv6_route").unwrap_or_default(),
        )
        .and_then(|i| {
            let (rx, tx) = net_bytes(&read(&self.root, "proc/net/dev")?, &i)?;
            Some((i, rx, tx, now))
        });
        if let (Some((i0, rx0, tx0, at0)), Some((i1, rx1, tx1, at1))) = (&self.net, &net) {
            let secs = at1.saturating_duration_since(*at0).as_secs_f64();
            // A route that moved to another interface has no rate until the next reading,
            // and neither has a counter that went back.
            if i0 == i1 && secs > 0.0 {
                let rate = |a: u64, b: u64| b.checked_sub(a).map(|d| (d as f64 / secs).round());
                r.net_rx_bps = rate(*rx0, *rx1);
                r.net_tx_bps = rate(*tx0, *tx1);
            }
        }
        self.net = net;
        r
    }
}

fn message(report: MachineReport) -> AgentMsg {
    AgentMsg::Health(HealthReport {
        id: REPORT_ID.to_string(),
        fps: 0.0,
        gpu: serde_json::Value::Null,
        budget_fit: None,
        t: None,
        render_ms_max: None,
        budget_every_pixel: None,
        boot_id: None,
        minecraft: None,
        machine: Some(report),
        vm_stats: None,
    })
}

/// Send the host's report now and every [`REPORT_EVERY_MS`] after, until nobody takes it.
pub(crate) async fn report_loop(mut sampler: Sampler, out: mpsc::UnboundedSender<AgentMsg>) {
    let mut tick = tokio::time::interval(Duration::from_millis(REPORT_EVERY_MS));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        if out.send(message(sampler.sample(Instant::now()))).is_err() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src/fleet/agent/machine_fixtures")
            .join(name)
    }

    fn sampler(name: &str, instance_type: Option<&str>, gpus: &[&str]) -> Sampler {
        let cfg = MachineCfg {
            instance_type: instance_type.map(str::to_string),
            root: fixture(name),
        };
        Sampler::new(
            &cfg,
            &gpus.iter().map(|g| g.to_string()).collect::<Vec<_>>(),
        )
    }

    #[test]
    fn the_parsers_say_only_what_they_read() {
        let stat = "cpu  100 0 50 800 50 0 0 0 0 0\ncpu0 1 2 3 4 5 6 7 8 9 10\n";
        assert_eq!(cpu_ticks(stat), Some((150, 1000)));
        assert_eq!(cpu_ticks("intr 1 2 3"), None);
        assert_eq!(cpu_ticks(""), None);
        assert_eq!(mem_mib("MemTotal: 1 kB\n"), None);
    }

    #[test]
    fn free_huge_pages_are_not_used_memory() {
        let m = "MemTotal: 10485760 kB\nMemAvailable: 2097152 kB\nHugePages_Total: 2048\n\
                 HugePages_Free: 1024\nHugepagesize: 2048 kB\n";
        // 8192 MiB not available, 2048 MiB of them a pool nobody is using.
        assert_eq!(mem_mib(m), Some((10240, 6144)));
    }

    #[test]
    fn a_gpu_the_inventory_does_not_name_is_still_named_to_a_page() {
        let r = sampler("x86", None, &["NVIDIA 10de:2236"]).sample(Instant::now());
        let told = fleet_core::machine::clean(&r, "a-host");
        assert_eq!(told.gpu_name.as_deref(), Some("NVIDIA device 2236"));
    }

    #[test]
    fn each_graviton_family_has_its_generation() {
        for (kind, is) in [
            ("c7g.metal", "AWS Graviton3"),
            ("c7gn.large", "AWS Graviton3E"),
            ("hpc7g.4xlarge", "AWS Graviton3E"),
        ] {
            assert_eq!(graviton(kind), Some(is), "{kind}");
        }
    }

    #[test]
    fn the_facts_come_from_proc() {
        let r =
            sampler("x86", Some("g4dn.metal"), &["Tesla T4", "Tesla T4"]).sample(Instant::now());
        assert_eq!(r.instance_type.as_deref(), Some("g4dn.metal"));
        assert_eq!(
            r.cpu_model.as_deref(),
            Some("Intel(R) Xeon(R) Platinum 8259CL CPU @ 2.50GHz")
        );
        assert_eq!(r.cpus, Some(2));
        assert_eq!(r.mem_total_mib, Some(386000));
        assert_eq!(r.mem_used_mib, Some(20000));
        assert_eq!((r.gpus, r.gpu_name.as_deref()), (Some(2), Some("Tesla T4")));
        assert_eq!(r.kernel.as_deref(), Some("6.12.1-example"));
        assert_eq!(r.load1, Some(3.25));
        // Rates need two readings.
        assert_eq!((r.cpu_pct, r.net_rx_bps), (None, None));
    }

    #[test]
    fn an_arm_host_is_named_by_its_instance_type_or_not_at_all() {
        let named = |t| sampler("arm", t, &[]).sample(Instant::now()).cpu_model;
        assert_eq!(named(Some("c7g.metal")).as_deref(), Some("AWS Graviton3"));
        assert_eq!(named(Some("m8g.large")).as_deref(), Some("AWS Graviton4"));
        assert_eq!(named(Some("z9q.metal")), None);
        assert_eq!(named(None), None);
    }

    #[test]
    fn rates_are_over_the_time_between_two_readings() {
        let dir = tempfile::tempdir().unwrap();
        for f in [
            "proc/stat",
            "proc/meminfo",
            "proc/net/route",
            "proc/net/dev",
        ] {
            let to = dir.path().join(f);
            std::fs::create_dir_all(to.parent().unwrap()).unwrap();
            std::fs::copy(fixture("x86").join(f), to).unwrap();
        }
        let cfg = MachineCfg {
            instance_type: None,
            root: dir.path().to_path_buf(),
        };
        let mut s = Sampler::new(&cfg, &[]);
        let t0 = Instant::now();
        s.sample(t0);
        // 300 more ticks busy of 400 more, 500 more bytes in and 2000 out on ens5.
        std::fs::write(
            dir.path().join("proc/stat"),
            "cpu  400 0 50 900 50 0 0 0 0 0\n",
        )
        .unwrap();
        let dev = std::fs::read_to_string(dir.path().join("proc/net/dev"))
            .unwrap()
            .replace("1000000 100", "1000500 101")
            .replace("2000000 100", "2002000 101");
        std::fs::write(dir.path().join("proc/net/dev"), dev).unwrap();
        let r = s.sample(t0 + Duration::from_secs(5));
        assert_eq!(r.cpu_pct, Some(75.0));
        assert_eq!((r.net_rx_bps, r.net_tx_bps), (Some(100.0), Some(400.0)));
    }

    #[test]
    fn the_default_interface_is_ipv4s_or_on_an_ipv6_only_host_ipv6s() {
        let read = |n: &str, f: &str| std::fs::read_to_string(fixture(n).join(f)).unwrap();
        assert_eq!(
            default_interface(&read("x86", "proc/net/route"), "").as_deref(),
            Some("ens5")
        );
        assert_eq!(
            default_interface(
                &read("arm", "proc/net/route"),
                &read("arm", "proc/net/ipv6_route")
            )
            .as_deref(),
            Some("eth0")
        );
        assert_eq!(default_interface("", ""), None);
    }

    /// The first report goes at once and the next one [`REPORT_EVERY_MS`] later, on tokio's
    /// paused clock.
    #[tokio::test(start_paused = true)]
    async fn a_report_goes_at_once_and_then_every_interval() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let start = tokio::time::Instant::now();
        let task = tokio::spawn(report_loop(sampler("x86", None, &[]), tx));
        for i in 0..3u64 {
            let Some(AgentMsg::Health(h)) = rx.recv().await else {
                panic!("no report")
            };
            assert_eq!(h.id, REPORT_ID);
            assert_eq!(h.machine.unwrap().cpus, Some(2));
            assert_eq!(start.elapsed(), Duration::from_millis(i * REPORT_EVERY_MS));
        }
        drop(rx);
        task.await.unwrap();
    }
}
