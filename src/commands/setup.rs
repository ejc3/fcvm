use anyhow::{Context, Result};

use crate::cli::args::SetupArgs;
use crate::paths;
use crate::setup::rootfs::{generate_config, get_kernel_profile, load_config};

/// Run setup to download kernel and create rootfs.
///
/// This downloads the released default kernel and creates the Layer 2 rootfs (~10GB).
/// The rootfs creation downloads Ubuntu cloud image and installs podman, taking 5-10 minutes.
pub async fn cmd_setup(args: SetupArgs) -> Result<()> {
    // Record --config before anything reads config. The --install-host-kernel
    // branch below returns early, so a later placement leaves that path reading
    // the discovered config instead of the requested one.
    if let Some(path) = args.config.as_deref() {
        crate::setup::rootfs::set_config_path(path);
    }

    // Handle --generate-config: write default config and exit
    if args.generate_config {
        let config_path = generate_config(args.force, args.build_config)?;
        println!("Generated config at: {}", config_path.display());
        println!("\nCustomize the config file, then run:");
        println!("  sudo fcvm setup");
        return Ok(());
    }

    // For host kernel install only, use temp paths (no btrfs needed)
    if args.install_host_kernel {
        if args.kernel_profile.is_none() {
            anyhow::bail!("--install-host-kernel requires --kernel-profile");
        }
        let profile_name = args.kernel_profile.as_ref().unwrap();

        // Use /tmp for kernel build (no btrfs required)
        paths::init_with_paths("/tmp/fcvm-kernel", "/tmp/fcvm-kernel");
        crate::paths::ensure_dir("/tmp/fcvm-kernel/kernels")?;
        // Store temps of host kernel builds killed before they finished (crate::reclaim).
        crate::reclaim::reclaim_abandoned().await;

        let profile = get_kernel_profile(profile_name)?.ok_or_else(|| {
            anyhow::anyhow!("kernel profile '{}' not found in config", profile_name)
        })?;

        println!(
            "Building and installing host kernel with profile '{}'...",
            profile_name
        );

        // Build the profile kernel
        let profile_kernel_path =
            crate::setup::ensure_kernel(profile_name, true, args.build_kernels)
                .await
                .context("building profile kernel")?;
        println!("  ✓ Kernel built: {}", profile_kernel_path.display());

        // Install as host kernel
        println!("\nInstalling host kernel with fcvm patches...");
        crate::setup::install_host_kernel(&profile, host_kernel_boot_args(&profile))
            .await
            .context("installing host kernel")?;

        return Ok(());
    }

    // Only the tmpfs base for VM states: nothing of the store is needed but its owner.
    if args.runtime_dir {
        let data_dir = match std::env::var_os("FCVM_DATA_DIR") {
            Some(dir) => std::path::PathBuf::from(dir),
            None => std::path::PathBuf::from(load_config(args.config.as_deref())?.0.paths.data_dir),
        };
        let (base, rule) = install_runtime_base(&data_dir)?;
        println!("  ✓ {} is ready for VM states", base.display());
        println!(
            "  ✓ {} makes it at every boot (remove that file to undo)",
            rule.display()
        );
        return Ok(());
    }

    // Build the pinned VMMs from source for vmm.yml and exit. Before the store setup: the
    // builds need only the assets directory, and the publishing runner has no btrfs.
    if let Some(dir) = args.vmm_artifacts.as_deref() {
        let (config, _, _) = load_config(args.config.as_deref())?;
        paths::init_from_loaded_config(&config);
        crate::paths::ensure_dir(paths::assets_dir())
            .with_context(|| format!("creating {}", paths::assets_dir().display()))?;
        return write_vmm_artifacts(&config, std::path::Path::new(dir)).await;
    }

    // Make the default profile's runtime assets and write them, with this fcvm, as a bundle
    // for runner-bundle.yml, then exit. Before the store setup for the same reason as above.
    if let Some(dir) = args.runner_bundle.as_deref() {
        let config_path = crate::setup::rootfs::find_config_file(args.config.as_deref())?;
        let (config, _, _) = load_config(args.config.as_deref())?;
        paths::init_from_loaded_config(&config);
        crate::paths::ensure_dir(paths::assets_dir())
            .with_context(|| format!("creating {}", paths::assets_dir().display()))?;
        return write_runner_bundle(&config, &config_path, std::path::Path::new(dir)).await;
    }

    // Load config and initialize paths (with helpful error if config missing). Before the
    // store setup, which makes the assets directory: when that is the data directory,
    // paths::ensure_dir makes it holding an entry only once it knows the data directory.
    let (config, _, _) = load_config(args.config.as_deref())?;
    paths::init_from_loaded_config(&config);

    // Ensure btrfs storage is ready (creates loopback if needed)
    // This must be done before accessing any paths under the configured assets_dir
    crate::setup::ensure_storage(args.config.as_deref()).context("initializing storage")?;

    // Store temps of setups killed before they finished (crate::reclaim). A setup under
    // sudo reclaims root's records, which no rootless launch reads.
    crate::reclaim::reclaim_abandoned().await;

    // Build the optional Cloud Hypervisor backend binary (#632) and exit. CH is an
    // optional VMM backend, so it is built on demand via `--cloud-hypervisor` rather
    // than on every setup (a CH build is as slow as a firecracker build).
    if args.cloud_hypervisor {
        let ch = config.cloud_hypervisor.as_ref().ok_or_else(|| {
            anyhow::anyhow!(
                "--cloud-hypervisor requires a [cloud_hypervisor] section (repo + commit) in the config"
            )
        })?;
        println!("Building Cloud Hypervisor backend...");
        let path = crate::setup::ensure_cloud_hypervisor(ch, true)
            .await
            .context("setting up cloud-hypervisor")?;
        println!("  ✓ Cloud Hypervisor ready: {}", path.display());
        return Ok(());
    }

    // Where VM states are kept (`crate::runtime_dir`). Root makes the owner's tmpfs
    // directory and has it made at every boot. Without it a user's states are kept in
    // the data directory, which works everywhere and is slower.
    let data_dir = paths::data_dir();
    if nix::unistd::geteuid().is_root() {
        match install_runtime_base(&data_dir) {
            Ok((base, rule)) => println!(
                "  ✓ VM states on tmpfs: {} (made at every boot by {})",
                base.display(),
                rule.display()
            ),
            Err(error) => println!(
                "  ! VM states stay in the data directory, where starts are slower: {error:#}"
            ),
        }
    } else if !runtime_base_exists(&data_dir) {
        println!(
            "  VM states are kept in the data directory. For faster starts, once: \
             sudo fcvm setup --runtime-dir"
        );
    }

    println!("Setting up fcvm (this may take 5-10 minutes on first run)...");

    // Ordinary setup downloads the released default artifact. Any source-kernel
    // release job can bootstrap it locally with --build-kernels when the release
    // is not published yet; the per-artifact flock serializes concurrent setup.
    //
    // A forced rebuild of the default profile itself must not fetch it first: the
    // fetch would take a file a runner kept from an earlier job, or fail where no
    // release exists yet, before the rebuild it was asked for (#957).
    let rebuilds_default =
        rebuilds_the_default_kernel(args.force_build_kernels, args.kernel_profile.as_deref());
    let kernel_path = if rebuilds_default {
        crate::setup::rebuild_kernel_from_source("default")
            .await
            .context("rebuilding the default kernel from source")?
    } else {
        crate::setup::ensure_kernel("default", true, args.build_kernels)
            .await
            .context("setting up kernel")?
    };
    println!("  ✓ Kernel ready: {}", kernel_path.display());

    // Build the pinned pasta if configured in [pasta] section (rootless
    // networking requires it when configured — see src/setup/pasta.rs)
    if let Some(path) = crate::setup::ensure_pasta(config.pasta.as_ref())
        .await
        .context("setting up pasta")?
    {
        println!("  ✓ Pasta ready: {}", path.display());
    }

    // Build the pinned libseccomp if configured in [libseccomp] section: the
    // static archive every Firecracker source build below links (see
    // src/setup/libseccomp.rs). A Firecracker build makes it too when it is
    // missing; here it is a step of its own, with its own line.
    if let Some(path) = crate::setup::ensure_libseccomp(config.libseccomp.as_ref())
        .await
        .context("setting up libseccomp")?
    {
        println!("  ✓ libseccomp ready: {}", path.display());
    }

    // Build default Firecracker if configured in [firecracker] section
    // The [firecracker] config is applied to explicit default profiles at load time.
    if config.firecracker.is_some() {
        let default_profile = crate::setup::rootfs::get_kernel_profile("default")?
            .ok_or_else(|| anyhow::anyhow!("default kernel profile not found in config"))?;
        crate::setup::ensure_profile_firecracker(&default_profile, "default")
            .await
            .context("setting up default firecracker")?;
    }

    // Setup kernel profile if requested — must happen BEFORE rootfs creation
    // because btrfs rootfs needs the profile kernel to boot the setup VM
    if let Some(profile_name) = &args.kernel_profile {
        let profile = get_kernel_profile(profile_name)?.ok_or_else(|| {
            anyhow::anyhow!("kernel profile '{}' not found in config", profile_name)
        })?;

        println!(
            "\nSetting up kernel profile '{}': {}",
            profile_name, profile.description
        );

        // Download or build the profile kernel. --force-build-kernels bypasses
        // the download so a release refresh cannot republish the artifact it
        // was asked to replace.
        let profile_kernel_path = if rebuilds_default {
            kernel_path.clone()
        } else if args.force_build_kernels {
            crate::setup::rebuild_kernel_from_source(profile_name)
                .await
                .context("rebuilding profile kernel from source")?
        } else {
            crate::setup::ensure_kernel(profile_name, true, args.build_kernels)
                .await
                .context("setting up profile kernel")?
        };
        println!(
            "  ✓ Profile kernel ready: {}",
            profile_kernel_path.display()
        );

        // Build profile firecracker if needed
        crate::setup::ensure_profile_firecracker(&profile, profile_name)
            .await
            .context("setting up profile firecracker")?;

        // A profile that pins an NVIDIA driver gets its driver image, built
        // against this profile's kernel.
        if profile.nvidia.is_some() {
            let image = crate::setup::ensure_nvidia_driver_image(profile_name, true)
                .await
                .context("setting up NVIDIA driver image")?;
            println!("  ✓ NVIDIA driver image ready: {}", image.display());
        }
    }

    // Resolve rootfs type: CLI override > kernel profile config > default (ext4)
    let rootfs_type = crate::setup::resolve_rootfs_type(
        args.rootfs_type.as_ref(),
        args.kernel_profile.as_deref().unwrap_or("default"),
    );

    // Ensure rootfs exists (creates Layer 2 if missing)
    let rootfs_path = crate::setup::ensure_rootfs(true, rootfs_type.as_deref())
        .await
        .context("setting up rootfs")?;
    println!("  ✓ Rootfs ready: {}", rootfs_path.display());

    // Ensure fc-agent initrd exists
    let initrd_path = crate::setup::ensure_fc_agent_initrd(true)
        .await
        .context("setting up fc-agent initrd")?;
    println!("  ✓ Initrd ready: {}", initrd_path.display());

    if let Some(profile_name) = &args.kernel_profile {
        println!("\nFor '{}' profile, use:", profile_name);
        println!(
            "  fcvm podman run --kernel-profile {} --privileged ...",
            profile_name
        );
    }

    println!("\nSetup complete! You can now run VMs with: fcvm podman run ...");

    Ok(())
}

