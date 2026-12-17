use anyhow::{Context, Result};
use tokio::process::Command;
use tracing::{debug, info, warn};

use super::types::{PortMapping, Protocol};

/// Refuse a mapping whose HOSTIP is an IPv6 address.
///
/// Bridged port forwarding is IPv4 DNAT through `iptables`, which has no rule for an
/// IPv6 destination. Without this the mapping fails as an iptables parse error, or is
/// rescoped to the veth address and carries on as if no address had been named.
pub fn require_ipv4_host_addresses(mappings: &[PortMapping]) -> Result<()> {
    for mapping in mappings {
        let Some(host_ip) = mapping.host_ip.as_deref() else {
            continue;
        };
        if host_ip.parse::<std::net::Ipv6Addr>().is_ok() {
            anyhow::bail!(
                "bridged networking cannot publish on the IPv6 host address [{host_ip}]:{}: \
                 its port forwarding is IPv4 iptables DNAT. Use --network routed or \
                 --network rootless for an IPv6 host address.",
                mapping.host_port
            );
        }
    }
    Ok(())
}

/// The iptables rules that publish `mappings` on `guest_ip`, as `-A` rule
/// specifications, four per mapping and in the order they are added: DNAT for traffic
/// arriving from outside, DNAT for locally generated traffic, MASQUERADE so the guest's
/// reply returns, and FORWARD to let the traffic through.
pub fn port_mapping_rules(guest_ip: &str, mappings: &[PortMapping]) -> Vec<String> {
    let mut rules = Vec::with_capacity(mappings.len() * 4);
    for mapping in mappings {
        let proto = match mapping.proto {
            Protocol::Tcp => "tcp",
            Protocol::Udp => "udp",
        };
        // If host_ip is specified, only match packets destined to that IP (security:
        // prevents exposing on all interfaces).
        let destination = mapping
            .host_ip
            .as_ref()
            .map(|host_ip| format!("-d {host_ip} "))
            .unwrap_or_default();
        for chain in ["PREROUTING", "OUTPUT"] {
            rules.push(format!(
                "-t nat -A {chain} {destination}-p {proto} --dport {} -j DNAT --to-destination {guest_ip}:{}",
                mapping.host_port, mapping.guest_port
            ));
        }
        rules.push(format!(
            "-t nat -A POSTROUTING -d {guest_ip} -p {proto} --dport {} -j MASQUERADE",
            mapping.guest_port
        ));
        rules.push(format!(
            "-A FORWARD -p {proto} -d {guest_ip} --dport {} -j ACCEPT",
            mapping.guest_port
        ));
    }
    rules
}

/// One of [`port_mapping_rules`], as the record that lets a later launch remove it
/// (`crate::reclaim`).
pub fn rule_resource(rule: &str) -> crate::reclaim::Resource {
    crate::reclaim::Resource::Rule {
        program: "iptables".to_string(),
        args: rule.split_whitespace().map(str::to_string).collect(),
    }
}

/// Sets up port mapping rules for a VM
///
/// Adds the rules of [`port_mapping_rules`]. Returns them, for cleanup. A rule that
/// cannot be added removes the ones added before it.
pub async fn setup_port_mappings(guest_ip: &str, mappings: &[PortMapping]) -> Result<Vec<String>> {
    if mappings.is_empty() {
        return Ok(Vec::new());
    }

    debug!(
        guest_ip = %guest_ip,
        mappings = mappings.len(),
        "setting up port mappings"
    );

    let mut created_rules: Vec<String> = Vec::new();
    for rule in port_mapping_rules(guest_ip, mappings) {
        let added = Command::new("iptables")
            .args(rule.split_whitespace())
            .output()
            .await
            .with_context(|| format!("adding iptables rule {rule}"));
        let failure = match added {
            Ok(output) if output.status.success() => None,
            Ok(output) => Some(anyhow::anyhow!(
                "failed to add iptables rule {rule}: {}",
                String::from_utf8_lossy(&output.stderr)
            )),
            Err(error) => Some(error),
        };
        if let Some(error) = failure {
            for rule in created_rules.iter().rev() {
                let _ = delete_rule(rule).await;
            }
            return Err(error);
        }
        created_rules.push(rule);
    }
    for mapping in mappings {
        info!(
            host_port = mapping.host_port,
            guest_port = mapping.guest_port,
            proto = ?mapping.proto,
            "port mapping created"
        );
    }
    Ok(created_rules)
}

/// Enables route_localnet on a network interface
///
/// This is required for localhost port forwarding to work. By default, Linux
/// doesn't route packets with 127.0.0.0/8 source to external interfaces.
/// Enabling route_localnet allows DNAT'd packets from localhost to be routed
/// to the guest VM.
pub async fn enable_route_localnet(interface: &str) -> Result<()> {
    let sysctl_path = format!("net.ipv4.conf.{}.route_localnet", interface);

    let output = Command::new("sysctl")
        .args(["-w", &format!("{}=1", sysctl_path)])
        .output()
        .await
        .with_context(|| format!("enabling route_localnet on {}", interface))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        warn!(
            "failed to enable route_localnet on {}: {}",
            interface, stderr
        );
    } else {
        info!(
            interface = %interface,
            "enabled route_localnet for localhost port forwarding"
        );
    }

    Ok(())
}

