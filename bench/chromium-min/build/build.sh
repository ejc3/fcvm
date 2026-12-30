#!/bin/bash
# build.sh NAME 'extra gn args' [patch files]: one arm64 headless_shell, stripped, as /b/out/NAME with its args. Runs in the container (box.sh).
# host_cpu is x64 on an arm64 machine on purpose: it gives the build graph Chromium's own arm64 Linux builds have, x64 build tools included. Those run through the kernel's registered x86-64 emulator; clang, lld, node, gn and ninja are native.
set -euo pipefail
N=$1 X=${2:-}; shift; [ $# = 0 ] || shift; cd /b/cr/src; O=out/${OUT_DIR:-r}; mkdir -p "$O" /b/logs /b/out; export PYTHONDONTWRITEBYTECODE=1 PATH=/b/cr/src/buildtools/linux64:/b/cr/src/third_party/ninja:$PATH
# Put back only files a patch changed, so that an unchanged file keeps its time and is not built again.
for r in . v8 third_party/skia third_party/angle third_party/swiftshader; do git -C $r diff --name-only -z --ignore-submodules | (cd $r && xargs -0 -r git checkout -q --); done
for p in "$@"; do d=$(sed -n 's/^# repo: //p' "$p" | head -1); git -C "${d:-.}" apply --whitespace=nowarn "$p"; echo "applied $(basename "$p") in ${d:-.}"; done
cat > "$O/args.gn.new" <<A
target_os = "linux"
target_cpu = "arm64"
host_cpu = "x64"
is_official_build = true
is_debug = false
is_component_build = false
is_chrome_for_testing = true
is_chrome_for_testing_branded = false
symbol_level = 0
blink_symbol_level = 0
v8_symbol_level = 0
proprietary_codecs = true
ffmpeg_branding = "Chrome"
headless_use_embedded_resources = false
clang_use_chrome_plugins = false
use_remoteexec = false
use_siso = false
$X
A
cmp -s "$O/args.gn.new" "$O/args.gn" && rm "$O/args.gn.new" || mv "$O/args.gn.new" "$O/args.gn"
gn gen "$O"; [ -z "${GEN_ONLY:-}" ] || exit 0
t0=$(date +%s); export NINJA_STATUS='[%f/%t %e s] '
# 80 CPUs: lld's own threads follow the affinity mask.
taskset -c 0-79 ninja -C "$O" -j "$JOBS" -k "${KEEP_GOING:-1}" headless_shell strip_chrome_for_testing_linux_files > "/b/logs/$N.log" 2>&1 || { grep -m1 -A25 "^FAILED" "/b/logs/$N.log" | cut -c1-600; echo "BUILD_FAILED $N after $(( $(date +%s) - t0 )) s"; exit 1; }
t=$(( $(date +%s) - t0 )); D=/b/out/$N; rm -rf "$D"; mkdir -p "$D"; ls -la "$O" | grep -E "headless_shell|\.so|\.pak" || true
cp "$O/headless_shell.stripped" "$D/chrome-headless-shell"
for f in headless_command_resources.pak headless_lib_data.pak headless_lib_strings.pak icudtl.dat libEGL.so libGLESv2.so libvk_swiftshader.so libvulkan.so.1 v8_context_snapshot.bin vk_swiftshader_icd.json hyphen-data locales; do if [ -e "$O/$f" ]; then cp -r "$O/$f" "$D/"; else echo "not built: $f"; fi; done
for l in "$D"/*.so "$D"/*.so.1; do third_party/llvm-build/Release+Asserts/bin/llvm-strip "$l"; done
cp "$O/args.gn" "$D/args.gn"; gn args "$O" --list --short > "$D/gn-args-all.txt"; ls -la "$D"; echo "BUILD_OK $N $t s"
