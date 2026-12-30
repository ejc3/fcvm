#!/bin/bash
# prep.sh: runs once in the container after fetch.sh and clang.sh. Native compiler and linker over the x64 ones in Chromium's package, and the files its version hooks write.
set -euo pipefail
cd /b/cr/src; export PYTHONDONTWRITEBYTECODE=1; T=third_party/llvm-build/Release+Asserts/bin
for f in "$T"/*; do n=$(basename "$f"); [ -L "$f" ] && continue; [ -e "/b/clang/bin/$n" ] || { echo "x64, emulated if used: $n"; continue; }; cp -L "/b/clang/bin/$n" "$f.new"; mv "$f.new" "$f"; done
cp /b/clang/libclang.so third_party/llvm-libclang/lib/libclang.so.new; mv third_party/llvm-libclang/lib/libclang.so.new third_party/llvm-libclang/lib/libclang.so
L="python3 build/util/lastchange.py"
$L -o build/util/LASTCHANGE; $L -m GPU_LISTS_VERSION --revision-id-only --header gpu/config/gpu_lists_version.h
$L -m SKIA_COMMIT_HASH -s third_party/skia --header skia/ext/skia_commit_hash.h
$L -m DAWN_COMMIT_HASH -s third_party/dawn --revision gpu/webgpu/DAWN_VERSION --header gpu/webgpu/dawn_commit_hash.h
echo '{}' > testing/location_tags.json; cat build/util/LASTCHANGE; $T/clang --version | head -1; echo PREP_OK
