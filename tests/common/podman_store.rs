//! The one lock on the podman store that the tests of a lane share. A build holds it shared and
//! a removal holds it alone, so a build never reads an image that is being removed (#3235:
//! `checking if cached image exists from a previous build: getting top layer info: layer not
//! known`). Builds do not wait for each other here, and running an image takes no lock.
//!
//! Tests reach `podman build`, `rmi`, `untag` and `system prune` through these functions only
//! (`tests/test_podman_store_lock.rs`).

use anyhow::{ensure, Context, Result};
use std::path::Path;
use std::process::{Command, Output};

const STORE_LOCK: &str = "/tmp/fcvm-image-store.lock";

fn locked(shared: bool, args: &[&str]) -> Result<Output> {
    let lock = fcvm::utils::open_lock_file_for_all_users(Path::new(STORE_LOCK))
        .context("opening the podman store lock")?;
    if shared {
        lock.lock_shared()
    } else {
        lock.lock()
    }
    .context("locking the podman store")?;
    Command::new("podman")
        .args(args)
        .output()
        .with_context(|| format!("running podman {args:?}"))
}

/// `podman build` with `args`, on this thread. The output is returned whatever the status.
pub fn podman_build_blocking(args: &[&str]) -> Result<Output> {
    let mut line = vec!["build"];
    line.extend_from_slice(args);
    locked(true, &line)
}

/// A removal from the store (`rmi`, `untag` or `system prune`, with its arguments), on this
/// thread. The output is returned whatever the status.
pub fn podman_remove_blocking(args: &[&str]) -> Result<Output> {
    ensure!(
        matches!(args, ["rmi" | "untag", ..] | ["system", "prune", ..]),
        "not a removal: podman {args:?}"
    );
    locked(false, args)
}

async fn off_the_runtime(run: fn(&[&str]) -> Result<Output>, args: &[&str]) -> Result<Output> {
    let args: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
    tokio::task::spawn_blocking(move || {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        run(&args)
    })
    .await
    .context("the podman task")?
}

/// [`podman_build_blocking`] from async code: the wait for the lock takes no runtime thread.
pub async fn podman_build(args: &[&str]) -> Result<Output> {
    off_the_runtime(podman_build_blocking, args).await
}

/// [`podman_remove_blocking`] from async code.
pub async fn podman_remove(args: &[&str]) -> Result<Output> {
    off_the_runtime(podman_remove_blocking, args).await
}
