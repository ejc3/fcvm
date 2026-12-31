# shellcheck shell=bash
# Sourced by touched.sh and functions.sh.
# warmed ID: returns once the image's entry script (bench/chromium/entry.sh) has said that its warm-up ended. DevTools answers
# before that. An image that never says so is refused, not drawn in early.
warmed() {
    for _ in $(seq "${WARM_TRIES:-1200}"); do
        podman logs "$1" 2>&1 | grep '^CHROMIUM_BENCH_READY ' >/dev/null && return
        sleep .1
    done
    echo "BLOCKED: the entry script has not said CHROMIUM_BENCH_READY, so its warm-up has not ended" >&2
    podman logs "$1" 2>&1 | tail -n 5 >&2; return 3
}