/// Deletes a single iptables rule
///
/// Converts an -A (append) rule to -D (delete) and executes it.
async fn delete_rule(rule: &str) -> Result<()> {
    let delete_rule = to_delete_rule(rule);

    let output = crate::utils::helper_command("iptables")
        .args(delete_rule.split_whitespace())
        .output()
        .await
        .context("deleting iptables rule")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        // "No chain/target/match", "Bad rule": the rule is gone already.
        if !stderr.contains("No chain")
            && !stderr.contains("does not exist")
            && !stderr.contains("Bad rule")
        {
            anyhow::bail!("deleting iptables rule {rule}: {}", stderr.trim());
        }
    }

    Ok(())
}

fn to_delete_rule(rule: &str) -> String {
    if let Some(rest) = rule.strip_prefix("-A ") {
        format!("-D {}", rest)
    } else {
        rule.replacen(" -A ", " -D ", 1)
    }
}

/// Cleans up port mapping rules for a VM
///
/// Takes the list of rules returned by setup_port_mappings() and removes them.
/// Rules are deleted in reverse order for proper cleanup.
pub async fn cleanup_port_mappings(rules: &[String]) -> Result<()> {
    if rules.is_empty() {
        return Ok(());
    }

    debug!(rules = rules.len(), "cleaning up port mapping rules");

    // Delete in reverse order, every one, and report the ones that stayed.
    let mut failures = Vec::new();
    for rule in rules.iter().rev() {
        if let Err(e) = delete_rule(rule).await {
            warn!(rule = %rule, error = %e, "failed to delete port mapping rule");
            failures.push(format!("{e:#}"));
        }
    }
    anyhow::ensure!(failures.is_empty(), "{}", failures.join("; "));
    Ok(())
}

/// Comment used to tag iptables rules that fcvm added.
///
/// `cleanup_global_nat_if_unused()` only deletes rules carrying this comment, so
/// fcvm never removes NAT configuration an admin or another tool put in place.
const FCVM_RULE_COMMENT: &str = "fcvm-bridged";

/// The subnets bridged guests send from: baseline guests' 172.30.x.y, and the
/// 10.x.y.2 namespace side of a clone's veth.
pub const BRIDGED_EGRESS_SUBNETS: [&str; 2] = ["172.30.0.0/16", "10.0.0.0/8"];

/// The `iptables -t nat` rule (after the chain name) that translates bridged guests'
/// traffic from `subnet` leaving through `iface` (#1735).
///
/// The source match is a subnet the host's own address can be in: 10.0.0.0/8 holds
/// many cloud hosts' VPC address, and a MASQUERADE on it rewrote every connection the
/// host opened. So the rule never matches an address the host owns (`addrtype !
/// --src-type LOCAL`); a guest's address, forwarded through the host, is never one.
/// And it translates to `source`, the default route's source address, which the
/// host's own connections leave from: MASQUERADE takes the uplink's primary address
/// for the next hop's subnet instead, and on a host whose uplink lists another
/// address first (a secondary private address with no public mapping) the guests'
/// traffic left from an address nothing answers. Without a route source the kernel's
/// own choice is the host's choice too, so MASQUERADE is kept.
pub fn global_nat_rule(subnet: &str, iface: &str, source: Option<&str>) -> Vec<String> {
    let mut rule: Vec<String> = [
        "-s",
        subnet,
        "-o",
        iface,
        "-m",
        "addrtype",
        "!",
        "--src-type",
        "LOCAL",
        "-m",
        "comment",
        "--comment",
        FCVM_RULE_COMMENT,
        "-j",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    match source {
        Some(source) => rule.extend(["SNAT".into(), "--to-source".into(), source.to_string()]),
        None => rule.push("MASQUERADE".into()),
    }
    rule
}

/// Held exclusively while the global NAT rules are placed or removed, and shared while a
/// start checks them against [`NAT_RECORD`].
const NAT_LOCK: &str = "bridged-nat.lock";

/// Held shared by every bridged VM from before its start checks the global NAT rules until
/// its stop gives them up ([`NatUse`]). The rules are removed only by a caller that gets it
/// exclusively, which no running bridged VM leaves possible.
const USERS_LOCK: &str = "bridged-users.lock";

/// The global NAT rules the last placement put in POSTROUTING, one per line as the
/// arguments after the chain name, in [`super::HOST_NETWORK_LOCK_DIR`] (tmpfs, empty after
/// a reboot). Written under [`NAT_LOCK`] held exclusively after the rules are in, and
/// removed under it before they are taken out.
const NAT_RECORD: &str = "bridged-nat.placed";

/// A bridged VM's use of the host's global NAT rules: while it is held, no stop removes
/// them. Dropping it gives the use up.
#[derive(Debug)]
pub struct NatUse {
    _users: nix::fcntl::Flock<std::fs::File>,
}

/// The host's IPv4 default route, as `ip -4 route show default` prints its first line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostRoute {
    /// The output link's name (`dev`).
    pub iface: String,
    /// The route's preferred source (`src`), the address the host's own connections leave
    /// from, when the route names one.
    pub source: Option<String>,
}

/// The default route of the calling thread's network namespace, read over netlink.
pub fn read_default_route() -> Result<HostRoute> {
    let mut rtnl = super::rtnl::Rtnl::open().context("opening a netlink socket")?;
    let route = rtnl
        .default_route()
        .context("reading the default route")?
        .ok_or_else(no_default_route)?;
    let oif = route.oif.context(
        "the IPv4 default route names no output link (a route through a nexthop object?), \
         so bridged networking cannot pick an interface to NAT through",
    )?;
    let iface = super::rtnl::link_name(oif)
        .with_context(|| format!("the default route's link {oif} has no name"))?;
    Ok(HostRoute {
        iface,
        source: route.source.map(|a| a.to_string()),
    })
}

