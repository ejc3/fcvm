# Benchmarks on a machine of their own

`box.py` launches a pbox, builds fcvm on it, installs fcvm's host kernel, tries the job in short form, runs it, copies the results back every minute and shuts the machine down.

```bash
bench/box/box.py start JOB_DIR    # checks the job here first; launches nothing if that fails
bench/box/box.py wait JOB_DIR     # returns when the job ends, is held for a repair, or its driver has died
bench/box/box.py resume JOB_DIR   # after a repair: tries the failed step again on the same machine
bench/box/box.py status JOB_DIR
```

A job is a directory outside the worktree's tracked files (`.scratch/`, say):

- `job.toml`:

  ```toml
  flavor = "kvm-192"                  # see `pbox flavors`
  args = ["--local-nvme", "--fallback"]
  max_minutes = 180                   # from launch; then the results are copied back (up to 20 minutes if that keeps failing) and it is shut down
  [revs]                              # commits to build, each in ~/bench/src/NAME; the last one's kernel is installed
  old = "65beb868c"
  new = "origin/main"
  ```

  `kernel = "stock"` keeps the machine's own kernel. With `kernel = "job"`, `job.sh kernel` installs one whose release ends in `-bench`, as what the boot loader starts next, and prints `KERNEL-DONE`; `box.py` then reboots and checks it. `smoke_minutes` (20) is the smoke test's limit, for a job that builds or downloads a lot in it. `hold_minutes` (20) is how long a failed step waits for a repair.
- `job.sh`, with three verbs. The last line each prints when it worked is what `box.py` looks for, so a step that prints nothing has failed.
  - `check` runs here before the launch and prints `CHECK-DONE`. Test every option and probe the job uses: run each version's `--help`, parse a sample of the output.
  - `smoke` runs on the machine and prints `SMOKE-DONE`. It is the real job, one short round of each arm, through to the summary.
  - `run` prints `RUN-DONE`. It writes to `~/bench/results`, each case as it finishes.
- `files/`, copied to `~/bench/files`.

`state.json` has the step, the status and why. Output is in `logs/` and `results/`. Starting the job again moves the last run to `earlier-TIME/`.

## When a step fails

The status becomes `HELD` and the machine stays up for 20 minutes. Read `state.json` and `logs/STEP.log`, repair the cause here and run `resume`, which starts a new driver at that step. It copies `setup.sh`, `job.sh` and `files/` again. With no repair in time the results are copied back and the machine is shut down. `BOX STILL UP` means the shutdown failed: shut it down by the instance id in `state.json`.

The driver is a systemd user unit (`start` needs `loginctl enable-linger`), so it outlives the session and a reboot of this host, and goes on from the step it was in. A machine that another job marked first is left alone and never shut down.

Tests: `make test-bench-box`.