/// Whether setup rebuilds the default kernel from source in place of fetching it:
/// only when it was asked to force-build the default profile itself.
fn rebuilds_the_default_kernel(force_build_kernels: bool, kernel_profile: Option<&str>) -> bool {
    force_build_kernels && kernel_profile == Some("default")
}

/// Make the tmpfs base of `data_dir`'s owner and its tmpfiles.d rule
/// (`crate::runtime_dir::install_base`).
fn install_runtime_base(
    data_dir: &std::path::Path,
) -> Result<(std::path::PathBuf, std::path::PathBuf)> {
    use crate::runtime_dir::{install_base, Host, RUN, TMPFILES_DIR};
    use std::path::Path;
    install_base(
        data_dir,
        Path::new(RUN),
        Path::new(TMPFILES_DIR),
        &Host::current()?,
    )
}

/// Whether the tmpfs base of `data_dir`'s owner is there.
fn runtime_base_exists(data_dir: &std::path::Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(data_dir).is_ok_and(|metadata| {
        std::path::Path::new(crate::runtime_dir::RUN)
            .join(format!("fcvm-{}", metadata.uid()))
            .is_dir()
    })
}

/// Build every pinned VMM from source into the store and copy each binary, with a
/// manifest.json of `[vmm_artifacts]` entries, to `dir` (`fcvm setup --vmm-artifacts`).
async fn write_vmm_artifacts(
    config: &crate::setup::rootfs::Plan,
    dir: &std::path::Path,
) -> Result<()> {
    use crate::setup::vmm_artifacts::VmmArtifact;
    crate::paths::ensure_dir(dir).with_context(|| format!("creating {}", dir.display()))?;
    let arch = std::env::consts::ARCH;
    let libc = crate::setup::kernel::libc_version_tag();
    let mut files: Vec<VmmArtifact> = Vec::new();
    let mut add = |path: &std::path::Path, commit: &str| -> Result<()> {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .context("a built VMM has no file name")?
            .to_string();
        if files.iter().any(|f| f.name == name) {
            return Ok(());
        }
        let copy = dir.join(&name);
        std::fs::copy(path, &copy)
            .with_context(|| format!("copying {} to {}", path.display(), copy.display()))?;
        let sha256 = crate::commands::snapshot_export::sha256_hex(&copy)?;
        println!("  {name} {sha256}");
        files.push(VmmArtifact {
            name,
            commit: commit.to_string(),
            arch: arch.to_string(),
            libc: libc.clone(),
            sha256,
        });
        Ok(())
    };
    let mut profiles: Vec<_> = config
        .kernel_profiles
        .iter()
        .filter_map(|(name, by_arch)| {
            by_arch
                .get(crate::setup::rootfs::config_arch())
                .map(|p| (name, p))
        })
        .filter(|(_, p)| p.is_published() && p.firecracker_repo.is_some())
        .collect();
    profiles.sort_by(|a, b| a.0.cmp(b.0));
    for (name, profile) in profiles {
        let commit = profile
            .firecracker_commit
            .clone()
            .with_context(|| format!("profile {name} builds Firecracker from no pinned commit, so nothing can be published for it"))?;
        if let Some(path) =
            crate::setup::kernel::ensure_profile_firecracker_from(profile, name, false)
                .await
                .with_context(|| format!("building Firecracker for profile {name}"))?
        {
            add(&path, &commit)?;
        }
    }
    if let Some(ch) = config.cloud_hypervisor.as_ref() {
        let path = crate::setup::ensure_cloud_hypervisor(ch, false)
            .await
            .context("building Cloud Hypervisor")?;
        add(&path, &ch.commit)?;
    }
    let manifest = dir.join("manifest.json");
    std::fs::write(&manifest, serde_json::to_vec_pretty(&files)?)
        .with_context(|| format!("writing {}", manifest.display()))?;
    println!("Wrote {} builds and {}", files.len(), manifest.display());
    Ok(())
}

