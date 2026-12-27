//! A pool of rootless network namespaces that are recycled between VMs.
//!
//! Building a rootless VM's namespace (its holder, a TAP, a bridge, pasta) and destroying
//! it holds the kernel's `rtnl_mutex` for milliseconds, and the mutex is one for the whole
//! host. `fcvm netpool serve` builds a number of namespaces ahead of time and lends each to
//! one VM at a time, so a clone's start takes a namespace that exists and its stop gives it
//! back.
//!
//! # Ownership
//!
//! One pool process per data directory and user ([`proto::dir`]): it holds `pool.lock` for
//! its life and listens on `pool.sock`. Every holder and every pasta is the pool's child,
//! armed with `PR_SET_PDEATHSIG`, so nothing of a pool outlives it. A clone never starts a
//! pool: that would be a process with no parent to die with.
//!
//! # The lease
//!
//! A claim is one connection to `pool.sock` ([`client::claim`]). The pool answers it with a
//! free namespace: descriptors of its user and network namespaces, a channel to its holder
//! for sockets in it, and the TAP's name. The connection is the lease. Nothing is written
//! down, so nothing can be left behind: the kernel closes the connection when the last
//! process that holds it exits.
//!
//! The clone alone holding the lease would not be enough. A killed clone's descriptors
//! close before its VMM has been told to die, and the pool would lend the namespace while
//! that VMM still had its TAP. So the VMM inherits the lease across its exec
//! ([`crate::utils::NamespaceParams::keep_fds`]), and the connection reads end-of-file only
//! when the clone and its VMM have both closed it, the VMM by exiting. A process closes its
//! files partway through its exit, so at that moment the VMM may not be a zombie yet; it
//! runs no more of its own code and has no descriptor of the TAP.
//!
//! # Reset
//!
//! At the end of a lease the pool has the namespace's pasta forget its guest (a reset over
//! pasta's control socket, `crate::network::pesto`), has the holder remove
//! what a VM's use leaves ([`crate::network::netns_agent::reset`]) and compares the
//! namespace's [fingerprint](crate::network::fingerprint) with the one taken when it was
//! built. A namespace that differs is destroyed and built again. Its generation counts the
//! leases it has had; a namespace of generation 2 or more has been recycled.
//!
//! A claim that finds no namespace free waits for one that is being reset, half a second at
//! most ([`server::CLAIM_WAIT`]), and no more claims wait than namespaces are being reset. A
//! refused clone builds a namespace of its own, under the `rtnl_mutex` the resets need: a pool
//! that refused while many were in reset slowed its own resets and stayed empty (#3009).
//!
//! # Destroying
//!
//! The kernel destroys a namespace in a worker after its last process has exited, a batch
//! of dead namespaces under one `rtnl_mutex` hold, and on kernels before Linux
//! 25ae123db10b each bridge in the batch costs an `rcu_barrier()` under it: 14 ms a
//! namespace on a 192-CPU host, measured (`bench/start-rate/pieces/RESULTS.md`). A thousand
//! at once stop every network change on the host for 15 s. The pool therefore destroys one
//! namespace at a time, [`server::DESTROY_SPACING`] apart.
//!
//! # The TUN stack
//!
//! A pool started with `--rootless-stack tun` builds its namespaces with a TUN device in
//! place of pasta's TAP, and lends them to clones on the TUN stack only: the stack is part
//! of the key. The pool runs no forwarder. The clone a namespace is lent to asks the holder
//! for the TUN on its own channel and runs the forwarder (`crate::network::tun_forward`)
//! for its guest, as an unpooled clone does, so one clone's traffic never shares a process
//! with another's. The clone stops its forwarder before it gives the namespace back, its
//! flows and their host sockets go with it, and the holder empties the TUN's queue when it
//! adopts the next lessee, so the next tenant inherits nothing of the last.
//!
//! A clone's published TCP ports are its own too: it listens on the host and relays each
//! connection through a socket the holder makes in the namespace. It stops the relays before
//! it gives the namespace back, and the reset destroys the TCP sockets a killed one left.
//!
//! # What is not pooled
//!
//! A clone with a published port on the pasta stack or a published UDP port, an isolated namespace, a cold boot, and any clone when
//! no pool runs or no namespace is free or about to be take the path they always took, through the same
//! builder. On the pasta stack published ports wait for pasta to report whether it bound a
//! forward added through its control socket; until then a pooled pasta has no forwards. A
//! published UDP port needs a filter on the namespace's TAP until the restore is acknowledged
//! (`crate::network::udp_gate`), which the reset does not undo.

use std::path::Path;

pub mod client;
pub mod proto;
pub mod server;
pub mod slots;

/// `fcvm netpool serve` as the child of a process whose VMs use the pool. It waits for a pool
/// that still holds the data directory's lock, which the pool of a parent restarted a moment ago
/// does while it drains, and says so in the parent's log ([`server::SUPERVISED_LOG`]).
pub fn command(fcvm_bin: &Path, size: server::Size) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(fcvm_bin);
    command.args(["netpool", "serve", "--slots", &size.slots.to_string()]);
    if size != server::Size::fixed(size.slots) {
        command.args(["--ready", &size.ready.to_string()]);
    }
    command
        .arg("--wait")
        .env("RUST_LOG", server::SUPERVISED_LOG)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::inherit());
    command
}
