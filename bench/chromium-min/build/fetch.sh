#!/bin/bash
# fetch.sh DIR: everything the build reads, into DIR. Runs on the host, through the host's proxy; nothing here compiles, and the build itself has no network.
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd -P)"
# The proxy's address can hold a credential: it is inherited, never an argument, and nothing else is.
if [ -z "${FETCH_CLEAN:-}" ]; then for v in $(compgen -e); do case $v in PATH|HTTPS_PROXY|https_proxy) ;; *) unset "$v" 2>/dev/null || true;; esac; done; export FETCH_CLEAN=1 PATH=/usr/bin:/bin USER=build LANG=C.UTF-8; fi
set -x
B="$(realpath "$1")"; TAG=161.0.8219.4; G=https://chromium.googlesource.com; cd "$B"
export HOME=$B/home TMPDIR=$B/tmp DEPOT_TOOLS_METRICS=0 DEPOT_TOOLS_UPDATE=1 PYTHONDONTWRITEBYTECODE=1 CIPD_CACHE_DIR=$B/home/cipd VPYTHON_VIRTUALENV_ROOT=$B/home/vpython GSUTIL_STATE=$B/home/gsutil
git config --global user.name build; git config --global user.email build@example.com; git config --global advice.detachedHead false
at() { local d=$1 u=$2 r=$3; [ -e "$d/.fetched" ] && return; mkdir -p "$d"; git -C "$d" init -q; git -C "$d" remote add origin "$u" 2>/dev/null || true; git -C "$d" fetch -q --depth 1 origin "$r"; git -C "$d" checkout -q -f FETCH_HEAD; [ "$d" = cr/src ] || touch "$d/.fetched"; }
[ -d depot_tools/.git ] || git clone -q --depth 1 $G/chromium/tools/depot_tools.git; export PATH=$B/depot_tools:$PATH
mkdir -p cr; at cr/src $G/chromium/src.git refs/tags/$TAG
# Both sysroots: the build has an x64 host and an arm64 target, as Chromium's own arm64 Linux builds do.
cat > cr/.gclient <<C
solutions = [{ "name": "src", "url": "$G/chromium/src.git", "managed": False, "custom_deps": {}, "custom_vars": { "checkout_pgo_profiles": True } }]
target_os = ["linux"]
target_cpu = ["arm64", "x64"]
C
(cd cr && gclient sync --no-history --shallow -D --force --nohooks -j 24)
cd cr
for a in arm64 amd64; do python3 src/build/linux/sysroot_scripts/install-sysroot.py --arch=$a; done
P=$(cat src/chrome/build/linux.pgo.txt); [ -s "src/chrome/build/pgo_profiles/$P" ] || { mkdir -p src/chrome/build/pgo_profiles; curl -fsS -o "src/chrome/build/pgo_profiles/$P.part" "https://storage.googleapis.com/chromium-optimization-profiles/pgo_profiles/$P"; mv "src/chrome/build/pgo_profiles/$P.part" "src/chrome/build/pgo_profiles/$P"; }
python3 src/v8/tools/builtins-pgo/download_profiles.py download --depot-tools src/third_party/depot_tools --check-v8-revision
cd ..
# Chromium's scripts run node from this path; it only turns sources into the paks, so the arm64 one of the same version stands in.
V=$(sed -nE 's/^NODE_VERSION="(.*)"/\1/p' cr/src/third_party/node/update_node_binaries); [ -s "tmp/node-$V-linux-arm64.tar.xz" ] || { curl -fsS -o "tmp/node-$V-linux-arm64.tar.xz.part" "https://nodejs.org/dist/$V/node-$V-linux-arm64.tar.xz"; mv "tmp/node-$V-linux-arm64.tar.xz.part" "tmp/node-$V-linux-arm64.tar.xz"; }
curl -fsS "https://nodejs.org/dist/$V/SHASUMS256.txt" | grep " node-$V-linux-arm64.tar.xz$" | sed 's#  #  tmp/#' | sha256sum -c
tar -C cr/src/third_party/node/linux/node-linux-x64 --strip-components=1 -xf "tmp/node-$V-linux-arm64.tar.xz" "node-$V-linux-arm64/bin/node"
bash "$HERE/fetch-llvm.sh" "$B"
bash "$HERE/fetch-qemu.sh" "$B"
# vpython writes its environment, the proxy's address included, into its logs, and the container sees this directory.
find home/vpython -path "*/logs/*" -type f -print0 | while IFS= read -r -d "" f; do chmod u+w "$(dirname "$f")"; rm -f "$f"; done
echo FETCH_DONE
