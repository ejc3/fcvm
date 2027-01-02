SHELL := /bin/bash

# Guard: never run make as root on the host. Running build plumbing
# as root leaves root-owned files in target/ that break subsequent user builds
# with BrokenPipe errors from nextest finding stale binaries.
# Skip this guard inside containers (where root is normal).
ifeq ($(shell id -u),0)
ifeq ($(wildcard /.dockerenv /run/.containerenv),)
$(error Do not run make as root. Use 'make test-root' as your normal user — it uses sudo only for the test runner)
endif
endif

# Find Rust toolchain bin directory and set PATH
# Prefer stable (has musl target), fall back to any toolchain
RUST_BIN := $(shell command -v cargo >/dev/null 2>&1 && dirname $$(command -v cargo) || \
	(test -x $(HOME)/.cargo/bin/cargo && echo $(HOME)/.cargo/bin) || \
	(ls -d $(HOME)/.rustup/toolchains/stable-*/bin 2>/dev/null | head -1) || \
	(ls -d $(HOME)/.rustup/toolchains/*/bin 2>/dev/null | head -1))
export PATH := $(RUST_BIN):$(PATH)
CARGO_BIN ?= cargo
# Every Cargo command issued by this Makefile holds a shared lease on this
# worktree's target directory.  runner-disk-preflight.sh takes the same lease
# exclusively before pruning idle artifacts, so age-check -> delete cannot race
# a build.  `override` prevents `make CARGO=cargo ...` from silently bypassing
# the safety protocol; CARGO_BIN remains available for toolchain selection.
override CARGO = "$(MAKEFILE_DIR)scripts/cargo-target-run.sh" $(CARGO_BIN) $(CARGO_LOCAL_CONFIG) $(CARGO_CI_CONFIG)

# Custom dependencies bin directory
CUSTOM_DEPS_BIN := /mnt/fcvm-btrfs/deps/bin
ifneq ($(wildcard $(CUSTOM_DEPS_BIN)),)
export PATH := $(CUSTOM_DEPS_BIN):$(PATH)
endif

# Brief notes (see .claude/CLAUDE.md for details):
#   FILTER=x STREAM=1 - filter tests, stream output
#   Assets are content-addressed (kernel by URL SHA, rootfs by script SHA, initrd by binary SHA)
#   Logs: /tmp/fcvm-test-logs/
.PHONY: show-notes
show-notes:
	@echo "━━━ fcvm ━━━  FILTER=$(FILTER) STREAM=$(STREAM)  Assets=SHA-cached  (see .claude/CLAUDE.md)"

.PHONY: test-runner-acceptance
test-runner-acceptance:
	python3 scripts/test-runner-acceptance.py

# Offline CI trust and AWS argument regressions. No credentials or builds.
.PHONY: test-ci-scope
# The tests run record under the real strace, so they get the patched one
# (scripts/ci-install-strace.sh, #2410) first on PATH, built once into ~/.cache.
test-ci-scope:
	bin=$$(bash scripts/ci-install-strace.sh) && PATH="$$bin:$$PATH" python3 scripts/test-ci-stack-scope.py

# scripts/ci-pool/ci_pool.py (pooled CI, docs/ci-pool.md) against a fake gh and temporary
# git repositories. Needs git, jq and Python 3.9 or later; no network.
.PHONY: test-ci-pool
test-ci-pool:
	python3 scripts/test-ci-pool.py

# scripts/vmm-artifacts.py (vmm.yml's publisher and digest recorder) against fixtures. No network.
.PHONY: test-vmm-artifacts
test-vmm-artifacts:
	python3 scripts/test-vmm-artifacts.py

# scripts/check-runner-kernel.py against fixture repositories. Needs git 2.29 and Python 3.11.4
# (tomllib, tarfile's extraction filter, fetch --no-write-fetch-head) or later.
.PHONY: test-runner-kernel
test-runner-kernel:
	python3 -B scripts/test-check-runner-kernel.py

.PHONY: test-ci-security test-ci-workflow-security test-ami-security
test-ci-security: test-ci-workflow-security test-ami-security
test-ci-workflow-security:
	python3 scripts/test-ci-workflows.py
test-ami-security:
	python3 scripts/test-ami-security.py

# Paths (can be overridden via environment)
FUSE_BACKEND_RS ?= /home/ubuntu/fuse-backend-rs
FUSE_BACKEND_RS_OVERRIDE ?=
FUSER ?= /home/ubuntu/fuser

# Container settings
CONTAINER_TAG := fcvm-test:latest

# Per-mode data directories (prevents UID conflicts between test modes)
ROOT_DATA_DIR := /mnt/fcvm-btrfs/root
CONTAINER_DATA_DIR := /mnt/fcvm-btrfs/container
# Where fcvm inside the test container keeps its VM states (FCVM_RUNTIME_DIR). The
# container's fcvm is root with a /run of its own, made new for every run, so by default
# its states would go there, and the data directory, which outlives the run, records where
# its states are: the next run in the same boot would be refused a data directory whose
# runtime directory it cannot see. So the container is given a base on the store, the same
# in every run. It is short because the namespace pool binds each slot's pasta control
# socket at <base>/<key>/boot-<boot>/netpool/<user>/slots/<n>/pasta.ctl, which must fit
# sockaddr_un's 107 bytes: under $(CONTAINER_DATA_DIR)/runtime-dirs it was 114 and every
# pool test timed out (the pool now refuses such a base at start).
CONTAINER_RUNTIME_DIR := /mnt/fcvm-btrfs/crt

# Test options: FILTER=pattern STREAM=1 LIST=1 IGNORED=1
FILTER ?=
ifeq ($(IGNORED),1)
NEXTEST_IGNORED := --run-ignored=all
else
NEXTEST_IGNORED :=
endif

# On IPv6-only hosts, auto-exclude bridged tests (they require IPv4 iptables)
# User can still explicitly run bridged tests with FILTER=bridged
ifeq ($(IPV6_ONLY),1)
ifndef FILTER
# No filter set: exclude bridged tests
NEXTEST_PARTITION := --partition hash:1/2
IPV6_FILTER := -E 'not test(/bridged/)'
else
# User set a filter: respect it (they know what they're doing)
IPV6_FILTER :=
endif
else
IPV6_FILTER :=
endif

# CI runs a representative SUBSET of the active nested (NV2) tests, not all of them.
# Nested tests are the arm64 long pole and do NOT parallelize — they degrade ~3.7x under
# mutual contention (measured before #770 dropped the dsb(sy) patch; see the
# [test-groups.nested-tests] comment in .config/nextest.toml), so concurrency can't shrink
# them. Instead CI runs five that cover the distinct nested risks and skips the rest
# (which still run locally with a normal `make test-root`):
#   - test_nested_run_fcvm_inside_vm  : nesting works at all + /dev/kvm usable in the guest
#   - test_nested_l2_with_large_files : FUSE-over-FUSE data integrity at unbounded max_write
#   - test_nested_l2_nfs              : the NFS-share data path under nesting
#   - test_vsock_integrity_nested     : 2.5 GB of L2 vsock traffic checked byte for byte (arm64)
#   - test_nested_l2_user_space_reads_the_kernels_counter : L1's and L2's EL0 counter against
#                                       the kernel's, 17 to 110 s (arm64; #2249)
# Skipped in CI (still run locally): test_nested_l2_fuse (FUSE path is covered by large_files),
# test_nested_l2_network_fuse / _network_nfs (iperf throughput — the slowest AND flakiest under
# any contention), test_utimensat_pjdfstest_nested_kernel, the three L3 tests (97 to 225 s
# each), test_nested_l4 (1227 to 1424 s) and test_podman_load_over_fuse. The benchmark test
# is #[ignore]'d.
# Gated on CI=true (set by GitHub Actions). Override anytime with an explicit FILTER=...
# Scoped to package(fcvm) so fuse-pipe's fast test_nested_file unit test is NOT excluded.
# Mutually exclusive with IPV6_FILTER in practice — CI runners have an IPv4 route, so
# IPV6_ONLY is never set there (two -E filtersets would be UNIONED, not intersected).
CI ?=
ifndef FILTER
ifeq ($(CI),true)
# Base test-root CI filter: the nested subset (exclude all nested except the five kept).
CI_ROOT_BASE := (not (package(fcvm) & (test(/nested/) | test(/podman_load_over_fuse/))) | test(=test_nested_run_fcvm_inside_vm) | test(=test_nested_l2_with_large_files) | test(=test_nested_l2_nfs) | test(=test_vsock_integrity_nested) | test(=test_nested_l2_user_space_reads_the_kernels_counter))
ifeq ($(FCVM_NO_SNAPSHOT),)
# SnapshotEnabled mode (FCVM_NO_SNAPSHOT unset): ALSO drop test_nested_l2_with_large_files.
# It guards FUSE-over-FUSE DATA INTEGRITY (the corruption the dropped #630 DSB patches once
# fixed, #770) — a live-traffic property independent of the snapshot feature — and it already
# runs in the SnapshotDisabled job (~225s). Under SnapshotEnabled it runs TWICE (cold + restore)
# and the warm run is a 4GB *nested* VM UFFD restore whose page faults go through double Stage-2
# translation (~842s), ~18 min total for zero extra integrity coverage. Snapshot/restore
# correctness is covered by test_startup_snapshot_* and the CH/clone roundtrips. This is the
# single biggest lever on the arm64 SnapshotEnabled long pole (the file copy itself is only ~20s).
CI_NESTED_FILTER := -E '$(CI_ROOT_BASE) & not test(=test_nested_l2_with_large_files)'
else
# SnapshotDisabled mode: keep test_nested_l2_with_large_files (the FUSE-integrity guard runs here).
# Drop the fuzz gym's per-PR scenarios: they take every snapshot they test explicitly, and
# FCVM_NO_SNAPSHOT only turns off the startup snapshot cache, so this lane would rerun the
# same scenarios (the CacheHit origin turns the cache back on for itself).
CI_NESTED_FILTER := -E '$(CI_ROOT_BASE) & not test(/^gym_(hugepage_)?pairs_/)'
endif
endif
endif

# Default log level: fcvm debug, suppress FUSE spam
# Override with: RUST_LOG=debug make test-root
TEST_LOG ?= fcvm=debug,health-monitor=info,fuser=warn,fuse_backend_rs=warn,passthrough=warn
ifeq ($(STREAM),1)
NEXTEST_CAPTURE := --no-capture
endif
ifeq ($(LIST),1)
NEXTEST_CMD := list
else
NEXTEST_CMD := run
endif

# Architecture detection
ARCH := $(shell uname -m)
ifeq ($(ARCH),aarch64)
MUSL_TARGET := aarch64-unknown-linux-musl
else
MUSL_TARGET := x86_64-unknown-linux-musl
endif

# IPv6-only detection: If no IPv4 default route exists, bridged networking won't work
# (bridged uses IPv4 iptables DNAT). Auto-exclude bridged tests on IPv6-only hosts.
HAS_IPV4 := $(shell ip route show default 2>/dev/null | grep -q . && echo 1 || echo 0)
ifeq ($(HAS_IPV4),0)
IPV6_ONLY := 1
$(info Note: IPv6-only host detected - bridged tests will be skipped)
endif


# Build artifacts go in a per-worktree directory on btrfs; scripts/cargo-target-link.sh
# owns the derivation and the symlink, and is the ONLY place that computes the path.
# Overridable so tests/test_cargo_target_link.rs can point it at a temp dir.
BTRFS_ROOT ?= /mnt/fcvm-btrfs
export BTRFS_ROOT
MAKEFILE_DIR := $(dir $(abspath $(lastword $(MAKEFILE_LIST))))
# A Make-only patch leaves the checked-in manifests resolvable by Dependabot.
# Use one absolute path for Cargo, provenance, and the container bind mount.
FUSE_BACKEND_RS_OVERRIDE_PATH := $(if $(strip $(FUSE_BACKEND_RS_OVERRIDE)),$(shell realpath -m -- "$(FUSE_BACKEND_RS_OVERRIDE)"))
CARGO_LOCAL_CONFIG = $(if $(FUSE_BACKEND_RS_OVERRIDE_PATH),--config 'patch."https://github.com/ejc3/fuse-backend-rs.git".fuse-backend-rs.path="$(FUSE_BACKEND_RS_OVERRIDE_PATH)"')
# CI's build profile for this workspace (ci.yml sets FCVM_CI_PROFILE=light): codegen-units=16 and
# no LTO, given to this workspace's cargo commands only. Environment overrides
# (CARGO_PROFILE_RELEASE_*) would also reach the Firecracker and Cloud Hypervisor builds that
# `fcvm setup` runs, which keep their own profiles. Unset, cargo builds the shipped profile.
CARGO_CI_CONFIG = $(if $(filter light,$(FCVM_CI_PROFILE)),--config profile.release.codegen-units=16 --config 'profile.release.lto="off"')
# The pinned cargo-deny cannot consume Cargo's CLI patch configuration.
ifneq ($(FUSE_BACKEND_RS_OVERRIDE_PATH),)
ifneq ($(filter lint,$(MAKECMDGOALS)),)
$(error lint audits the locked Git graph; unset FUSE_BACKEND_RS_OVERRIDE and run make dependency-metadata first, or use make clippy for local code)
endif
endif

# Base test command
# `target` is a symlink into BTRFS_ROOT, created by the cargo-target-link target
# (a prerequisite of every build/test target).
export CARGO_TARGET_DIR := target
# Cargo does not forward global --config to external subcommands.
NEXTEST := $(CARGO) nextest $(NEXTEST_CMD) $(CARGO_LOCAL_CONFIG) $(CARGO_CI_CONFIG) --release
TEST_CONFIG_WRAPPER := ./scripts/with-test-config.sh
# sudo resets the environment, so a caller's FCVM_CONFIG_DIR has to be passed
# through explicitly; without it `fcvm setup` under sudo regenerates and reads
# root's config instead of the caller's isolated one. The recipe shell expands
# "$FCVM_CONFIG_DIR" itself, so spaces and double quotes in the directory
# survive. It is exported only when set, because fcvm rejects an empty value.
ifneq ($(FCVM_CONFIG_DIR),)
export FCVM_CONFIG_DIR
endif
SUDO_FCVM := sudo $(if $(FCVM_CONFIG_DIR),env "FCVM_CONFIG_DIR=$$FCVM_CONFIG_DIR",)
# Extra flags forwarded to every criterion bench recipe (see bench-quick).
#
# Criterion's flags belong to the BENCH BINARY, so they have to follow `--`.
# Given to cargo directly they are rejected by its own argument parser before
# any benchmark starts:
#
#     $ cargo bench -p fuse-pipe --bench throughput --sample-size 10
#     error: unexpected argument '--sample-size' found
#       tip: to pass '--sample-size' as a value, use '-- --sample-size'
#     Usage: cargo bench --package [<SPEC>] --bench [<NAME>] [-- [ARGS]...]
#
# BENCH_SEPARATED is what the recipes interpolate, and it stays empty when
# BENCH_ARGS is, so plain `make bench` carries no trailing separator.
BENCH_ARGS ?=
BENCH_SEPARATED = $(if $(strip $(BENCH_ARGS)),-- $(BENCH_ARGS))

# Where criterion keeps baselines and reports. Pinned to an absolute path
# because criterion's default is not the directory it looks like.
#
# Its second choice after CRITERION_HOME is `$CARGO_TARGET_DIR/criterion`, and
# CARGO_TARGET_DIR here is the relative string `target`, which criterion
# resolves inside the bench binary, whose working directory cargo sets to the
# package root. Every suite was therefore writing to `fuse-pipe/target/criterion`
# while the ownership repair scanned `target/` at the repo root and found
# nothing to do. Overridable so tests can point it at a scratch directory.
CRITERION_HOME ?= $(CURDIR)/target/criterion

# cargo/nextest target runner for the privileged suites. cargo-nextest stays unprivileged
# and only the test binary is elevated, so the `sudo` hop sits in the middle of the process
# tree — and a privilege boundary breaks parent->child teardown in BOTH directions: nextest
# (uid 1000) cannot signal the uid-0 test binary at all, and `sudo` cannot forward the
# SIGKILL that killed it. The elevated test binary is then orphaned-but-alive and its whole
# microVM subtree with it. root-test-runner.sh restores the link with a kernel-enforced
# PR_SET_PDEATHSIG; see that script's header for the measurements.
ROOT_TEST_RUNNER := sudo -E env PATH=$(PATH) $(CURDIR)/scripts/root-test-runner.sh

# Trust class of this run (scripts/ci-trust-class.sh): empty outside CI, else main or pr. The
# container's target directory is keyed by it like the host's (scripts/cargo-target-link.sh), so a
# pull_request job's build output is never mounted into a main job.
CI_TRUST_CLASS := $(shell "$(MAKEFILE_DIR)scripts/ci-trust-class.sh")
CONTAINER_TARGET_SUFFIX := $(if $(CI_TRUST_CLASS),-ci-$(CI_TRUST_CLASS))

# Optional cargo cache directory (for CI caching)
CARGO_CACHE_DIR ?=
ifneq ($(CARGO_CACHE_DIR),)
# CI mode: use cache directory for both registry and target
CONTAINER_TARGET_DIR := $(CARGO_CACHE_DIR)/target$(CONTAINER_TARGET_SUFFIX)
CARGO_CACHE_MOUNT := -v $(CARGO_CACHE_DIR)/registry:/usr/local/cargo/registry
else
# Local mode: use temp directory for target (avoids permission conflicts)
CONTAINER_TARGET_DIR := /tmp/fcvm-container-target$(CONTAINER_TARGET_SUFFIX)
CARGO_CACHE_MOUNT :=
endif
TARGET_MOUNT := -v $(CONTAINER_TARGET_DIR):/workspace/fcvm/target

# Test log directory (mounted into container)
TEST_LOG_DIR := /tmp/fcvm-test-logs

# The test options (FILTER, STREAM, LIST, IGNORED) reach the make inside the container
# through its environment: make exports a variable set on its command line to the
# recipe, and `-e NAME` copies it into the container only when it is set. Passing them
# as arguments instead would need FILTER's own quotes (-E 'test(...)') quoted again.
# Without this, `make container-test-unit FILTER=x` ran every test.
CONTAINER_TEST_OPTIONS := -e FILTER -e STREAM -e LIST -e IGNORED
# CI's build profile (CARGO_CI_CONFIG); unset outside CI, so the container builds the shipped one.
CONTAINER_TEST_OPTIONS += -e FCVM_CI_PROFILE

# Container run command (base)
# Note: Use -v instead of --device for /dev/kvm to preserve group permissions in rootless mode
# See: https://github.com/containers/podman/issues/16701
# The cache mount presents a different inode inside the container. Pass the
# host generation's lease through FD 3 so it also survives the Podman CLI.
CONTAINER_RUN_BASE := "$(MAKEFILE_DIR)scripts/cargo-target-run.sh" \
	/bin/bash -ec 'exec 3<target; flock -s 3; exec "$$@"' -- \
	podman run --preserve-fds=1 --rm --privileged \
	--security-opt label=disable --group-add keep-groups \
	-v .:/workspace/fcvm \
	$(TARGET_MOUNT) \
	-v "$(if $(FUSE_BACKEND_RS_OVERRIDE_PATH),$(FUSE_BACKEND_RS_OVERRIDE_PATH),$(FUSE_BACKEND_RS)):/workspace/fuse-backend-rs" -v $(FUSER):/workspace/fuser \
	$(if $(FUSE_BACKEND_RS_OVERRIDE_PATH),-e FUSE_BACKEND_RS_OVERRIDE=/workspace/fuse-backend-rs) \
	--device /dev/fuse -v /dev/kvm:/dev/kvm -v /dev/userfaultfd:/dev/userfaultfd \
	--ulimit nofile=65536:65536 --ulimit nproc=-1:-1 \
	-v /mnt/fcvm-btrfs:/mnt/fcvm-btrfs \
	-v $(TEST_LOG_DIR):$(TEST_LOG_DIR) $(CARGO_CACHE_MOUNT) \
	-e FCVM_DATA_DIR=$(CONTAINER_DATA_DIR) -e FCVM_RUNTIME_DIR=$(CONTAINER_RUNTIME_DIR) $(CONTAINER_TEST_OPTIONS)

# Container run with high process limits (for parallel test suites)
CONTAINER_RUN := $(CONTAINER_RUN_BASE) --ulimit nproc=65536:65536 --pids-limit=65536

.PHONY: all help build clean clean-test-data check-disk check-host-kernel-build \
	test test-unit test-agent-unit test-fast test-all test-root test-packaging test-ci-infrastructure test-clone-floor-overlap fuzz race-gym _race-gym race-gym-cases \
	_test-unit _test-agent-unit _test-fast _test-all _test-root _setup-fcvm _bench \
	container-build container-test container-test-unit container-test-fast container-test-all container-test-fc-mock \
	container-setup-fcvm container-shell container-clean container-bench \
	cargo-target-link build-host-tools setup-btrfs setup-default release-default-kernel setup-fcvm setup-gpu gpu-host setup-phone phone-emulator phone-system-image phone-test phone-app-test gpu-residue-test gpu-routed-test setup-cloud-hypervisor setup-passt setup-pjdfstest setup-hugepages bench bench-vm bench-hugepages bench-hugepages-test \
	bench-container-import bench-sni-front bench-computesdk bench-gpu-restore proxy-lab moves-lab test-gpu-restore test-computesdk bench-chromium analyze-chromium-request analyze-chromium-campaign bench-clone-latency test-chromium-request test-potatobench test-playwright \
	bench-start-rate-prep bench-start-rate-run bench-start-rate-churn bench-start-rate-teardown test-start-rate \
	bench-start-pieces-build bench-start-pieces test-start-pieces \
	bench-chromium-request-build bench-webkit-request-build bench-webkit-request-golden bench-webkit-request-verify bench-webkit-request-run test-chromium bench-chromium-request-golden bench-chromium-request-verify \
	bench-chromium-corpus bench-chromium-corpus-extra bench-kitesurf-build bench-live-campaign bench-stop \
	bench-chromium-request-run bench-chromium-request-all bench-chromium-hostcdp bench-chromium-fault \
	bench-chromium-request-diag bench-webkit-request-diag test-boot-race test-bench-box build-boot-race-workload \
	bench-chromium-scale check-chromium-scale analyze-chromium-scale report-chromium-scale test-chromium-scale \
	test-chromium-fault \
	bench-quick bench-throughput bench-operations bench-protocol \
	lint fmt update-dependency ssh test-serve-sdk

all: build

help:
	@echo "fcvm Makefile"
	@echo ""
	@echo "Build:"
	@echo "  build              Build fcvm + fc-agent"
	@echo "  build-fc-mock      Build fc-mock (Firecracker mock for container mode)"
	@echo "  update-dependency  Update one Cargo.lock package (PACKAGE=..., optional VERSION=...)"
	@echo "  clean              Remove target directory"
	@echo ""
	@echo "Test (host):"
	@echo "  test-unit          Unit tests only (no VMs, no sudo)"
	@echo "  test-agent-unit    fc-agent unit tests only (no VMs, no sudo)"
	@echo "  test-fast          + quick VM tests (rootless, no sudo)"
	@echo "  test-all           + slow VM tests (rootless, no sudo)"
	@echo "  test-root, test    + privileged tests (bridged, pjdfstest, sudo)"
	@echo "  test-fc-mock       Run tests with fc-mock (no KVM required)"
	@echo "  test-clone-floor-overlap  Reproduce the clone/CH/hugepage lifecycle overlap"
	@echo "  test-ci-infrastructure  Deterministic runner-failure classifier fixtures"
	@echo "  fuzz               Seeded lifecycle chaos fuzz (SEEDS=N|list OPS=M, defaults 1/10)"
	@echo "  race-gym           Race gym: enumerate interleavings of concurrent actors (SCENARIO= PHASE=pairs|walk SCHEDULES= PARALLEL=; REPLAY=<file> [EMIT=<name>])"
	@echo "  race-gym-cases     Run the race gym replays emitted into test_lifecycle_interleave.rs"
	@echo ""
	@echo "Test (container):"
	@echo "  container-test-unit    Unit tests in container"
	@echo "  container-test-fast    + quick VM tests in container"
	@echo "  container-test-all, container-test  + slow VM tests in container"
	@echo "  container-test-fc-mock  fc-mock tests in container (no KVM)"
	@echo ""
	@echo "Container:"
	@echo "  container-build    Build test container"
	@echo "  container-shell    Interactive shell in container"
	@echo "  container-bench    Run benchmarks in container"
	@echo ""
	@echo "Setup:"
	@echo "  setup-btrfs        Create btrfs loopback at /mnt/fcvm-btrfs"
	@echo "  setup-fcvm         Download kernel and create rootfs"
	@echo "  setup-gpu          Build the gpu profile kernel and NVIDIA driver image"
	@echo "  gpu-host           Ready the host's GPUs as a fleet host's boot does (vfio-pci, lock files, hugepages)"
	@echo "  setup-phone        Build the phone profile (gpu + KVM) kernel, Firecracker and driver image"
	@echo "  phone-emulator     Build the Android Emulator from source for the phone (about 25 min once)"
	@echo "  phone-system-image Build the phone's Android system image and tools from AOSP source (x86_64 host)"
	@echo "  phone-test         A phone VM renders on the GPU and moves to GPU2 by warm snapshot (GPU=, GPU2=)"
	@echo "  phone-app-test     Robot Park's scene unit tests and shader check (fleet/phone-app)"
	@echo "  gpu-residue-test   GPU memory residue between VMs (GPU=<pci address>)"
	@echo "  gpu-routed-test    A routed GPU VM and its restore hold their IPv6 address (GPU=<pci address>)"
	@echo "  setup-passt        Build and install the pinned upstream pasta/passt"
	@echo "  setup-pjdfstest    Build pjdfstest"
	@echo "  setup-lint-tools   Install cargo-audit and cargo-deny"
	@echo "  install-host-kernel  Build and install host kernel with patches (requires reboot)"
	@echo "  check-host-kernel-build  Check packages and free space install-host-kernel needs"
	@echo ""
	@echo "Formal models (verify/, Lean 4):"
	@echo "  verify             Check the models: every proof and every recorded break (lake build), the axiom"
	@echo "                     sweeps, the gate tests, the 19 small wake-up searches, the boundary drift check and search"
	@echo "  verify-search      Run all 76 wake-up searches against search.expected (45 min of CPU, 3.3 GB; JOBS=7: 8 min, 3.3 GB each)"
	@echo "  verify-harness     Compare the model's kernel rules with the kernel's own functions"
	@echo "  verify-gate-search Run the exhaustive search of the snapshot network boundary (about 5 seconds)"
	@echo "  verify-gate-drift  Compare the boundary model's restore order with the order fc-agent's tests pin"
	@echo "  verify-resume-search Run the exhaustive search of arm64 timer and interrupt state across restore (RESUME_ARGS=traces|spins|mutants)"
	@echo "  verify-counter-probe Measure what a counter write does on this host's arm64 KVM (needs kvm-arm.mode=nested)"
	@echo ""
	@echo "Kernel patches:"
	@echo "  kernel-patch-create PROFILE=nested NAME=0004-fix FILE=fs/fuse/dir.c"
	@echo "  kernel-patch-edit PROFILE=nested PATCH=0002"
	@echo "  kernel-patch-validate PROFILE=nested"
	@echo ""
	@echo "SDK:"
	@echo "  test-serve-sdk     Run ComputeSDK E2E test (requires Node.js 22+; starts VMs)"
	@echo ""
	@echo "Benchmarks:"
	@echo "  bench              Run fuse-pipe benchmarks"
	@echo "  bench-vm           Run VM benchmarks (exec, clone)"
	@echo "  bench-hugepages    Run hugepages benchmark (32GB VM, 16GB dirty)"
	@echo "  bench-hugepages-test  Run hugepages benchmark (2GB VM, 256MB dirty)"
	@echo "  bench-container-import  Compare podman load vs direct image mount"
	@echo "  bench-sni-front    GPU host IPv4 front: first-frame latency direct vs through it"
	@echo "  bench-computesdk   ComputeSDK Burst TTI against fcvm serve (CONCURRENCY=, ITERATIONS=, BURSTS=)"
	@echo "  bench-gpu-restore  Cache-hit GPU VM restore latency, N runs (needs vfio-pci bound GPUs)"
	@echo "  moves-lab          The moves demo on one machine, with its faults (SECONDS=60, IDLE=0; needs bird2, sudo)"
	@echo "  proxy-lab          VMs moving between hosts through two proxies with BGP (needs bird2, sudo)"
	@echo "  bench-chromium     Chromium shared-nothing clone bench (egress x memory matrix)"
	@echo "  bench-chromium-request-build   Build the request-bench container image"
	@echo "  bench-webkit-request-build     Build the WebKit request-bench container image"
	@echo "  bench-chromium-request-golden  Create golden snapshot (TAG=, HUGEPAGES=1, NETMODE=, GUEST_ENV=)"
	@echo "  bench-chromium-request-verify  Prove CDP hops on a restored clone (TAG=)"
	@echo "  bench-chromium-request-run     Measured run (TAG=, BACKEND=, UFFD_MODE=, UFFD_PREFETCH=, REPS=, WARMUP=, ARMS=, RESULTS=)"
	@echo "  bench-chromium-request-all     Full chain: image, golden, verify, run"
	@echo "  bench-chromium-request-diag    In-guest load diagnostics, one traced render per clone, serve always --uffd-prefetch off (TAG=, BACKEND=, UFFD_MODE=, DIAG_URLS=, DIAG_REPS=, DIAG_EXPECT_IPS=, DIAG_MAX_LOAD_MS=, RESULTS=)"
	@echo "  bench-webkit-request-diag      WebKit twin of bench-chromium-request-diag (TAG=, BACKEND=, DIAG_URLS=, DIAG_REPS=, DIAG_EXPECT_IPS=, DIAG_MAX_LOAD_MS=, RESULTS=)"
	@echo "  bench-chromium-corpus         Corpus campaign, orchestrator frozen per run (TAG=, CPU=, PHASE=, NETMODE=)"
	@echo "  bench-chromium-corpus-extra   Host-control and matched-memory corpus campaign (PHASES=, RESULTS=)"
	@echo "  bench-kitesurf-build          Build the pinned Kitesurf engine for PHASES=kitesurf (KITESURF_DIR=)"
	@echo "  bench-live-campaign           fcvm + Browser Run over the live corpus, one host, one window (LIVE_STAMP=, CPU=, REPS=, WARMUP=, BR_REPS=)"
	@echo "  bench-stop                    Stop all bench processes, reap stray VMs, restore dnsmasq"
	@echo "  bench-chromium-hostcdp         Host direct-CDP baseline (COMPARISON_LABEL=standalone CPU_BUDGET=unlimited; CPUS= needs CPU_BUDGET=vm-matched)"
	@echo "  bench-chromium-fault           Page-fault bench (FAULT_OUT= required; needs bench.sh goldens)"
	@echo "  analyze-chromium-request  Re-run publication gates for RESULTS=/path/to/run"
	@echo "  analyze-chromium-campaign  Index retained CAMPAIGN_RUNS='run1 run2' into CAMPAIGN_OUT=path"
	@echo "  test-chromium          Run ALL bench unit tests (what CI runs)"
	@echo "  test-gpu-restore       Run bench/gpu-restore/summarize.py's unit tests"
	@echo "  test-computesdk        Run bench/computesdk/run.sh's output-directory checks"
	@echo "  test-playwright        Run the Playwright packages' tests on real VMs"
	@echo "  test-chromium-request  Run the request benchmark's deterministic unit tests"
	@echo "  build-boot-race-workload  Build bench/boot-race's static workload binary (aarch64 musl)"
	@echo "  test-bench-box        Run the tests of bench/box, which runs benchmarks on a machine of their own"
	@echo "  test-boot-race        Run bench/boot-race's workload and page renderer tests"
	@echo "  bench-chromium-scale  Open-loop FILE/UFFD Chromium request scalability run"
	@echo "  check-chromium-scale  Validate the SCALE_* variables and their schedule, no VM"
	@echo "  analyze-chromium-scale  Validate a scale run and write deterministic JSON"
	@echo "  report-chromium-scale   Validate a scale run and write plain Markdown"
	@echo "  test-chromium-scale  Run the scale harness's deterministic unit tests"
	@echo "  test-chromium-fault  Run the fault harness's deterministic unit tests"
	@echo "  bench-clone-latency  Clone spawn->exec-ready latency (LABEL=, N=)"
	@echo "  bench-start-rate-prep/-run/-teardown  Snapshot clones reaching healthy per second (OUT=, PREP=, COUNT=, CONCURRENCY=, NETWORK=, UFFD=1)"
	@echo "  bench-start-rate-churn                The start rate held with ALIVE clones up, each for LIFETIME, in a namespace pool (PREP=, OUT=, ALIVE=, LIFETIME=, CONCURRENCY=, DURATION=)"
	@echo "  bench-start-pieces[-build]            One piece of a clone start, N times at C (PIECE=, OUT=, COUNT=, CONCURRENCY=, ALIVE=)"
	@echo ""
	@echo "Pooled CI (docs/ci-pool.md): python3 scripts/ci-pool/ci_pool.py build|publish|flush|status|bisect|land|cost|failures"
	@echo ""
	@echo "Other:"
	@echo "  lint               Run linting (auto-installs tools if needed)"
	@echo "  fmt                Format code"
	@echo "  clean-test-data    Remove VM disks, snapshots, state (keeps cached assets)"
	@echo "  check-disk         Check disk space requirements"
	@echo ""
	@echo "Options: FILTER=pattern STREAM=1 LIST=1"
# Point this worktree's target/ at its own directory on btrfs.
#
# Every entry point that invokes cargo must depend on this. `make build` had no
# such prerequisite, so a fresh worktree created a REAL target/ on the root
# filesystem — which is nearly full — silently defeating the whole arrangement.
.PHONY: cargo-target-link
cargo-target-link:
	@BTRFS_ROOT="$(BTRFS_ROOT)" "$(MAKEFILE_DIR)scripts/cargo-target-link.sh"

# One lease per RECIPE, for the recipes that reach through target/ outside
# Cargo.
#
# cargo-target-run.sh leases the published generation for the length of one
# Cargo process. A concurrent make waiting to republish target/ is granted the
# exclusive lease the moment that process exits, so a recipe that writes a file
# through the link and then reads it back can read a generation its own build
# never wrote. make runs a recipe line as `$(SHELL) $(.SHELLFLAGS) "<line>"`,
# so naming the wrapper as a target-specific SHELL puts the whole line inside
# one shared lease; each such line names the targets below, and
# makefile_leases_every_raw_target_access pins that no raw target/ access is
# left outside one.
#
# `private` keeps the wrapper off the prerequisites, whose recipes run before
# target/ exists (cargo-target-link is what creates it). It is deliberately NOT
# the Makefile-wide SHELL: that also governs parse-time $(shell ...) and every
# recipe of every target, including in the scratch checkouts that
# tests/test_dep_provenance.rs stages with a partial scripts/ directory, where
# every recipe line then dies with `Error 127`.
TARGET_LEASE_SHELL := $(MAKEFILE_DIR)scripts/cargo-target-run.sh

# Disk space check - fails if either root or btrfs is too full
# Requires 10GB free on root (for cargo target) and 15GB on btrfs (for VMs)
check-disk: cargo-target-link
	@# Ensure test log directory exists for container mounts
	@mkdir -p $(TEST_LOG_DIR)
	@# Fix advisory-db ownership (sudo/non-sudo mixing corrupts it)
	@sudo chown -R $$(id -u):$$(id -g) "$$HOME/.cargo/advisory-db" 2>/dev/null || true
	@sudo chown -R $$(id -u):$$(id -g) "$$HOME/.cargo/advisory-dbs" 2>/dev/null || true
	@# Symlink ~/.cargo and target/ to btrfs so cargo builds don't fill root filesystem
	@if [ -d /mnt/fcvm-btrfs ] && ! [ -L "$$HOME/.cargo" ]; then \
		if [ -d "$$HOME/.cargo" ]; then \
			echo "==> Moving existing ~/.cargo to /mnt/fcvm-btrfs/cargo..."; \
			sudo rm -rf /mnt/fcvm-btrfs/cargo; \
			mv "$$HOME/.cargo" /mnt/fcvm-btrfs/cargo; \
		elif [ ! -e "$$HOME/.cargo" ]; then \
			mkdir -p /mnt/fcvm-btrfs/cargo; \
		fi; \
		ln -sf /mnt/fcvm-btrfs/cargo "$$HOME/.cargo"; \
		echo "==> Symlinked ~/.cargo → /mnt/fcvm-btrfs/cargo"; \
	fi
	@# Self-heal a wiped cargo home. The btrfs above is ephemeral and can be reset
	@# out from under us, leaving ~/.cargo a dangling symlink. cargo can't restore
	@# itself, so recreate the symlink's TARGET dir (mkdir through a dangling symlink
	@# fails, so operate on the readlink'd path) and relink the rustup toolchain
	@# shims; the registry re-downloads on the next build.
	@if [ -L "$$HOME/.cargo" ] && ! [ -e "$$HOME/.cargo/bin/cargo" ]; then \
		echo "==> cargo home wiped; restoring toolchain..."; \
		TGT=$$(readlink "$$HOME/.cargo"); \
		mkdir -p "$$TGT/bin"; \
		TCBIN=$$(ls -d "$$HOME"/.rustup/toolchains/*/bin 2>/dev/null | head -1); \
		if [ -n "$$TCBIN" ]; then \
			for b in cargo rustc cargo-clippy clippy-driver rustfmt cargo-fmt rustdoc; do \
				[ -e "$$TCBIN/$$b" ] && ln -sf "$$TCBIN/$$b" "$$TGT/bin/$$b"; \
			done; \
			echo "==> Restored cargo shims from $$TCBIN into $$TGT/bin"; \
		else echo "==> WARNING: no rustup toolchain found to restore cargo from"; fi; \
	fi
	@# Ensure cargo-nextest (the test runner; a separate install from rustup).
	@if ! PATH="$$HOME/.cargo/bin:$$PATH" $(CARGO) nextest --version >/dev/null 2>&1; then \
		echo "==> Installing cargo-nextest..."; \
		case "$$(uname -m)" in aarch64|arm64) NURL=https://get.nexte.st/latest/linux-arm ;; *) NURL=https://get.nexte.st/latest/linux ;; esac; \
		mkdir -p "$$HOME/.cargo/bin"; \
		curl -LsSf "$$NURL" | tar zxf - -C "$$HOME/.cargo/bin" \
			|| PATH="$$HOME/.cargo/bin:$$PATH" $(CARGO) install cargo-nextest --locked; \
	fi
	@BTRFS_FREE=$$(df -BG /mnt/fcvm-btrfs 2>/dev/null | awk 'NR==2 {gsub("G",""); print $$4}'); \
	if [ -n "$$BTRFS_FREE" ] && [ "$$BTRFS_FREE" -lt 15 ]; then \
		echo "ERROR: Need 15GB free on /mnt/fcvm-btrfs (have $${BTRFS_FREE}GB)"; \
		echo "Try: make clean-test-data"; \
		exit 1; \
	fi; \
	echo "Disk check passed: /mnt/fcvm-btrfs has $${BTRFS_FREE}GB free"

