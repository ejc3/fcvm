//! Every failpoint name, so a harness can enumerate them.
//!
//! `failpoint/tests/registry.rs` reads `src/` and `fc-agent/src/` and fails when a
//! `failpoint::hit*` call names a point missing here, or a point here has no call. A
//! deleted point therefore cannot leave a race gym replay that stops naming its window.

/// Points hit by fcvm on the host. Any of them can `park`.
pub const HOST_POINTS: &[&str] = &[
    "balloon.post_set_pre_report",
    "bridged.subnet_locked",
    "cache.miss",
    "cache.pre_ack",
    "exec.post_connect_pre_send",
    "fleet.agent.slot_running",
    "health.pre_persist_healthy",
    "lifecycle.before_ready_claim",
    "memory_file.mark_in_use",
    "paths.dir_holding.pre_rename",
    "pool.post_claim",
    "pool.pre_reset",
    "restore.acked_pre_verify",
    "restore.locked",
    "restore.post_clone_disk",
    "restore.pre_spawn_vmm",
    "restore.pre_load",
    "restore.post_network_pre_resume",
    "restore.post_resume_pre_mmds",
    "restore.pre_resume",
    "restore.unlocked",
    "snapshot.create.locked",
    "snapshot.disk_copy",
    "snapshot.disk_only.frozen",
    "snapshot.export.pre_rename",
    "snapshot.import.externals_staged",
    "snapshot.import.pre_publish",
    "snapshot.in_place.half_written",
    "snapshot.in_place.marked",
    "snapshot.install.pre_rename",
    "snapshot.install.post_rename",
    "snapshot.parent_reader_refused",
    "snapshot.parent_window_given_back",
    "snapshot.post_balloon_read_pre_save",
    "snapshot.post_resume_pre_reopen",
    "snapshot.post_save_pre_resume",
    "snapshot.pre_pause",
    "snapshot.startup.pre_create",
    "teardown.pre_kill",
    "teardown.pre_remove_data_dir",
    "uffd.marker_placed",
    "uffd.pre_hand_over",
    "uffd.refusal.pre_record",
    "working_set.pre_persist",
];

/// Host points whose operation can be made to fail (`failpoint::fails`).
pub const FALLIBLE_POINTS: &[&str] = &["memory_file.mark_in_use", "snapshot.disk_copy"];

/// Points hit by fc-agent in the guest. They take `sleep` and `burn` only.
pub const GUEST_POINTS: &[&str] = &[
    "cache_ready.pre_send",
    "exec.post_accept_pre_read",
    "exec.post_ack_pre_go",
    "finish.pre_exit_notify",
    "launch.egress_pre_connect",
    "launch.pre_container_start",
    "restore.post_epoch_read",
    "restore.pre_ack_connect",
    "restore.pre_boundary",
    "restore.pre_gate_verify",
];
