#!/bin/bash
# Build the guest's container runtime inside $BUILDER_IMAGE (ubuntu:noble). Run by
# scripts/container-runtime-build.sh, which mounts this directory read-only at /in and an
# empty directory at /out, and packs /out/root afterwards.
#
# /out/root gets:
#   usr/bin/podman, usr/bin/crun, usr/bin/conmon
#   usr/libexec/podman/netavark          (podman 6 looks for it on every start)
#   etc/containers/policy.json           (`podman load` refuses to run without one)
#   usr/share/containers/seccomp.json    podman's default profile from its pinned source,
#       without the AF_VSOCK rules (seccomp-allow-vsock.sh)
#   usr/share/fcvm-container-runtime/needed-packages   the noble packages whose shared
#       libraries the binaries load, one per line, for the rootfs to install
set -euxo pipefail
# The engine may run this as the host's root (docker): give what it wrote to /out's owner,
# so the caller can pack it and remove it, also after a failed build.
trap 'chown -R --reference=/out /out' EXIT
. /in/pins.env
arch=$(uname -m)
case "$arch" in
    x86_64) goarch=amd64 ;;
    aarch64) goarch=arm64 ;;
    *) echo "no Go pin for $arch" >&2; exit 2 ;;
esac

export DEBIAN_FRONTEND=noninteractive
# The driver mounts the host's CA bundle when the host has a proxy. Every downloader here
# trusts it, not apt alone: behind a proxy that intercepts TLS with a CA only the host
# trusts, the Go and Rust downloads, git and cargo fail verification against the image's
# store. The host's bundle holds the public roots as well.
if [ -f /run/fcvm-host-ca.crt ]; then
    export SSL_CERT_FILE=/run/fcvm-host-ca.crt
    export CURL_CA_BUNDLE=/run/fcvm-host-ca.crt
    export GIT_SSL_CAINFO=/run/fcvm-host-ca.crt
    export CARGO_HTTP_CAINFO=/run/fcvm-host-ca.crt
