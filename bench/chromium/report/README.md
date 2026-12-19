# Report source of record

`shared-nothing-renders.html` is the source for the published benchmark report:
https://ejc3.github.io/fcvm/shared-nothing-renders.html

The HTML is the maintained report source. `../REVIEW.md` records withdrawals
and the status of historical evidence.

## Status

- The page quotes one campaign, listed under "The campaign f3324aa0" below,
  and nothing else: every fcvm figure is from the records of that campaign,
  at one fcvm commit, on three hosts of one instance type, each on one boot.
  Earlier runs stay in `results/` as history and are not quoted; the
  sections on them below are kept as their record.
- `../test_report_one_campaign.py` fails the page if it cites a record of
  another campaign, if the cited records disagree on the commit, the
  instance type, the Firecracker binary or, per engine, the image, the
  browser or the runtime bundle, if the records name more or fewer boots
  than Setup states hosts, if an A/B/A spans two boots, if a date appears
  outside Setup's campaign-date cell and Cloudflare's source lines, or if
  Limits holds anything more measurement could remove.
- **External publication (2026-09-26):** GitHub Pages publishes this file at the
  URL above on every merge to main that changes it (see Publishing).

## Publishing

The file is a page fragment: a `<title>` and a `<style>`, followed by a header,
a `<main>` and a footer. It carries no `<!doctype>`, `<html>`, `<head>` or
`<body>`. `wrap_page.py` splits it after `</style>`, puts the title and style in
`<head>` and the rest in `<body>`, and `.github/workflows/pages.yml` runs it on
every push to main that touches this file or the wrapper, publishing the result
beside `docs/` at https://ejc3.github.io/fcvm/shared-nothing-renders.html.
There is no second
copy: edit here, merge, and the deploy follows. `../test_report_page.py` checks
the wrapping and that the workflow still runs it.

Preview locally:

    python3 bench/chromium/report/wrap_page.py \
        bench/chromium/report/shared-nothing-renders.html > /tmp/report.html

The Claude artifacts that carried earlier revisions are not maintained; this
page is the publication.

## Where the records are