/// A host with no IPv4 default route gets its own diagnosis: a host that routes only over
/// IPv6 has none at all.
fn no_default_route() -> anyhow::Error {
    anyhow::anyhow!(
        "this host has no IPv4 default route, so bridged networking cannot \
         pick an interface to NAT through. Hosts that route only over IPv6 \
         hit this; use --network rootless there, or add an IPv4 default \
         route."
    )
}

/// The global NAT rules for `route`, one per subnet of [`BRIDGED_EGRESS_SUBNETS`].
fn global_nat_rules(route: &HostRoute) -> Vec<Vec<String>> {
    BRIDGED_EGRESS_SUBNETS
        .iter()
        .map(|subnet| global_nat_rule(subnet, &route.iface, route.source.as_deref()))
        .collect()
}

/// The content of [`NAT_RECORD`] for `rules`.
fn nat_record(rules: &[Vec<String>]) -> String {
    rules.iter().map(|rule| rule.join(" ") + "\n").collect()
}

fn nat_record_path() -> std::path::PathBuf {
    std::path::Path::new(super::HOST_NETWORK_LOCK_DIR).join(NAT_RECORD)
}

/// Whether [`NAT_RECORD`] names exactly `rules`.
fn nat_record_matches(rules: &[Vec<String>]) -> bool {
    std::fs::read_to_string(nat_record_path()).is_ok_and(|placed| placed == nat_record(rules))
}

/// Remove [`NAT_RECORD`]; one that is not there is removed.
fn remove_nat_record() -> Result<()> {
    let path = nat_record_path();
    match std::fs::remove_file(&path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(e).with_context(|| format!("removing the global NAT record {}", path.display()))
        }
        _ => Ok(()),
    }
}

/// Refuse a host with IP forwarding off (we don't set it: that's a system-wide setting
/// the admin should configure, e.g. via sysctl.conf or cloud-init).
fn require_ip_forwarding() -> Result<()> {
    if let Ok(value) = std::fs::read_to_string("/proc/sys/net/ipv4/ip_forward") {
        if value.trim() != "1" {
            anyhow::bail!(
                "IP forwarding is disabled. Bridged networking requires net.ipv4.ip_forward=1.\n\
                 Enable it with: sudo sysctl -w net.ipv4.ip_forward=1\n\
                 To persist across reboots: echo 'net.ipv4.ip_forward=1' | sudo tee /etc/sysctl.d/99-ip-forward.conf"
            );
        }
    }
    Ok(())
}

/// Enable forwarding on the outbound interface specifically (per-interface forwarding may
/// be disabled even when global ip_forward=1). A write of the value it already has is left
/// out.
fn enable_forwarding_on(iface: &str) {
    let path = format!("/proc/sys/net/ipv4/conf/{iface}/forwarding");
    if std::fs::read_to_string(&path).is_ok_and(|v| v.trim() == "1") {
        return;
    }
    if let Err(e) = std::fs::write(&path, "1") {
        warn!("failed to enable forwarding on {}: {}", iface, e);
    }
}