fi
# Through a host proxy apt fetches the archive over HTTPS, checked against the host's CA bundle,
# because a proxy that only tunnels refuses apt's plain-HTTP requests; fcvm setup's package
# download does the same (src/setup/rootfs.rs, apt_transport). Without a CA bundle apt keeps
# the http:// sources and uses http_proxy. Not traced: a proxy URL can carry credentials.
set +x
tunnel=${https_proxy:-${HTTPS_PROXY:-${http_proxy:-${HTTP_PROXY:-}}}}
if [ -n "$tunnel" ] && [ -f /run/fcvm-host-ca.crt ]; then
    sed -i 's#http://#https://#g' /etc/apt/sources.list.d/*.sources
    printf 'Acquire::https::Proxy "%s";\nAcquire::https::CaInfo "/run/fcvm-host-ca.crt";\n' \
        "$tunnel" > /etc/apt/apt.conf.d/99zz-fcvm-transport
fi
set -x
apt-get update -q
apt-get install -y -q --no-install-recommends \
    build-essential ca-certificates curl git pkg-config xz-utils \
    autoconf automake libtool python3 jq \
    libseccomp-dev libcap-dev libsystemd-dev libjson-c-dev libglib2.0-dev \
    libgpgme-dev libassuan-dev libbtrfs-dev libsqlite3-dev libapparmor-dev libsubid-dev \
    protobuf-compiler

work=/tmp/build
mkdir -p "$work"
go_sha_var="GO_SHA256_$goarch"
curl -fsSL --retry 5 -o "$work/go.tgz" "https://go.dev/dl/go${GO_VERSION}.linux-${goarch}.tar.gz"
echo "${!go_sha_var}  $work/go.tgz" | sha256sum -c -
tar -C /usr/local -xzf "$work/go.tgz"
rust_sha_var="RUST_SHA256_$arch"
curl -fsSL --retry 5 -o "$work/rust.tar.xz" \
    "https://static.rust-lang.org/dist/rust-${RUST_VERSION}-${arch}-unknown-linux-gnu.tar.xz"
echo "${!rust_sha_var}  $work/rust.tar.xz" | sha256sum -c -
mkdir "$work/rust"
tar -C "$work/rust" -xJf "$work/rust.tar.xz" --strip-components=1
"$work/rust/install.sh" --prefix=/usr/local --components="rustc,cargo,rust-std-${arch}-unknown-linux-gnu"
export PATH=/usr/local/go/bin:/usr/local/bin:$PATH GOTOOLCHAIN=local GOFLAGS=-trimpath

# fetch <repo> <commit> <dir>: exactly <commit>, with its submodules.
fetch() {
    git init -q "$3"
    git -C "$3" fetch -q --depth 1 "$1" "$2"
    git -C "$3" checkout -q FETCH_HEAD
    git -C "$3" submodule update -q --init --recursive --depth 1
    [ "$(git -C "$3" rev-parse HEAD)" = "$2" ]
}
fetch "$PODMAN_REPO" "$PODMAN_COMMIT" "$work/podman"
fetch "$CRUN_REPO" "$CRUN_COMMIT" "$work/crun"
fetch "$CONMON_REPO" "$CONMON_COMMIT" "$work/conmon"
fetch "$NETAVARK_REPO" "$NETAVARK_COMMIT" "$work/netavark"

root=/out/root
install -d "$root/usr/bin" "$root/usr/libexec/podman" "$root/etc/containers" \
    "$root/usr/share/containers" "$root/usr/share/fcvm-container-runtime"

# Each build dates itself from its commit, not from the clock.
epoch() { git -C "$1" log -1 --format=%ct; }

( cd "$work/podman"
  SOURCE_DATE_EPOCH=$(epoch .) make bin/podman
  install -m 0755 bin/podman "$root/usr/bin/podman" )

( cd "$work/crun"
  export SOURCE_DATE_EPOCH=$(epoch .)
  echo "$CRUN_VERSION" > .tarball-version
  ./autogen.sh
  ./configure --prefix=/usr
  # The whole default target: `make crun` skips the generated headers (git-version.h, ocispec/).
  make -j"$(nproc)"
  install -m 0755 crun "$root/usr/bin/crun" )

( cd "$work/conmon"
  patch -p1 --fuzz=0 --no-backup-if-mismatch < /in/conmon-exec-console-race.patch
  SOURCE_DATE_EPOCH=$(epoch .) make bin/conmon
  install -m 0755 bin/conmon "$root/usr/bin/conmon" )

( cd "$work/netavark"
  export SOURCE_DATE_EPOCH=$(epoch .)
  cargo build --release --locked --bin netavark
  install -m 0755 target/release/netavark "$root/usr/libexec/podman/netavark" )

install -m 0644 /in/policy.json "$root/etc/containers/policy.json"
bash /in/seccomp-allow-vsock.sh "$work/podman/vendor/go.podman.io/common/pkg/seccomp/seccomp.json" \
    "$root/usr/share/containers/seccomp.json"
chmod 0644 "$root/usr/share/containers/seccomp.json"

# The packages that own every shared library the binaries load.
for bin in "$root/usr/bin/"* "$root/usr/libexec/podman/"*; do
    ldd "$bin" | awk '/=> \// {print $3}'
done | sort -u | while read -r lib; do
    dpkg -S "$(readlink -f "$lib")" 2>/dev/null || dpkg -S "$lib"
done | cut -d: -f1 | sort -u > "$root/usr/share/fcvm-container-runtime/needed-packages"
cat "$root/usr/share/fcvm-container-runtime/needed-packages"
"$root/usr/bin/podman" --version
v=$("$root/usr/bin/crun" --version)
[ "${v%%$'\n'*}" = "crun version $CRUN_VERSION" ]
"$root/usr/bin/conmon" --version
"$root/usr/libexec/podman/netavark" --version