/// Make the default profile's kernel, pasta, Firecracker and fc-agent initrd in the store and
/// write them with this fcvm, its fc-agent and the config to `dir` (`fcvm setup
/// --runner-bundle`). The rootfs is not made: an image that boots its own disks does not need it.
async fn write_runner_bundle(
    config: &crate::setup::rootfs::Plan,
    config_path: &std::path::Path,
    dir: &std::path::Path,
) -> Result<()> {
    let mut assets = vec![crate::setup::ensure_kernel("default", true, false)
        .await
        .context("setting up kernel")?];
    if let Some(path) = crate::setup::ensure_pasta(config.pasta.as_ref())
        .await
        .context("setting up pasta")?
    {
        assets.push(path);
    }
    // The static archive a Firecracker source build links; the bundle does not carry it.
    crate::setup::ensure_libseccomp(config.libseccomp.as_ref())
        .await
        .context("setting up libseccomp")?;
    if let Some(profile) = bundled_firecracker_profile(config) {
        if let Some(path) = crate::setup::ensure_profile_firecracker(profile, "default")
            .await
            .context("setting up default firecracker")?
        {
            assets.push(path);
        }
    }
    assets.push(
        crate::setup::ensure_fc_agent_initrd(true)
            .await
            .context("setting up fc-agent initrd")?,
    );
    let fcvm = std::env::current_exe().context("finding this fcvm")?;
    let fc_agent = crate::setup::rootfs::find_fc_agent_binary()?;
    let files = stage_runner_bundle(
        &paths::assets_dir(),
        &assets,
        &[
            ("fcvm", fcvm.as_path()),
            ("fc-agent", fc_agent.as_path()),
            ("rootfs-config.toml", config_path),
        ],
        dir,
    )?;
    println!("Wrote {} files and MANIFEST to {}", files, dir.display());
    Ok(())
}

