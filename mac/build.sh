#!/bin/bash
# Builds fcvm for macOS and signs it for Apple's Virtualization.framework. No Apple account is needed.
set -euo pipefail
cd "$(dirname "$0")"
swift build -c release "$@"
bin=$(swift build -c release --show-bin-path "$@")/fcvm
codesign --force --sign - --entitlements fcvm.entitlements "$bin"
echo "$bin"
