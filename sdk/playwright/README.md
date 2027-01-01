# fcvm-playwright

Playwright whose browsers each run in a microVM of their own. Change the import and keep the rest of the
code.

```diff
-import { chromium } from 'playwright';
+import { chromium } from 'fcvm-playwright';
```

```diff
-from playwright.sync_api import sync_playwright
+from fcvm_playwright.sync_api import sync_playwright
```

The async API is in `fcvm_playwright.async_api`. With Playwright Test:

```diff
-import { test, expect } from '@playwright/test';
+import { test, expect } from 'fcvm-playwright/test';
```

`launch()` restores a snapshot of a VM in which the browser already runs and has drawn a page. `close()`
ends the VM. The VM also ends when your process does, even if it is killed. Chromium, Firefox and WebKit work.
They are the builds in Playwright's own container image, except Chromium on arm64. There, when your Playwright is
for Chromium 161.0.8219.4 (1.66.1 is), the VM runs [fcvm's build](../../bench/chromium-min) of the same version. It starts a
page sooner and takes less memory in a VM. The first launch downloads it from this repository's GitHub releases.
With Playwright Test, each worker has one browser, in one VM.

## Set up

You need Linux with KVM, `flock`, and Node 20 or later or Python 3.9 or later. Build fcvm and run
[`fcvm setup`](../../README.md#quick-start). Put `fcvm` on the `PATH`, or its path in `FCVM_BIN`.

The packages are not on npm or PyPI yet. Install them from a checkout, here in `./fcvm`:

```bash
npm install --install-links playwright ./fcvm/sdk/playwright/js     # and @playwright/test, if you use it
pip install playwright ./fcvm/sdk/playwright/python
```

The first `launch()` for a browser downloads Playwright's image (about 2 GB) and `playwright-core` from npm,
boots a VM and takes the snapshot. That can take minutes, longer than the time a test usually has. To do it
ahead of time, for example when a CI machine is made:

```bash
npx fcvm-playwright prepare chromium webkit
python -c 'from fcvm_playwright import prepare; prepare("chromium")'
```

There is one snapshot for each browser, version of Playwright, image, `cpu`, `memory` and set of launch
options. These commands make the one for a `launch()` without options. For another, give `prepare(browser,
options)` what you give `launch()`. `prepare` makes the snapshot again if there is one. `fcvm snapshots ls` and
`fcvm snapshots delete` list and remove them.

## Servers on your machine

The browser is in another machine. It reaches yours only as `localhost`, and only on the ports you name:

```js
const browser = await chromium.launch({ fcvm: { localhost: [3000] } });
const page = await browser.newPage();
await page.goto('http://localhost:3000/');
```

The server must listen on IPv4 (127.0.0.1 or 0.0.0.0). In Python it is `launch(fcvm={"localhost": [3000]})`. Where the code names no ports,
`FCVM_PLAYWRIGHT_LOCALHOST=3000,8080` does. Playwright Test adds the port of a `baseURL` on `localhost`.

The internet and the other machines on your network are reachable. Your own machine's LAN address is not, and
neither is a cloud host's credentials service (169.254.169.254).

## Options

`launch()` takes Playwright's options and an `fcvm` object:

| Option | Meaning | Default |
|---|---|---|
| `localhost` | Ports of your `localhost` that the browser reaches | `FCVM_PLAYWRIGHT_LOCALHOST` |
| `cpu` | Virtual CPUs of the VM | 4 |
| `memory` | Memory of the VM in MiB | 2048 |

`FCVM_PLAYWRIGHT_IMAGE` names another container image. It needs Node with npm, and the browsers of your
version of Playwright. The VM then runs that image's Chromium. To keep Playwright's own on arm64, name Playwright's image:
`mcr.microsoft.com/playwright:v1.66.1-noble`.

## With pytest-playwright

```python
# conftest.py
import pytest
from fcvm_playwright.sync_api import use_vms

@pytest.fixture(scope="session")
def playwright(playwright):
    return use_vms(playwright)
```

`--base-url` does not name a port. Set `FCVM_PLAYWRIGHT_LOCALHOST` for that.

## What is different

- There is no window: `headless: false`, `--headed` and `devtools` are refused.
- `launchPersistentContext` and `launchServer` are refused, and so are `executablePath`, every
  `channel` but `chromium`, and the options that name a directory for downloads or traces. Import `playwright` itself for those.
- The browser is remote to Playwright, so its rules for one apply: use `saveAs()` for a download or a video,
  not `path()`. Traces and the videos of Playwright Test arrive on your machine by themselves.

## What it costs

The same script with `playwright` and with `fcvm-playwright`, alternating, on an otherwise idle 96-core
Graviton4 machine. Medians of 20 rounds with Playwright's own headless Chromium on both sides, a page from a server on the machine,
and the snapshot already made:

| | On the host | In a VM |
|---|---|---|
| Launch, load a page, take a screenshot | 87 ms | 196 ms |
| Ten times: fill a field, click, read, take a screenshot | 683 ms | 707 ms |
| Close | 14 ms | 43 ms |
| Memory for each browser with eight open | 78 MiB | 236 MiB |

The memory is the proportional set size of the processes behind the eight browsers, divided by eight. For a VM
that is all of its memory in use, with its kernel. To repeat it, in `sdk/playwright/js`: `npm install`,
`npx playwright install chromium`,
`FCVM_PLAYWRIGHT_IMAGE=mcr.microsoft.com/playwright:v1.66.1-noble node test/bench.mjs`.

## Isolation

Each browser has a kernel, memory, disk and network namespace of its own, and KVM keeps it from the host and
from the other browsers.

Two VMs restored from one snapshot begin with the same memory. In Chromium, a page in each got different values
from `crypto.randomUUID()` and `Math.random()`, which a test checks. Firefox and WebKit are not tested for this.
A secret that the browser made before the snapshot is the same in both.

The port that Playwright uses to drive a browser is published on 127.0.0.1 and asks for a token. All VMs of one
snapshot have the same one. It is in `~/.cache/fcvm-playwright` and in the snapshot, and only you can read
either.

## Tests

In the repository's root, `make build setup-fcvm` and then `make test-playwright` runs both packages against real
VMs.