/// Ensures global NAT is enabled for VM traffic, and returns this VM's use of it.
///
/// Sets up:
/// 1. Verifies IP forwarding is enabled (errors if not — admin must configure)
/// 2. Enables per-interface forwarding on the outbound interface
/// 3. The NAT rule for each of [`BRIDGED_EGRESS_SUBNETS`] (tagged with an fcvm comment
///    so cleanup only ever removes rules fcvm created)
///
/// A start runs no program here unless the rules have to be placed (#2378). It takes
/// [`USERS_LOCK`] shared for the life of the VM before it looks at the rules, so no stop
/// removes them after it has looked, and checks them against [`NAT_RECORD`] under
/// [`NAT_LOCK`] held shared, so starts do not wait for each other. The rules are placed,
/// under [`NAT_LOCK`] held exclusively, when the record is missing or differs from the
/// rules for the current default route. A start that finds no other bridged VM using the
/// rules removes the record first: rules removed while no bridged VM ran (a ruleset
/// reload, an older fcvm's cleanup) are put back by the next start. While bridged VMs run,
/// a rule removed by someone else stays removed until the record is removed too
/// (`rm /run/fcvm/host-network/bridged-nat.placed`).
///
/// flock does not queue a shared request behind a waiting exclusive one, so a stop or a
/// placement waits for a moment when no start holds the NAT lock. A start holds it shared
/// for one route dump and one file read (0.5 ms at the median, 64 starts at a time).
///
/// The interface and the route source are read together from one default route under
/// [`NAT_LOCK`]: a launch that read them earlier could hold an interface the default route
/// has since left, and its replacement would delete the rule a later launch made for the
/// current one.
pub async fn ensure_global_nat() -> Result<NatUse> {
    debug!("ensuring global NAT configuration");
    require_ip_forwarding()?;

    // No other bridged VM uses the rules: nothing vouches for the record, so it goes, and
    // this start places the rules below. Holding the users lock exclusively, no start is
    // between taking its use and trusting the record, and none is placing (both hold a
    // use), so a start that reads the record after this reads one written after a
    // placement that succeeded.
    if let Some(_alone) = super::try_host_network_lock(USERS_LOCK).await? {
        remove_nat_record()?;
    }
    let users = super::acquire_host_network_lock_shared(USERS_LOCK)
        .await
        .context("acquiring the bridged NAT users lock")?;
    let use_ = NatUse { _users: users };

    {
        let _nat_lock = super::acquire_host_network_lock_shared(NAT_LOCK)
            .await
            .context("acquiring bridged NAT lock")?;
        let route = read_default_route()?;
        enable_forwarding_on(&route.iface);
        if nat_record_matches(&global_nat_rules(&route)) {
            debug!("global NAT rules are in place");
            return Ok(use_);
        }
    }

    // Serialize the placement against cleanup_global_nat_if_unused() running in a
    // concurrently stopping fcvm process, and against other placements. Starts that
    // found no record together place the rules once: the others find the record here.
    let _nat_lock = super::acquire_host_network_lock(NAT_LOCK)
        .await
        .context("acquiring bridged NAT lock")?;
    let route = read_default_route()?;
    enable_forwarding_on(&route.iface);
    let rules = global_nat_rules(&route);
    if nat_record_matches(&rules) {
        debug!("global NAT rules were placed by another start");
        return Ok(use_);
    }
    // The record names the rules only while they are exactly the rules it names: a
    // placement that fails part-way leaves no record, and the next start places again.
    remove_nat_record()?;
    for (subnet, rule) in BRIDGED_EGRESS_SUBNETS.iter().zip(&rules) {
        place_global_nat_rule(subnet, rule, &mut |args| {
            Box::pin(async move {
                let output = Command::new("iptables")
                    .args(&args)
                    .output()
                    .await
                    .with_context(|| format!("running iptables {args:?}"))?;
                Ok(IptablesRun {
                    ok: output.status.success(),
                    stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                    stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
                })
            })
        })
        .await?;
    }
    let path = nat_record_path();
    let staged = path.with_extension("placed.tmp");
    std::fs::write(&staged, nat_record(&rules))
        .and_then(|()| std::fs::rename(&staged, &path))
        .with_context(|| format!("recording the global NAT rules in {}", path.display()))?;
    debug!("global NAT configuration complete");
    Ok(use_)
}

/// Removes global NAT rules if no bridged VMs are running
///
/// A bridged VM holds [`USERS_LOCK`] shared while it runs ([`NatUse`]); the caller gives
/// its own use up first. If nobody holds it, removes the record, and then, if no bridged
/// VM's veth (`veth0-*`) remains, the fcvm-tagged rules for both subnets (rules without
/// the fcvm comment were added by someone else and are left alone). IP forwarding is
/// intentionally left enabled (other services may depend on it).
///
/// Tries [`USERS_LOCK`] without waiting, and returns if a use is held; otherwise removes
/// the record before it gives that lock up (a start whose own try failed meanwhile trusts
/// the record), takes [`NAT_LOCK`] exclusively and tries again (a start holds
/// [`USERS_LOCK`] while it waits for [`NAT_LOCK`]). A start that took its use first keeps the rules; one that takes it
/// after waits on [`NAT_LOCK`] and finds no record, so it places them again. No program
/// runs here while a bridged VM remains.
pub async fn cleanup_global_nat_if_unused() -> Result<()> {
    // A stop while other bridged VMs run takes no lock it would wait for: flock queues no
    // shared request behind an exclusive one, so the NAT lock waits for a gap in starts.
    let Some(alone) = super::try_host_network_lock(USERS_LOCK).await? else {
        debug!("other bridged VMs still running, keeping global NAT rules");
        return Ok(());
    };
    // Whoever holds the users lock exclusively removes the record: a start whose own try
    // fails because this one holds it trusts the record, as when another VM holds a use.
    remove_nat_record().context("global NAT rules left in place")?;
    drop(alone);
    // Serialize against ensure_global_nat() in other fcvm processes, then look again: a
    // start may have taken its use since.
    let _nat_lock = super::acquire_host_network_lock(NAT_LOCK)
        .await
        .context("acquiring the bridged NAT lock; global NAT rules left in place")?;
    let Some(_users) = super::try_host_network_lock(USERS_LOCK).await? else {
        debug!("other bridged VMs still running, keeping global NAT rules");
        return Ok(());
    };

    // No use is held, so nothing vouches for the record. Without it the next start places
    // the rules again, whatever this cleanup does below.
    remove_nat_record().context("global NAT rules left in place")?;

    // A bridged VM of an fcvm from before the users lock holds no use; its veth says it
    // is there. Read over netlink, and only once no use is held.
    let mut rtnl = super::rtnl::Rtnl::open().context("opening a netlink socket")?;
    let links = rtnl
        .link_names()
        .context("listing interfaces to see whether bridged VMs remain")?;
    if links.iter().any(|name| name.starts_with("veth0-")) {
        debug!("bridged VM interfaces remain, keeping global NAT rules");
        return Ok(());
    }

    info!("no bridged VMs running, cleaning up global NAT rules");

    // Remove every fcvm-tagged rule for the guests' subnets, whatever its interface
    // or translation: the rule carries the source address the host's default route
    // had when it was added, which can have changed since.
    let listed = crate::utils::helper_command("iptables")
        .args(["-t", "nat", "-S", "POSTROUTING"])
        .output()
        .await
        .context("listing the NAT rules to remove")?;
    anyhow::ensure!(
        listed.status.success(),
        "`iptables -t nat -S POSTROUTING` failed: {}",
        String::from_utf8_lossy(&listed.stderr).trim()
    );
    let mut failures = Vec::new();
    for rule in global_nat_rules_in(&String::from_utf8_lossy(&listed.stdout)) {
        let output = crate::utils::helper_command("iptables")
            .args(["-t", "nat", "-D", "POSTROUTING"])
            .args(&rule)
            .output()
            .await;
        match output {
            Ok(o) if o.status.success() => debug!(?rule, "removed a bridged NAT rule"),
            Ok(o) => failures.push(format!(
                "{rule:?}: {}",
                String::from_utf8_lossy(&o.stderr).trim()
            )),
            Err(e) => failures.push(format!("{rule:?}: {e}")),
        }
    }

    // Note: we intentionally do NOT disable ip_forward here.
    // Other services on the host (Docker, Kubernetes, VPNs, etc.) may depend on
    // IP forwarding being enabled. Since we can't know whether fcvm was the one
    // that enabled it, the safe default is to leave it on.

    anyhow::ensure!(
        failures.is_empty(),
        "removing the shared MASQUERADE rules failed: {}",
        failures.join("; ")
    );
    debug!("global NAT cleanup complete");
    Ok(())
}

