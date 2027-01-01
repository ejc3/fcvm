//! `fcvm proxy`, and what `--proxy` changes of a run and of a restore ([`crate::proxy`]).

use anyhow::{bail, Context, Result};

use crate::cli::{NetworkMode, ProxyArgs, ProxyCommands, RootlessStack, RunArgs, SnapshotRunArgs};
use crate::firecracker::FcNetworkMode;
use crate::network::GuestPort;
use crate::proxy::client::Proxies;
use crate::proxy::document::Store;
use crate::storage::SnapshotMetadata;

pub async fn cmd_proxy(args: ProxyArgs) -> Result<()> {
    match args.cmd {
        ProxyCommands::Serve(serve) => {
            let mut stop =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                    .context("watching for SIGTERM")?;
            let listener = tokio::net::TcpListener::bind(serve.listen)
                .await
                .with_context(|| format!("listening on {}", serve.listen))?;
            let address = listener.local_addr()?;
            let cancel = tokio_util::sync::CancellationToken::new();
            let stopped = cancel.clone();
            tokio::spawn(async move {
                tokio::select! {
                    _ = stop.recv() => {}
                    _ = tokio::signal::ctrl_c() => {}
                }
                stopped.cancel();
            });
            let resolver = match serve.resolver {
                Some(resolver) => resolver,
                None => crate::network::host_name_servers()
                    .iter()
                    .filter_map(|server| server.parse().ok())
                    .find(|server: &std::net::Ipv4Addr| !server.is_loopback())
                    .context(
                        "this machine has no name server the VMs could use: give --resolver",
                    )?,
            };
            let config = crate::proxy::server::Config {
                tls: serve.proxy_tls,
                store: serve.store,
                kernel: crate::proxy::kernel::Config {
                    device: serve.device,
                    network: serve.network,
                    table: serve.route_table,
                    mtu: serve.mtu,
                    resolver,
                    nat: serve.nat,
                },
            };
            // For whoever asked for port 0.
            let ready = || println!("listening on {address}");
            crate::proxy::server::serve(listener, config, cancel, ready).await
        }
        ProxyCommands::Forget(forget) => {
            let store = Store::open(&forget.store)?;
            let addresses = match forget.ended {
                true => store.addresses()?,
                false => forget.addresses,
            };
            for address in addresses {
                let Some((document, version)) = store.read(address)? else {
                    bail!("no VM has the address {address}");
                };
                if document.ended || forget.force {
                    if !store.forget(address, &version)? {
                        bail!("the VM at {address} has changed meanwhile");
                    }
                    println!("{address}");
                } else if !forget.ended {
                    bail!(
                        "the VM at {address} has not ended, as far as its proxies know (--force)"
                    );
                }
            }
            Ok(())
        }
        ProxyCommands::Certs(certs) => {
            for made in crate::proxy::tls::make(&certs.dir, &certs.hosts)? {
                println!("{}", made.display());
            }
            Ok(())
        }
    }
}

/// The proxies of `--proxy` and `--proxy-tls`.
pub fn proxies(addresses: &[String], tls: &Option<std::path::PathBuf>) -> Result<Option<Proxies>> {
    if addresses.is_empty() {
        return Ok(None);
    }
    let tls = tls
        .clone()
        .context("--proxy needs --proxy-tls, the directory with this host's certificate")?;
    Ok(Some(Proxies {
        addresses: addresses.to_vec(),
        tls,
    }))
}

/// Settle the options a proxied run implies, and refuse those that name this host's network,
/// which the guest is not on.
pub fn apply_to_run(args: &mut RunArgs) -> Result<()> {
    if !matches!(args.network, NetworkMode::Rootless) {
        bail!("--proxy needs --network rootless");
    }
    for (given, option) in [
        (!args.forward_localhost.is_empty(), "--forward-localhost"),
        (args.host_loopback_ports.is_some(), "--host-loopback-ports"),
        (args.allow_host_metadata, "--allow-host-metadata"),
        (
            args.publish_limit_per_source.is_some(),
            "--publish-limit-per-source",
        ),
    ] {
        if given {
            bail!("{option} is about this host's network, and a VM with --proxy is not on it");
        }
    }
    args.rootless_stack = RootlessStack::Tun;
    // The same address on every host the VM moves to.
    args.dns
        .get_or_insert_with(|| crate::proxy::RESOLVER.to_string());
    Ok(())
}

/// Refuse `snapshot create --move` of a VM that could not go on with its connections.
pub fn require_movable(vm: &crate::state::VmConfig) -> Result<()> {
    if vm.network.proxy.is_none() {
        bail!("--move: this VM has no address of its own; start it with --proxy");
    }
    if vm.hypervisor != crate::hypervisor::Backend::Firecracker {
        bail!("--move works with Firecracker only");
    }
    Ok(())
}

pub fn require_publishable(ports: &[GuestPort]) -> Result<()> {
    if ports.iter().any(|port| port.loopback_client) {
        bail!("--publish .../loopback is not supported with --proxy");
    }
    Ok(())
}

/// Settle what a restore with or without `--proxy` changes of the snapshot's settings.
pub fn apply_to_restore(args: &mut SnapshotRunArgs, meta: &mut SnapshotMetadata) -> Result<()> {
    let moving = meta.network_config.proxy.is_some();
    let resolver = crate::proxy::RESOLVER.to_string();
    if args.proxy.is_empty() {
        if moving {
            bail!(
                "its guest kept its connections (`snapshot create --move`), which only the proxy \
                 that holds them can go on with: restore it with --proxy"
            );
        }
        // The resolver that only a proxy has.
        if meta.dns_override == Some(Some(resolver)) {
            meta.dns_override = Some(None);
        }
        return Ok(());
    }
    if meta.network_mode != FcNetworkMode::Rootless {
        bail!("--proxy needs a snapshot made with --network rootless");
    }
    for (given, option) in [
        (
            !meta.forward_localhost.is_empty(),
            "the snapshot's --forward-localhost",
        ),
        (args.host_loopback_ports.is_some(), "--host-loopback-ports"),
        (args.allow_host_metadata, "--allow-host-metadata"),
        (
            args.publish_limit_per_source.is_some(),
            "--publish-limit-per-source",
        ),
    ] {
        if given {
            bail!("{option} is about this host's network, and a VM with --proxy is not on it");
        }
    }
    // The guest shows these ports' clients to its programs as local ones, whatever this restore
    // publishes, and at the proxy the clients are anybody.
    require_publishable(&meta.guest_ports())?;
    if moving && !args.publish.is_empty() {
        bail!("--publish: the proxy has this VM's ports open already, and keeps them");
    }
    args.rootless_stack = RootlessStack::Tun;
    if !matches!(&meta.dns_override, Some(Some(_))) {
        meta.dns_override = Some(Some(resolver));
    }
    Ok(())
}
