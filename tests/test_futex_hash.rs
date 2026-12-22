//! Every Firecracker runs on the kernel's global futex hash (`PR_FUTEX_HASH`, set by the fork's
//! main). With a futex hash of its own, a Firecracker that ends soon after its start leaves its
//! VM to one kernel worker, which destroys one VM at a time.

#![cfg(feature = "privileged-tests")]

mod common;

use anyhow::{ensure, Context, Result};
use std::io::Error;
use std::os::unix::fs::FileExt;

const PR_FUTEX_HASH: libc::c_int = 78;
const PR_FUTEX_HASH_GET_SLOTS: libc::c_ulong = 2;

/// The address of a system call instruction in the vDSO of `pid`.
fn syscall_instruction(pid: i32) -> Result<u64> {
    #[cfg(target_arch = "x86_64")]
    const SYSCALL: &[u8] = &[0x0f, 0x05];
    #[cfg(target_arch = "aarch64")]
    const SYSCALL: &[u8] = &[0x01, 0x00, 0x00, 0xd4]; // svc #0

    let maps = std::fs::read_to_string(format!("/proc/{pid}/maps"))?;
    let (start, end) = maps
        .lines()
        .find(|line| line.ends_with("[vdso]"))
        .and_then(|line| line.split_once(' ')?.0.split_once('-'))
        .context("no vDSO")?;
    let (start, end) = (
        u64::from_str_radix(start, 16)?,
        u64::from_str_radix(end, 16)?,
    );
    let mut code = vec![0; (end - start) as usize];
    std::fs::File::open(format!("/proc/{pid}/mem"))?.read_exact_at(&mut code, start)?;
    let at = code
        .windows(SYSCALL.len())
        .position(|bytes| bytes == SYSCALL)
        .context("no system call in the vDSO")?;
    Ok(start + at as u64)
}

/// What `prctl(PR_FUTEX_HASH, PR_FUTEX_HASH_GET_SLOTS)` returns in the main thread of `pid`, or a
/// negative errno. The answer covers the calling process only, so the thread is made to call it.
/// It does not get its registers back: the process is killed.
fn take_futex_hash_slots(pid: u32) -> Result<i64> {
    let pid = i32::try_from(pid)?;
    let ptrace = |request: libc::c_uint, addr: usize, data: usize| {
        // SAFETY: `data` is 0, options, or the address of an iovec over live registers.
        let rc = unsafe { libc::ptrace(request as _, pid, addr, data) };
        ensure!(rc == 0, "ptrace {request:#x}: {}", Error::last_os_error());
        Ok(())
    };
    let wait = || {
        let mut status = 0;
        // SAFETY: `status` is a live integer.
        let waited = unsafe { libc::waitpid(pid, &mut status, libc::__WALL) };
        ensure!(waited == pid, "waitpid: {}", Error::last_os_error());
        Ok(status)
    };
    let stopped = |status: i32| {
        ensure!(libc::WIFSTOPPED(status), "not stopped: {status:#x}");
        Ok(())
    };
    // SAFETY: the registers are plain integers.
    let mut regs: libc::user_regs_struct = unsafe { std::mem::zeroed() };
    let mut iov = libc::iovec {
        iov_base: std::ptr::addr_of_mut!(regs).cast(),
        iov_len: std::mem::size_of_val(&regs),
    };
    let iov = std::ptr::addr_of_mut!(iov) as usize;
    let general = libc::NT_PRSTATUS as usize;

    let options = libc::PTRACE_O_EXITKILL | libc::PTRACE_O_TRACESYSGOOD;
    ptrace(libc::PTRACE_SEIZE as _, 0, options as usize)?;
    let result = (|| {
        ptrace(libc::PTRACE_INTERRUPT as _, 0, 0)?;
        stopped(wait()?)?;
        ptrace(libc::PTRACE_GETREGSET as _, general, iov)?;
        let instruction = syscall_instruction(pid)?;
        #[cfg(target_arch = "x86_64")]
        {
            regs.rip = instruction;
            regs.orig_rax = u64::MAX;
            regs.rax = libc::SYS_prctl as u64;
            (regs.rdi, regs.rsi) = (PR_FUTEX_HASH as u64, PR_FUTEX_HASH_GET_SLOTS);
            (regs.rdx, regs.r10, regs.r8) = (0, 0, 0);
        }
        #[cfg(target_arch = "aarch64")]
        {
            regs.pc = instruction;
            regs.regs[8] = libc::SYS_prctl as u64;
            let arguments = [PR_FUTEX_HASH as u64, PR_FUTEX_HASH_GET_SLOTS, 0, 0, 0];
            regs.regs[..5].copy_from_slice(&arguments);
        }
        ptrace(libc::PTRACE_SETREGSET as _, general, iov)?;
        // To the entry of the call, then to its return. PTRACE_O_TRACESYSGOOD marks those two
        // stops; any other is a signal's, which is delivered. One is sent here (Firecracker
        // ignores SIGCHLD), so that every run meets a stop that is not the call's.
        // SAFETY: the call takes integers only.
        let sent = unsafe { libc::syscall(libc::SYS_tgkill, pid, pid, libc::SIGCHLD) };
        ensure!(sent == 0, "tgkill: {}", Error::last_os_error());
        let (mut syscall_stops, mut signal) = (0, 0);
        while syscall_stops < 2 {
            ptrace(libc::PTRACE_SYSCALL as _, 0, signal)?;
            let status = wait()?;
            stopped(status)?;
            signal = match libc::WSTOPSIG(status) {
                stop if stop == libc::SIGTRAP | 0x80 => {
                    syscall_stops += 1;
                    0
                }
                // PTRACE_SEIZE's own event stops carry an event and no signal to deliver.
                _ if status >> 16 != 0 => 0,
                other => other as usize,
            };
        }
        ptrace(libc::PTRACE_GETREGSET as _, general, iov)?;
        #[cfg(target_arch = "x86_64")]
        return Ok(regs.rax as i64);
        #[cfg(target_arch = "aarch64")]
        return Ok(regs.regs[0] as i64);
    })();
    // fcvm sees its Firecracker's exit once the tracer has.
    // SAFETY: `pid` is a child being traced by this thread, so the number is not reused.
    unsafe { libc::kill(pid, libc::SIGKILL) };
    while !libc::WIFSIGNALED(wait()?) {}
    result
}

