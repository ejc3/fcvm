//! Tests for --user UID:GID mode.
//!
//! Verifies that the container inside the VM runs as the specified user
//! via rootless podman with --userns=keep-id.

#![cfg(feature = "integration-fast")]

mod common;

use anyhow::{Context, Result};

/// A login of the container user in the guest must not take the container's runtime state with
/// it. `/run/user/<uid>` holds podman's run root, and logind mounts a fresh tmpfs over it on a
/// login and removes it on the logout unless logind already owns it (fc-agent's
/// `own_runtime_dir_through_logind`). Without that, the exec after the logout fails with
/// `default OCI runtime "crun" not found`.
#[tokio::test]
async fn test_user_mode_container_survives_a_login_of_its_user() -> Result<()> {
    let (vm_name, _, _, _) = common::unique_names("user-login");
    let uid = 1000;
    let username = nix::unistd::User::from_uid(nix::unistd::Uid::from_raw(uid))
        .ok()
        .flatten()
        .map(|u| u.name)
        .unwrap_or_else(|| format!("u{}", uid));
    let (mut _child, fcvm_pid) = common::spawn_fcvm(&[
        "podman",
        "run",
        "--name",
        &vm_name,
        "--network",
        "rootless",
        "--user",
        &format!("{}:{}", uid, uid),
        common::ALPINE_IMAGE,
        "sleep",
        "300",
    ])
    .await
    .context("spawning fcvm with --user")?;
    common::poll_health_by_pid(fcvm_pid, 300).await?;

    let before = common::exec_in_container(fcvm_pid, &["id", "-u"]).await?;
    assert_eq!(before.trim(), uid.to_string(), "exec before the login");

    let login = common::exec_in_vm(
        fcvm_pid,
        &[
            "su",
            "-",
            &username,
            "-c",
            "true",
            "&&",
            "echo",
            "logged-in",
        ],
    )
    .await?;
    assert!(
        login.contains("logged-in"),
        "su - {username} failed: {login}"
    );
    // logind stops a user's units UserStopDelaySec (10 s) after the last session ends.
    tokio::time::sleep(std::time::Duration::from_secs(15)).await;

    let dir = common::exec_in_vm(
        fcvm_pid,
        &[
            "test",
            "-d",
            &format!("/run/user/{uid}/containers"),
            "&&",
            "echo",
            "present",
            "||",
            "echo",
            "absent",
        ],
    )
    .await?;
    let after = common::exec_in_container(fcvm_pid, &["id", "-u"]).await;
    common::kill_process(fcvm_pid).await;
    assert!(
        dir.contains("present"),
        "/run/user/{uid}/containers is gone after the logout: {dir}"
    );
    let after = after?;
    assert_eq!(
        after.trim(),
        uid.to_string(),
        "exec after the login and logout"
    );
    Ok(())
}

/// Test that --user creates the specified user and runs the container as that user.
/// Verifies: user creation in VM, rootless podman, correct UID/GID in container.
/// Username is auto-injected from host $USER (no --env USER= needed).
#[tokio::test]
async fn test_user_mode_runs_as_specified_uid() -> Result<()> {
    println!("\nUser mode test: container runs as specified user");
    println!("================================================");

    let (vm_name, _, _, _) = common::unique_names("user-mode");
    let uid = 1000;
    let gid = 1000;
    // Username comes from host $USER, auto-injected by fcvm
    // fcvm resolves username from host /etc/passwd for the given UID (like podman keep-id)
    let username = nix::unistd::User::from_uid(nix::unistd::Uid::from_raw(uid))
        .ok()
        .flatten()
        .map(|u| u.name)
        .unwrap_or_else(|| format!("u{}", uid));

    println!(
        "  Starting VM with --user {}:{} (username={})...",
        uid, gid, username
    );
    let (mut _child, fcvm_pid) = common::spawn_fcvm(&[
        "podman",
        "run",
        "--name",
        &vm_name,
        "--network",
        "rootless",
        "--user",
        &format!("{}:{}", uid, gid),
        common::ALPINE_IMAGE,
        "sleep",
        "120",
    ])
    .await
    .context("spawning fcvm with --user")?;

    println!("  fcvm PID: {}", fcvm_pid);
    println!("  Waiting for VM to become healthy...");

    common::poll_health_by_pid(fcvm_pid, 300).await?;
    println!("  VM is healthy");

    // Verify the container process runs as the specified UID
    println!("  Checking container user identity...");
    let id_output = common::exec_in_container(fcvm_pid, &["id"]).await?;
    println!("  Container id output: {}", id_output.trim());

    assert!(
        id_output.contains(&format!("uid={}", uid)),
        "Container should run as uid={}, got: {}",
        uid,
        id_output.trim()
    );
    assert!(
        id_output.contains(&format!("gid={}", gid)),
        "Container should run as gid={}, got: {}",
        gid,
        id_output.trim()
    );

    // Verify the user was created in the VM with the correct name (from host $USER)
    println!("  Checking VM user creation...");
    let passwd_output = common::exec_in_vm(fcvm_pid, &["grep", &username, "/etc/passwd"]).await?;
    println!("  /etc/passwd entry: {}", passwd_output.trim());
    assert!(
        passwd_output.contains(&username),
        "User '{}' should exist in VM /etc/passwd, got: {}",
        username,
        passwd_output.trim()
    );

    // Verify rootless podman storage is separate (under the user's home)
    println!("  Checking rootless podman storage...");
    let storage_output = common::exec_in_vm(
        fcvm_pid,
        &[
            "runuser",
            "-u",
            &username,
            "--",
            "podman",
            "info",
            "--format",
            "{{.Store.GraphRoot}}",
        ],
    )
    .await?;
    println!("  Podman storage root: {}", storage_output.trim());
    assert!(
        !storage_output.contains("/var/lib/containers"),
        "Rootless podman should NOT use /var/lib/containers, got: {}",
        storage_output.trim()
    );

    println!("  Stopping VM...");
    common::kill_process(fcvm_pid).await;

    println!("  PASSED!");
    Ok(())
}