/// The default profile, when it builds a Firecracker the bundle must carry: its repo may come
/// from the global `[firecracker]` section (copied into the profile at load) or from the profile
/// itself, so the profile decides, not the global section.
fn bundled_firecracker_profile(
    config: &crate::setup::rootfs::Plan,
) -> Option<&crate::setup::rootfs::KernelProfile> {
    config
        .kernel_profiles
        .get("default")
        .and_then(|by_arch| by_arch.get(crate::setup::rootfs::config_arch()))
        .filter(|profile| profile.firecracker_repo.is_some())
}

/// Copy `assets` (files under `assets_dir`) to `assets/` at the same relative paths, with each
/// one's siblings named `<file>.<suffix>` (Firecracker's confinement filters) except the store's
/// `.lock` files, and `extras` to `<name>`, then write `MANIFEST`: `fcvm <version>`,
/// `libc <tag>` (the libc tag pasta's and Firecracker's names carry, which a consumer's libc must
/// match for fcvm to resolve them) and one `<sha256>  ./<path>` line per file, sorted by path.
/// Everything is written into a private directory beside `out`, which is then renamed to `out`.
/// The rename fails when `out` is not empty, so two runs never mix files in one bundle and a
/// failed run leaves nothing at `out`. Returns the number of files copied.
fn stage_runner_bundle(
    assets_dir: &std::path::Path,
    assets: &[std::path::PathBuf],
    extras: &[(&str, &std::path::Path)],
    out: &std::path::Path,
) -> Result<usize> {
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    // Stage beside the destination itself, not beside a spelling of it: the parent of `.` or
    // `out/.` is the destination.
    let out = if out.exists() {
        std::fs::canonicalize(out).with_context(|| format!("resolving {}", out.display()))?
    } else {
        std::path::absolute(out).with_context(|| format!("resolving {}", out.display()))?
    };
    let out = out.as_path();
    let parent = out
        .parent()
        .with_context(|| format!("{} has no parent directory", out.display()))?
        .to_path_buf();
    crate::paths::ensure_dir(&parent).with_context(|| format!("creating {}", parent.display()))?;
    let staging = tempfile::Builder::new()
        .prefix(".runner-bundle-")
        .tempdir_in(&parent)
        .with_context(|| format!("making a staging directory in {}", parent.display()))?;
    let root = staging.path().to_path_buf();
    // tempfile makes the directory 0700; the bundle is read by whoever runs fcvm.
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755))
        .with_context(|| format!("opening {} to every user", root.display()))?;
    let mut copied: Vec<PathBuf> = Vec::new();
    let mut copy = |from: &Path, rel: PathBuf| -> Result<()> {
        let to = root.join(&rel);
        if let Some(parent) = to.parent() {
            crate::paths::ensure_dir(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        std::fs::copy(from, &to)
            .with_context(|| format!("copying {} to {}", from.display(), to.display()))?;
        copied.push(rel);
        Ok(())
    };
    for asset in assets {
        let rel = asset.strip_prefix(assets_dir).with_context(|| {
            format!("{} is not under {}", asset.display(), assets_dir.display())
        })?;
        copy(asset, Path::new("assets").join(rel))?;
        let name = asset
            .file_name()
            .and_then(|n| n.to_str())
            .with_context(|| format!("{} has no file name", asset.display()))?;
        let parent = asset.parent().context("an asset has no directory")?;
        let mut siblings: Vec<PathBuf> = Vec::new();
        for entry in
            std::fs::read_dir(parent).with_context(|| format!("reading {}", parent.display()))?
        {
            let entry = entry.with_context(|| format!("reading {}", parent.display()))?;
            let file_name = entry.file_name();
            let Some(n) = file_name.to_str() else {
                continue;
            };
            if !n.starts_with(&format!("{name}.")) || n.ends_with(".lock") {
                continue;
            }
            let kind = entry
                .file_type()
                .with_context(|| format!("reading {}", entry.path().display()))?;
            if kind.is_file() {
                siblings.push(entry.path());
            }
        }
        siblings.sort();
        for sibling in siblings {
            let rel = sibling.strip_prefix(assets_dir)?.to_path_buf();
            copy(&sibling, Path::new("assets").join(rel))?;
        }
    }
    for (name, from) in extras {
        copy(from, PathBuf::from(name))?;
    }
    copied.sort();
    let mut manifest = format!(
        "fcvm {}\nlibc {}\n",
        env!("CARGO_PKG_VERSION"),
        crate::setup::kernel::libc_version_tag()
    );
    for rel in &copied {
        let sha = crate::commands::snapshot_export::sha256_hex(&root.join(rel))?;
        manifest.push_str(&format!("{sha}  ./{}\n", rel.display()));
    }
    std::fs::write(root.join("MANIFEST"), manifest)
        .with_context(|| format!("writing {}", root.join("MANIFEST").display()))?;
    // rename(2) replaces an empty directory and refuses one with entries (ENOTEMPTY or
    // EEXIST), so `out` is claimed in one step. On failure `staging` is removed when dropped.
    std::fs::rename(&root, out).map_err(|e| {
        anyhow::anyhow!(
            "{} is not empty, or cannot take the bundle staged at {}: {e}",
            out.display(),
            root.display()
        )
    })?;
    let _kept = staging.keep();
    Ok(copied.len())
}

#[cfg(test)]
mod runner_bundle_tests {
    use super::stage_runner_bundle;
    use std::fs;

    fn sha(bytes: &[u8]) -> String {
        use sha2::{Digest, Sha256};
        hex::encode(Sha256::digest(bytes))
    }

    #[test]
    fn stages_assets_with_their_filters_and_writes_a_sorted_manifest() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("store");
        fs::create_dir_all(store.join("firecracker")).unwrap();
        fs::create_dir_all(store.join("initrd")).unwrap();
        let fc = store.join("firecracker/firecracker-default-abc.bin");
        fs::write(&fc, b"fc").unwrap();
        fs::write(
            store.join("firecracker/firecracker-default-abc.bin.confined-log-1.bpf"),
            b"bpf",
        )
        .unwrap();
        // Another build in the same store directory is not part of the bundle.
        fs::write(
            store.join("firecracker/firecracker-default-old.bin"),
            b"old",
        )
        .unwrap();
        let initrd = store.join("initrd/fc-agent-123.initrd");
        fs::write(&initrd, b"initrd").unwrap();
        fs::write(store.join("initrd/fc-agent-123.lock"), b"").unwrap();
        // The store's per-build lock file beside the binary stays behind too.
        fs::write(
            store.join("firecracker/firecracker-default-abc.bin.lock"),
            b"",
        )
        .unwrap();
        let exe = tmp.path().join("fcvm-bin");
        fs::write(&exe, b"fcvm").unwrap();
        let out = tmp.path().join("out");

        let n =
            stage_runner_bundle(&store, &[fc, initrd], &[("fcvm", exe.as_path())], &out).unwrap();

        assert_eq!(n, 4);
        assert_eq!(
            fs::read(out.join("assets/firecracker/firecracker-default-abc.bin.confined-log-1.bpf"))
                .unwrap(),
            b"bpf"
        );
        assert!(!out
            .join("assets/firecracker/firecracker-default-old.bin")
            .exists());
        assert!(!out.join("assets/initrd/fc-agent-123.lock").exists());
        assert!(!out
            .join("assets/firecracker/firecracker-default-abc.bin.lock")
            .exists());
        let manifest = fs::read_to_string(out.join("MANIFEST")).unwrap();
        let lines: Vec<&str> = manifest.lines().collect();
        assert_eq!(lines[0], format!("fcvm {}", env!("CARGO_PKG_VERSION")));
        assert_eq!(
            lines[1],
            format!("libc {}", crate::setup::kernel::libc_version_tag())
        );
        assert_eq!(
            &lines[2..],
            &[
                format!(
                    "{}  ./assets/firecracker/firecracker-default-abc.bin",
                    sha(b"fc")
                )
                .as_str(),
                format!(
                    "{}  ./assets/firecracker/firecracker-default-abc.bin.confined-log-1.bpf",
                    sha(b"bpf")
                )
                .as_str(),
                format!("{}  ./assets/initrd/fc-agent-123.initrd", sha(b"initrd")).as_str(),
                format!("{}  ./fcvm", sha(b"fcvm")).as_str(),
            ]
        );
    }

    #[test]
    fn refuses_a_non_empty_output_and_an_asset_outside_the_store() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("store");
        fs::create_dir_all(&store).unwrap();
        let outside = tmp.path().join("elsewhere.bin");
        fs::write(&outside, b"x").unwrap();
        let err =
            stage_runner_bundle(&store, &[outside], &[], &tmp.path().join("out1")).unwrap_err();
        assert!(format!("{err:#}").contains("is not under"), "{err:#}");

        let full = tmp.path().join("full");
        fs::create_dir_all(&full).unwrap();
        fs::write(full.join("left-over"), b"").unwrap();
        let exe = tmp.path().join("fcvm-bin");
        fs::write(&exe, b"fcvm").unwrap();
        let err = stage_runner_bundle(&store, &[], &[("fcvm", exe.as_path())], &full).unwrap_err();
        assert!(format!("{err:#}").contains("is not empty"), "{err:#}");
        // The bundle that lost the claim leaves `full` as it was and no staging directory.
        let names: Vec<String> = fs::read_dir(&full)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(names, ["left-over"]);
        let staged: Vec<String> = fs::read_dir(tmp.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n.starts_with(".runner-bundle-"))
            .collect();
        assert!(staged.is_empty(), "staging left behind: {staged:?}");
    }

    #[test]
    fn an_empty_output_directory_takes_the_bundle() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("store");
        fs::create_dir_all(&store).unwrap();
        let exe = tmp.path().join("fcvm-bin");
        fs::write(&exe, b"fcvm").unwrap();
        let out = tmp.path().join("out");
        fs::create_dir_all(&out).unwrap();
        assert_eq!(
            stage_runner_bundle(&store, &[], &[("fcvm", exe.as_path())], &out).unwrap(),
            1
        );
        assert_eq!(fs::read(out.join("fcvm")).unwrap(), b"fcvm");
    }

    fn set_default_firecracker_repo(plan: &mut crate::setup::rootfs::Plan, repo: Option<&str>) {
        plan.kernel_profiles
            .get_mut("default")
            .and_then(|by_arch| by_arch.get_mut(crate::setup::rootfs::config_arch()))
            .expect("the default profile for this architecture")
            .firecracker_repo = repo.map(str::to_string);
    }

    #[test]
    fn every_user_can_read_the_bundle() {
        // An image unpacks the bundle as root and runs fcvm as another user, and tar keeps
        // the bundle root's mode, so a private (0700) staging directory locks that user out.
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("store");
        fs::create_dir_all(&store).unwrap();
        let exe = tmp.path().join("fcvm-bin");
        fs::write(&exe, b"fcvm").unwrap();
        let out = tmp.path().join("out");
        stage_runner_bundle(&store, &[], &[("fcvm", exe.as_path())], &out).unwrap();
        let mode = fs::metadata(&out).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755, "bundle root mode {mode:o}");
    }

    #[test]
    fn a_destination_named_with_a_dot_stages_beside_it() {
        // `--runner-bundle .` from an empty directory: staging must not land inside it.
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("store");
        fs::create_dir_all(&store).unwrap();
        let exe = tmp.path().join("fcvm-bin");
        fs::write(&exe, b"fcvm").unwrap();
        let out = tmp.path().join("out");
        fs::create_dir_all(&out).unwrap();
        stage_runner_bundle(&store, &[], &[("fcvm", exe.as_path())], &out.join(".")).unwrap();
        assert_eq!(fs::read(out.join("fcvm")).unwrap(), b"fcvm");
    }

    #[test]
    fn a_firecracker_set_only_on_the_default_profile_is_bundled() {
        let mut plan: crate::setup::rootfs::Plan =
            toml::from_str(include_str!("../../rootfs-config.toml")).unwrap();
        plan.firecracker = None;
        set_default_firecracker_repo(&mut plan, None);
        assert!(super::bundled_firecracker_profile(&plan).is_none());
        set_default_firecracker_repo(&mut plan, Some("https://github.com/example/firecracker"));
        assert!(super::bundled_firecracker_profile(&plan).is_some());
    }

    #[test]
    fn the_bundle_is_claimed_by_one_rename_of_a_private_staging_directory() {
        // Two runs into one directory must not interleave their files. A check that the
        // directory is empty followed by copies into it cannot hold that: both runs pass the
        // check. Each run stages privately and claims the directory with one rename.
        let source = include_str!("setup.rs");
        let start = source
            .find("\nfn stage_runner_bundle(")
            .expect("stage_runner_bundle");
        let body = &source[start..start + source[start..].find("\n}\n").unwrap()];
        assert!(
            body.contains(".tempdir_in(&parent)"),
            "no private staging directory"
        );
        assert!(
            body.contains("std::fs::rename(&root, out)"),
            "no claim by rename"
        );
        assert!(
            !body.contains("out.join(&rel)"),
            "files are copied into out directly"
        );
    }
}

