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
        std::fs::create_dir_all("/tmp/fcvm-kernel/kernels")?;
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
        crate::setup::install_host_kernel(&profile, profile.boot_args.as_deref())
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
        std::fs::create_dir_all(paths::assets_dir())
            .with_context(|| format!("creating {}", paths::assets_dir().display()))?;
        return write_vmm_artifacts(&config, std::path::Path::new(dir)).await;
    }

    // Ensure btrfs storage is ready (creates loopback if needed)
    // This must be done before accessing any paths under the configured assets_dir
    crate::setup::ensure_storage(args.config.as_deref()).context("initializing storage")?;

    // Load config and initialize paths (with helpful error if config missing)
    let (config, _, _) = load_config(args.config.as_deref())?;
    paths::init_from_loaded_config(&config);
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
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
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