# Clean leftover test data (VM disks, snapshots, state files)
# Preserves cached assets (kernels, rootfs, initrd, image-cache)
# CRITICAL: Uses fcvm's proper cleanup commands to handle btrfs CoW correctly
# CLEAN_PRUNE=0 skips `fcvm snapshots prune` and therefore the build it needs; the rm lines
# below remove the same directories. The Container job uses it: it builds fcvm only inside
# the container. cargo-target-link stays: TARGET_LEASE_SHELL refuses to run without target/.
CLEAN_PRUNE ?= 1
clean-test-data: private SHELL := $(TARGET_LEASE_SHELL)
clean-test-data: cargo-target-link $(if $(filter 1,$(CLEAN_PRUNE)),build)
	@echo "==> Killing stale VM processes from previous runs..."
	@sudo pkill -9 firecracker 2>/dev/null; sudo pkill -9 pasta 2>/dev/null; sudo kill -9 $$(pgrep -x sleep -P 1) 2>/dev/null; sleep 1; true
	@echo "==> Cleaning stale network namespaces..."
	@for ns in $$(sudo ip netns list 2>/dev/null | grep -E '^(fcvm-|test-lf-|test-pf-|test-proxy-)' | awk '{print $$1}'); do sudo ip netns del "$$ns" 2>/dev/null && echo "  deleted $$ns"; done; true
	@echo "==> Cleaning stale iptables rules from fcvm VMs..."
	@sudo iptables-save -t nat 2>/dev/null | grep -E 'MASQUERADE.*(172\.30\.|10\.0\.)' | sed 's/^-A//' | while read rule; do sudo iptables -t nat -D $$rule 2>/dev/null; done; true
	@sudo ip6tables-save -t nat 2>/dev/null | grep 'MASQUERADE' | grep -v NETAVARK | sed 's/^-A//' | while read rule; do sudo ip6tables -t nat -D $$rule 2>/dev/null; done; true
	@echo "==> Force unmounting stale FUSE mounts..."
	@# Find and force unmount any FUSE mounts from previous test runs
	@mount | grep fuse | grep -E '/tmp|/var/tmp' | cut -d' ' -f3 | xargs -r -I{} fusermount3 -u -z {} 2>/dev/null || true
	@echo "==> Cleaning snapshots via fcvm (handles btrfs CoW properly)..."
	@# Use fcvm's snapshot prune for proper cleanup - handles reflinks correctly
	[ "$(CLEAN_PRUNE)" != 1 ] || sudo ./target/release/fcvm snapshots prune --all --force 2>/dev/null || true
	@# Also clean per-mode directories
	[ "$(CLEAN_PRUNE)" != 1 ] || sudo FCVM_DATA_DIR=$(ROOT_DATA_DIR) ./target/release/fcvm snapshots prune --all --force 2>/dev/null || true
	[ "$(CLEAN_PRUNE)" != 1 ] || sudo FCVM_DATA_DIR=$(CONTAINER_DATA_DIR) ./target/release/fcvm snapshots prune --all --force 2>/dev/null || true
	@# Fallback: remove any snapshots that prune couldn't parse (stale/incompatible configs)
	sudo rm -rf /mnt/fcvm-btrfs/snapshots/*
	sudo rm -rf $(ROOT_DATA_DIR)/snapshots/* $(CONTAINER_DATA_DIR)/snapshots/*
	@echo "==> Cleaning leftover VM disks..."
	sudo rm -rf /mnt/fcvm-btrfs/vm-disks/*
	sudo rm -rf $(ROOT_DATA_DIR)/vm-disks/* $(CONTAINER_DATA_DIR)/vm-disks/*
	@echo "==> Cleaning state files..."
	@# The VMs were killed above, so their states (in the runtime directories) and each
	@# data directory's record of its runtime directory go together: the next fcvm binds
	@# a new one. What an older layout kept in the data directory goes too.
	@# A runtime directory is /run/fcvm-<uid>/<key> or <data_dir>/run, the key being
	@# 16 hex digits of the SHA-256 of the data directory's canonical path
	@# (src/runtime_dir.rs).
	for d in /mnt/fcvm-btrfs $(ROOT_DATA_DIR) $(CONTAINER_DATA_DIR); do \
		key=$$(printf %s "$$(realpath -m $$d)" | sha256sum | cut -c1-16); \
		sudo rm -rf /run/fcvm-*/$$key $$d/run $(CONTAINER_RUNTIME_DIR) \
			$$d/state/runtime $$d/state/vms $$d/state/names $$d/state/pids $$d/state/*.json* $$d/state/sweep.*; \
	done
	@echo "==> Removing root owner records that root does not own..."
	@# A reclaim/0 owned by another uid was written by a rootless container's root (host uid
	@# 1000), and every root fcvm on this host refuses it. Root's own records stay for reclaim.
	sudo find /mnt/fcvm-btrfs/reclaim -mindepth 1 -maxdepth 1 -name 0 ! -uid 0 -exec rm -rf {} + 2>/dev/null || true
	@echo "==> Cleaning UFFD sockets..."
	sudo rm -f /mnt/fcvm-btrfs/uffd-*.sock
	sudo rm -f $(ROOT_DATA_DIR)/uffd-*.sock $(CONTAINER_DATA_DIR)/uffd-*.sock
	@echo "==> Cleaned test data (kept cached assets and test logs)"

# Record Cargo.lock's resolved FUSE Git sources, not unused sibling checkouts.
# An explicit fuse-backend-rs override reports the selected checkout instead:
# git describe plus a tracked-diff digest distinguishes local dirty states.
# Issue #807: two local fuse-backend-rs checkouts drifted 19 commits apart
# and no build log recorded which one a given binary used. Pinned by
# tests/test_dep_provenance.rs.
.PHONY: dep-provenance
dep-provenance:
	@if [ -n "$(FUSE_BACKEND_RS_OVERRIDE_PATH)" ]; then \
		dir="$(FUSE_BACKEND_RS_OVERRIDE_PATH)"; \
		if desc=$$(git -C "$$dir" describe --always --dirty 2>/dev/null); then \
			case "$$desc" in \
				*-dirty) desc="$$desc+$$(git -C "$$dir" diff --no-ext-diff HEAD | sha256sum | cut -c1-12)" ;; \
			esac; \
		else desc=MISSING; fi; \
	else \
		desc=$$(awk -F'"' '/^name = "fuse-backend-rs"$$/ {f=1; next} f && /^\[\[package\]\]/ {exit} f && /^source = / {print $$2; exit}' "$(MAKEFILE_DIR)Cargo.lock" 2>/dev/null); \
	fi; \
	echo "fuse-backend-rs: $${desc:-MISSING}"
	@src=$$(awk -F'"' '/^name = "fuser"$$/ {f=1; next} f && /^\[\[package\]\]/ {exit} f && /^source = / {print $$2; exit}' "$(MAKEFILE_DIR)Cargo.lock" 2>/dev/null); \
	echo "fuser: $${src:-MISSING}"

# The provenance the dep-provenance prerequisite prints only describes the
# sources cargo read if nothing changed the sibling tree mid-build. Both
# build targets therefore snapshot the provenance before their cargo
# commands, re-derive it after, and fail on any difference instead of
# logging a line about a tree cargo never saw.
#
# The cargo commands, the copy that reads their output back through target/,
# and the config sync that runs the binary they produced are one recipe line,
# so one lease covers all of it. The sync is best-effort (the config is
# embedded at compile time and only needs pushing to the user config dir), so
# `test -x` is what states that the binary must exist; `|| true` on the sync
# would otherwise let `make build` report success with no target/release/fcvm.
# The config goes in target/release/build-config, beside this checkout's binary, which reads
# it before the user-wide file: that file is shared by every checkout (#2288).
build: private SHELL := $(TARGET_LEASE_SHELL)
build: cargo-target-link dep-provenance
	@echo "==> Building..."
	@set -e; \
	before="$$($(MAKE) --no-print-directory dep-provenance)"; \
	CARGO_TARGET_DIR=target $(CARGO) build --release -p fcvm; \
	CARGO_TARGET_DIR=target $(CARGO) build --release -p fc-agent --target $(MUSL_TARGET); \
	mkdir -p target/release; \
	cp target/$(MUSL_TARGET)/release/fc-agent target/release/fc-agent; \
	after="$$($(MAKE) --no-print-directory dep-provenance)"; \
	if [ "$$before" != "$$after" ]; then \
		printf 'ERROR: dependency provenance changed during the build\nbefore:\n%s\nafter:\n%s\n' "$$before" "$$after" >&2; \
		exit 1; \
	fi; \
	test -x target/release/fcvm; \
	./target/release/fcvm setup --generate-config --build-config --force > /dev/null

# Host-native tools used by the kernel-builder AMI/workflow. Unlike `build`,
# this does not require a musl Rust target for the guest agent.
build-host-tools: cargo-target-link dep-provenance
	@echo "==> Building host-native fcvm and fc-agent..."
	@set -e; \
	before="$$($(MAKE) --no-print-directory dep-provenance)"; \
	CARGO_TARGET_DIR=target $(CARGO) build --release -p fcvm -p fc-agent; \
	after="$$($(MAKE) --no-print-directory dep-provenance)"; \
	if [ "$$before" != "$$after" ]; then \
		printf 'ERROR: dependency provenance changed during the build\nbefore:\n%s\nafter:\n%s\n' "$$before" "$$after" >&2; \
		exit 1; \
	fi

# The coordinator needs the host binary, not a guest agent or VM assets. Keep
# these entry points under the same worktree target lease as the other builds.
.PHONY: build-fleet-coordinator test-fleet-coordinator
build-fleet-coordinator: private SHELL := $(TARGET_LEASE_SHELL)
build-fleet-coordinator: cargo-target-link dep-provenance
	@set -e; \
	before="$$($(MAKE) --no-print-directory dep-provenance)"; \
	CARGO_TARGET_DIR=target $(CARGO) build --locked --release -p fcvm; \
	after="$$($(MAKE) --no-print-directory dep-provenance)"; \
	test "$$before" = "$$after"; \
	test -x target/release/fcvm

test-fleet-coordinator: private SHELL := $(TARGET_LEASE_SHELL)
test-fleet-coordinator: cargo-target-link dep-provenance
	CARGO_TARGET_DIR=target $(CARGO) test --locked --release --no-default-features -p fcvm --test test_fleet_coord

# Pages mode's host module on its own, as a systemd unit started with sudo
# (bench/chromium/renders_bench.sh lists the knobs; command-line variables reach it):
#   make fleet-renders-bench OUT=dir KITESURF=dir [TAG=] [LEVELS=F,K] [SECONDS_RUN=]
# It runs target/release/fcvm as built and has no build dependency: a figure is taken from
# the binary the snapshot was made with.
.PHONY: fleet-renders-bench
fleet-renders-bench:
	@test -n "$(OUT)" || { echo "fleet-renders-bench needs OUT=DIR" >&2; exit 2; }
	bench/chromium/renders_bench.sh run

# End a pages-mode module at each stage (SIGKILL, and SIGTERM while it renders) and count
# what is left: processes, cgroups, namespaces, clones, sockets, ports, the run directory.
# Needs what fleet-renders-bench needs, on a host that is otherwise idle.
#   make test-fleet-renders-teardown OUT=dir KITESURF=dir [STAGES=a,b:TERM]
.PHONY: test-fleet-renders-teardown
test-fleet-renders-teardown:
	@test -n "$(OUT)" || { echo "test-fleet-renders-teardown needs OUT=DIR" >&2; exit 2; }
	bench/chromium/renders_bench.sh teardown-check $(STAGES)

# The same module under `fcvm fleet agent --renders`, with the coordinator's side played by
# bench/chromium/renders_agent_check.py over the agent's --stdio: the hello, renders on both
# sides, an overlay order, a stop while rendering and while held at HOLD_STAGES (the agent
# stays up and renders again), and SIGKILL of the agent at each of STAGES (SIGTERM at
# running:TERM). Every census count must be zero. No build dependency, as above.
#   make test-fleet-renders-agent OUT=dir KITESURF=dir [STAGES=a,b:TERM] [HOLD_STAGES=a,b] [CASES=running,held,kill]
.PHONY: test-fleet-renders-agent
test-fleet-renders-agent:
	@test -n "$(OUT)" || { echo "test-fleet-renders-agent needs OUT=DIR" >&2; exit 2; }
	bench/chromium/renders_bench.sh agent-check $(STAGES)

# The directed camera's program with no votes, as JSON (fleet/core/examples/program.rs):
# make fleet-program SEED=1 SECS=600 OUT=program.json
.PHONY: fleet-program
fleet-program: private SHELL := $(TARGET_LEASE_SHELL)
fleet-program: cargo-target-link
	@test -n "$(OUT)" || { echo "fleet-program needs OUT=FILE" >&2; exit 2; }
	CARGO_TARGET_DIR=target $(CARGO) run --locked --release -q -p fleet-core --example program -- $(or $(SEED),1) $(or $(SECS),600) > $(OUT)

# The coordinator's snapshot with N Minecraft servers on one host: its size, and the time one
# encode takes (docs/fleet/minecraft.md, "Many servers on one host").
# make fleet-snapshot-size COUNTS="8 64 256 512"
.PHONY: fleet-snapshot-size
fleet-snapshot-size: private SHELL := $(TARGET_LEASE_SHELL)
fleet-snapshot-size: cargo-target-link
	CARGO_TARGET_DIR=target $(CARGO) run --locked --release -q -p fleet-core --example snapshot_size -- $(COUNTS)

# The hot potato player (fleet/potato): a static binary in a small image, one per player VM.
POTATO_IMAGE ?= localhost/fcvm-potato:dev
.PHONY: potato-image
potato-image: private SHELL := $(TARGET_LEASE_SHELL)
potato-image: cargo-target-link
	CARGO_TARGET_DIR=target $(CARGO) build --locked --release -p fleet-potato --target $(MUSL_TARGET)
	ctx=$$(mktemp -d) && trap 'rm -rf "$$ctx"' EXIT && \
	cp target/$(MUSL_TARGET)/release/potato fleet/potato/Containerfile "$$ctx/" && \
	podman build $(PODMAN_BUILD_PROXY) --squash-all -t $(POTATO_IMAGE) -f "$$ctx/Containerfile" "$$ctx"

# The starts split-flap guest (fleet/starts): a static vsock ping/state binary in a small image.
STARTS_IMAGE ?= localhost/fcvm-starts:dev
.PHONY: starts-image
starts-image: private SHELL := $(TARGET_LEASE_SHELL)
starts-image: cargo-target-link
	CARGO_TARGET_DIR=target $(CARGO) build --locked --release -p fleet-starts --bin starts-guest --target $(MUSL_TARGET) && \
	ctx=$$(mktemp -d) && trap 'rm -rf "$$ctx"' EXIT && \
	cp target/$(MUSL_TARGET)/release/starts-guest fleet/starts/Containerfile "$$ctx/" && \
	podman build $(PODMAN_BUILD_PROXY) --squash-all -t $(STARTS_IMAGE) -f "$$ctx/Containerfile" "$$ctx"

# The moves demo's VM (fleet/moves, docs/fleet/moves.md): its program in a small image.
MOVES_IMAGE ?= localhost/fcvm-moves:dev
.PHONY: moves-image
moves-image: private SHELL := $(TARGET_LEASE_SHELL)
moves-image: cargo-target-link
	CARGO_TARGET_DIR=target $(CARGO) build --locked --release -p fleet-moves --bin moves-guest --target $(MUSL_TARGET) && \
	ctx=$$(mktemp -d) && trap 'rm -rf "$$ctx"' EXIT && \
	cp target/$(MUSL_TARGET)/release/moves-guest fleet/moves/Containerfile "$$ctx/" && \
	podman build $(PODMAN_BUILD_PROXY) --squash-all -t $(MOVES_IMAGE) -f "$$ctx/Containerfile" "$$ctx"

# The Minecraft mode's tile (fleet/minecraft, docs/fleet/minecraft.md): Pumpkin built from
# PUMPKIN_COMMIT of the ejc3/Pumpkin fork (upstream plus a login timeout), and mctile. Its own
# Cargo workspace on its own pinned toolchains (azalea, the bot client, needs nightly); the build
# runs in the image and runs mctile's tests first.
# A proxy on the host's loopback is reached from a build container only on the host's network: such
# a build runs with --network=host and keeps its proxy variables (scripts/podman-build-proxy-args.sh).
PODMAN_BUILD_PROXY = $(shell $(MAKEFILE_DIR)scripts/podman-build-proxy-args.sh)
MINECRAFT_IMAGE ?= localhost/fcvm-minecraft:dev
PUMPKIN_COMMIT ?= 1aa35ecca1e35a44d6fe7f10acb11d7750f8fc36
# The one Java Edition version that commit speaks (its pumpkin-data CURRENT_MC_VERSION).
MINECRAFT_JAVA_VERSION ?= 26.3
# The podman that builds it. The fleet host recipe builds into root's store with
# MINECRAFT_PODMAN="sudo podman" (fleet/ami/host/build.sh).
MINECRAFT_PODMAN ?= podman
# The build raises the open file limit: cargo runs one rustc per core, and on a 192-core host the
# Pumpkin build failed under podman's default with "Too many open files (os error 24)".
.PHONY: minecraft-image test-minecraft
minecraft-image:
	$(MINECRAFT_PODMAN) build $(PODMAN_BUILD_PROXY) --ulimit nofile=65536:65536 --squash-all --build-arg PUMPKIN_COMMIT=$(PUMPKIN_COMMIT) --build-arg PUMPKIN_SHORT=$(shell printf %.8s $(PUMPKIN_COMMIT)) \
	  --build-arg MINECRAFT_JAVA_VERSION=$(MINECRAFT_JAVA_VERSION) -t $(MINECRAFT_IMAGE) -f fleet/minecraft/Containerfile fleet/minecraft

# mctile's unit tests on this host (needs rustup; the toolchain is fleet/minecraft's), and the
# density harness's tests. fleet/minecraft is a workspace of its own with its own target
# directory, which the run leases like every other Cargo command (scripts/cargo-target-run.sh);
# CARGO_LOCAL_CONFIG is the root workspace's and is not passed.
MINECRAFT_TARGET ?= target
test-minecraft:
	cd fleet/minecraft && mkdir -p "$(MINECRAFT_TARGET)" && CARGO_TARGET_DIR="$(MINECRAFT_TARGET)" "$(MAKEFILE_DIR)scripts/cargo-target-run.sh" $(CARGO_BIN) test --locked --release
	python3 -B fleet/minecraft/bench/test_bench.py
	python3 -B fleet/minecraft/test_image_build.py

build-fc-mock: private SHELL := $(TARGET_LEASE_SHELL)
build-fc-mock: cargo-target-link
	@echo "==> Building fc-mock..."
	CARGO_TARGET_DIR=target $(CARGO) build --release -p fc-mock
	@# Install to /usr/local/bin so it's accessible from within user namespaces
	@# (rootless networking uses nsenter which can't traverse /home/ubuntu/ with 750 perms)
	sudo install -m 755 target/release/fc-mock /usr/local/bin/fc-mock

# Test that the release binary works without source tree (simulates cargo install)
test-packaging: private SHELL := $(TARGET_LEASE_SHELL)
test-packaging: build
	@echo "==> Testing packaging (simulates cargo install)..."
	./scripts/test-packaging.sh target/release/fcvm

clean:
	@# Publish an empty namespace; the disk guard safely reclaims the retired
	@# generation without unlinking dentries that may be foreign mountpoints.
	@BTRFS_ROOT="$(BTRFS_ROOT)" "$(MAKEFILE_DIR)scripts/cargo-target-link.sh" --rotate

# Run-only targets (no setup deps, used by container)
_test-unit: cargo-target-link
	$(TEST_CONFIG_WRAPPER) $(NEXTEST) --no-default-features $(FILTER)

# fc-agent's unit tests read no fcvm config, so they run without the test config wrapper,
# which needs ./target/release/fcvm to make one: the lane works in a tree where fcvm was
# never built.
_test-agent-unit: cargo-target-link
	$(NEXTEST) -p fc-agent $(FILTER)

_test-fast: cargo-target-link
	RUST_LOG="$(TEST_LOG)" \
	$(TEST_CONFIG_WRAPPER) ./scripts/no-sudo.sh $(NEXTEST) $(NEXTEST_CAPTURE) --no-default-features --features integration-fast $(FILTER)

_test-all: cargo-target-link
	RUST_LOG="$(TEST_LOG)" \
	$(TEST_CONFIG_WRAPPER) ./scripts/no-sudo.sh $(NEXTEST) $(NEXTEST_CAPTURE) $(FILTER)

_test-root: private SHELL := $(TARGET_LEASE_SHELL)
_test-root: cargo-target-link
	@if find target/ -user root -print -quit 2>/dev/null | grep -q .; then \
		echo "==> WARNING: root-owned files in target/ (from sudo cargo?). Fixing ownership..."; \
		sudo chown -R $$(id -u):$$(id -g) target/; \
	fi
	@RUST_LOG="$(TEST_LOG)" \
	FCVM_DATA_DIR=$(ROOT_DATA_DIR) \
	CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUNNER='$(ROOT_TEST_RUNNER)' \
	CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER='$(ROOT_TEST_RUNNER)' \
	$(TEST_CONFIG_WRAPPER) $(NEXTEST) $(NEXTEST_CAPTURE) $(NEXTEST_IGNORED) --features privileged-tests $(IPV6_FILTER) $(CI_NESTED_FILTER) $(FILTER) || \
	{ echo ""; \
	  echo "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━"; \
	  echo "TEST FAILED - Check debug logs for root cause:"; \
	  echo "  📋 Debug logs: /tmp/fcvm-test-logs/*.log"; \
	  echo "  💡 Re-run with STREAM=1 to see tracing output in real-time"; \
	  echo "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━"; \
	  exit 1; }

# Host targets (with setup, check-disk first to fail fast if disk is full)
test-unit: show-notes check-disk build _test-unit
test-agent-unit: show-notes check-disk cargo-target-link _test-agent-unit
test-fast: show-notes check-disk setup-fcvm _test-fast
test-all: show-notes check-disk setup-fcvm _test-all

# --confine's CI gate (src/confine.rs): the rootless VM tests that cover each restore path
# and device, with every VMM confined (FCVM_CONFINE=required) and its syscall allowlist
# enforcing, run through scripts/confine-gate.sh. An unlisted syscall kills the VMM; the gate
# runs each test once (no retry, so a stop on one try of two cannot pass as flaky), fails on
# any policy stop in the lane's output or its per-test logs, fails when a test passed
# without asserting its VMM confined (tests/common assert_vmm_confined_under_the_gate), and
# fails when the filter matches fewer tests than CONFINE_TEST_MIN. Needs a kernel with
# Landlock ABI 9 or later; below it every confined start is refused. It runs the default
# feature set (integration-fast and integration-slow): the snapshot clone and FUSE snapshot
# matrix tests are integration-slow. Hugepage tests are privileged-tests, and a root start is
# not confined yet, so they are not here.
CONFINE_TEST_FILTER ?= -E 'test(/^test_confine_/) | test(=the_compiled_filter_traps_a_syscall_the_policy_does_not_list) | test(=firecracker::vm::tests::a_trapped_syscall_stops_the_vmm_and_is_reported) | test(=firecracker::vm::tests::a_syscall_trapped_in_a_log_line_stops_the_vmm_and_is_reported) | test(=test_sanity_rootless) | test(=test_large_boot_plan_rootless) | test(=test_first_firecracker_log_line_from_the_api_thread_rootless) | test(=test_exec_rootless) | (test(/^test_pmem_/) & !test(/sudo/)) | test(/^test_fuse_snapshot_matrix_/) | test(/snapshot_clone/) | test(=test_clone_while_baseline_running_rootless) | test(=test_vms_share_held_memory_and_one_brings_an_overlay)'
# How many tests that filter matches. A filter that matches fewer fails the gate; raise it
# with the filter.
CONFINE_TEST_MIN ?= 41
# The tests in the filter that start no VMM through the test helpers: one loads the compiled
# filter in a child process, two run a Firecracker that serves no guest, and one starts a
# VMM that fcvm has to kill.
CONFINE_NO_VMM_TESTS ?= the_compiled_filter_traps_a_syscall_the_policy_does_not_list firecracker::vm::tests::a_trapped_syscall_stops_the_vmm_and_is_reported firecracker::vm::tests::a_syscall_trapped_in_a_log_line_stops_the_vmm_and_is_reported test_confine_cold_boot_kills_a_vmm_whose_filter_installs_nothing
# The tests in the filter whose VM has to fail its boot: it never turns healthy, so the gate
# takes a VMM read as confined while the VM was starting for these and for no other test.
CONFINE_BOOT_FAILS_TESTS ?= test_pmem_covered_through_a_guest_symlink_fails_the_boot test_pmem_covering_an_earlier_disk_through_a_guest_symlink_fails_the_boot
test-confine: show-notes check-disk setup-fcvm
	CONFINE_GATE_NO_VMM_TESTS="$(CONFINE_NO_VMM_TESTS)" CONFINE_GATE_BOOT_FAILS_TESTS="$(CONFINE_BOOT_FAILS_TESTS)" \
		./scripts/confine-gate.sh $(CONFINE_TEST_MIN) \
		$(MAKE) --no-print-directory _test-all FILTER="$(CONFINE_TEST_FILTER)"

# The confined seccomp policies are generated: the fork's shipped filters for the pinned
# Firecracker commit (resources/seccomp/fork-*.json) plus resources/seccomp/confined-changes.json.
# confine-seccomp-refresh fetches the fork's filters for [firecracker] commit after a repin;
# confine-seccomp-policy writes the policies; the confine:: unit tests fail until both are done.
confine-seccomp-refresh:
	@commit=$$(awk '/^\[firecracker\]/{f=1;next} /^\[/{f=0} f && /^commit *=/{gsub(/[" ]/,"",$$3); print $$3}' rootfs-config.toml); \
	repo=$$(awk '/^\[firecracker\]/{f=1;next} /^\[/{f=0} f && /^repo *=/{gsub(/[" ]/,"",$$3); print $$3}' rootfs-config.toml); \
	test -n "$$commit" && test -n "$$repo" || { echo "no [firecracker] repo/commit in rootfs-config.toml" >&2; exit 1; }; \
	for arch in x86_64 aarch64; do \
	  curl -fsSL "https://raw.githubusercontent.com/$$repo/$$commit/resources/seccomp/$$arch-unknown-linux-musl.json" \
	    -o resources/seccomp/fork-$$arch-unknown-linux-musl.json || exit 1; \
	done; \
	echo "fetched $$repo@$$commit; set fork.commit in resources/seccomp/confined-changes.json and CONFINED_FIRECRACKER_COMMIT in src/confine.rs to it, then make confine-seccomp-policy"
confine-seccomp-policy:
	FCVM_WRITE_SECCOMP_POLICY=1 $(MAKE) --no-print-directory test-unit FILTER=the_confined_policies_are_the_fork_filters_plus_the_declared_changes

# Discovery tool for the policy, not a gate: the same tests in log mode, failing on any
# syscall the policy does not list. Needs auditd: without it the kernel prints the
# type=1326 records to the kernel log through printk_ratelimit, so a run can drop records
# and a clean result would mean nothing; the script refuses to run without it.
test-confine-audit: show-notes check-disk setup-fcvm
	./scripts/confine-seccomp-audit.sh $(MAKE) --no-print-directory _test-all FILTER="$(CONFINE_TEST_FILTER)"
test-root: show-notes check-disk setup-fcvm setup-pjdfstest setup-hugepages setup-cloud-hypervisor _test-root
test: test-root

# Seeded lifecycle chaos fuzz (tests/test_fuzz_chaos.rs): one rootless VM per
# seed, randomized-but-seeded op schedule, end-state oracles. Runs through the
# same _test-root machinery as the rest of the suite.
# Usage: make fuzz SEEDS=25 OPS=30   (defaults: SEEDS=1 OPS=10)
# SEEDS is a count N (runs seeds 1..=N) or a comma list of literal seeds
# ("3,17,42"; a trailing comma like "7," replays exactly seed 7).
SEEDS ?= 1
OPS ?= 10
fuzz: show-notes check-disk setup-fcvm
	FCVM_FUZZ_SEEDS=$(SEEDS) FCVM_FUZZ_OPS=$(OPS) $(MAKE) _test-root FILTER=fuzz_lifecycle_chaos

# Fuzz gym (tests/test_fuzz_gym.rs, #1009): the valid crossings of how a VM is created,
# restored and used, FCVM_GYM_PARALLEL at a time; FCVM_GYM_SHARD=i/n runs every n-th, and
# FCVM_GYM_SAMPLES adds seeded random repeats. The per-PR suite runs its all-pairs
# covering set (gym_pairs_NN, gym_hugepage_pairs_NN) with the rest of test-root.
fuzz-gym: show-notes check-disk setup-fcvm setup-hugepages setup-cloud-hypervisor
	$(MAKE) _test-root IGNORED=1 FILTER="-E 'test(=gym_full_cross_product)'"

# Race gym (docs/race-gym.md): concurrent fcvm actors parked at named failpoints and
# released in enumerated orders. Rootless, so it runs as the invoking user.
#   make race-gym SCENARIO=cold-run PHASE=pairs SCHEDULES=N PARALLEL=P
#   make race-gym PHASE=walk SCHEDULES=200 SEED=1
#   make race-gym REPLAY=<file>                 rerun one recorded schedule
#   make race-gym REPLAY=<file> EMIT=<name> [PIN=outcome]   add it as a case to test_lifecycle_interleave.rs
#                                                failing while a PIN oracle fails (default: any)
#   make race-gym-cases                         run the emitted cases
# Host inputs come from the environment: RACE_GYM_GPUS (one --gpu per actor),
# RACE_GYM_ARGS (extra podman run arguments), RACE_GYM_IMAGE, RACE_GYM_OUT.
SCENARIO ?= cold-run
PHASE ?= pairs
SCHEDULES ?=
PARALLEL ?= 1
SEED ?= 1
FIRST ?= 0
REPLAY ?=
EMIT ?=
RERECORD ?=
PIN ?=
race-gym: show-notes check-disk
ifneq ($(EMIT),)
	./scripts/race-gym-emit.sh "$(REPLAY)" "$(EMIT)" "$(PIN)"
else
	$(MAKE) setup-fcvm _race-gym
endif

_race-gym: cargo-target-link
	RACE_GYM_SCENARIO="$(SCENARIO)" RACE_GYM_PHASE="$(PHASE)" RACE_GYM_SCHEDULES="$(SCHEDULES)" \
	RACE_GYM_PARALLEL="$(PARALLEL)" RACE_GYM_SEED="$(SEED)" RACE_GYM_FIRST="$(FIRST)" RACE_GYM_REPLAY="$(REPLAY)" RACE_GYM_RERECORD="$(RERECORD)" \
	$(TEST_CONFIG_WRAPPER) $(NEXTEST) $(NEXTEST_CAPTURE) --no-default-features --features race-gym -E 'binary(test_race_gym)'

race-gym-cases: show-notes check-disk setup-fcvm cargo-target-link
	$(TEST_CONFIG_WRAPPER) $(NEXTEST) $(NEXTEST_CAPTURE) --no-default-features --features integration-fast,race-gym \
		-E 'binary(test_lifecycle_interleave) & test(/lifecycle_interleave_gym_/)'

# fc-mock: container-mode tests (no KVM required)
# Uses fc-mock binary instead of Firecracker.
# Only runs tests known to work with fc-mock (no KVM, no real Firecracker).
FC_MOCK_FILTER := package(fcvm) & (test(=test_sanity_bridged) | test(=test_sanity_rootless) | test(/fc_mock/) | test(/state_manager/) | test(/health_monitor/) | test(/no_sudo/))
_test-fc-mock: cargo-target-link
	@FCVM_FIRECRACKER_BIN=/usr/local/bin/fc-mock \
	RUST_LOG="$(TEST_LOG)" \
	FCVM_DATA_DIR=$${FCVM_DATA_DIR:-$(ROOT_DATA_DIR)} \
	CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUNNER='$(ROOT_TEST_RUNNER)' \
	CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER='$(ROOT_TEST_RUNNER)' \
	$(TEST_CONFIG_WRAPPER) $(NEXTEST) $(NEXTEST_CAPTURE) --profile fc-mock --features privileged-tests -E '$(FC_MOCK_FILTER)' $(FILTER) || \
	{ echo ""; \
	  echo "TEST FAILED (fc-mock mode)"; \
	  exit 1; }
test-fc-mock: show-notes check-disk build build-fc-mock setup-fcvm _test-fc-mock

# Container targets (setup on host where needed, run-only in container)
# Container uses shadowed target/ mount to avoid permission conflicts
# check-disk runs on host before container tests start

# fc-mock in container (subset — networking tests excluded)
# Rootless podman containers can't create nested user namespaces or TAP devices,
# so only fc-mock unit tests run here. Full fc-mock tests run on bare metal (test-fc-mock).
FC_MOCK_CONTAINER_FILTER := package(fcvm) & (test(/fc_mock/) | test(/state_manager/) | test(/health_monitor/) | test(/no_sudo/)) & not test(=test_fc_mock_sanity) & not test(=test_fc_mock_container_launch) & not test(/fc_mock_leftover/)
container-test-fc-mock: check-disk container-build setup-btrfs
	@echo "==> Running fc-mock tests in container (unit tests only)..."
	$(CONTAINER_RUN) $(CONTAINER_TAG) bash -c 'make build build-fc-mock && exec make _test-container-fc-mock "$$@"' -- \
		FILTER='$(FILTER)' STREAM='$(STREAM)' LIST='$(LIST)' TEST_LOG='$(TEST_LOG)' \
		FC_MOCK_CONTAINER_FILTER='$(FC_MOCK_CONTAINER_FILTER)'

# Construct Cargo arguments after the dependency override is remapped inside.
.PHONY: _test-container-fc-mock
_test-container-fc-mock: cargo-target-link
	FCVM_FIRECRACKER_BIN=/usr/local/bin/fc-mock \
	RUST_LOG="$(TEST_LOG)" \
	$(NEXTEST) $(NEXTEST_CAPTURE) --profile fc-mock --features privileged-tests -E "$(FC_MOCK_CONTAINER_FILTER)" $(FILTER) || \
	{ echo "TEST FAILED (fc-mock container mode)"; exit 1; }

container-test-unit: check-disk container-build
	@echo "==> Running unit tests in container..."
	$(CONTAINER_RUN) $(CONTAINER_TAG) make build _test-unit

container-test-fast: check-disk container-setup-fcvm
	@echo "==> Running fast tests in container..."
	$(CONTAINER_RUN) $(CONTAINER_TAG) make _test-fast

container-test-all: check-disk container-setup-fcvm
	@echo "==> Running all tests in container..."
	$(CONTAINER_RUN) $(CONTAINER_TAG) make _test-all

container-test: container-test-all

CONTAINER_CACHE_REPO ?= ghcr.io/ejc3/fcvm-cache
# Only push cache if authenticated to ghcr.io (CI has login, local dev doesn't), and never
# from a pull_request run: a later build on main pulls these layers (scripts/ci-trust-class.sh).
CACHE_TO_FLAG := $(shell [ "$(CI_TRUST_CLASS)" != pr ] && podman login --get-login ghcr.io >/dev/null 2>&1 && echo "--cache-to $(CONTAINER_CACHE_REPO)" || echo "")

container-build:
	@sudo mkdir -p /mnt/fcvm-btrfs 2>/dev/null || true
	@mkdir -p "$(CONTAINER_TARGET_DIR)"
	podman build $(PODMAN_BUILD_PROXY) -t $(CONTAINER_TAG) -f Containerfile \
		--layers --cache-from $(CONTAINER_CACHE_REPO) $(CACHE_TO_FLAG) . \
	|| podman build $(PODMAN_BUILD_PROXY) -t $(CONTAINER_TAG) -f Containerfile \
		--layers --cache-from $(CONTAINER_CACHE_REPO) .

container-shell: cargo-target-link container-build
	$(CONTAINER_RUN) -it $(CONTAINER_TAG) bash

container-clean:
	podman rmi $(CONTAINER_TAG) 2>/dev/null || true

# Setup targets
setup-cloud-hypervisor: private SHELL := $(TARGET_LEASE_SHELL)
setup-cloud-hypervisor: build setup-btrfs
	./target/release/fcvm setup --cloud-hypervisor --config "$(CURDIR)/rootfs-config.toml"

setup-passt:
	./scripts/build-passt.sh

setup-pjdfstest:
	@./scripts/setup-pjdfstest.sh

# Hugepage pool for privileged tests (512 pages = 1GB, enough for 512MB test VMs)
HUGEPAGE_POOL_TESTS := 512
# The pool lock (/mnt/fcvm-btrfs/hugepage-pool.lock) is shared with
# bench-chromium-fault and bench/chromium/reqbench.sh, and taken through
# scripts/hugepage-pool-lock.sh, which opens it read-only (never O_CREAT, so
# fs.protected_regular cannot refuse it whoever owns it) and creates it
# atomically when absent. Do not touch, chmod, or chown the lock here: a
# root-created file with a `flock <path>` open behind it is how every
# unprivileged run after the first died with "Permission denied". (Keep this
# comment HERE: a `#` line inside the continued recipe below is shell text
# and eats the trailing backslash -- that is how #868's first revision
# produced `syntax error: unexpected end of file`.)
setup-hugepages:
	@current=$$(cat /sys/kernel/mm/hugepages/hugepages-2048kB/nr_hugepages 2>/dev/null || echo 0); \
	if [ "$$current" -ge "$(HUGEPAGE_POOL_TESTS)" ]; then \
		echo "==> Hugepages already allocated: $$current (need $(HUGEPAGE_POOL_TESTS))"; \
	else \
		echo "==> Allocating hugepage pool ($(HUGEPAGE_POOL_TESTS) pages = $$(( $(HUGEPAGE_POOL_TESTS) * 2 ))MB)..."; \
		scripts/hugepage-pool-lock.sh \
			sudo sh -c 'echo $(HUGEPAGE_POOL_TESTS) > /proc/sys/vm/nr_hugepages'; \
	fi

setup-btrfs:
	@if [ -d /mnt/fcvm-btrfs ] && stat -f -c '%T' /mnt/fcvm-btrfs 2>/dev/null | grep -q btrfs; then \
		echo '==> /mnt/fcvm-btrfs already on btrfs'; \
		sudo chown $$(id -un):$$(id -gn) /mnt/fcvm-btrfs; \
	elif stat -f -c '%T' /mnt 2>/dev/null | grep -q btrfs; then \
		echo '==> /mnt is btrfs, creating /mnt/fcvm-btrfs as directory (no loopback needed)'; \
		sudo mkdir -p /mnt/fcvm-btrfs && \
		sudo chown $$(id -un):$$(id -gn) /mnt/fcvm-btrfs && \
		mkdir -p /mnt/fcvm-btrfs/{kernels,rootfs,initrd,cache,image-cache}; \
	elif ! mountpoint -q /mnt/fcvm-btrfs 2>/dev/null; then \
		echo '==> Creating btrfs loopback (host is not btrfs)...'; \
		if [ ! -f /var/fcvm-btrfs.img ]; then \
			sudo truncate -s 60G /var/fcvm-btrfs.img && sudo mkfs.btrfs /var/fcvm-btrfs.img; \
		fi && \
		sudo mkdir -p /mnt/fcvm-btrfs && \
		sudo mount -o loop /var/fcvm-btrfs.img /mnt/fcvm-btrfs && \
		sudo mkdir -p /mnt/fcvm-btrfs/{kernels,rootfs,initrd,cache,image-cache} && \
		sudo chown -R $$(id -un):$$(id -gn) /mnt/fcvm-btrfs && \
		echo '==> btrfs ready at /mnt/fcvm-btrfs'; \
	fi
	@# Ensure these dirs exist with correct permissions (may be missing after reboot/corruption)
	@sudo mkdir -p /mnt/fcvm-btrfs/image-cache /mnt/fcvm-btrfs/containers
	@sudo chown $$(id -un):$$(id -gn) /mnt/fcvm-btrfs/image-cache /mnt/fcvm-btrfs/containers
	@# Heal root-owned store entries (see the script header for why)
	@./scripts/normalize-store-ownership.sh /mnt/fcvm-btrfs
	@# Enable IP forwarding (required for bridged networking)
	@sudo sysctl -q -w net.ipv4.ip_forward=1
	@# Create per-mode data directories (state, snapshots, vm-disks)
	@# Default: owned by current user (test-fast runs as ubuntu)
	@mkdir -p /mnt/fcvm-btrfs/{state,snapshots,vm-disks,tmp}
	@# ROOT_DATA_DIR: owned by root (test-root runs with sudo)
	@sudo mkdir -p $(ROOT_DATA_DIR)/{state,snapshots,vm-disks}
	@# CONTAINER_DATA_DIR: owned by current user (podman rootless maps to subordinate UIDs)
	@sudo mkdir -p $(CONTAINER_DATA_DIR)/{state,snapshots,vm-disks}
	@sudo chown -R $$(id -un):$$(id -gn) $(CONTAINER_DATA_DIR)

setup-default: private SHELL := $(TARGET_LEASE_SHELL)
setup-default: build setup-btrfs
	@FREE_GB=$$(df -BG /mnt/fcvm-btrfs 2>/dev/null | awk 'NR==2 {gsub("G",""); print $$4}'); \
	if [ -n "$$FREE_GB" ] && [ "$$FREE_GB" -lt 15 ]; then \
		echo "ERROR: Need 15GB on /mnt/fcvm-btrfs (have $${FREE_GB}GB)"; \
		exit 1; \
	fi
	@echo "==> Running fcvm setup (default kernel; builds only if release is absent)..."
	@# Tests run fcvm via sudo, which reads /root/.config/fcvm — sync BOTH the
	@# user and root configs or a rootfs-config.toml change silently boots the
	@# previous rootfs under sudo (root keeps the stale SHA).
	$(SUDO_FCVM) ./target/release/fcvm setup --generate-config --force
	./target/release/fcvm setup --kernel-profile default --build-kernels --config "$(CURDIR)/rootfs-config.toml"
	@# VM states on tmpfs (/run/fcvm-<uid>, remade at every boot by a tmpfiles.d rule).
	@# Without it the store keeps them in <data_dir>/run, and starts are slower.
	$(SUDO_FCVM) ./target/release/fcvm setup --runtime-dir --config "$(CURDIR)/rootfs-config.toml"

# The default kernel as a publishable release artifact.
#
# The release workflow uses this instead of calling `fcvm setup` directly, so that
# storage setup, config synchronisation and any future build routing stay in one
# place rather than being duplicated in YAML.
#
# It always rebuilds from source (--force-build-kernels). The workflow runs it
# only when the release is missing or a rebuild was forced, and either way the
# file it publishes must come from this build: --build-kernels takes a file a
# persistent runner kept under the same content-addressed name, or downloads
# the release a forced rebuild was asked to replace (#957). KERNEL_FILE names
# the artifact to assert on.
release-default-kernel: private SHELL := $(TARGET_LEASE_SHELL)
release-default-kernel: build setup-btrfs
	@if [ -z "$(KERNEL_FILE)" ]; then \
		echo "ERROR: release-default-kernel needs KERNEL_FILE=<vmlinux-...bin> to assert the build produced it"; \
		exit 1; \
	fi
	$(SUDO_FCVM) ./target/release/fcvm setup --generate-config --force
	$(SUDO_FCVM) ./target/release/fcvm setup --kernel-profile default --force-build-kernels \
		--config "$(CURDIR)/rootfs-config.toml"
	@if [ ! -f "/mnt/fcvm-btrfs/kernels/$(KERNEL_FILE)" ]; then \
		echo "ERROR: setup finished without producing /mnt/fcvm-btrfs/kernels/$(KERNEL_FILE)"; \
		ls -la /mnt/fcvm-btrfs/kernels/; \
		exit 1; \
	fi

setup-fcvm: private SHELL := $(TARGET_LEASE_SHELL)
setup-fcvm: setup-default
	@echo "==> Running fcvm setup --kernel-profile nested..."
	./target/release/fcvm setup --kernel-profile nested --build-kernels --config "$(CURDIR)/rootfs-config.toml"
	@echo "==> Running fcvm setup --kernel-profile btrfs..."
	./target/release/fcvm setup --kernel-profile btrfs --build-kernels --config "$(CURDIR)/rootfs-config.toml"

# GPU passthrough guest: the gpu profile's kernel, its Firecracker build, and
# the NVIDIA driver image built against that kernel (src/setup/nvidia.rs). Not
# part of setup-fcvm: it downloads the NVIDIA driver (~300-400 MB). Reads this
# checkout's rootfs-config.toml rather than syncing it over ~/.config/fcvm.
setup-gpu: private SHELL := $(TARGET_LEASE_SHELL)
setup-gpu: build setup-btrfs
	./target/release/fcvm setup --kernel-profile gpu --build-kernels --config "$(CURDIR)/rootfs-config.toml"

# The host's GPUs as a fleet host's boot leaves them (fleet/ami/host/bind-vfio.sh, run by
# fcvm-fleet-vfio.service): every NVIDIA function on vfio-pci, each GPU's lock and handoff
# files under /var/lib/fcvm/gpu (a GPU run refuses a GPU without its lock file, and a
# rootless run cannot create one), and the surplus hugepage ceiling GPU restores take
# their prefilled memory from (without it they fall back to the File backend). The GPU
# tests depend on it, so they run the same way on any host as on a fleet host, and running
# one rebinds every NVIDIA GPU on the host to vfio-pci. It prints each change it makes, a
# second run changes nothing, and it refuses to unbind a GPU a process has open through its
# driver, naming the process. A fleet host's agent runs as root and creates its own spare
# directory; a rootless run cannot create one under root's /dev/hugepages, and without it
# every GPU restore falls back to the File backend, so gpu-host makes the caller's.
gpu-host:
	sudo ./fleet/ami/host/bind-vfio.sh
	@d=/dev/hugepages/fcvm-$$(id -u); \
	test "$$(stat -f -c %T /dev/hugepages 2>/dev/null)" = hugetlbfs || { echo "gpu-host: /dev/hugepages is not a hugetlbfs mount" >&2; exit 1; }; \
	test -d "$$d" || { sudo install -d -m 0755 -o "$$(id -u)" -g "$$(id -g)" "$$d" && echo "gpu-host: created $$d for this user's hugepage spares"; }

# Phone guest (x86_64): the gpu profile's kernel plus KVM, the Firecracker fork that keeps a
# guest's nested virtualization state in snapshots, and the NVIDIA driver image for that
# kernel (docs/fleet/ARCHITECTURE.md, "Phones mode").
setup-phone: private SHELL := $(TARGET_LEASE_SHELL)
setup-phone: build setup-btrfs
	./target/release/fcvm setup --kernel-profile phone --build-kernels --config "$(CURDIR)/rootfs-config.toml"

# The Android Emulator built from source with the console's gpu release and gpu retake
# (scripts/phone/emulator.sh): about 25 minutes the first time, then reused.
phone-emulator:
	./scripts/phone/emulator.sh

# The phone's Android 15 system image and the tools the phone test uses (adb, and what
# builds the probe app), built from AOSP source (scripts/phone/aosp-build.sh) into
# /mnt/fcvm-btrfs/aosp-build/<id>/dist. Runs only on an x86_64 host and needs about 400 GB
# free. scripts/phone/aosp.sh fetches the published build by its pinned checksums.
phone-system-image:
	./scripts/phone/aosp-build.sh

# A phone VM renders on its GPU and survives a warm snapshot onto a second GPU
# (scripts/phone/run.sh): KVM works in the restored VM, an Android Emulator built from source
# boots the AOSP-built system image with -gpu host, SurfaceFlinger and an app render on the
# GPU, the running phone releases the GPU and takes it up again, and a clone of its warm
# snapshot runs the app on GPU2. Fetches the pinned system image and tools first
# (scripts/phone/aosp.sh), builds the emulator, and builds Robot Park (scripts/phone/app.sh)
# with the AOSP build's tools, which then draws seamless tiles, survives surface loss and
# takes its actions (scripts/phone/scene-test.sh). The web browser (scripts/phone/browser.sh)
# opens www.nvidia.com through the phone web proxy and comes to the front in the clone.
phone-test: private SHELL := $(TARGET_LEASE_SHELL)
phone-test: $(if $(strip $(GPU)),gpu-host setup-phone phone-emulator)
	@test -n "$(GPU)" && test -n "$(GPU2)" || { echo "usage: make phone-test GPU=<pci address> GPU2=<another pci address>" >&2; exit 2; }
	./scripts/phone/test-aosp-lock.sh
	./scripts/phone/test-gpu-hook.sh
	./scripts/phone/test-phone-sh.sh
	./scripts/phone/test-run-checks.sh
	./scripts/phone/test-seam.sh
	./scripts/phone/test-app-sh.sh
	./scripts/phone/test-held-check.sh
	./fleet/phone-app/test-build-apk.sh
	./scripts/phone/aosp.sh
	./scripts/phone/app.sh > /dev/null
	./scripts/phone/browser.sh > /dev/null
	FCVM=./target/release/fcvm ./scripts/phone/run.sh "$(GPU)" "$(GPU2)"

# Robot Park's scene tests and shader check (fleet/phone-app), in its build container; no SDK.
phone-app-test:
	$(MAKE) -C fleet/phone-app test

# A routed GPU VM, and one restored from its snapshot at another address, hold the
# --ipv6-address they were given on eth0 and reach the internet over IPv6
# (scripts/gpu-routed/run.sh). Needs root, a GPU on vfio-pci and a routable prefix.
gpu-routed-test: private SHELL := $(TARGET_LEASE_SHELL)
gpu-routed-test: $(if $(strip $(GPU)),gpu-host setup-gpu)
	@test -n "$(GPU)" || { echo "usage: make gpu-routed-test GPU=<pci address>" >&2; exit 2; }
	sudo -E FCVM=./target/release/fcvm ./scripts/gpu-routed/run.sh "$(GPU)"

# Cross-tenant GPU memory residue (scripts/gpu-residue/run.sh): one VM fills a
# GPU's memory with a marker and ends, the next VM on that GPU counts the marker
# in fresh allocations. Needs a host with the GPU on vfio-pci.
gpu-residue-test: private SHELL := $(TARGET_LEASE_SHELL)
gpu-residue-test: $(if $(strip $(GPU)),gpu-host setup-gpu)
	@test -n "$(GPU)" || { echo "usage: make gpu-residue-test GPU=<pci address> [RESIDUE_OUT=<dir>]" >&2; exit 2; }
	FCVM=./target/release/fcvm ./scripts/gpu-residue/run.sh "$(GPU)" $(RESIDUE_OUT)

# Build and install host kernel with all patches from kernel/patches/
# Requires reboot to activate the new kernel
install-host-kernel: private SHELL := $(TARGET_LEASE_SHELL)
install-host-kernel: check-host-kernel-build build setup-btrfs
	dir=$$($(MAKEFILE_DIR)scripts/check-host-kernel-build.sh) || exit 2; \
	$(SUDO_FCVM) env FCVM_HOST_KERNEL_BUILD_DIR="$$dir" ./target/release/fcvm setup --kernel-profile nested --build-kernels --install-host-kernel --config "$(CURDIR)/rootfs-config.toml"

# Under make -j a prerequisite's position orders nothing, so when the goal is
# install-host-kernel the check is an order-only prerequisite of the build steps.
ifneq ($(filter install-host-kernel,$(MAKECMDGOALS)),)
build setup-btrfs: | check-host-kernel-build
endif

# Fails before anything is compiled when a package `bindeb-pkg` needs is missing
# or the build directory lacks room (scripts/check-host-kernel-build.sh), and
# prints the directory the build will use: on the scratch disk when /tmp is on
# the root disk.
check-host-kernel-build:
	@dir=$$($(MAKEFILE_DIR)scripts/check-host-kernel-build.sh) && echo "==> host kernel build directory: $$dir"

# Run setup inside container (for CI - container has Firecracker)
container-setup-fcvm: cargo-target-link container-build setup-btrfs
	@echo "==> Running fcvm setup in container..."
	@# Fix ownership for rootless podman: container UID 0 maps to host user,
	@# so /mnt/fcvm-btrfs/firecracker must be writable by current user (not root)
	@sudo chown -R $$(id -un):$$(id -gn) /mnt/fcvm-btrfs/firecracker 2>/dev/null || true
	$(CONTAINER_RUN) $(CONTAINER_TAG) make build _setup-fcvm

_setup-fcvm: private SHELL := $(TARGET_LEASE_SHELL)
_setup-fcvm:
	@FREE_GB=$$(df -BG /mnt/fcvm-btrfs 2>/dev/null | awk 'NR==2 {gsub("G",""); print $$4}'); \
	if [ -n "$$FREE_GB" ] && [ "$$FREE_GB" -lt 15 ]; then \
		echo "ERROR: Need 15GB on /mnt/fcvm-btrfs (have $${FREE_GB}GB)"; \
		exit 1; \
	fi
	$(SUDO_FCVM) ./target/release/fcvm setup --generate-config --force
	$(SUDO_FCVM) ./target/release/fcvm setup --kernel-profile default --build-kernels --config "$(CURDIR)/rootfs-config.toml"
	$(SUDO_FCVM) ./target/release/fcvm setup --kernel-profile nested --build-kernels --config "$(CURDIR)/rootfs-config.toml"
	$(SUDO_FCVM) ./target/release/fcvm setup --kernel-profile btrfs --build-kernels --config "$(CURDIR)/rootfs-config.toml"

# SDK E2E test: requires Node.js 22 or newer. `npm ci` installs exactly what tests/package-lock.json
# names, and no package here needs an install script.
test-serve-sdk: build
	@echo "==> Running ComputeSDK E2E test..."
	cd tests && npm ci --ignore-scripts --no-audit --no-fund --silent
	tests/node_modules/.bin/tsx tests/test_fcvm_provider.ts
	tests/node_modules/.bin/tsx tests/test_serve_sdk.ts

# ComputeSDK Burst TTI (computesdk/benchmarks' sandbox TTI task at a pinned commit) against
# `fcvm serve` on this host. Method and results: docs/benchmarks/computesdk-burst-tti.md.
# Knobs: CONCURRENCY, ITERATIONS, BURSTS, WORK, OUT (see bench/computesdk/run.sh).
bench-computesdk: setup-default
	@bash bench/computesdk/run.sh

# The moves demo (docs/fleet/moves.md) on one machine. Needs bird2. Knobs: SECONDS, IDLE, BIRD.
moves-lab: private SHELL := $(TARGET_LEASE_SHELL)
moves-lab: setup-default moves-image
	CARGO_TARGET_DIR=target $(CARGO) build --locked --release -p fleet-moves && \
	sudo env PATH="$$PATH" BIRD="$(or $(BIRD),bird)" IDLE="$(or $(IDLE),0)" IMAGE="$(MOVES_IMAGE)" python3 fleet/moves/lab.py $(or $(SECONDS),60)

# Real VMs moving between two hosts through two proxies, with BGP, on one machine. Needs bird2.
# Knobs: SCENARIOS (default all: moves proxies faults routing loss many speed), BIRD.
proxy-lab: setup-default
	@bash bench/proxy-lab/run.sh $(SCENARIOS)

# Cache-hit GPU VM restore latency: N `fcvm podman run --gpu` runs, rotating over the host's
# vfio-pci bound NVIDIA GPUs. Knobs: N (default 104), IMAGE, OUT.
bench-gpu-restore: gpu-host setup-gpu
	@bash bench/gpu-restore/run.sh

# Chromium shared-nothing benchmark: per-request clone latency + memory density
# across every egress path, vs host-native baselines. Results land in
# bench/chromium/results/<timestamp>/report.md. Knobs: R, REBUILD, PHASES —
# see bench/chromium/bench.sh header.
bench-chromium: build
	@echo "==> Running Chromium shared-nothing benchmark..."
	@bash bench/chromium/bench.sh run

# Request-optimized Chromium benchmark: one make target per reqbench.sh phase,
# so the dependency chain is explicit instead of discovered at runtime. The
# golden needs the fcvm binary AND the default-profile assets (kernel, rootfs,
# initrd, firecracker — that is `setup-default`, whose absence is the
# "Custom firecracker not found" golden failure of 2026-08-13). The measured
# phases (verify/run) deliberately do NOT depend on `build`: reqbench.sh
# stages fcvm+fc-agent+its own sources into a hash-sealed runtime bundle, and
# the run refuses a golden whose provenance records a different bundle hash —
# a rebuild between golden and run would swap the binary under test, so the
# binary must come from the golden-time build and a missing/stale one fails
# closed with a clear error. Structural pin: MakefileBenchGraph in
# bench/chromium/test_reqbench.py (make test-chromium-request).
#
# Knobs reach reqbench.sh through the environment — make exports command-line
# variables — so e.g.:
#   make bench-chromium-request-golden TAG=cb-req-golden-huge HUGEPAGES=1
#   make bench-chromium-request-run TAG=cb-req-golden-huge UFFD_MODE=minor \
#        UFFD_PREFETCH=on REPS=202 ARMS=exec,noop,cdp-fast,cdp
# The run driver invokes reqanalyze.py afterwards and propagates its
# publication-gate status, so a Make success means both the producer and the
# analyzer accepted the result.
BACKEND ?= uffd
REPS ?= 200
WARMUP ?= 2
ifndef RESULTS
RESULTS := $(CURDIR)/bench/chromium/results/reqbench-$(shell date +%Y%m%d-%H%M%S)-$(BACKEND)
endif

bench-chromium-request-build: build
	@echo "==> Building Chromium request-bench container image..."
	@bash bench/chromium/reqbench.sh build

# The WebKit arm's image. Separate from the Chromium one on purpose: they are
# different engines behind the same BENCH_READY contract, and rebuilding the
# Chromium image changes its digest, which invalidates goldens already recorded
# against it.
bench-webkit-request-build: build
	@echo "==> Building WebKit request-bench container image..."
	@ENGINE=webkit bash bench/chromium/reqbench.sh build

# The WebKit twins of the chromium request targets: same reqbench.sh, same
# seal, same gates -- ENGINE=webkit swaps the render driver (wddrive over W3C
# WebDriver classic on 9515), the image default, and the arm list (cdp,noop:
# cdp-fast is CDP WebSocket prewiring and exec's guest driver is CDP-only).
bench-webkit-request-golden: bench-webkit-request-build setup-default
	@echo "==> Creating WebKit golden snapshot (TAG=$(if $(TAG),$(TAG),cb-req-webkit))..."
	@ENGINE=webkit TAG=$(if $(TAG),$(TAG),cb-req-webkit) bash bench/chromium/reqbench.sh golden

bench-webkit-request-verify:
	@echo "==> Verifying WD hops on a restored WebKit clone..."
	@ENGINE=webkit TAG=$(if $(TAG),$(TAG),cb-req-webkit) bash bench/chromium/reqbench.sh verify

bench-webkit-request-run:
	@echo "==> Running WebKit request benchmark ($(BACKEND), $(REPS) measured attempts per arm)..."
	@ENGINE=webkit TAG=$(if $(TAG),$(TAG),cb-req-webkit) \
		BACKEND="$(BACKEND)" REPS="$(REPS)" WARMUP="$(WARMUP)" RESULTS="$(RESULTS)" \
		bash bench/chromium/reqbench.sh run

# TAG is quoted: unquoted, `TAG='x #'` left bash an assignment followed by a
# comment and the target exited 0 having run nothing; reqbench.sh is what
# refuses a bad tag and has to be reached.
bench-webkit-request-diag:
	@echo "==> Diagnosing page loads on restored WebKit clones ($(BACKEND), $(if $(DIAG_REPS),$(DIAG_REPS),3) clone(s) per URL)..."
	@ENGINE=webkit TAG="$(if $(TAG),$(TAG),cb-req-webkit)" \
		BACKEND="$(BACKEND)" DIAG_URLS="$(DIAG_URLS)" DIAG_REPS="$(DIAG_REPS)" \
		DIAG_EXPECT_IPS="$(DIAG_EXPECT_IPS)" DIAG_MAX_LOAD_MS="$(DIAG_MAX_LOAD_MS)" \
		RESULTS="$(RESULTS)" bash bench/chromium/reqbench.sh diag

bench-chromium-request-golden: bench-chromium-request-build setup-default
	@echo "==> Creating golden snapshot (TAG=$(if $(TAG),$(TAG),cb-req-golden), HUGEPAGES=$(if $(HUGEPAGES),$(HUGEPAGES),0))..."
	@bash bench/chromium/reqbench.sh golden

bench-chromium-request-verify:
	@echo "==> Verifying CDP hops on a restored clone..."
	@bash bench/chromium/reqbench.sh verify

bench-chromium-request-run:
	@echo "==> Running gated Chromium request benchmark ($(BACKEND), $(REPS) measured attempts per arm)..."
	@BACKEND="$(BACKEND)" REPS="$(REPS)" WARMUP="$(WARMUP)" RESULTS="$(RESULTS)" \
		bash bench/chromium/reqbench.sh run

# In-guest load diagnostics on the golden the run uses: one clone per (URL,
# rep), one render each with cdpdrive's --net-trace (Network.* rows the
# measured arms never ask for), and a summary naming every remote IP, name
# that did not resolve, stall and failed render. Same seal rule as verify and
# run: no build dependency. The DIAG_* knobs are forwarded the way run
# forwards BACKEND and RESULTS; reqbench.sh holds their defaults.
bench-chromium-request-diag:
	@echo "==> Diagnosing page loads on restored clones ($(BACKEND), $(if $(DIAG_REPS),$(DIAG_REPS),3) clone(s) per URL)..."
	@BACKEND="$(BACKEND)" DIAG_URLS="$(DIAG_URLS)" DIAG_REPS="$(DIAG_REPS)" \
		DIAG_EXPECT_IPS="$(DIAG_EXPECT_IPS)" DIAG_MAX_LOAD_MS="$(DIAG_MAX_LOAD_MS)" \
		RESULTS="$(RESULTS)" bash bench/chromium/reqbench.sh diag

bench-chromium-request-all: build setup-default
	@echo "==> Full request-bench chain (image, golden, verify, measured run) under one seal..."
	@BACKEND="$(BACKEND)" REPS="$(REPS)" WARMUP="$(WARMUP)" RESULTS="$(RESULTS)" \
		bash bench/chromium/reqbench.sh all

# Corpus campaign, PACKAGED PER RUN.
#
# corpus_campaign.sh is the orchestrator, and bash reads a script incrementally
# by byte offset: editing it while it runs resumes mid-line and executes
# whatever the shifted bytes happen to spell. Observed 2026-08-16, inserting a
# block into a running campaign:
#     corpus_campaign.sh: line 201: not: command not found
# which killed a three-cell sweep after its first cell had already gated clean.
#
# reqbench.sh already solves this FOR ITSELF: it stages its six sources plus
# the two binaries into a content-addressed bundle, chmod 0555, and execs the
# copy. This applies the same discipline one layer up, from make, so a campaign
# is immune to edits in the working tree for its whole lifetime. Everything for
# one run -- the frozen orchestrator, its manifest, the source revision, and
# every reqbench record -- lands under a single directory.
.PHONY: bench-stop
# `:=` NOT `?=`/`=`. A recursively expanded $(shell date) re-runs on every
# reference, so a run that crosses a second boundary creates one directory and
# writes later artifacts into another -- the exact contamination this per-run
# packaging exists to prevent. checkmake flags the recursive form for this
# reason (timestampexpanded). An explicit CORPUS_STAMP= on the command line
# still wins, because make gives command-line variables precedence.
CORPUS_STAMP := $(shell date +%Y%m%d-%H%M%S)
CORPUS_RUN_DIR := $(CURDIR)/bench/chromium/results/corpus-$(CORPUS_STAMP)
# Stop every benchmark process cleanly, and put the host back.
#
# A killed campaign leaves three kinds of debris: its own orchestrator and
# samplers, the microVMs it had in flight, and the host services it borrowed.
# The campaign script stops dnsmasq to take 127.0.0.1:53 for the replay server
# and restores it from an EXIT trap -- which does not run when the script is
# SIGKILLed, so a killed campaign leaves the box with no dnsmasq.
#
# It NEVER kills its own process tree. `pkill -f` matches whole command lines,
# so it will happily kill the shell that invoked make whenever that shell's
# command line merely MENTIONS a pattern -- which happens constantly: an editor
# session, a grep, a heredoc containing these very comments. Bracketing the
# pattern is not enough, because the mention may be unbracketed in the caller.
# Observed here: make died with 144 before restoring dnsmasq, because the
# invoking shell's command line contained the campaign script's name in prose.
# So matches are filtered against this process's own ancestor chain first.
#
# Stray microVM groups are delegated to ci-stray-vm-guard.sh rather than
# reimplemented: it captures per-TID kernel stacks, wchan and status BEFORE
# killing, which is exactly the state SIGKILL destroys and exactly what you
# need when a firecracker is stuck non-zombie in D state.
.PHONY: bench-stop
bench-stop:
	@echo "==> stopping benchmark orchestrators and samplers"
	@# PPid from /proc/<pid>/status, NOT field 4 of /proc/<pid>/stat: comm sits in
	@# field 2 wrapped in parens and may contain spaces, which shifts every later
	@# field. That misparse read the state field and failed with
	@#   [: S: integer expression expected
	@ancestors=" $$$$ "; pid=$$$$; \
	while [ "$$pid" -gt 1 ]; do \
		pid=$$(awk '/^PPid:/{print $$2}' /proc/$$pid/status 2>/dev/null); \
		case "$$pid" in ''|*[!0-9]*) break ;; esac; \
		ancestors="$$ancestors$$pid "; \
	done; \
	for pat in 'corpus_campaign\.sh' 'cpuprobe\.py' 'reqbench\.sh' 'reqbench\.py' \
	           'reqscale\.py' 'corpus_serve\.py'; do \
		for victim in $$(pgrep -f "$$pat" 2>/dev/null || true); do \
			case "$$ancestors" in *" $$victim "*) continue ;; esac; \
			echo "  kill $$victim ($$pat)"; \
			kill "$$victim" 2>/dev/null || sudo kill "$$victim" 2>/dev/null || true; \
		done; \
	done
	@sleep 2
	@echo "==> reaping stray microVM process groups (evidence captured first)"
	@-sudo bash scripts/ci-stray-vm-guard.sh bench-stop || true
	@echo "==> restoring host services the campaign borrows"
	@# The campaign takes 127.0.0.1:53 from dnsmasq. corpus_serve.py can still be
	@# holding that port while it shuts down, so `systemctl start` loses the race
	@# and, suppressed, this target printed "clean" over a box left with NO DNS
	@# resolution -- the failure a teardown target exists to prevent. Retry until
	@# the port is free, then REPORT the outcome rather than asserting it.
	@for i in 1 2 3 4 5 6 7 8 9 10; do \
		sudo systemctl start dnsmasq >/dev/null 2>&1 && break; \
		sleep 1; \
	done; \
	state=$$(systemctl is-active dnsmasq 2>/dev/null || echo unknown); \
	echo "dnsmasq=$$state"; \
	if [ "$$state" != active ]; then \
		echo "FAILED: dnsmasq is $$state after teardown; this box has no DNS. \
Check for a process still holding :53 (sudo ss -lnup 'sport = :53')." >&2; \
		exit 1; \
	fi
	@echo "==> clean"

# A campaign against a DIRTY tree records a source_revision that does not
# contain the code that ran. The seal binds the revision and the runtime bundle
# hash, but an uncommitted edit leaves the revision identical while changing the
# behaviour, so the record looks sealed and is unreproducible. Untracked files
# are fine (results/, scratch); modifications to tracked files are not.
.PHONY: require-clean-tree
require-clean-tree:
	@dirty="$$(git -C "$(CURDIR)" status --porcelain --untracked-files=no)"; \
	if [ -n "$$dirty" ]; then \
		echo "REFUSING: uncommitted changes to tracked files. A measured run would record a"; \
		echo "source_revision that does not describe what ran. Commit or stash first:"; \
		echo "$$dirty"; \
		exit 2; \
	fi

# The Kitesurf arm's engine (bench/chromium/kitesurf_build.sh): cloudflare/kitesurf
# at the commit kitesurf_pins.sh names, built with Bazel outside this checkout
# (KITESURF_DIR, default /mnt/fcvm-btrfs/kitesurf) and sealed. The measured phase
# is `make bench-chromium-corpus-extra PHASES=kitesurf`, which never builds.
bench-kitesurf-build:
	@bash bench/chromium/kitesurf_build.sh

# The live-site arms in one window on one host (bench/chromium/live_campaign.sh):
# an fcvm golden resolving with 1.1.1.1 (LIVE_DNS), reqbench over the 14 live corpus URLs,
# and Browser Run batches (browserrun.py) beside it until it finishes.
bench-live-campaign:
	@bash bench/chromium/live_campaign.sh

bench-chromium-corpus-extra: private SHELL := $(TARGET_LEASE_SHELL)
bench-chromium-corpus-extra: require-clean-tree build setup-default
	@bash bench/chromium/corpus_extra.sh

# Not leased as a whole: the orchestrator runs `make -C` once per phase, and
# each sub-make's cargo-target-link prerequisite takes the target generation's
# lease exclusively. A recipe line holding that lease shared for the whole
# campaign leaves the sub-make waiting on its own ancestor forever (observed
# 2026-09-02: `flock -x` parked in locks_lock_inode_wait with the box idle).
# The one direct target/ read below takes the lease for that command alone.
bench-chromium-corpus: require-clean-tree build setup-default
	@mkdir -p "$(dir $(CORPUS_RUN_DIR))"
	@# Reserve, do not reuse: plain mkdir FAILS on collision. `mkdir -p` would
	@# accept an existing directory and interleave a second campaign's records
	@# with the first's under one stamp, which is unrecoverable after the fact
	@# because nothing in a record says which run wrote it.
	@mkdir "$(CORPUS_RUN_DIR)" || { \
		echo "REFUSING: $(CORPUS_RUN_DIR) already exists; pass CORPUS_STAMP=<new> for a second run" >&2; \
		exit 1; }
	@mkdir -p "$(CORPUS_RUN_DIR)/orchestrator"
	@cp bench/chromium/corpus_campaign.sh "$(CORPUS_RUN_DIR)/orchestrator/corpus_campaign.sh"
	@chmod 0555 "$(CORPUS_RUN_DIR)/orchestrator/corpus_campaign.sh"
	@cd "$(CORPUS_RUN_DIR)/orchestrator" && sha256sum corpus_campaign.sh > MANIFEST.sha256
	@$(TARGET_LEASE_SHELL) sha256sum "$(CURDIR)/target/release/fcvm" >> "$(CORPUS_RUN_DIR)/orchestrator/MANIFEST.sha256"
	@git -C "$(CURDIR)" rev-parse HEAD > "$(CORPUS_RUN_DIR)/orchestrator/SOURCE_REVISION"
	@# Pin the revision behind a ref of its own. Every record cites
	@# source_revision, and reqbench REFUSES a golden whose revision differs from
	@# the running tree -- so a record is only reproducible while its commit is
	@# still reachable. A squash-merge or a deleted branch makes that SHA
	@# unreachable and the record becomes an orphan citation. Branches are cheap;
	@# an unreproducible measurement is not.
	@rev="$$(git -C "$(CURDIR)" rev-parse HEAD)"; \
	ref="bench-run/$(CORPUS_STAMP)-$${rev%$${rev#??????????}}"; \
	if existing="$$(git -C "$(CURDIR)" rev-parse --verify -q "refs/heads/$$ref")"; then \
		[ "$$existing" = "$$rev" ] || { \
			echo "REFUSING: $$ref already pins $$existing, not $$rev; an earlier record cites it" >&2; \
			exit 1; }; \
	else \
		git -C "$(CURDIR)" branch "$$ref" "$$rev" >/dev/null || { \
			echo "REFUSING: could not pin $$rev behind $$ref; the record would cite an unreachable commit" >&2; \
			exit 1; }; \
	fi; \
	echo "$$ref" > "$(CORPUS_RUN_DIR)/orchestrator/SOURCE_REF"; \
	if git -C "$(CURDIR)" push -q origin "refs/heads/$$ref:refs/heads/$$ref" 2>/dev/null; then \
		echo "pushed" >> "$(CORPUS_RUN_DIR)/orchestrator/SOURCE_REF"; \
		echo "==> revision pinned: $$ref (pushed)"; \
	else \
		echo "LOCAL-ONLY" >> "$(CORPUS_RUN_DIR)/orchestrator/SOURCE_REF"; \
		echo "==> WARNING: $$ref exists only locally; push it or this run's revision"; \
		echo "    can be lost to a squash-merge and the records become unreproducible"; \
	fi
	@echo "==> campaign frozen at $(CORPUS_RUN_DIR)/orchestrator (read-only; edits to the tree cannot reach this run)"
	@REPO="$(CURDIR)" RESULTS="$(CORPUS_RUN_DIR)/reqbench" \
		bash "$(CORPUS_RUN_DIR)/orchestrator/corpus_campaign.sh"

# Host-container direct-CDP baseline (no VM): same image, same driver, warm
# pool on the host. Needs only the container image, not VM assets.
bench-chromium-hostcdp: bench-chromium-request-build
	@echo "==> Running host-container direct-CDP baseline..."
	@COMPARISON_LABEL="$${COMPARISON_LABEL-standalone}" \
		CPU_BUDGET="$${CPU_BUDGET-unlimited}" \
		bash bench/chromium/hostcdp.sh

# Per-request guest page-fault count/cost per memory backend. Requires the
# bench.sh goldens (cb-golden-*) to exist; cells without one are skipped.
# faultbench selects uffd-huge-minor whenever the huge golden exists, and
# bench.sh restores the pool (commonly to zero) after creating that golden —
# so the pool must be provisioned HERE or the entry point fails immediately
# after the workflow that created its own prerequisite. Default sized for
# --guest-mib 2048: backing memfd (1024 pages) + concurrent clones.
FAULT_POOL ?= 4096
bench-chromium-fault: build setup-default
	@test -n "$(FAULT_OUT)" || (echo "ERROR: FAULT_OUT required (results directory)"; exit 1)
	@if ls -d /mnt/fcvm-btrfs/snapshots/cb-golden-huge* >/dev/null 2>&1; then \
		scripts/hugepage-pool-lock.sh sh -c ' \
			current=$$(cat /proc/sys/vm/nr_hugepages 2>/dev/null || echo 0); \
			if [ "$$current" -lt "$(FAULT_POOL)" ]; then \
				echo "==> Growing hugepage pool $$current -> $(FAULT_POOL) for the huge cells..."; \
				sudo sh -c "echo $(FAULT_POOL) > /proc/sys/vm/nr_hugepages"; \
				after=$$(cat /proc/sys/vm/nr_hugepages 2>/dev/null || echo 0); \
				if [ "$$after" -lt "$(FAULT_POOL)" ]; then \
					echo "ERROR: hugepage pool only $$after/$(FAULT_POOL) pages (fragmentation)"; \
					exit 1; \
				fi; \
			fi'; \
	fi
	@echo "==> Running per-request page-fault benchmark..."
	@python3 bench/chromium/faultbench.py --out "$(FAULT_OUT)" $(FAULT_ARGS)

analyze-chromium-request:
	@test -f "$(RESULTS)/reqbench.jsonl" || { echo "ERROR: no $(RESULTS)/reqbench.jsonl" >&2; exit 2; }
	@python3 bench/chromium/reqanalyze.py --json-out "$(RESULTS)/analysis.json" \
		$(if $(STALL_MAX_MS),--stall-max-ms $(STALL_MAX_MS),) "$(RESULTS)/reqbench.jsonl"

analyze-chromium-campaign:
	@test -n "$(CAMPAIGN_OUT)" || { echo "ERROR: CAMPAIGN_OUT required" >&2; exit 2; }
	@test -n "$(CAMPAIGN_RUNS)" || { echo "ERROR: CAMPAIGN_RUNS required" >&2; exit 2; }
	@python3 bench/chromium/campaign_summary.py --out "$(CAMPAIGN_OUT)" $(CAMPAIGN_RUNS)

# What CI runs (ci.yml globs test_*.py). The per-harness targets below are
# narrower dev conveniences; run THIS before pushing, because a new test file is
# invisible to every one of them until somebody remembers to add a target, and
# the failure mode of forgetting is a green local run.
test-chromium:
	@python3 -m unittest discover -s bench/chromium -p 'test_*.py' \
		$(if $(FILTER),-k '$(FILTER)',)

test-gpu-restore:
	@python3 -m unittest discover -s bench/gpu-restore -p 'test_*.py' \
		$(if $(FILTER),-k '$(FILTER)',)

test-computesdk:
	@python3 -m unittest discover -s bench/computesdk -p 'test_*.py' \
		$(if $(FILTER),-k '$(FILTER)',)

test-bench-box:
	@python3 -B bench/box/test_box.py

# The unit tests of a Firecracker checkout, each as root in a network namespace of its own.
test-firecracker:
	@./scripts/test-firecracker.sh "$(FIRECRACKER_DIR)"

# bench/boot-race: the workload is its own crate (not a workspace member) with its own target
# dir, which its Cargo commands lease like every other (scripts/cargo-target-run.sh).
BOOT_RACE_TARGET ?= bench/boot-race/workload/target
build-boot-race-workload:
	mkdir -p "$(abspath $(BOOT_RACE_TARGET))"
	cd bench/boot-race/workload && CARGO_TARGET_DIR="$(abspath $(BOOT_RACE_TARGET))" \
		"$(MAKEFILE_DIR)scripts/cargo-target-run.sh" $(CARGO_BIN) build --release --target aarch64-unknown-linux-musl
	@echo "$(abspath $(BOOT_RACE_TARGET))/aarch64-unknown-linux-musl/release/boot-race-workload"

test-boot-race:
	mkdir -p "$(abspath $(BOOT_RACE_TARGET))"
	cd bench/boot-race/workload && CARGO_TARGET_DIR="$(abspath $(BOOT_RACE_TARGET))" \
		"$(MAKEFILE_DIR)scripts/cargo-target-run.sh" $(CARGO_BIN) test --release
	@python3 -m unittest discover -s bench/boot-race -p 'test_*.py' \
		$(if $(FILTER),-k '$(FILTER)',)

test-chromium-request:
	@python3 -m unittest discover -s bench/chromium -p 'test_reqbench.py' \
		$(if $(FILTER),-k '$(FILTER)',)

# The Playwright packages (sdk/playwright) against real VMs. After `make build setup-fcvm`.
PLAYWRIGHT_SDK := $(MAKEFILE_DIR)sdk/playwright
test-playwright:
	cd $(PLAYWRIGHT_SDK)/js && npm install --silent --no-package-lock
	python3 -m venv $(PLAYWRIGHT_SDK)/python/.venv
	$(PLAYWRIGHT_SDK)/python/.venv/bin/pip install --quiet playwright==1.66.1 pytest
	cd $(PLAYWRIGHT_SDK)/js && FCVM_BIN=$(MAKEFILE_DIR)target/release/fcvm node --test test/missing.test.js test/vm.test.js
	cd $(PLAYWRIGHT_SDK)/python && FCVM_BIN=$(MAKEFILE_DIR)target/release/fcvm .venv/bin/python -m pytest -q tests

test-potatobench:
	@python3 -m unittest discover -s fleet/potato/bench -p 'test_*.py' \
		$(if $(FILTER),-k '$(FILTER)',)

test-chromium-scale:
	@python3 -m unittest discover -s bench/chromium -p 'test_reqscale.py' \
		$(if $(FILTER),-k '$(FILTER)',)

test-chromium-fault:
	@python3 -m unittest discover -s bench/chromium -p 'test_faultbench.py' \
		$(if $(FILTER),-k '$(FILTER)',)

# Open-loop CDP-fast scalability and page-fault measurement. Unlike
# `bench-chromium-request`, whose driver loops `for rep in range(...)` and so can
# only ever measure a closed loop, this one launches on absolute deadlines and can
# therefore hold an arrival RATE. It also interleaves FILE and UFFD inside each
# rate interval rather than across separate runs, so the backend comparison is not
# confounded with drift.
#
# Every cell and every publication gate is required: an accidental benchmark is
# worse than no benchmark, so there are no defaults to fall back on.
# The memory server's mode for the UFFD backend, and the host control's page.
# SCALE_URL may be a comma-separated list (the corpus); then SCALE_CONTROL_URL
# names the one page the control renders, and SCALE_CONTROL_RESOLVE_ALL_TO maps
# the control's names to a replay server.
SCALE_UFFD_MODE ?= copy
SCALE_UFFD_PREFETCH ?= on
SCALE_CONTROL_URL ?=
SCALE_CONTROL_RESOLVE_ALL_TO ?=
# The corpus campaign's DIAG_MAX_LOAD_MS, recorded in the run's provenance so
# the analysis holds the campaign's diag to the ceiling it ran under.
SCALE_DIAG_MAX_LOAD_MS ?=
# reqscale.py's arguments, one list for the schedule check and the measured run,
# so the check validates exactly what the run will be given.
SCALE_REQSCALE_ARGS = --url "$(SCALE_URL)" --rates "$(SCALE_RATES)" \
	--bursts "$(SCALE_BURSTS)" --control-chromium "$(SCALE_CONTROL_CHROMIUM)" \
	--max-offered-rps-error-pct "$(SCALE_MAX_OFFERED_ERROR_PCT)" \
	--min-departure-ratio "$(SCALE_MIN_DEPARTURE_RATIO)" \
	--max-score-end-backlog "$(SCALE_MAX_BACKLOG)" \
	--max-p95-launch-lag-ms "$(SCALE_MAX_LAUNCH_LAG_MS)" \
	--max-control-median-drift-pct "$(SCALE_MAX_CONTROL_DRIFT_PCT)" \
	--seed "$(SCALE_SEED)" \
	--uffd-mode "$(SCALE_UFFD_MODE)" --uffd-prefetch "$(SCALE_UFFD_PREFETCH)" \
	$(if $(SCALE_CONTROL_URL),--control-url "$(SCALE_CONTROL_URL)") \
	$(if $(SCALE_CONTROL_RESOLVE_ALL_TO),--control-resolve-all-to "$(SCALE_CONTROL_RESOLVE_ALL_TO)") \
	$(if $(SCALE_DIAG_MAX_LOAD_MS),--diag-max-load-ms "$(SCALE_DIAG_MAX_LOAD_MS)") \
	--out-dir "$(SCALE_OUT)" $(SCALE_TRACE_ARGS)
# Validates the SCALE_* variables and the schedule they make with reqscale.py's
# own rules (whole requests per 15 s ramp, whole corpus cycles per 60 s window,
# at least 200 scored requests per cell), in seconds and without a VM.
# corpus_campaign.sh runs it before the golden; bench-chromium-scale runs it first.
check-chromium-scale:
	@test -n "$(SCALE_RATES)" || (echo "ERROR: SCALE_RATES required, per path: e.g. 2,4,8 for one page, or 0.933333333333,1.4,1.866666666667 for the 14-page corpus (multiples of 7/15)"; exit 1)
	@test -n "$(SCALE_BURSTS)" || (echo "ERROR: SCALE_BURSTS required (must be at least 5)"; exit 1)
	@test -n "$(SCALE_SEED)" || (echo "ERROR: SCALE_SEED required"; exit 1)
	@test -n "$(SCALE_OUT)" || (echo "ERROR: SCALE_OUT required"; exit 1)
	@test -n "$(SCALE_URL)" || (echo "ERROR: SCALE_URL required"; exit 1)
	@test -n "$(SCALE_TAG)" || (echo "ERROR: SCALE_TAG required"; exit 1)
	@test -n "$(SCALE_CONTROL_CHROMIUM)" || (echo "ERROR: SCALE_CONTROL_CHROMIUM required"; exit 1)
	@test -n "$(SCALE_MAX_OFFERED_ERROR_PCT)" || (echo "ERROR: SCALE_MAX_OFFERED_ERROR_PCT required"; exit 1)
	@test -n "$(SCALE_MIN_DEPARTURE_RATIO)" || (echo "ERROR: SCALE_MIN_DEPARTURE_RATIO required"; exit 1)
	@test -n "$(SCALE_MAX_BACKLOG)" || (echo "ERROR: SCALE_MAX_BACKLOG required"; exit 1)
	@test -n "$(SCALE_MAX_LAUNCH_LAG_MS)" || (echo "ERROR: SCALE_MAX_LAUNCH_LAG_MS required"; exit 1)
	@test -n "$(SCALE_MAX_CONTROL_DRIFT_PCT)" || (echo "ERROR: SCALE_MAX_CONTROL_DRIFT_PCT required"; exit 1)
	@python3 bench/chromium/reqscale.py --check-schedule --snapshot-tag "$(SCALE_TAG)" \
		$(SCALE_REQSCALE_ARGS)

bench-chromium-scale: check-chromium-scale
	@echo "==> Running open-loop Chromium request scalability benchmark..."
	TAG="$(SCALE_TAG)" RESULTS="$(RESULTS)" bash bench/chromium/reqbench.sh scale \
		$(SCALE_REQSCALE_ARGS)

# Both run the analyzer the run was measured with: the checkout's copy checks
# the run's runtime bundle (reqscale_analyze.run_bundle) and execs the bundle's
# own reqscale_analyze.py, so an edit to the checkout during a long campaign
# cannot produce or authorize the analysis that names that bundle.
analyze-chromium-scale:
	@test -n "$(SCALE_RUN_DIR)" || (echo "ERROR: SCALE_RUN_DIR required"; exit 1)
	@test -n "$(SCALE_ANALYSIS_JSON)" || (echo "ERROR: SCALE_ANALYSIS_JSON required"; exit 1)
	python3 bench/chromium/reqscale_analyze.py --from-run-bundle \
		--run-dir "$(SCALE_RUN_DIR)" --json-out "$(SCALE_ANALYSIS_JSON)"

report-chromium-scale:
	@test -n "$(SCALE_RUN_DIR)" || (echo "ERROR: SCALE_RUN_DIR required"; exit 1)
	@test -n "$(SCALE_REPORT)" || (echo "ERROR: SCALE_REPORT required"; exit 1)
	python3 bench/chromium/reqscale_analyze.py --from-run-bundle \
		--run-dir "$(SCALE_RUN_DIR)" --markdown-out "$(SCALE_REPORT)"

# Run three ordinary nextest lanes concurrently. Each lane keeps the repository's
# normal scheduling (in particular, hugepage tests remain serialized by their
# configured test group); separate lanes are needed on one-CPU test hosts where a
# single nextest process cannot overlap the clone stress test with lifecycle tests.
# Standard helpers keep writing their per-fcvm debug logs, while each lane also
# captures its complete nextest and cleanup transcript.
CLONE_FLOOR_CLONE_FILTER := -E 'package(fcvm) & test(=test_snapshot_clone_stress_100_bridged)'
CLONE_FLOOR_CH_FILTER := -E 'package(fcvm) & test(=test_cloud_hypervisor_cold_boot)'
CLONE_FLOOR_HUGEPAGE_FILTER := -E 'package(fcvm) & (test(=test_hugepage_vm_boot) | test(=test_hugepage_cache_restore_uses_uffd) | test(=test_hugepage_snapshot_clone))'
test-clone-floor-overlap: show-notes check-disk setup-fcvm setup-hugepages
	@mkdir -p $(TEST_LOG_DIR)
	@set -uo pipefail; \
		run_lane() { \
			lane="$$1"; filter="$$2"; \
			$(MAKE) --no-print-directory _test-root STREAM=1 FILTER="$$filter" 2>&1 | \
				tee "$(TEST_LOG_DIR)/clone-floor-overlap-$${lane}.log"; \
		}; \
		run_lane clones "$(CLONE_FLOOR_CLONE_FILTER)" & clones_job=$$!; \
		run_lane cloud-hypervisor "$(CLONE_FLOOR_CH_FILTER)" & ch_job=$$!; \
		run_lane hugepages "$(CLONE_FLOOR_HUGEPAGE_FILTER)" & hugepages_job=$$!; \
		clones_rc=0; wait "$$clones_job" || clones_rc=$$?; \
		ch_rc=0; wait "$$ch_job" || ch_rc=$$?; \
		hugepages_rc=0; wait "$$hugepages_job" || hugepages_rc=$$?; \
		echo "clone-floor overlap results: clones=$$clones_rc cloud-hypervisor=$$ch_rc hugepages=$$hugepages_rc"; \
		test "$$clones_rc" -eq 0 -a "$$ch_rc" -eq 0 -a "$$hugepages_rc" -eq 0

test-ci-infrastructure:
	@PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s tests -p 'test_ci_infrastructure.py'

# One criterion suite under the privileged runner. throughput and operations
# mount a real FUSE filesystem, so they take the runner the root tests use;
# protocol is pure serialization and stays unprivileged.
#
# Each privileged suite hands target/ back afterwards. criterion writes its
# results from inside the bench binary, so under that runner target/criterion
# ends up root-owned, and two things break: bench-protocol, which is
# deliberately unprivileged, fails every write with `Permission denied (os
# error 13)` — it still prints timings but persists nothing, so criterion never
# holds a baseline for it and can never report a change — and `_test-root`
# refuses to start until the ownership is repaired. The repair is inline rather
# than a $(MAKE) call because a sub-make runs even under `make -n`, and this
# one would invoke sudo.
#
# The repair's own status decides the recipe's. Keeping only the benchmark's
# status reports the suite green while target/ is still root-owned, which is
# precisely the state the repair exists to prevent, and the next unprivileged
# run is the one that pays for it. The scan is treated the same way: a find
# that cannot read target/ has not established that no repair is needed.
define run_privileged_bench
	CRITERION_HOME='$(CRITERION_HOME)' \
	CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUNNER='$(ROOT_TEST_RUNNER)' \
	CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER='$(ROOT_TEST_RUNNER)' \
	$(CARGO) bench -p fuse-pipe --bench $(1) $(BENCH_SEPARATED); \
	bench_rc=$$?; \
	if [ ! -d '$(CRITERION_HOME)' ]; then \
		if [ $$bench_rc -eq 0 ]; then \
			echo "ERROR: --bench $(1) exited 0 but $(CRITERION_HOME) does not exist. criterion logs persistence failures and still returns 0, so the suite printed timings and saved no sample.json, estimates.json or baseline: nothing can be compared and no regression can ever be reported" >&2; \
			exit 1; \
		fi; \
		exit $$bench_rc; \
	fi; \
	if ! root_owned=$$(find '$(CRITERION_HOME)' -user root -print -quit); then \
		echo "ERROR: cannot scan $(CRITERION_HOME) for root-owned files, so the ownership repair after --bench $(1) never ran" >&2; \
		exit 1; \
	fi; \
	if [ -n "$$root_owned" ] && ! sudo chown -R $$(id -u):$$(id -g) '$(CRITERION_HOME)'; then \
		echo "ERROR: $(CRITERION_HOME) is still root-owned after --bench $(1); bench-protocol cannot persist criterion output and _test-root will refuse to start" >&2; \
		exit 1; \
	fi; \
	exit $$bench_rc
endef

# One criterion suite without privilege elevation. Container callers already
# run as root and do not need the host ownership repair.
define run_unprivileged_bench
	CRITERION_HOME='$(CRITERION_HOME)' $(CARGO) bench -p fuse-pipe --bench $(1) $(BENCH_SEPARATED); \
	bench_rc=$$?; \
	if [ ! -d '$(CRITERION_HOME)' ] && [ $$bench_rc -eq 0 ]; then \
		echo "ERROR: --bench $(1) exited 0 but $(CRITERION_HOME) does not exist. criterion logs persistence failures and still returns 0, so the suite printed timings and saved no sample.json, estimates.json or baseline: nothing can be compared and no regression can ever be reported" >&2; \
		exit 1; \
	fi; \
	exit $$bench_rc
endef

# The three fuse-pipe suites, in order.
#
# One target with three recipe lines, not three prerequisites. Make
# parallelizes prerequisites but never the lines of a single recipe, so this
# cannot start two suites at once under `make -j`, nor under a -j inherited
# through MAKEFLAGS from a parent make. The prerequisite form did: with a stub
# cargo under `make -j8 bench`, all three suites were running together.
# Concurrent suites time each other, and the unprivileged protocol suite races
# the privileged suites for ownership of target/criterion. A comment saying
# "do not use -j" is not a control.
#
# GNU Make 4.3 is what this repo builds on, and neither of make's own
# mechanisms is usable there: `.NOTPARALLEL` ignores its prerequisites before
# 4.4 and serializes the whole makefile rather than this target, and `.WAIT`
# arrived in 4.4.
bench: build
	@echo "==> Running fuse-pipe benchmarks: throughput, operations, protocol"
	$(call run_privileged_bench,throughput)
	$(call run_privileged_bench,operations)
	$(call run_unprivileged_bench,protocol)

bench-throughput: build
	$(call run_privileged_bench,throughput)

bench-operations: build
	$(call run_privileged_bench,operations)

bench-protocol: build
	$(call run_unprivileged_bench,protocol)

# The same three suites, shortened for iteration. A target-specific variable
# reaches the prerequisite, so this needs no recursive make.
#
# Quote `make bench` in any report, never this: the intervals are wide. Note
# also that a group calling `sample_size()` in code keeps its own count, so
# --sample-size only reaches the groups that do not, while --warm-up-time and
# --measurement-time reach all of them.
bench-quick: BENCH_ARGS := --sample-size 10 --warm-up-time 1 --measurement-time 3
bench-quick: bench

# VM benchmarks (exec, clone) - require KVM, Firecracker, setup. Each benchmark runs once
# (criterion's --test). They are built as `cargo test --release` with test-root's features
# and package set, not with `cargo bench`: the bench profile is a separate profile, so
# `cargo bench` rebuilt the workspace crates after test-root had built them (7.6 to 7.9
# min in the SnapshotEnabled lanes, run 45935858819). This way only the two bench
# binaries are compiled.
BENCH_VM_CARGO = CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUNNER='$(ROOT_TEST_RUNNER)' \
	CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER='$(ROOT_TEST_RUNNER)' \
	$(CARGO) test --release --features privileged-tests
bench-vm: build setup-default
	@echo "==> Running VM benchmarks..."
	$(BENCH_VM_CARGO) --bench exec -- --test
	$(BENCH_VM_CARGO) --bench clone -- --test

# Hugepages benchmark: compare clone speed with 4KB vs 2MB pages
# Full mode: 32GB VM, 16GB dirty memory (~20 min)
# Test mode: 2GB VM, 256MB dirty memory (~5 min)
HUGEPAGE_POOL_FULL := 17000
HUGEPAGE_POOL_TEST := 1200

bench-hugepages: build setup-default
	@echo "==> Allocating hugepage pool ($(HUGEPAGE_POOL_FULL) pages = $$(( $(HUGEPAGE_POOL_FULL) * 2 ))MB)..."
	scripts/hugepage-pool-lock.sh sudo sh -c 'echo $(HUGEPAGE_POOL_FULL) > /proc/sys/vm/nr_hugepages'
	@echo "==> Running hugepages benchmark (full)..."
	TMPDIR=/mnt/fcvm-btrfs/tmp $(CARGO) bench --bench hugepages; \
	RC=$$?; \
	echo "==> Releasing hugepage pool..."; \
	scripts/hugepage-pool-lock.sh sudo sh -c 'echo 0 > /proc/sys/vm/nr_hugepages'; \
	exit $$RC

bench-hugepages-test: build setup-default
	@echo "==> Allocating hugepage pool ($(HUGEPAGE_POOL_TEST) pages = $$(( $(HUGEPAGE_POOL_TEST) * 2 ))MB)..."
	scripts/hugepage-pool-lock.sh sudo sh -c 'echo $(HUGEPAGE_POOL_TEST) > /proc/sys/vm/nr_hugepages'
	@echo "==> Running hugepages benchmark (test)..."
	TMPDIR=/mnt/fcvm-btrfs/tmp $(CARGO) bench --bench hugepages -- --test; \
	RC=$$?; \
	echo "==> Releasing hugepage pool..."; \
	scripts/hugepage-pool-lock.sh sudo sh -c 'echo 0 > /proc/sys/vm/nr_hugepages'; \
	exit $$RC

bench-container-import: build setup-default
	@echo "==> Running container import benchmark..."
	$(CARGO) bench --bench container_import

# The GPU host's IPv4 front: connect + TLS + upgrade + first frame, direct and through it.
#   make bench-sni-front [SNI_BENCH_N=2000] [SNI_BENCH_EXTERNAL=<ip:port> SNI_BENCH_PLACE_PORT=<port>]
bench-sni-front: cargo-target-link
	$(CARGO) bench --bench sni_front

# Clone hot-path latency: `fcvm snapshot run` spawn -> exec-server-ready, N times.
# Event-driven readiness (waits on the debug log's marker), plus a stage breakdown
# parsed from the RUST_LOG=fcvm=debug timeline.
# Results in /tmp/fcvm-clone-latency-$(LABEL)/ (never committed).
#   make bench-clone-latency LABEL=before N=10
bench-clone-latency: build setup-default
	@echo "==> Running clone latency benchmark..."
	bench/clone-latency.sh $(or $(LABEL),run) $(or $(N),10)

# Blood Browser and Chromium, a fresh browser per page, on the host and in fcvm clones
# (bench/blood-browser/README.md). Has no build dependency: STEP=run would then measure
# snapshots another binary made.
#   make build setup-default && make bench-blood-browser OUT=dir [STEP=setup|start|tune|run|memory|report|stop]
.PHONY: bench-blood-browser
bench-blood-browser:
	bench/blood-browser/run.sh $(or $(STEP),all) $(OUT)

# Start rate: snapshot clones reaching healthy per second (bench/start-rate/README.md).
#   make bench-start-rate-prep OUT=/mnt/fcvm-btrfs/sr/prep-rootless NETWORK=rootless UFFD=1
#   make bench-start-rate-run PREP=/mnt/fcvm-btrfs/sr/prep-rootless/prep.json OUT=... COUNT=1000 CONCURRENCY=128
#   RATE=500 paces the starts at 500 a second (CONCURRENCY then only caps how many are starting at once)
#   make bench-start-rate-teardown PREP=...
# NETWORK=bridged|routed run fcvm under sudo. run and teardown have no build dependency:
# a rebuild between prep and run would measure clones of a snapshot another binary made.
START_RATE := python3 bench/start-rate/startrate.py
START_RATE_FCVM := $(CURDIR)/target/release/fcvm
bench-start-rate-prep: build setup-default
	@test -n "$(OUT)" || { echo "OUT= is required"; exit 2; }
	$(START_RATE) prep --fcvm $(START_RATE_FCVM) --out $(OUT) --network $(or $(NETWORK),rootless) \
		$(if $(UFFD),--uffd) $(if $(filter rootless,$(or $(NETWORK),rootless)),,--sudo) \
		--cpu $(or $(CPU),1) --mem $(or $(MEM),256) $(if $(IMAGE),--image $(IMAGE)) \
		$(if $(IPV6_PREFIX),--ipv6-prefix $(IPV6_PREFIX))

bench-start-rate-run:
	@test -n "$(PREP)" -a -n "$(OUT)" -a -n "$(COUNT)" -a -n "$(CONCURRENCY)" || { echo "PREP= OUT= COUNT= CONCURRENCY= are required"; exit 2; }
	$$(jq -e .sudo $(PREP) >/dev/null && echo sudo -E) $(START_RATE) run --fcvm $(START_RATE_FCVM) --prep $(PREP) --out $(OUT) --count $(COUNT) \
		--concurrency $(CONCURRENCY) --launchers $(or $(LAUNCHERS),4) --timeout $(or $(TIMEOUT),180) --hold $(or $(HOLD),0) $(if $(RATE),--rate $(RATE))

# Keeps ALIVE clones up, each for LIFETIME, in a namespace pool that is already running
# (`fcvm netpool serve`), and measures the rate of starts and stops that takes: the loop is
# closed, so the rate is an outcome, not a setting. The run fails unless the window is a
# sustained rate.
#   make bench-start-rate-churn PREP=... OUT=... ALIVE=1000 LIFETIME=1 CONCURRENCY=128
bench-start-rate-churn:
	@test -n "$(PREP)" -a -n "$(OUT)" -a -n "$(ALIVE)" -a -n "$(LIFETIME)" -a -n "$(CONCURRENCY)" || { echo "PREP= OUT= ALIVE= LIFETIME= CONCURRENCY= are required"; exit 2; }
	$(START_RATE) churn --fcvm $(START_RATE_FCVM) --prep $(PREP) --out $(OUT) --alive $(ALIVE) \
		--lifetime $(LIFETIME) --concurrency $(CONCURRENCY) --duration $(or $(DURATION),120) \
		--launchers $(or $(LAUNCHERS),4) --timeout $(or $(TIMEOUT),30)

bench-start-rate-teardown:
	@test -n "$(PREP)" || { echo "PREP= is required"; exit 2; }
	$(START_RATE) teardown --prep $(PREP)

test-start-rate:
	python3 -m unittest discover -s bench/start-rate -p 'test_*.py' -v

# Start pieces: one piece of a clone start, COUNT times at CONCURRENCY with ALIVE held,
# through fcvm's own code (bench/start-rate/pieces/README.md).
#   make bench-start-pieces-build
#   make bench-start-pieces PIECE=rootless-net COUNT=1000 CONCURRENCY=128 ALIVE=1000 OUT=...
# The run has no build dependency, so a matrix measures one binary. It runs in a systemd
# scope of its own: CPU per op is read from that cgroup.
START_PIECES := $(CURDIR)/target/release/start-pieces
bench-start-pieces-build: private SHELL := $(TARGET_LEASE_SHELL)
bench-start-pieces-build: cargo-target-link
	CARGO_TARGET_DIR=target $(CARGO) build --release -p start-pieces

bench-start-pieces:
	@test -n "$(PIECE)" -a -n "$(OUT)" || { echo "PIECE= OUT= are required"; exit 2; }
	@test -x $(START_PIECES) || { echo "run make bench-start-pieces-build first"; exit 2; }
	systemd-run --user --scope --quiet --collect -- $(START_PIECES) drive --piece $(PIECE) --out $(OUT) \
		--count $(or $(COUNT),100) --concurrency $(or $(CONCURRENCY),1) --alive $(or $(ALIVE),0) \
		$(if $(SNAPSHOT_DIR),--snapshot-dir $(SNAPSHOT_DIR)) $(if $(FIRECRACKER),--firecracker $(FIRECRACKER)) \
		$(if $(UFFD_SOCKET),--uffd-socket $(UFFD_SOCKET)) $(if $(PERF_FREQ),--perf-freq $(PERF_FREQ)) \
		$(if $(PERF_EVENTS),--perf-events $(PERF_EVENTS)) $(if $(COLD),--cold) $(ARGS)

test-start-pieces: private SHELL := $(TARGET_LEASE_SHELL)
test-start-pieces: cargo-target-link
	CARGO_TARGET_DIR=target $(CARGO) test --release -p start-pieces
	python3 -m unittest discover -s bench/start-rate/pieces -p 'test_*.py' -v

# Container benchmark target (used by nightly CI)
# Uses CONTAINER_RUN_BASE (no --ulimit nproc) to avoid EPERM on GHA ubuntu-latest
container-bench: check-disk container-build
	@echo "==> Running benchmarks in container..."
	$(CONTAINER_RUN_BASE) $(CONTAINER_TAG) make build _bench

_bench: cargo-target-link
	@echo "==> Running benchmarks..."
	$(call run_unprivileged_bench,throughput)
	$(call run_unprivileged_bench,operations)
	$(call run_unprivileged_bench,protocol)

# Lint tools versions (keep in sync with CI)
CARGO_AUDIT_VERSION := 0.23.0
CARGO_DENY_VERSION := 0.22.3

setup-lint-tools: cargo-target-link
	@which cargo-audit > /dev/null || (echo "Installing cargo-audit..." && $(CARGO) install cargo-audit@$(CARGO_AUDIT_VERSION) --locked)
	@which cargo-deny > /dev/null || (echo "Installing cargo-deny..." && $(CARGO) install cargo-deny@$(CARGO_DENY_VERSION) --locked)

lint: setup-lint-tools
	$(CARGO) fmt -p fcvm -p fuse-pipe -p fc-agent -p failpoint -p fleet-core -p fleet-potato -p fleet-moves -p start-pieces --check
	$(MAKE) clippy
	$(CARGO) audit
	$(CARGO) deny check

.PHONY: clippy
clippy: cargo-target-link
	$(CARGO) clippy $(CARGO_LOCAL_CONFIG) --all-targets -- -D warnings

update-dependency: cargo-target-link
	@test -n "$(PACKAGE)" || (echo "ERROR: PACKAGE required"; exit 1)
	$(CARGO) update -p "$(PACKAGE)" $(if $(VERSION),--precise "$(VERSION)")

.PHONY: dependency-metadata
dependency-metadata: cargo-target-link
	@$(CARGO) metadata --format-version 1 $(METADATA_FLAGS)

fmt: cargo-target-link
	$(CARGO) fmt

# SSH to jumpbox (IP from terraform: cd ~/src/aws && terraform output jumpbox_ssh_command)
JUMPBOX_IP ?=
ssh:
	@test -n "$(JUMPBOX_IP)" || { echo "set JUMPBOX_IP (terraform output jumpbox_ssh_command)" >&2; exit 2; }
	ssh -i ~/.ssh/fcvm-ec2 ubuntu@$(JUMPBOX_IP)

# Kernel patch helpers - generates properly formatted patches
# Usage: make kernel-patch-create PROFILE=nested NAME=0004-my-fix FILE=fs/fuse/dir.c
PROFILE ?= nested
NAME ?=
PATCH ?=
FILE ?=

kernel-patch-create:
	@test -n "$(NAME)" || (echo "ERROR: NAME required (e.g., NAME=0004-my-fix)"; exit 1)
	@test -n "$(FILE)" || (echo "ERROR: FILE required (e.g., FILE=fs/fuse/dir.c)"; exit 1)
	./scripts/kernel-patch.sh create $(PROFILE) $(NAME) $(FILE)

kernel-patch-edit:
	@test -n "$(PATCH)" || (echo "ERROR: PATCH required (e.g., PATCH=0002)"; exit 1)
	./scripts/kernel-patch.sh edit $(PROFILE) $(PATCH)

kernel-patch-validate:
	./scripts/kernel-patch.sh validate $(PROFILE)

# ---- Formal models (verify/): the vCPU wake-up path, the snapshot network boundary, arm64 resume ----
# Lean 4, toolchain pinned in verify/lean-toolchain (slean). elan installs lake under ~/.elan/bin;
# verify/install-lean.sh installs the toolchain, holding slean to its checksum. To check with the
# official Lean instead: rm -rf verify/.lake && ELAN_TOOLCHAIN=leanprover/lean4:v4.37.1 make verify
# SLEAN_CDN=0: slean builds every proof here and takes none ready-built from its CDN.
export SLEAN_CDN := 0
VERIFY_LAKE ?= $(shell command -v lake 2>/dev/null || echo $(HOME)/.elan/bin/lake)

.PHONY: verify verify-search verify-harness verify-lake verify-gate-search verify-gate-drift verify-resume-search verify-counter-probe
verify-lake:
	@test -x "$(VERIFY_LAKE)" || { \
		echo "BLOCKED: lake not found. Install elan (https://github.com/leanprover/elan); it reads verify/lean-toolchain." >&2; \
		exit 2; }
	@verify/install-lean.sh

# What the CI job (.github/workflows/verify.yml) runs, in the same order. check-imports.sh and
# check-sweep.sh are what `lake build` cannot check about itself; the two test scripts and the
# quick comparison are the gates of the search and of the harness (verify/README.md, "CI"); the
# last two are the boundary model's drift check and its search against GateVerify/search.expected.
verify: verify-lake
	verify/check-imports.sh
	cd verify && "$(VERIFY_LAKE)" build
	PATH="$(dir $(VERIFY_LAKE)):$$PATH" verify/check-sweep.sh
	PATH="$(dir $(VERIFY_LAKE)):$$PATH" verify/test-search.sh
	PATH="$(dir $(VERIFY_LAKE)):$$PATH" verify/harness/test-run.sh
	PATH="$(dir $(VERIFY_LAKE)):$$PATH" verify/search-expected.sh quick
	cd verify && "$(VERIFY_LAKE)" exe gate-seq check ../fc-agent/src/snapshot_network.rs $(GATE_BOOK)
	cd verify && LEAN_ABORT_ON_PANIC=1 "$(VERIFY_LAKE)" exe gate-breaks summary | diff GateVerify/search.expected -
	set -o pipefail; cd verify && LEAN_ABORT_ON_PANIC=1 "$(VERIFY_LAKE)" exe resume-breaks | diff ResumeVerify/search.expected -
	set -o pipefail; cd verify && LEAN_ABORT_ON_PANIC=1 "$(VERIFY_LAKE)" exe resume-breaks mutants | diff ResumeVerify/mutants.expected -
	set -o pipefail; cd verify && LEAN_ABORT_ON_PANIC=1 "$(VERIFY_LAKE)" exe resume-breaks traces | ./gen-resume-breaks.py | diff ResumeVerify/Breaks.lean -
	set -o pipefail; cd verify && LEAN_ABORT_ON_PANIC=1 "$(VERIFY_LAKE)" exe resume-breaks mutants traces | ./gen-resume-breaks.py mutants | diff ResumeVerify/MutantBreaks.lean -

# All 76 searches, compared with verify/WakeVerify/search.expected. JOBS=7 runs one process a
# rule book. For the step-by-step runs: cd verify && LEAN_ABORT_ON_PANIC=1 lake exe breaks [PATTERN]
verify-search: verify-lake
	cd verify && "$(VERIFY_LAKE)" build breaks
	PATH="$(dir $(VERIFY_LAKE)):$$PATH" JOBS=$(or $(JOBS),1) verify/search-expected.sh full

verify-harness: verify-lake
	PATH="$(dir $(VERIFY_LAKE)):$$PATH" verify/harness/run.sh

# RESUME_ARGS=traces prints every shortest run; RESUME_ARGS=spins lists the spinning states;
# RESUME_ARGS=mutants searches each mutant and fails if one has no break.
verify-resume-search: verify-lake
	cd verify && "$(VERIFY_LAKE)" exe resume-breaks $(RESUME_ARGS)

# What a userspace write of the guest counters does on this host's KVM (arm64, /dev/kvm,
# kvm-arm.mode=nested): a measurement of the host kernel, run by hand.
verify-counter-probe:
	verify/probe/run.sh

verify-gate-search: verify-lake
	cd verify && "$(VERIFY_LAKE)" exe gate-breaks $(GATE_ARGS)

# The rule book of this tree's fc-agent (verify/GateVerify/Today.lean).
GATE_BOOK ?= owed
verify-gate-drift: verify-lake
	cd verify && "$(VERIFY_LAKE)" exe gate-seq check ../fc-agent/src/snapshot_network.rs $(GATE_BOOK)
