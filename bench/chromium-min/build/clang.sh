#!/bin/bash
# clang.sh: the compiler and linker Chromium pins, built for this arm64 machine. Runs in the container (box.sh). Result: /b/clang.
# Same source, targets and options that change code as tools/clang/scripts/build.py; no plugins, runtimes or tests, which come with Chromium's own package.
set -euo pipefail
export PATH=/b/cmake/bin:$PATH; cd /b; rm -rf clang-out clang; mkdir -p clang-out; cd clang-out
CV=llvmorg-24-init-22876-g87a9299d-3
cmake -GNinja ../llvm/llvm -DCMAKE_BUILD_TYPE=Release -DCMAKE_C_COMPILER=clang-18 -DCMAKE_CXX_COMPILER=clang++-18 -DLLVM_ENABLE_LLD=ON -DLLVM_ENABLE_PROJECTS='clang;lld' -DLLVM_TARGETS_TO_BUILD='AArch64;ARM;WebAssembly;X86' \
  -DLLVM_ENABLE_ASSERTIONS=OFF -DLLVM_ENABLE_IO_SANDBOX=OFF -DLLVM_ENABLE_PIC=OFF -DLLVM_ENABLE_Z3_SOLVER=OFF -DCLANG_PLUGIN_SUPPORT=OFF -DCLANG_ENABLE_STATIC_ANALYZER=OFF -DCLANG_ENABLE_CIR=OFF -DLLVM_ENABLE_CURL=OFF -DLLVM_ENABLE_LIBXML2=OFF \
  -DLLVM_ENABLE_ZLIB=FORCE_ON -DLLVM_ENABLE_ZSTD=ON -DLLVM_USE_STATIC_ZSTD=ON -DLLVM_ENABLE_PER_TARGET_RUNTIME_DIR=ON -DLLVM_ENABLE_UNWIND_TABLES=OFF -DLLVM_INCLUDE_TESTS=OFF -DLLVM_INCLUDE_BENCHMARKS=OFF -DLLVM_INCLUDE_EXAMPLES=OFF \
  -DLLVM_DEFAULT_TARGET_TRIPLE=x86_64-unknown-linux-gnu -DLLVM_APPEND_VC_REV=ON -DCMAKE_INSTALL_PREFIX=/b/clang > cmake.log
T="clang lld llvm-ar llvm-nm llvm-objcopy llvm-objdump llvm-readobj llvm-symbolizer llvm-profdata llvm-undname llvm-dwp llvm-pdbutil llvm-ml llvm-rc"
t0=$(date +%s); ninja -j "$JOBS" $T > ninja.log 2>&1 || { tail -30 ninja.log; echo CLANG_FAILED; exit 1; }
mkdir -p /b/clang/bin; cp -P bin/* /b/clang/bin/; /b/clang/bin/clang --version; /b/clang/bin/ld.lld --version; echo "CLANG_OK $(( $(date +%s) - t0 )) s ($CV)"
# V8's metagen loads libclang into the build's own (arm64) python. A shared library needs position-independent code, so it has a tree of its own.
mkdir -p /b/libclang-out; cd /b/libclang-out
cmake -GNinja ../llvm/llvm -DCMAKE_BUILD_TYPE=Release -DCMAKE_C_COMPILER=clang-18 -DCMAKE_CXX_COMPILER=clang++-18 -DLLVM_ENABLE_LLD=ON -DLLVM_ENABLE_PROJECTS=clang -DLLVM_TARGETS_TO_BUILD='AArch64;ARM;X86' \
  -DLLVM_ENABLE_ASSERTIONS=OFF -DLLVM_ENABLE_IO_SANDBOX=OFF -DLLVM_ENABLE_PIC=ON -DLLVM_ENABLE_Z3_SOLVER=OFF -DCLANG_ENABLE_STATIC_ANALYZER=OFF -DCLANG_ENABLE_CIR=OFF -DLLVM_ENABLE_CURL=OFF -DLLVM_ENABLE_LIBXML2=OFF \
  -DLLVM_INCLUDE_TESTS=OFF -DLLVM_INCLUDE_BENCHMARKS=OFF -DLLVM_INCLUDE_EXAMPLES=OFF -DLLVM_DEFAULT_TARGET_TRIPLE=x86_64-unknown-linux-gnu > cmake.log
ninja -j "$JOBS" libclang > ninja.log 2>&1 || { tail -30 ninja.log; echo LIBCLANG_FAILED; exit 1; }
cp -L lib/libclang.so /b/clang/bin/../libclang.so; echo LIBCLANG_OK