/// Test that --user works with FUSE volume mounts (files readable as target user).
#[tokio::test]
async fn test_user_mode_fuse_mount_readable() -> Result<()> {
    println!("\nUser mode test: FUSE mount readable as user");
    println!("=============================================");

    let (vm_name, _, _, _) = common::unique_names("user-fuse");
    let uid = 1000;
    let gid = 1000;
    // fcvm resolves username from host /etc/passwd for the given UID (like podman keep-id)
    let username = nix::unistd::User::from_uid(nix::unistd::Uid::from_raw(uid))
        .ok()
        .flatten()
        .map(|u| u.name)
        .unwrap_or_else(|| format!("u{}", uid));

    // Create a temp directory with a test file
    let host_dir = tempfile::tempdir().context("creating temp dir")?;
    let test_file = host_dir.path().join("hello.txt");
    std::fs::write(&test_file, "hello from host").context("writing test file")?;

    let map_arg = format!("{}:/mnt/data", host_dir.path().display());

    println!("  Starting VM with --user and --map...");
    let (mut _child, fcvm_pid) = common::spawn_fcvm(&[
        "podman",
        "run",
        "--name",
        &vm_name,
        "--network",
        "rootless",
        "--user",
        &format!("{}:{}", uid, gid),
        "--map",
        &map_arg,
        common::ALPINE_IMAGE,
        "sleep",
        "120",
    ])
    .await
    .context("spawning fcvm with --user and --map")?;

    println!("  fcvm PID: {}", fcvm_pid);
    println!("  Waiting for VM to become healthy...");

    common::poll_health_by_pid(fcvm_pid, 300).await?;
    println!("  VM is healthy");

    // The FUSE mount is at /mnt/data in the VM; the container bind-mounts it
    // Verify the file is readable inside the container
    println!("  Reading test file through FUSE mount in container...");
    let cat_output = common::exec_in_container(fcvm_pid, &["cat", "/mnt/data/hello.txt"]).await?;
    println!("  File content: {}", cat_output.trim());
    assert_eq!(
        cat_output.trim(),
        "hello from host",
        "FUSE mount should be readable as user in container"
    );

    // Verify the file is also readable in the VM as the target user
    println!("  Reading test file as target user in VM...");
    let vm_cat_output = common::exec_in_vm(
        fcvm_pid,
        &[
            "runuser",
            "-u",
            &username,
            "--",
            "cat",
            "/mnt/data/hello.txt",
        ],
    )
    .await?;
    assert_eq!(
        vm_cat_output.trim(),
        "hello from host",
        "FUSE mount should be readable as target user in VM"
    );

    println!("  Stopping VM...");
    common::kill_process(fcvm_pid).await;

    println!("  PASSED!");
    Ok(())
}