/// The fcvm-tagged rules for the guests' subnets in `iptables -t nat -S POSTROUTING`
/// output, as the arguments that follow the chain name.
fn global_nat_rules_in(listing: &str) -> Vec<Vec<String>> {
    listing
        .lines()
        .filter_map(|line| line.strip_prefix("-A POSTROUTING "))
        .map(|rule| {
            rule.split_whitespace()
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .filter(|rule| {
            let has = |a: &str, b: &str| rule.windows(2).any(|w| w[0] == a && w[1] == b);
            has("--comment", FCVM_RULE_COMMENT)
                && BRIDGED_EGRESS_SUBNETS
                    .iter()
                    .any(|subnet| has("-s", subnet))
        })
        .collect()
}

/// What one `iptables` run returned.
pub(crate) struct IptablesRun {
    ok: bool,
    stdout: String,
    stderr: String,
}

/// Runs `iptables` with the given arguments.
type IptablesRunner<'a> = dyn FnMut(
        Vec<String>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<IptablesRun>> + Send>>
    + Send
    + 'a;

/// How many times `place_global_nat_rule` lists the chain and places its rule.
const PLACE_ATTEMPTS: usize = 3;

/// Put `rule` in POSTROUTING for `subnet` and delete the fcvm rules it replaces.
///
/// The rule replaces any fcvm rule for this subnet that differs from it: one added
/// under an earlier route source would otherwise keep translating to an address the
/// host no longer has. It goes where the first of those stood, so it keeps that rule's
/// place among rules others added, and in before they are deleted, so no guest
/// connection leaves untranslated between. The NAT lock does not hold off other
/// firewall writers: a position from the listing can be past the end once one has
/// deleted rules, and a stale rule can be gone already. A refused insert lists the
/// chain again; a stale rule already gone is not a failure.
async fn place_global_nat_rule(
    subnet: &str,
    rule: &[String],
    run: &mut IptablesRunner<'_>,
) -> Result<()> {
    let strings = |args: &[&str]| args.iter().map(|a| a.to_string()).collect::<Vec<_>>();
    let mut last_refusal = String::new();
    for _attempt in 0..PLACE_ATTEMPTS {
        let listed = run(strings(&["-t", "nat", "-S", "POSTROUTING"])).await?;
        anyhow::ensure!(
            listed.ok,
            "`iptables -t nat -S POSTROUTING` failed: {}",
            listed.stderr.trim()
        );
        let (insert, stale) = global_nat_replacement(&listed.stdout, subnet, rule);
        let mut args = match insert {
            Insert::Present => None,
            Insert::At(position) => Some(
                strings(&["-t", "nat", "-I", "POSTROUTING"])
                    .into_iter()
                    .chain([position.to_string()])
                    .collect::<Vec<_>>(),
            ),
            Insert::Append => Some(strings(&["-t", "nat", "-A", "POSTROUTING"])),
        };
        if let Some(args) = args.as_mut() {
            args.extend(rule.iter().cloned());
            let inserted = run(args.clone()).await?;
            if !inserted.ok {
                last_refusal = inserted.stderr.trim().to_string();
                continue;
            }
        }
        for old in stale {
            let mut args = strings(&["-t", "nat", "-D", "POSTROUTING"]);
            args.extend(old.iter().cloned());
            let deleted = run(args).await?;
            let gone = deleted.stderr.contains("does a matching rule exist")
                || deleted.stderr.contains("Bad rule");
            anyhow::ensure!(
                deleted.ok || gone,
                "failed to remove the stale bridged NAT rule {old:?}: {}",
                deleted.stderr.trim()
            );
        }
        return Ok(());
    }
    anyhow::bail!("failed to add the bridged NAT rule {rule:?}: {last_refusal}")
}

/// Where `ensure_global_nat` puts its rule.
#[derive(Debug, PartialEq, Eq)]
enum Insert {
    /// The rule is in the chain already.
    Present,
    /// Before the rule at this 1-based position: the first fcvm rule for the subnet.
    At(usize),
    /// At the end: no fcvm rule for the subnet is in the chain.
    Append,
}

/// What `ensure_global_nat` does to the listed rules for `subnet`: where `wanted`
/// goes, and the fcvm rules for the subnet to delete because they differ from it.
fn global_nat_replacement(
    listing: &str,
    subnet: &str,
    wanted: &[String],
) -> (Insert, Vec<Vec<String>>) {
    let for_subnet = |rule: &[String]| rule.windows(2).any(|w| w[0] == "-s" && w[1] == subnet);
    let ours: Vec<Vec<String>> = global_nat_rules_in(listing)
        .into_iter()
        .filter(|rule| for_subnet(rule))
        .collect();
    // The 1-based position of the first fcvm rule for the subnet among the chain's
    // rules, as `iptables -I` counts them.
    let first = listing
        .lines()
        .filter_map(|line| line.strip_prefix("-A POSTROUTING "))
        .map(|rule| {
            rule.split_whitespace()
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .position(|rule| ours.contains(&rule));
    let insert = if ours.iter().any(|rule| rule == wanted) {
        Insert::Present
    } else if let Some(index) = first {
        Insert::At(index + 1)
    } else {
        Insert::Append
    };
    let stale = ours.into_iter().filter(|rule| rule != wanted).collect();
    (insert, stale)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The bridged NAT rule leaves the host's own traffic alone (#1735). Its source
    /// match is a subnet the host's own address can be in (10.20.30.40 is in
    /// 10.0.0.0/8), and a MASQUERADE there rewrote every connection the host opened
    /// to the uplink's primary address, which had no public mapping: the host lost
    /// IPv4 for as long as a bridged VM ran. The rule now excludes every address the
    /// host owns, and translates to the default route's source address, the one the
    /// host's own connections use.
    #[test]
    fn the_bridged_nat_rule_never_translates_the_hosts_own_traffic() {
        let has = |rule: &[String], run: &[&str]| rule.windows(run.len()).any(|w| w == run);
        for subnet in BRIDGED_EGRESS_SUBNETS {
            for source in [Some("10.20.30.40"), None] {
                let rule = global_nat_rule(subnet, "eth0", source);
                assert!(has(&rule, &["-s", subnet]), "{rule:?}");
                assert!(
                    has(&rule, &["-m", "addrtype", "!", "--src-type", "LOCAL"]),
                    "the rule's source match covers the host's own addresses: {rule:?}"
                );
                match source {
                    Some(source) => assert!(
                        has(&rule, &["-j", "SNAT", "--to-source", source]),
                        "{rule:?}"
                    ),
                    None => assert!(has(&rule, &["-j", "MASQUERADE"]), "{rule:?}"),
                }
            }
        }
    }

    /// A rule added under an earlier route source is replaced, not shadowed: it came
    /// first in the chain and kept translating to the old address.
    #[test]
    fn a_rule_for_an_old_route_source_is_replaced() {
        let wanted = global_nat_rule("10.0.0.0/8", "eth0", Some("10.20.30.40"));
        let old = global_nat_rule("10.0.0.0/8", "eth0", Some("10.20.30.7"));
        let other = global_nat_rule("172.30.0.0/16", "eth0", Some("10.20.30.7"));
        // A rule someone else added for part of the subnet: it keeps its precedence.
        let admins: Vec<String> = "-s 10.42.0.0/16 -o eth0 -j SNAT --to-source 192.0.2.9"
            .split(' ')
            .map(str::to_string)
            .collect();
        let listing = |rules: &[&Vec<String>]| {
            rules
                .iter()
                .map(|rule| format!("-A POSTROUTING {}\n", rule.join(" ")))
                .collect::<String>()
        };
        assert_eq!(
            global_nat_replacement(&listing(&[&admins, &old, &other]), "10.0.0.0/8", &wanted),
            (Insert::At(2), vec![old.clone()])
        );
        assert_eq!(
            global_nat_replacement(&listing(&[&old, &wanted]), "10.0.0.0/8", &wanted),
            (Insert::Present, vec![old.clone()])
        );
        assert_eq!(
            global_nat_replacement(&listing(&[&admins, &other]), "10.0.0.0/8", &wanted),
            (Insert::Append, Vec::<Vec<String>>::new())
        );
    }

    /// A position from the listing can be past the end once another firewall writer
    /// has deleted rules: the refused insert lists the chain again and places the rule
    /// there, and a stale rule someone else already removed is not a failure.
    #[tokio::test]
    async fn a_refused_insert_lists_the_chain_again() {
        let wanted = global_nat_rule("10.0.0.0/8", "eth0", Some("10.20.30.40"));
        let old = global_nat_rule("10.0.0.0/8", "eth0", Some("10.20.30.7"));
        let line = |rule: &[String]| format!("-A POSTROUTING {}\n", rule.join(" "));
        let first = format!(
            "-A POSTROUTING -s 192.0.2.0/24 -j RETURN\n-A POSTROUTING -s 192.0.2.128/25 -j RETURN\n{}",
            line(&old)
        );
        let second = line(&old);
        let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Vec<String>>::new()));
        let mut listings = vec![second, first];
        let seen = calls.clone();
        let mut run = move |args: Vec<String>| {
            seen.lock().unwrap().push(args.clone());
            let reply = match args[2].as_str() {
                "-S" => IptablesRun {
                    ok: true,
                    stdout: listings.pop().unwrap_or_default(),
                    stderr: String::new(),
                },
                // The first insert's position (3) is past the end of the shrunk chain.
                "-I" if args[4] == "3" => IptablesRun {
                    ok: false,
                    stdout: String::new(),
                    stderr: "iptables: Index of insertion too big.".into(),
                },
                "-D" => IptablesRun {
                    ok: false,
                    stdout: String::new(),
                    stderr: "iptables: Bad rule (does a matching rule exist in that chain?)."
                        .into(),
                },
                _ => IptablesRun {
                    ok: true,
                    stdout: String::new(),
                    stderr: String::new(),
                },
            };
            Box::pin(async move { Ok(reply) })
                as std::pin::Pin<Box<dyn std::future::Future<Output = Result<IptablesRun>> + Send>>
        };
        place_global_nat_rule("10.0.0.0/8", &wanted, &mut run)
            .await
            .unwrap();
        let calls = calls.lock().unwrap();
        let verbs: Vec<(&str, &str)> = calls
            .iter()
            .map(|args| {
                (
                    args[2].as_str(),
                    args.get(4).map(String::as_str).unwrap_or(""),
                )
            })
            .collect();
        assert_eq!(
            verbs[..4],
            [("-S", ""), ("-I", "3"), ("-S", ""), ("-I", "1")],
            "{calls:?}"
        );
        assert_eq!(calls[4][2], "-D");
    }

    /// The interface and the route source are read together under the NAT lock, so a
    /// launch never replaces another's rule using an interface it read before the
    /// default route moved; and a start takes its use of the rules before it looks at
    /// them, so no stop removes them after it looked.
    #[test]
    fn the_nat_rule_is_built_from_one_default_route_read_under_the_lock() {
        let source = include_str!("portmap.rs");
        let body = &source[source.find("pub async fn ensure_global_nat(").unwrap()..];
        let body = &body[..body.find("\n}\n").unwrap()];
        assert!(
            body.starts_with("pub async fn ensure_global_nat() -> Result<NatUse>"),
            "ensure_global_nat takes an interface read before its lock"
        );
        let users = body
            .find("acquire_host_network_lock_shared(USERS_LOCK)")
            .unwrap();
        let reads: Vec<usize> = body
            .match_indices("read_default_route()")
            .map(|(at, _)| at)
            .collect();
        assert_eq!(
            reads.len(),
            2,
            "one read in the check, one in the placement"
        );
        let locks: Vec<usize> = body
            .match_indices("_host_network_lock")
            .filter(|(at, _)| {
                body[*at..].starts_with("_host_network_lock_shared(NAT_LOCK)")
                    || body[*at..].starts_with("_host_network_lock(NAT_LOCK)")
            })
            .map(|(at, _)| at)
            .collect();
        assert_eq!(locks.len(), 2, "{locks:?}");
        assert!(
            users < locks[0] && locks[0] < reads[0] && reads[0] < locks[1] && locks[1] < reads[1],
            "the default route is read outside the NAT lock, or the rules are looked at \
             before the start's use of them is held"
        );
        // The check runs no program: everything that runs one comes after the exclusive lock.
        let check = &body[locks[0]..locks[1]];
        assert!(!check.contains("Command::new"), "{check}");
        // A start alone drops the record before it takes its use, holding the users lock
        // exclusively, so no other start trusts a record nothing vouches for.
        let alone = body
            .find("try_host_network_lock(USERS_LOCK)")
            .expect("ensure_global_nat asks whether it is alone");
        let dropped = body.find("remove_nat_record()").unwrap();
        assert!(alone < dropped && dropped < users, "{body}");

        // Cleanup removes the record before the rules, and only with no use held.
        let cleanup = &source[source
            .find("pub async fn cleanup_global_nat_if_unused(")
            .unwrap()..];
        let cleanup = &cleanup[..cleanup.find("\n}\n").unwrap()];
        // A stop while a use is held returns before it waits for the NAT lock. Every hold
        // of the users lock exclusively removes the record before it is given up: a start
        // whose try it made fail trusts the record.
        let first_try = cleanup.find("try_host_network_lock(USERS_LOCK)").unwrap();
        let nat = cleanup.find("acquire_host_network_lock(NAT_LOCK)").unwrap();
        let first_record = cleanup.find("remove_nat_record()").unwrap();
        let given_up = cleanup.find("drop(alone)").unwrap();
        assert!(
            first_try < first_record && first_record < given_up && given_up < nat,
            "{cleanup}"
        );
        let try_users = nat
            + cleanup[nat..]
                .find("try_host_network_lock(USERS_LOCK)")
                .expect("the stop looks at the uses again under the NAT lock");
        // Once no use is held the record goes, whether or not the rules do.
        let record = try_users
            + cleanup[try_users..]
                .find("remove_nat_record()")
                .expect("the record is removed under the NAT lock too");
        let veths = cleanup
            .find("name.starts_with(\"veth0-\")")
            .expect("cleanup keeps the rules while a bridged VM's veth remains");
        let rules = cleanup.find("helper_command(\"iptables\")").unwrap();
        assert!(
            try_users < record && record < veths && veths < rules,
            "{cleanup}"
        );

        // Starts that found no record together place the rules once: under the exclusive
        // lock each looks at the record again before it runs anything.
        let placement = &body[locks[1]..];
        let again = placement
            .find("nat_record_matches(")
            .expect("the placement looks at the record again");
        let dropped = again
            + placement[again..]
                .find("remove_nat_record()")
                .expect("a placement drops the record before it changes a rule");
        assert!(
            dropped < placement.find("Command::new").unwrap(),
            "{placement}"
        );
    }

    /// Cleanup removes fcvm's rules for the guests' subnets in any form, and nothing
    /// else.
    #[test]
    fn cleanup_selects_only_fcvms_rules_for_the_guests_subnets() {
        let listing = "-P POSTROUTING ACCEPT\n\
            -A POSTROUTING -s 10.0.0.0/8 -o eth0 -m comment --comment fcvm-bridged -j MASQUERADE\n\
            -A POSTROUTING -s 172.30.0.0/16 -o eth0 -m addrtype ! --src-type LOCAL -m comment --comment fcvm-bridged -j SNAT --to-source 10.20.30.40\n\
            -A POSTROUTING -d 172.30.1.2/32 -p tcp -m tcp --dport 80 -m comment --comment fcvm-bridged -j MASQUERADE\n\
            -A POSTROUTING -s 10.0.0.0/8 -o eth0 -j MASQUERADE\n";
        let rules = global_nat_rules_in(listing);
        assert_eq!(rules.len(), 2, "{rules:?}");
        assert_eq!(rules[0][..2], ["-s".to_string(), "10.0.0.0/8".to_string()]);
        assert_eq!(
            rules[1][..2],
            ["-s".to_string(), "172.30.0.0/16".to_string()]
        );
    }

    #[test]
    fn an_ipv6_only_host_is_diagnosed_not_reported_as_a_parse_failure() {
        // Measured on a devserver whose only default route is IPv6: `ip route
        // show default` printed nothing, and the old message ended in a colon
        // with nothing after it.
        let text = format!("{:#}", no_default_route());
        assert!(text.contains("no IPv4 default route"), "{text}");
        assert!(
            text.contains("rootless"),
            "must name the way forward: {text}"
        );
    }

    /// The record names the rules for both subnets, one per line, as placed.
    #[test]
    fn the_record_names_each_subnets_rule() {
        let route = HostRoute {
            iface: "eth0".into(),
            source: Some("10.20.30.40".into()),
        };
        let rules = global_nat_rules(&route);
        assert_eq!(rules.len(), BRIDGED_EGRESS_SUBNETS.len());
        let record = nat_record(&rules);
        let lines: Vec<&str> = record.lines().collect();
        for (subnet, line) in BRIDGED_EGRESS_SUBNETS.iter().zip(&lines) {
            assert_eq!(
                *line,
                global_nat_rule(subnet, "eth0", Some("10.20.30.40")).join(" ")
            );
        }
        let moved = HostRoute {
            iface: "eth1".into(),
            ..route.clone()
        };
        assert_ne!(record, nat_record(&global_nat_rules(&moved)));
    }

    fn mapping(host_ip: Option<&str>) -> PortMapping {
        PortMapping {
            host_ip: host_ip.map(str::to_string),
            host_port: 8080,
            guest_port: 80,
            proto: Protocol::Tcp,
            loopback_client: false,
        }
    }

    #[test]
    fn an_ipv6_host_address_is_refused_by_name() {
        let ipv4 = [
            mapping(None),
            mapping(Some("127.0.0.1")),
            mapping(Some("0.0.0.0")),
        ];
        require_ipv4_host_addresses(&ipv4).unwrap();

        for host_ip in ["::", "::1", "2001:db8::1"] {
            let error = require_ipv4_host_addresses(&[mapping(None), mapping(Some(host_ip))])
                .unwrap_err()
                .to_string();
            assert!(error.contains(&format!("[{host_ip}]:8080")), "{error}");
        }
    }

    #[test]
    fn test_delete_rule_conversion() {
        let forward_rule = "-A FORWARD -p tcp -d 172.30.1.2 --dport 80 -j ACCEPT";
        let dnat_rule =
            "-t nat -A PREROUTING -p tcp --dport 8080 -j DNAT --to-destination 172.30.1.2:80";

        let forward_delete = to_delete_rule(forward_rule);
        let dnat_delete = to_delete_rule(dnat_rule);

        assert_eq!(
            forward_delete,
            "-D FORWARD -p tcp -d 172.30.1.2 --dport 80 -j ACCEPT"
        );
        assert_eq!(
            dnat_delete,
            "-t nat -D PREROUTING -p tcp --dport 8080 -j DNAT --to-destination 172.30.1.2:80"
        );
    }

    #[cfg(feature = "privileged-tests")]
    #[tokio::test]
    async fn test_port_mapping_lifecycle() {
        // Test that we can create and cleanup rules (requires root for iptables)
        // Use a scoped host_ip so rules don't conflict with parallel tests
        let veth_ip = "172.30.99.1"; // Fake veth IP for testing
        let guest_ip = "172.30.99.2";
        let mappings = vec![PortMapping {
            host_ip: Some(veth_ip.to_string()), // Scope DNAT to this IP
            host_port: 8080,
            guest_port: 80,
            proto: Protocol::Tcp,
            loopback_client: false,
        }];

        // Setup
        let rules = setup_port_mappings(guest_ip, &mappings)
            .await
            .expect("setup port mappings (requires root)");

        assert_eq!(rules.len(), 4); // DNAT (PREROUTING) + DNAT (OUTPUT) + MASQUERADE + FORWARD

        // Cleanup
        cleanup_port_mappings(&rules).await.unwrap();
    }
}