/// What a Firecracker answers when it asked for the global hash: 0, or -EINVAL where the kernel
/// gives a process no futex hash of its own.
fn slots_of_the_global_hash() -> Result<i64> {
    std::thread::spawn(|| ()).join().expect("an empty thread");
    // SAFETY: the call takes integers only.
    let own = unsafe { libc::prctl(PR_FUTEX_HASH, PR_FUTEX_HASH_GET_SLOTS, 0, 0, 0) };
    if own == -1 {
        let error = Error::last_os_error();
        ensure!(error.raw_os_error() == Some(libc::EINVAL), "{error}");
        return Ok(-i64::from(libc::EINVAL));
    }
    // This process has had a second thread and asked for nothing.
    ensure!(own > 0, "this process has {own} slots");
    Ok(0)
}

/// The slots of the healthy VM `fcvm_pid`'s Firecracker, which ends the VM.
fn take_slots_of_vm(fcvm_pid: u32) -> Result<i64> {
    match common::firecracker_children(fcvm_pid)[..] {
        [vmm] => take_futex_hash_slots(vmm),
        ref other => anyhow::bail!("firecracker children of {fcvm_pid}: {other:?}"),
    }
}

#[tokio::test]
async fn test_booted_and_cloned_vms_use_the_global_futex_hash() -> Result<()> {
    let (name, clone, tag, _) = common::unique_names("futex-hash");
    let args = ["podman", "run", "--name", &name, "--no-snapshot"];
    let args = [&args[..], &[common::TEST_IMAGE]].concat();
    let (mut child, pid) = common::spawn_fcvm_with_logs(&args, &name).await?;
    let booted = async {
        common::poll_health_by_pid(pid, 300).await?;
        common::create_snapshot_by_pid(pid, &tag).await?;
        take_slots_of_vm(pid).context("the booted VM")
    }
    .await;
    common::kill_process(pid).await;
    let _ = child.wait().await;

    let slots = async {
        let booted = booted?;
        let args = ["snapshot", "run", "--snapshot", &tag, "--name", &clone];
        let (mut child, pid) = common::spawn_fcvm_with_logs(&args, &clone).await?;
        let cloned = async {
            common::poll_health_by_pid(pid, 180).await?;
            take_slots_of_vm(pid).context("the clone")
        }
        .await;
        common::kill_process(pid).await;
        let _ = child.wait().await;
        Ok::<_, anyhow::Error>([("booted", booted), ("clone", cloned?)])
    }
    .await;
    let _ = common::delete_snapshot(&tag).await;
    let expected = slots_of_the_global_hash()?;
    assert_eq!(
        slots?,
        [("booted", expected), ("clone", expected)],
        "futex hash slots of each VM's Firecracker"
    );
    Ok(())
}