A run directory named below as `results/<run>` keeps its small records in this tree
(DNS evidence, diag summary, `external-logs.json`, and a scale run's `analysis.json`).
Its large records (a request run's `analysis.json`,
`reqbench.jsonl`, `restore-ack.jsonl`, `logs/serve.log`, memory samples, the replay
logs) are in `ejc3/fcvm-bench-records` at the same path, each listed with its size and
sha256 in `results/records-<campaign>.json`; `../records.py verify` checks them.

## Publication rule: corpus only

**Published numbers come from the Cloudflare 14-URL corpus mix, and nothing
else.** `medium.html` is a synthetic fixture: 1.4 KB of HTML, a 14-rule
stylesheet, 806 B of JS and four generated PNGs, served with `Cache-Control:
no-store` so every render re-fetches and re-compiles. That determinism is
exactly what makes it a good MICRO-BENCHMARK for optimisation work, where the
question is whether a configuration change moved a number. It is not a workload
anyone runs, so it must not carry a published figure.

The 348.7 ms direct-CDP figure and the fixture latency/decomposition tables
remain optimisation evidence only. They do not appear as corpus headlines or
support CPU, memory or network-mode comparisons against Cloudflare.

That leaves the corpus mix as the publishable headline. The page quotes the campaign
f3324aa0 alone: its headline is the 8 vCPU rung, the median of three runs' request
medians, each run on its own golden, indexed by
`results/campaign-f3324aa0-summary.json`. The campaign 40657613 and the runs of
2026-08-30, 2026-09-02, 2026-10-22 and 2026-11-04 remain records of earlier builds and
are not quoted. The page's live-site section cites one record outside the campaign,
`results/live-w3`, and says so.

Regeneration follows the same rule: anything intended for publication is a
corpus run, not a fixture run.

## The campaign f3324aa0

One campaign of `make bench-chromium-corpus`, `make bench-chromium-corpus-extra` (memory,
host control and Kitesurf phases) and `MEASURE=scale`, from fcvm `f3324aa0` (main after #1910,
one queue each way on every veth), on three AWS c8g.metal-48xl hosts, 2026-11-14 to
2026-11-15, 8.4 hours of recorded runs. fcvm, fc-agent, the Firecracker build, the guest kernel,
rootfs and initrd, both container images and the Kitesurf build were built once on one host and
copied to the other two, with matching sha256 checked before the first run
(`results/campaign-f3324aa0-artifacts.txt`, the same list on the three hosts). Each host ran on
one boot. The serial runs went in three rounds, one per host, each running every configuration
once in a seeded order; each A/B/A sequence ran on one host and one golden;
`results/campaign-f3324aa0-plan.tsv` lists every step with its host. Every serial run is
DNS-verified clean, with 0 failures in 230 attempts per arm (430 in bridged and routed runs),
and every scale rate passed. The Kitesurf step's first attempt stopped at start-up because the
2 vCPU scale run before it, whose host control Chromium ran as root, had created a root-owned
`$HOME/.config` where wrangler could not create its directory (fixed in #1913); after the
directory's owner was restored it ran again at the same commit, and `results/corpusextra-f3324aa0-ks`
is that second attempt. The replay logs are in `ejc3/fcvm-bench-records`, those over 45 MB
gzipped (`external-logs.json` `encoding`). Index: `results/campaign-f3324aa0-summary.json`.

The live-site run (`results/live-w3`) is not part of this campaign: one run at fcvm `e0ed334e`
on one c8gd.metal-24xl, fcvm and Browser Run over the live sites; its raw files are in
`ejc3/fcvm-bench-records` under `bench/chromium/results/live-w3`, listed with their sha256 in
`results/live-w3/external-records.json`.

| run | configuration | record |
|---|---|---|
| r1-r4 | Chromium, 4 vCPU, routed, minor, 4 KiB pages, prefetch on | `results/reqbench-f3324aa0-r1-r4` |
| r1-c2 | Chromium, 2 vCPU, rootless, minor, 4 KiB pages, prefetch on | `results/reqbench-f3324aa0-r1-c2` |
| r1-b4 | Chromium, 4 vCPU, bridged, minor, 4 KiB pages, prefetch on | `results/reqbench-f3324aa0-r1-b4` |
| r1-c8 | Chromium, 8 vCPU, rootless, minor, 4 KiB pages, prefetch on | `results/reqbench-f3324aa0-r1-c8` |
| r1-h4 | Chromium, 4 vCPU, rootless, minor, 2 MiB pages, prefetch on | `results/reqbench-f3324aa0-r1-h4` |
| r1-w4 | WebKit, 4 vCPU, rootless, minor, 4 KiB pages, prefetch on | `results/reqbench-f3324aa0-r1-w4` |
| r1-c4 | Chromium, 4 vCPU, rootless, minor, 4 KiB pages, prefetch on | `results/reqbench-f3324aa0-r1-c4` |
| cm1-a1 | Chromium, 4 vCPU, rootless, minor, 4 KiB pages, prefetch on (copy against minor, A/B/A on one golden, step a1) | `results/reqbench-f3324aa0-cm1-a1` |
| cm1-b | Chromium, 4 vCPU, rootless, copy, 4 KiB pages, prefetch on (copy against minor, A/B/A on one golden, step b) | `results/reqbench-f3324aa0-cm1-b` |
| cm1-a2 | Chromium, 4 vCPU, rootless, minor, 4 KiB pages, prefetch on (copy against minor, A/B/A on one golden, step a2) | `results/reqbench-f3324aa0-cm1-a2` |
| pf1-a1 | Chromium, 4 vCPU, rootless, minor, 4 KiB pages, prefetch on (prefetch off against on, A/B/A on one golden, step a1) | `results/reqbench-f3324aa0-pf1-a1` |
| pf1-b | Chromium, 4 vCPU, rootless, minor, 4 KiB pages, prefetch off (prefetch off against on, A/B/A on one golden, step b) | `results/reqbench-f3324aa0-pf1-b` |
| pf1-a2 | Chromium, 4 vCPU, rootless, minor, 4 KiB pages, prefetch on (prefetch off against on, A/B/A on one golden, step a2) | `results/reqbench-f3324aa0-pf1-a2` |
| m4 | memory, screenshot, N = 2 to 48, golden cb-r1-c4 | `results/corpusextra-f3324aa0-m4` |
| s4 | open-loop throughput, 4 vCPU, 1.4, 2.8, 4.2 req/s per restore path | `results/reqbench-f3324aa0-s4` |
| m96 | memory, screenshot, N = 2 and 96, golden cb-r1-c4 | `results/corpusextra-f3324aa0-m96` |
| r2-h4 | Chromium, 4 vCPU, rootless, minor, 2 MiB pages, prefetch on | `results/reqbench-f3324aa0-r2-h4` |
| r2-r4 | Chromium, 4 vCPU, routed, minor, 4 KiB pages, prefetch on | `results/reqbench-f3324aa0-r2-r4` |
| r2-c8 | Chromium, 8 vCPU, rootless, minor, 4 KiB pages, prefetch on | `results/reqbench-f3324aa0-r2-c8` |
| r2-c2 | Chromium, 2 vCPU, rootless, minor, 4 KiB pages, prefetch on | `results/reqbench-f3324aa0-r2-c2` |
| r2-c4 | Chromium, 4 vCPU, rootless, minor, 4 KiB pages, prefetch on | `results/reqbench-f3324aa0-r2-c4` |
| r2-b4 | Chromium, 4 vCPU, bridged, minor, 4 KiB pages, prefetch on | `results/reqbench-f3324aa0-r2-b4` |
| r2-w4 | WebKit, 4 vCPU, rootless, minor, 4 KiB pages, prefetch on | `results/reqbench-f3324aa0-r2-w4` |
| cm2-a1 | Chromium, 4 vCPU, rootless, minor, 4 KiB pages, prefetch on (copy against minor, A/B/A on one golden, step a1) | `results/reqbench-f3324aa0-cm2-a1` |
| cm2-b | Chromium, 4 vCPU, rootless, copy, 4 KiB pages, prefetch on (copy against minor, A/B/A on one golden, step b) | `results/reqbench-f3324aa0-cm2-b` |
| cm2-a2 | Chromium, 4 vCPU, rootless, minor, 4 KiB pages, prefetch on (copy against minor, A/B/A on one golden, step a2) | `results/reqbench-f3324aa0-cm2-a2` |
| pf2-a1 | Chromium, 4 vCPU, rootless, minor, 4 KiB pages, prefetch on (prefetch off against on, A/B/A on one golden, step a1) | `results/reqbench-f3324aa0-pf2-a1` |
| pf2-b | Chromium, 4 vCPU, rootless, minor, 4 KiB pages, prefetch off (prefetch off against on, A/B/A on one golden, step b) | `results/reqbench-f3324aa0-pf2-b` |
| pf2-a2 | Chromium, 4 vCPU, rootless, minor, 4 KiB pages, prefetch on (prefetch off against on, A/B/A on one golden, step a2) | `results/reqbench-f3324aa0-pf2-a2` |
| m2 | memory, screenshot, N = 2 to 48, golden cb-r2-c2 | `results/corpusextra-f3324aa0-m2` |
| s2 | open-loop throughput, 2 vCPU, 1.4, 2.8, 4.2 req/s per restore path | `results/reqbench-f3324aa0-s2` |
| hc | host Chromium without a VM: no CPU limit, 2, 4 and 8 CPUs | `results/corpusextra-f3324aa0-hc` |
| ks | Kitesurf under wrangler dev on the replay, screenshot and HTML, 202 measured requests each (second attempt; see above) | `results/corpusextra-f3324aa0-ks` |
| r3-b4 | Chromium, 4 vCPU, bridged, minor, 4 KiB pages, prefetch on | `results/reqbench-f3324aa0-r3-b4` |
| r3-c4 | Chromium, 4 vCPU, rootless, minor, 4 KiB pages, prefetch on | `results/reqbench-f3324aa0-r3-c4` |
| r3-h4 | Chromium, 4 vCPU, rootless, minor, 2 MiB pages, prefetch on | `results/reqbench-f3324aa0-r3-h4` |
| r3-c8 | Chromium, 8 vCPU, rootless, minor, 4 KiB pages, prefetch on | `results/reqbench-f3324aa0-r3-c8` |
| r3-w4 | WebKit, 4 vCPU, rootless, minor, 4 KiB pages, prefetch on | `results/reqbench-f3324aa0-r3-w4` |
| r3-c2 | Chromium, 2 vCPU, rootless, minor, 4 KiB pages, prefetch on | `results/reqbench-f3324aa0-r3-c2` |
| r3-r4 | Chromium, 4 vCPU, routed, minor, 4 KiB pages, prefetch on | `results/reqbench-f3324aa0-r3-r4` |
| m8 | memory, screenshot, N = 2 to 48, golden cb-r3-c8 | `results/corpusextra-f3324aa0-m8` |
| s8 | open-loop throughput, 8 vCPU, 1.4, 2.8, 4.2 req/s per restore path | `results/reqbench-f3324aa0-s8` |
| m4h | memory, HTML extraction, N = 2 to 48, golden cb-r3-c4 | `results/corpusextra-f3324aa0-m4h` |
| pw3-a1 | Chromium, 4 vCPU, rootless, minor, 4 KiB pages, prefetch on (page target prewired against looked up, A/B/A on one golden, step a1) | `results/reqbench-f3324aa0-pw3-a1` |
| pw3-b | Chromium, 4 vCPU, rootless, minor, 4 KiB pages, prefetch on, page target prewired (page target prewired against looked up, A/B/A on one golden, step b) | `results/reqbench-f3324aa0-pw3-b` |
| pw3-a2 | Chromium, 4 vCPU, rootless, minor, 4 KiB pages, prefetch on (page target prewired against looked up, A/B/A on one golden, step a2) | `results/reqbench-f3324aa0-pw3-a2` |

## The campaign 40657613 (history, not quoted)

One campaign of `make bench-chromium-corpus`, `make bench-chromium-corpus-extra` and
`MEASURE=scale`, from fcvm `40657613` (main after #1511 and #1513), on three AWS
c8g.metal-48xl hosts, on-demand, 2026-11-04 to 2026-11-05, about 8 hours of runs. fcvm,
fc-agent, the Firecracker build, the guest kernel, rootfs and initrd and both container
images were built once on one host and copied to the other two, with matching sha256 checked
before the first run (`results/campaign-40657613-artifacts.txt`, the same list on the three
hosts). Each host ran on one boot. The serial runs went in three rounds, one per
host, each running every configuration once in a seeded order; each A/B/A sequence ran on one
host and one golden; `results/campaign-40657613-plan.tsv` lists every step with its host.
Every serial run is DNS-verified clean, with 0 failures in 230 attempts per arm (430 in bridged
and routed runs). One step, r2-c2, was refused at its preflight by the 1-minute load gate,
sampled right after make's build and setup steps, before any golden or measurement; it ran again as
`r2-c2-t2`, imported as `reqbench-40657613-r2-c2`. At 8 vCPUs and 4.2 req/s per path the
throughput run had one failed request, a fast-teardown reap that stopped with "Cannot call
rmtree on a symbolic link", so that rate is reported failed. The replay logs are in
`ejc3/fcvm-bench-records` at commit `fdfd71c4`, the scale runs' access logs gzipped
(`external-logs.json` `encoding`). Index: `results/campaign-40657613-summary.json`.

| run | configuration | record |
|---|---|---|
| r1-r4 | Chromium, 4 vCPU, routed, minor, 4 KiB pages, prefetch on | `results/reqbench-40657613-r1-r4` |
| r1-c2 | Chromium, 2 vCPU, rootless, minor, 4 KiB pages, prefetch on | `results/reqbench-40657613-r1-c2` |
| r1-b4 | Chromium, 4 vCPU, bridged, minor, 4 KiB pages, prefetch on | `results/reqbench-40657613-r1-b4` |
| r1-c8 | Chromium, 8 vCPU, rootless, minor, 4 KiB pages, prefetch on | `results/reqbench-40657613-r1-c8` |
| r1-h4 | Chromium, 4 vCPU, rootless, minor, 2 MiB pages, prefetch on | `results/reqbench-40657613-r1-h4` |
| r1-w4 | WebKit, 4 vCPU, rootless, minor, 4 KiB pages, prefetch on | `results/reqbench-40657613-r1-w4` |
| r1-c4 | Chromium, 4 vCPU, rootless, minor, 4 KiB pages, prefetch on | `results/reqbench-40657613-r1-c4` |
| cm1-a1 | Chromium, 4 vCPU, rootless, minor, 4 KiB pages, prefetch on (copy against minor, A/B/A on one golden, step a1) | `results/reqbench-40657613-cm1-a1` |
| cm1-b | Chromium, 4 vCPU, rootless, copy, 4 KiB pages, prefetch on (copy against minor, A/B/A on one golden, step b) | `results/reqbench-40657613-cm1-b` |
| cm1-a2 | Chromium, 4 vCPU, rootless, minor, 4 KiB pages, prefetch on (copy against minor, A/B/A on one golden, step a2) | `results/reqbench-40657613-cm1-a2` |
| pf1-a1 | Chromium, 4 vCPU, rootless, minor, 4 KiB pages, prefetch on (prefetch off against on, A/B/A on one golden, step a1) | `results/reqbench-40657613-pf1-a1` |
| pf1-b | Chromium, 4 vCPU, rootless, minor, 4 KiB pages, prefetch off (prefetch off against on, A/B/A on one golden, step b) | `results/reqbench-40657613-pf1-b` |
| pf1-a2 | Chromium, 4 vCPU, rootless, minor, 4 KiB pages, prefetch on (prefetch off against on, A/B/A on one golden, step a2) | `results/reqbench-40657613-pf1-a2` |
| m4 | memory, screenshot, N = 2 to 48, golden cb-r1-c4 | `results/corpusextra-40657613-m4` |
| s4 | open-loop throughput, 4 vCPU, 1.4, 2.8, 4.2 req/s per restore path | `results/reqbench-40657613-s4` |
| r2-h4 | Chromium, 4 vCPU, rootless, minor, 2 MiB pages, prefetch on | `results/reqbench-40657613-r2-h4` |
| r2-r4 | Chromium, 4 vCPU, routed, minor, 4 KiB pages, prefetch on | `results/reqbench-40657613-r2-r4` |
| r2-c8 | Chromium, 8 vCPU, rootless, minor, 4 KiB pages, prefetch on | `results/reqbench-40657613-r2-c8` |
| r2-c2 | Chromium, 2 vCPU, rootless, minor, 4 KiB pages, prefetch on | `results/reqbench-40657613-r2-c2` |
| r2-c4 | Chromium, 4 vCPU, rootless, minor, 4 KiB pages, prefetch on | `results/reqbench-40657613-r2-c4` |
| r2-b4 | Chromium, 4 vCPU, bridged, minor, 4 KiB pages, prefetch on | `results/reqbench-40657613-r2-b4` |
| r2-w4 | WebKit, 4 vCPU, rootless, minor, 4 KiB pages, prefetch on | `results/reqbench-40657613-r2-w4` |
| cm2-a1 | Chromium, 4 vCPU, rootless, minor, 4 KiB pages, prefetch on (copy against minor, A/B/A on one golden, step a1) | `results/reqbench-40657613-cm2-a1` |
| cm2-b | Chromium, 4 vCPU, rootless, copy, 4 KiB pages, prefetch on (copy against minor, A/B/A on one golden, step b) | `results/reqbench-40657613-cm2-b` |
| cm2-a2 | Chromium, 4 vCPU, rootless, minor, 4 KiB pages, prefetch on (copy against minor, A/B/A on one golden, step a2) | `results/reqbench-40657613-cm2-a2` |
| pf2-a1 | Chromium, 4 vCPU, rootless, minor, 4 KiB pages, prefetch on (prefetch off against on, A/B/A on one golden, step a1) | `results/reqbench-40657613-pf2-a1` |
| pf2-b | Chromium, 4 vCPU, rootless, minor, 4 KiB pages, prefetch off (prefetch off against on, A/B/A on one golden, step b) | `results/reqbench-40657613-pf2-b` |
| pf2-a2 | Chromium, 4 vCPU, rootless, minor, 4 KiB pages, prefetch on (prefetch off against on, A/B/A on one golden, step a2) | `results/reqbench-40657613-pf2-a2` |
| m2 | memory, screenshot, N = 2 to 48, golden cb-r2-c2 | `results/corpusextra-40657613-m2` |
| s2 | open-loop throughput, 2 vCPU, 1.4, 2.8, 4.2 req/s per restore path | `results/reqbench-40657613-s2` |
| hc | host Chromium without a VM: no CPU limit, 2, 4 and 8 CPUs | `results/corpusextra-40657613-hc` |
| r3-b4 | Chromium, 4 vCPU, bridged, minor, 4 KiB pages, prefetch on | `results/reqbench-40657613-r3-b4` |
| r3-c4 | Chromium, 4 vCPU, rootless, minor, 4 KiB pages, prefetch on | `results/reqbench-40657613-r3-c4` |
| r3-h4 | Chromium, 4 vCPU, rootless, minor, 2 MiB pages, prefetch on | `results/reqbench-40657613-r3-h4` |
| r3-c8 | Chromium, 8 vCPU, rootless, minor, 4 KiB pages, prefetch on | `results/reqbench-40657613-r3-c8` |
| r3-w4 | WebKit, 4 vCPU, rootless, minor, 4 KiB pages, prefetch on | `results/reqbench-40657613-r3-w4` |
| r3-c2 | Chromium, 2 vCPU, rootless, minor, 4 KiB pages, prefetch on | `results/reqbench-40657613-r3-c2` |
| r3-r4 | Chromium, 4 vCPU, routed, minor, 4 KiB pages, prefetch on | `results/reqbench-40657613-r3-r4` |
| m8 | memory, screenshot, N = 2 to 48, golden cb-r3-c8 | `results/corpusextra-40657613-m8` |
| s8 | open-loop throughput, 8 vCPU, 1.4, 2.8, 4.2 req/s per restore path | `results/reqbench-40657613-s8` |
| m4h | memory, HTML extraction, N = 2 to 48, golden cb-r3-c4 | `results/corpusextra-40657613-m4h` |


## The 2026-11-04 runs (history, not quoted)

Four serial corpus runs of `make bench-chromium-corpus` on an AWS c8g.metal-48xl, on
fcvm `0142e05e` (main after #1499, #1501 and #1503), with
`ARMS=cdp,cdp-fast,html-fast,noop,noop-fast` and the default 5 ms target polling
(#1495). fc-agent's restore work in them (the cdp arm's median `guest_phases.total_ms`
in `restore-ack.jsonl`, over all 230 cdp rows of a run, warm-ups included) is 12.7 to
18.8 ms per run, against 203.7 to 374.8 ms on 2026-10-22. They also differ from the
2026-10-22 runs in Chromium (156.0.8078.79), Firecracker (`3057dcb7`) and the poll
interval, so their request medians do not isolate what the restore changes did to the
request. c8 ran on a second boot of the instance type with its own image build: the
first box was terminated by a spot reclaim during c8 (EC2's state reason, not in the run
records), and that partial c8 is not kept. Each run is DNS-verified clean, with 0
failures in 230 attempts per arm. The replay logs are in `ejc3/fcvm-bench-records` at
the same paths (`external-logs.json`). Index: `results/campaign-20261104-summary.json`.

| run | configuration | fcvm source | record |
|---|---|---|---|
| c2 | 2 vCPU, minor, 4 KiB pages, prefetch on, 5 ms polling | `0142e05e` | `results/reqbench-20261104-corpus-c2` |
| c4a | 4 vCPU, minor, 4 KiB pages, prefetch on, 5 ms polling | `0142e05e` | `results/reqbench-20261104-corpus-c4a` |
| c4b | 4 vCPU, minor, 4 KiB pages, prefetch on, 5 ms polling | `0142e05e` | `results/reqbench-20261104-corpus-c4b` |
| c8 | 8 vCPU, minor, 4 KiB pages, prefetch on, 5 ms polling | `0142e05e` | `results/reqbench-20261104-corpus-c8` |

## The 2026-10-22 campaign (history, not quoted)

Every run below is a corpus run of `make bench-chromium-corpus` (or, for the memory, host-control and throughput records, `make bench-chromium-corpus-extra` and `MEASURE=scale`) on an AWS c8g.metal-48xl, with the knobs its meta line records (the serial runs' meta lines name the instance type; the other records do not all do so). Goldens are named G1, G2, ... in the order they appear; runs that share one are A/B or A/B/A comparisons. `restore-ack.jsonl` beside each run's `reqbench.jsonl` was read out of the run's clone logs by `restore_ack.py`; `logs/serve.log` is the memory server's log of the measured run. The replay server's two logs, `corpus-access.log` and `corpus-dns.log`, are kept in the separate repository `ejc3/fcvm-bench-records` at the same paths; each run's `external-logs.json` names the commit there, and `campaign_summary.py` verifies them only with `FCVM_BENCH_RECORDS` set to a checkout of it.

| run | configuration | golden | fcvm source | record |
|---|---|---|---|---|
| c2a | 2 vCPU, minor, 4 KiB pages, prefetch on, 50 ms polling | G1 | `ff9aef9e` | `results/reqbench-20261022-corpus-c2a` |
| c2b | 2 vCPU, minor, 4 KiB pages, prefetch on, 50 ms polling | G2 | `ff9aef9e` | `results/reqbench-20261022-corpus-c2b` |
| c4a | 4 vCPU, minor, 4 KiB pages, prefetch on, 50 ms polling | G3 | `ec5def10` | `results/reqbench-20261022-corpus-c4a` |
| c4b | 4 vCPU, minor, 4 KiB pages, prefetch on, 50 ms polling | G4 | `ff9aef9e` | `results/reqbench-20261022-corpus-c4b` |
| c4c | 4 vCPU, minor, 4 KiB pages, prefetch on, 50 ms polling | G5 | `ff9aef9e` | `results/reqbench-20261022-corpus-c4c` |
| c4e | 4 vCPU, minor, 4 KiB pages, prefetch on, 50 ms polling | G6 | `ff9aef9e` | `results/reqbench-20261022-corpus-c4e` |
| c4e-p50b | 4 vCPU, minor, 4 KiB pages, prefetch on, 50 ms polling | G6 | `ff9aef9e` | `results/reqbench-20261022-corpus-c4e-p50b` |
| c4f | 4 vCPU, minor, 4 KiB pages, prefetch on, 50 ms polling | G7 | `fcbeec9e` | `results/reqbench-20261022-corpus-c4f` |
| c4f-minorb | 4 vCPU, minor, 4 KiB pages, prefetch on, 50 ms polling | G7 | `fcbeec9e` | `results/reqbench-20261022-corpus-c4f-minorb` |
| c8a | 8 vCPU, minor, 4 KiB pages, prefetch on, 50 ms polling | G8 | `ff9aef9e` | `results/reqbench-20261022-corpus-c8a` |
| c8b | 8 vCPU, minor, 4 KiB pages, prefetch on, 50 ms polling | G9 | `ff9aef9e` | `results/reqbench-20261022-corpus-c8b` |
| c4b-off | 4 vCPU, minor, 4 KiB pages, prefetch off, 50 ms polling | G4 | `ff9aef9e` | `results/reqbench-20261022-corpus-c4b-off` |
| c4c-off3 | 4 vCPU, minor, 4 KiB pages, prefetch off, 50 ms polling | G5 | `ff9aef9e` | `results/reqbench-20261022-corpus-c4c-off3` |
| c4e-p5 | 4 vCPU, minor, 4 KiB pages, prefetch on, 5 ms polling | G6 | `ff9aef9e` | `results/reqbench-20261022-corpus-c4e-p5` |
| c4f-copy | 4 vCPU, copy, 4 KiB pages, prefetch on, 50 ms polling | G7 | `fcbeec9e` | `results/reqbench-20261022-corpus-c4f-copy` |

Records that are not serial corpus runs:

| record | what it measures | fcvm source | path |
|---|---|---|---|
| memory, html | clones and warm host containers held at once, N = 2 to 48, 4 vCPU, prefetch on | `fcbeec9e` | `results/corpusextra-20261023-011703-814a3ab38d5e4229948f274f6b10606c/memory` |
| memory, screenshot | clones and warm host containers held at once, N = 2 to 48, 4 vCPU, prefetch on | `ffab8ecd` | `results/corpusextra-20261022-165733-a749c4da790c42d79da23db5f64e9ca2/memory` |
| host control, cpu2 | host Chromium without a VM, 2 CPUs, in-process driver | `fcbeec9e` | `results/corpusextra-20261023-004330-fbc7a26f27be46b2964f738ed09156ed/hostcdp-cpu2` |
| host control, cpu4 | host Chromium without a VM, 4 CPUs, in-process driver | `fcbeec9e` | `results/corpusextra-20261023-005104-46646123fe6d4d92a4b4a883ee754fb7/hostcdp-cpu4` |
| host control, cpu8 | host Chromium without a VM, 8 CPUs, in-process driver | `fcbeec9e` | `results/corpusextra-20261023-005833-4c9bbd35513c4a92ad1a50d02ff48c00/hostcdp-cpu8` |
| host control, free | host Chromium without a VM, no CPU limit, in-process driver | `fcbeec9e` | `results/corpusextra-20261023-003603-f0e8696f6ae14e259a4a71463f892836/hostcdp-free` |
| throughput | open loop, 0.93, 1.40, 1.87 req/s per restore path, FILE and UFFD interleaved, 4 vCPU | `fcbeec9e` | `results/reqbench-20261022-corpus-s13/scale-20261023-000033-1468478` |

## Corrections closed in the source

The network-mode, concurrency/memory, memory-frontier, ablation and WebKit
sections depended on probe directories that no longer exist. Their quantitative
tables and conclusions are removed, including repeated claims in the Kitesurf
table, provenance and bottom line. The earlier instantaneous CPU-demand series
is withdrawn for live-DNS contamination; it no longer supplies a demand chart or
host/guest queueing attribution. The historical fixture VMM CPU counter is not
presented as whole-system corpus CPU, and the separately measured fixture stage
differences are not treated as a causal virtualization/memory decomposition.

Provenance states which records are missing. The zero-failure statement covers
only published cells and retains the historical refused bridged attempt. The
fixture table already identifies different goldens and runtime seals; only
same-golden A/B pairs support configuration deltas. The 2026-08-16 corpus
withdrawal and verified replacement ladder are documented below.

The August 30 host-browser and memory experiments do not replace the missing
probe sets. Their retained metadata, summaries and reduction inputs are listed
in [evidence/20260830/README.md](evidence/20260830/README.md). Blocked arms,
changing URL mixes, unreconciled memory bases and missing provenance prevent
publication comparisons from those records. No new campaign is needed for the
current latency report; those measurements are follow-up research.

## The 2026-09-02 ladder and the 2026-08-16 withdrawal (history)

A DNS-verified 2/4/8 vCPU ladder exists, measured 2026-09-02; it is below, under "The
verified ladder". The 2026-08-16 ladder that used to stand here is withdrawn and stays
withdrawn. Every run in that series (the ten gated campaign runs
`results/reqbench-20260816-*-corpus`, the 2 vCPU rerun
`results/reqbench-20260816-134130-corpus`, the three cpuprobe source runs, and the
earlier `results/reqbench-20260814-042319-uffd`) has a source_revision that does not
contain fcvm `90733b854e`. Before that commit pasta claimed the guest's port 53 and
redirected it to the host's own resolver, so the guest resolved the corpus hostnames on
the live internet instead of at the replay server; `scripts/probe-pasta-dns-gateway.sh`
reproduces the redirect with the pinned pasta binary and no VM. Each directory carries a
`WITHDRAWN` marker with the per-run evidence; `campaign_summary.py` refuses a marked
run, and refuses the shape itself (hostname URLs with no recorded resolver) whether or
not a marker is present. Each run's `analysis.json` is in `ejc3/fcvm-bench-records`
(listed in `results/records-20260816.json`, and for `reqbench-20260814-042319-uffd` in
`results/records-20260814.json`) and names the sha256 of its inputs under
`analysis_identity.inputs`. The runs' `reqbench.jsonl` files are in neither repository,
so the per-record figures in the list below cannot be rechecked from committed records.
Re-analysis does not rehabilitate the series: the current reqanalyze exits 5 on every
record because the meta assigns no complete cell and the record names no resolver; on
the 2026-08-16 runs the 15 s stall gate also fails, on 16 to 22 elmundo load events per
run, while the 2026-08-14 run has none over 15 s and passes it.

What the records show, read from the same reqbench.jsonl files the figures
came from:

- `render.nav.dns_ms` (Chrome Navigation Timing) is nonzero in 8 of 460 render
  records of the withdrawn 4 vCPU run, seven of them between 149 and 158 ms.
  The verified 2026-08-30 run has 2 nonzero of 230, at 4.6 and 4.9 ms, and the
  three ladder runs have none of 230 each, with `render.nav.ttfb_ms` maxima of
  15.1, 2.5 and 2.2 ms at 2, 4 and 8 vCPU.
- `render.nav.ttfb_ms`: the verified run's maximum (15.0 ms) is below the
  withdrawn 2 vCPU run's median (16.2 ms); the withdrawn runs' maxima are
  1.0 to 7.4 s against a replay server on the host loopback.
- The corpus is frozen (`corpus-live/`, one commit), yet news.ycombinator.com
  produced 11 distinct screenshot hashes across 15 renders in each of the
  withdrawn 2 and 4 vCPU runs, against 1 across 15 in the verified run.
- www.elmundo.es: 30,912 ms median at 2 vCPU and 31,046 at 4 (cdp arm, n=14
  each), unmoved by a vCPU doubling; 3,842 ms in the verified run.
- Controls at matched 2 vCPU (withdrawn `reqbench-20260816-121054-corpus`
  against the verified run): noop 41.0 vs 44.8 ms (the verified run is slower),
  resolve 155.8 vs 154.3, connect_total 173.0 vs 163.8, screenshot 82.8 vs
  80.3, navigate 598.4 vs 409.1. The two runs were measured on different
  hosts: the withdrawn series on a host with `cell.host_kernel_release`
  7.0.14-fcvm-cd6cd2b4b52e, the verified run on a 6.17.0-1019-aws host, each on
  its own golden and fcvm binary. So neither the navigate change nor the 3.8 ms noop shift is
  attributed to the DNS fix. The withdrawn 982.9 is 37.9% above the
  verified 712.6 across that host change; how much of the gap is DNS is
  not measured.

### The verified ladder

The ladder was re-run on a source_revision that contains `90733b854e`
(`1e9e9b70937c`): three rungs measured back to back in one session, one runtime
bundle (`b1194fed78b8`), one golden per rung because the guest vCPU count is
baked into the snapshot. Every rung passed its gates: 202 measured non-warmup
cdp requests, 0 failures in 230 attempts per arm (202 measured plus 28 warmup;
exact 95% interval 0 to 1.59%), `dns-evidence.json` verdict clean with
first_mismatch null, diag violations none, teardown failures none.

The figures are the `blocking_ms` medians in each run's `analysis.json`
(`results/records-20260902.json` lists them).

| guest vCPUs | cdp p50 | CI | noop | record |
|---|---|---|---|---|
| 2 | 770.3 ms | [596.2, 807.8] | 44.9 ms | `results/reqbench-20260902-023115-corpus-c2/analysis.json` |
| 4 | 549.4 ms | [467.9, 632.4] | 45.1 ms | `results/reqbench-20260902-025115-corpus-c4/analysis.json` |
| 8 | 580.2 ms | [520.8, 645.9] | 45.8 ms | `results/reqbench-20260902-031115-corpus-c8/analysis.json` |

Index: `results/campaign-20260902-box2-ladder-summary.json`, which carries the
per-cell seals, DNS verdicts and load evidence.

2 to 4 vCPU is a step of 220.9 ms: 549.4 is 28.7% below 770.3, and all 14 URLs
had a lower median at 4 than at 2. 4 to 8 does not separate. Each rung's median
sits inside the other's interval, and 8 vCPU had the higher median on 11 of the
14 URLs, the lower only on the three heaviest (elmundo 2,907.2 against 2,945.2,
rtp.pt 1,945.8 against 2,195.0, theguardian 894.9 against 913.7). 4 vCPU has
the lower request median in these runs, but each rung ran once and the stage
where 8 loses moves in 50 ms poll steps (below), so the runs do not show that 4
is faster than 8.

Two limits on that reading. The intervals are within-run: 202 requests of one
run, not run-to-run variance. The 2 and 4 intervals overlap between 596.2 and
632.4, so the step is read from the medians and the per-URL sweep, not from
disjoint intervals; neither median falls inside the other's interval, which is
what separates that pair from 4 against 8. And the ladder prices latency only:
twice the vCPUs per render halves how many renders a fixed core budget holds
concurrently, and no run here measures that.

The 4-to-8 difference is not in the render. Stage medians, cdp arm:

| rung | resolve | upgrade | Page.enable | navigate | screenshot | cdp p50 |
|---|---|---|---|---|---|---|
| 2 vCPU | 152.9 | 6.1 | 2.5 | 414.1 | 81.4 | 770.3 ms |
| 4 vCPU | 153.1 | 2.6 | 2.8 | 301.0 | 67.1 | 549.4 ms |
| 8 vCPU | 204.6 | 3.1 | 3.8 | 267.2 | 64.1 | 580.2 ms |

navigate and screenshot both keep falling from 4 to 8. What rises is `resolve`,
by 51.5 ms, and that stage is a poll, not a lookup. cdpdrive.py's
`resolve_target` GETs `http://{cdp_host}/json/list` until the answer carries a
page target, sleeping between attempts: 50 ms in these runs (`RESOLVE_RETRY_S`,
still cdpdrive's own default; reqbench has passed 5 ms since 2026-11,
`RESOLVE_POLL_MS`). `cdp_host` is `127.0.0.2:9222` in every record, an IP
literal, so nothing is name-resolved. The GET goes to pasta's host-side listener
for the forwarded port, the same path as `tcp_ms`; a poll gets a page target
only once Chromium in the restored guest answers with one, and the records do
not say whether an earlier poll failed to connect or found no page.

So the stage advances in 50 ms steps. `render.resolve_attempts` has median 4, 4
and 5 at 2, 4 and 8 vCPU, and pooled over the four verified runs the median
`resolve_ms` is 104.1 ms at 3 attempts, 153.6 at 4, 204.6 at 5 and 254.4 at 6.
Subtracting the sleeps leaves 3.1, 3.2 and 4.5 ms of non-sleep time per rung,
so the stage is almost entirely waiting. The 51.5 ms is one extra poll: at
8 vCPU the endpoint was not ready at the attempt that served the 4 vCPU rung.
The whole distribution shifts, not just the median, so this is not a boundary
crossing: mean attempts are 3.58, 3.97 and 4.95. By how much the 8 vCPU guest
was later is not measured. The stage resolves nothing finer than its own 50 ms
quantum, and it spans host and guest with no field separating the wait from the
request.

The host was not equally quiet at every rung. `load_max_1min` is 2.62 at
2 vCPU, 18.3 at 4 and 16.97 at 8, against 2.87 in the 2026-08-30 run, and the
per-request samples in the campaign index have medians 2.14, 4.41 and 4.19. The
quiet-box gate is checked only at run start, with a limit of 2.0. The noop arm,
which the drift gate watches, restores a clone and stops its clock at the first
successful TCP connect to pasta's host-side forwarded-port listener, which can
accept before the snapshot is loaded; it does not navigate, and its teardown is
timed separately, outside that figure. It reads 44.9, 45.1 and 45.8 ms across
the three rungs. That figure ends before any render stage, so it says nothing
about whether the extra load changed the render stages, and no run here
measures that.

The two verified 2 vCPU cells are 57.7 ms apart: this ladder's 770.3 and the
2026-08-30 run's 712.6, measured on different goldens, fcvm binaries, container
images (`cell.image_id` 5b870d814e5d and 334fc21f7c8c) and host boots
(`cell.host_boot_sha256` prefixes cba28e78 and 34dd09df). Both ran on kernel
6.17.0-1019-aws on aarch64. The ladder's `hostinfo.json` records the instance type and
`instance_sha256` (prefix bb28b8ba), and the 2026-08-30 run has no
`hostinfo.json`, so whether that is one box rebooted or two is not
established. Their within-run intervals overlap, which says nothing about
run-to-run variation: no configuration here was measured twice under the same
conditions, so nothing in this report prices that term. The pair gives one
observed spread between two 2 vCPU runs, 57.7 ms. One pair does not bound
run-to-run variation, so it cannot show that the 220.9 ms step from 2 to 4 vCPU
inside the ladder exceeds that variation. Five bursts per rung would price the
run-to-run term, and that campaign has not been run.

The direction argument that stood here, derived from the six URLs whose
screenshots are byte-identical between each withdrawn rung and the 2026-08-30
run, is superseded by the ladder above and removed. No figure from the
withdrawn series is used to size the step.

Two things about the withdrawn table, so nobody restores it from memory:

- Its 2 vCPU rung, 982.9 ms, was the MAXIMUM of the five withdrawn uffd/minor
  2 vCPU cells in the series (916.9 to 982.9 ms, mean 949.0), which by itself
  inflated the 2->4 step from 253 ms to 287 ms; the eight withdrawn 2 vCPU
  cells across uffd/minor, uffd/copy and file backends and four fcvm binaries
  span 878.5 to 982.9 ms (mean 938.2).
- Its "the guest is CPU-starved rather than slow" argument rested on
  `Page.enable` costing 6.8 ms on 2 vCPUs against 3.9 on 4 while "TCP connect
  is 0.1 ms throughout". That 0.1 ms is `stages.tcp_ms`, which cdpdrive.py
  defines as its own TCP connect to the WebSocket endpoint: the harness on the
  host reaching the guest's forwarded CDP port on 127.0.0.2:9222 over loopback.
  It is not the page's connection to any origin and cannot rule network
  effects in or out. The page-side timings in the same records
  (`render.nav.dns_ms`, `render.nav.ttfb_ms`, above) show the renders waiting
  on live DNS. The conclusion is withdrawn, and the verified ladder above does
  not re-derive it. `Page.enable` there runs 2.5 ms at 2 vCPU, 2.8 at 4 and 3.8
  at 8, slower as cores are added, and the two verified 2 vCPU runs differ by
  more (2.5 against 4.3 ms, a 1.9 ms gap) than the ladder spans from 2 to 8
  (1.4 ms). The section makes no claim about why 2 vCPU is slower than 4.

**elmundo was waiting on the live internet.** The 31,046 ms median this file
called an unresolved guest-specific stall, and the "untested: DNS through the
wildcard override" hedge under it, were the defect above: the guest resolved
elmundo's hostnames on the live internet, so its requests went to the live
hosts instead of the replay server, and the render waited on those hosts. The
replay answers every request that reaches it: an uncaptured GET, HEAD or POST
gets an empty 404, and a CORS preflight gets 204. The DNS-verified run
measures elmundo at 3,842 ms
median [3,714, 3,879], n=14, on 2 vCPUs, one screenshot form across all 14
renders. The 114 ms it used to add to the mix median and the 581.8 ms
elmundo-excluded figure are withdrawn with the run that produced them. The
unretained host-container probe supplies no current comparison.

Records: `results/reqbench-20260902-023115-corpus-c2/analysis.json`,
`results/reqbench-20260902-025115-corpus-c4/analysis.json`,
`results/reqbench-20260902-031115-corpus-c8/analysis.json`,
`results/campaign-20260902-box2-ladder-summary.json`,
`results/reqbench-20260830-171007-corpus/analysis.json`,
`results/campaign-20260830-box2-summary.json`. Withdrawn, kept in the tree
with their markers: `results/reqbench-20260816-*-corpus/WITHDRAWN`,
`results/reqbench-20260814-042319-uffd/WITHDRAWN`,
`results/cpuprobe-20260816/WITHDRAWN`; `results/campaign-20260816-summary.json`
is a hand-written index of those cells, not a record, and is not cited.
Ledger: `../REVIEW.md`. Procedure: `../corpus_campaign.sh`.
