#!/bin/bash
# Builds pages mode's image.
#
#   pages-image.sh SHELL_DIR [TAG]
#
# SHELL_DIR holds the unpacked release of this build: chrome-headless-shell and its files, LICENSE, and touched.list, the pages
# of those files and of the image's libraries and fonts that the recorded sites use (touched.sh). localhost/chromium-bench-req
# must be built (make bench-chromium-request-build).
set -euo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"; shell="${1:?SHELL_DIR}"; tag="${2:-localhost/chromium-bench-min}"
for f in chrome-headless-shell touched.list LICENSE; do [ -f "$shell/$f" ] || { echo "BLOCKED: no $f in $shell" >&2; exit 2; }; done
ctx="$(mktemp -d)"; trap 'rm -rf "$ctx"' EXIT
mkdir "$ctx/shell"; cp -r "$shell/." "$ctx/shell/"; cp "$HERE/chromium.sh" "$HERE/Containerfile.pages" "$ctx/"
# --format docker: the base image's health check, which the snapshot waits for, is dropped otherwise.
podman build --format docker -t "$tag" -f "$ctx/Containerfile.pages" "$ctx"
podman image inspect "$tag" --format '{{json .HealthCheck}}' | grep -q health_state || { echo "BLOCKED: $tag has no health check" >&2; exit 1; }
