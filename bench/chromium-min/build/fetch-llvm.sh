#!/bin/bash
# fetch-llvm.sh DIR: the compiler's source, at the revision Chromium pins. On the host, through its proxy.
# tools/clang/scripts/build.py also names two picks (061865f32607, b8007a8e4020); both are ancestors of this pinned revision, and that script skips ancestors.
set -euo pipefail
B="$(realpath "$1")"; cd "$B"; export HOME=$B/home TMPDIR=$B/tmp; L=https://chromium.googlesource.com/external/github.com/llvm/llvm-project; U=cr/src/tools/clang/scripts
# LLVM needs a newer cmake than the container's Ubuntu has.
N=cmake-4.1.2-linux-aarch64; [ -x cmake/bin/cmake ] || { curl -fsSL -o tmp/$N.tar.gz https://github.com/Kitware/CMake/releases/download/v4.1.2/$N.tar.gz; echo "0634996f918b3bab11f45522899c81c987b09c9a64d15f6a0d2bb51c42099534  tmp/$N.tar.gz" | sha256sum -c; rm -rf cmake cmake.part; mkdir cmake.part; tar -C cmake.part --strip-components=1 -xf tmp/$N.tar.gz; mv cmake.part cmake; }
[ ! -e llvm/.fetched ] || exit 0
[ "$(sed -nE "s/^ *GitCherryPick\(LLVM_DIR, '([0-9a-f]{12}).*/\1/p" $U/build.py | xargs)" = "061865f32607 b8007a8e4020" ] || { echo "build.py's picks changed: check them"; exit 1; }
REV=$(sed -nE "s/^CLANG_REVISION = '.*-g([0-9a-f]+)'/\1/p" $U/update.py); FULL=$(curl -fsS "$L/+/$REV?format=JSON" | tail -n +2 | jq -er .commit)
rm -rf llvm; mkdir llvm; git -C llvm init -q; git -C llvm remote add origin $L
git -C llvm fetch -q --depth 1 origin "$FULL"; git -C llvm checkout -q -f FETCH_HEAD
git -C llvm log --oneline -1; touch llvm/.fetched; echo LLVM_FETCHED
