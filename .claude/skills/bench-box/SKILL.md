---
name: bench-box
description: Run any fcvm benchmark, A/B or long measurement on a machine of its own (pbox) with bench/box/box.py. Use before launching a pbox to measure something, instead of writing a new launch, wait or copy-back script.
---

# Benchmark on a machine of its own

Read `bench/box/README.md`, then:

1. **Fix the question first.** Write down the arms, the number that decides, and how many rounds. Run old against new in turn on one boot. Do not add cases later.
2. **Make a job directory** in `.scratch/`, with `job.toml` and `job.sh`. Do not write a launcher, a waiter or a copy loop. If `box.py` lacks something, change `box.py`.
3. **`box.py start`**, then run `box.py wait` in the background. It returns for a finished job, a failure or a dead driver, so do not write a `grep` or `tail -F` of your own.
4. **When `wait` returns, act at once.** On `HELD`, read the log, repair, `resume`, and start `wait` again. A step that fails twice for the same reason needs its cause found, not another try.
5. **Tell the user** when a run fails, in the same turn that you learn of it. Say what broke and the new time of the answer.
6. **Report from `results/`,** with the machine type, the date, the statistic and the number of rounds. Then check `pbox status` shows the machine down.