/// The guest runs the upstream container runtime the rootfs installs from
/// scripts/container-runtime (podman v6.2.1, crun 1.31, conmon v2.2.1, netavark v2.1.0),
/// for root and for the `--user` account, and podman mounts its store with the kernel's
/// overlay or btrfs: the rootfs has no fuse-overlayfs, so a store that needed one would
/// fail here rather than at a user's first run. The container runs from the image store the
/// host's podman built, read by the guest's podman 6. Podman reads the archive's seccomp
/// profile, which leaves AF_VSOCK sockets open to a container.
#[tokio::test]
async fn the_guest_runs_the_upstream_container_runtime_for_root_and_the_user() -> Result<()> {
    let (vm_name, _, _, _) = common::unique_names("ctr-runtime");
    let uid = 1000;
    let (mut _child, fcvm_pid) = common::spawn_fcvm(&[
        "podman",
        "run",
        "--name",
        &vm_name,
        "--network",
        "rootless",
        "--user",
        &format!("{uid}:{uid}"),
        common::ALPINE_IMAGE,
        "sleep",
        "300",
    ])
    .await
    .context("spawning fcvm with --user")?;
    let result = async {
        common::poll_health_by_pid(fcvm_pid, 300).await?;
        let prefix: Vec<String> = serde_json::from_str(
            &common::exec_in_vm(fcvm_pid, &["cat", "/run/fcvm-podman-cmd-prefix.json"]).await?,
        )
        .context("reading the user's podman command prefix")?;
        assert!(!prefix.is_empty(), "--user gave no podman command prefix");
        let as_user: Vec<&str> = prefix.iter().map(String::as_str).collect();
        for (who, prefix) in [("root", &[][..]), ("the user", &as_user[..])] {
            let mut argv = prefix.to_vec();
            argv.extend(["podman", "info", "--format", "json"]);
            let out = common::exec_in_vm(fcvm_pid, &argv).await?;
            let json = out
                .find('{')
                .map(|at| &out[at..])
                .with_context(|| format!("podman info as {who} printed no JSON: {out}"))?;
            let info: serde_json::Value = serde_json::from_str(json)
                .with_context(|| format!("podman info as {who}: {out}"))?;
            let text = |pointer: &str| info.pointer(pointer).and_then(|v| v.as_str()).unwrap_or("");
            assert_eq!(text("/version/Version"), "6.2.1", "podman as {who}");
            assert_eq!(text("/host/ociRuntime/name"), "crun", "runtime as {who}");
            assert!(
                text("/host/ociRuntime/version").contains("crun version 1.31"),
                "crun as {who}: {}",
                text("/host/ociRuntime/version")
            );
            assert!(
                text("/host/conmon/version").contains("conmon version 2.2.1"),
                "conmon as {who}: {}",
                text("/host/conmon/version")
            );
            assert_eq!(text("/host/networkBackend"), "netavark", "network as {who}");
            assert_eq!(
                text("/host/security/seccompProfilePath"),
                "/usr/share/containers/seccomp.json",
                "seccomp profile as {who}"
            );
            let driver = text("/store/graphDriverName");
            assert!(
                driver == "overlay" || driver == "btrfs",
                "graph driver as {who}: {driver}"
            );
            let options = info
                .pointer("/store/graphOptions")
                .cloned()
                .unwrap_or_default();
            assert!(
                !options.to_string().contains("mount_program"),
                "the store as {who} takes a mount program: {options}"
            );
        }
        // The installed profile lets a container open AF_VSOCK sockets (--vsock-dir), which
        // podman 6's built-in default answers with EPERM.
        let profile: serde_json::Value = serde_json::from_str(
            &common::exec_in_vm(fcvm_pid, &["cat", "/usr/share/containers/seccomp.json"]).await?,
        )
        .context("reading the guest's seccomp profile")?;
        let af_vsock = u64::from(libc::AF_VSOCK as u32);
        let naming_vsock: Vec<&serde_json::Value> = profile["syscalls"]
            .as_array()
            .context("the profile has no syscalls")?
            .iter()
            .filter(|rule| {
                rule["names"]
                    .as_array()
                    .is_some_and(|n| n.iter().any(|n| n == "socket"))
            })
            .filter(|rule| {
                rule["args"].as_array().into_iter().flatten().any(|arg| {
                    arg["index"] == 0 && (arg["value"] == af_vsock || arg["valueTwo"] == af_vsock)
                })
            })
            .collect();
        assert!(
            naming_vsock.is_empty(),
            "the guest's seccomp profile singles out AF_VSOCK: {naming_vsock:?}"
        );
        let id = common::exec_in_container(fcvm_pid, &["id", "-u"]).await?;
        assert_eq!(id.trim(), uid.to_string(), "the container's user");
        anyhow::Ok(())
    }
    .await;
    common::kill_process(fcvm_pid).await;
    result
}