/// The parameters `--install-host-kernel` writes to GRUB: the host kernel's own, never the
/// profile's `boot_args`, which are the guest's.
fn host_kernel_boot_args(profile: &crate::setup::rootfs::KernelProfile) -> Option<&str> {
    profile
        .host_kernel
        .as_ref()
        .and_then(|h| h.boot_args.as_deref())
}

#[cfg(test)]
mod host_kernel_boot_args_tests {
    use super::host_kernel_boot_args;
    use crate::setup::rootfs::{Plan, EMBEDDED_CONFIG};

    /// numa=off is the nested guest's. On a two-node host it made each Firecracker's memory
    /// setup cost 0.23 to 0.28 CPU-s against 0.034 to 0.049 without it, so the host kernel
    /// must not take it from the guest's line.
    #[test]
    fn the_host_kernel_boots_without_the_guests_numa_off() {
        let plan: Plan = toml::from_str(EMBEDDED_CONFIG).unwrap();
        let nested = &plan.kernel_profiles["nested"]["arm64"];
        assert!(nested
            .boot_args
            .as_deref()
            .unwrap()
            .split(' ')
            .any(|a| a == "numa=off"));
        let host: Vec<&str> = host_kernel_boot_args(nested).unwrap().split(' ').collect();
        assert_eq!(host, ["kvm-arm.mode=nested", "arm64.nv2"]);
        // The install passes these, not the profile's own.
        let source = include_str!("setup.rs");
        assert!(source.contains(
            "crate::setup::install_host_kernel(&profile, host_kernel_boot_args(&profile))"
        ));
        assert!(!source.contains(&format!(
            "install_host_kernel(&profile, {}",
            "profile.boot_args"
        )));
        for (name, by_arch) in &plan.kernel_profiles {
            for (arch, profile) in by_arch {
                if let Some(args) = host_kernel_boot_args(profile) {
                    assert!(
                        !args.split(' ').any(|a| a == "numa=off"),
                        "{name}.{arch}: the host kernel's boot_args hold numa=off"
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod default_kernel_tests {
    use super::rebuilds_the_default_kernel;

    #[test]
    fn a_forced_default_release_build_rebuilds_instead_of_fetching() {
        assert!(rebuilds_the_default_kernel(true, Some("default")));
        assert!(!rebuilds_the_default_kernel(false, Some("default")));
        // Another profile's forced rebuild still fetches the default kernel it boots.
        assert!(!rebuilds_the_default_kernel(true, Some("nested")));
        assert!(!rebuilds_the_default_kernel(true, None));
    }
}
