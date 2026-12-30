#!/bin/bash
# fetch-qemu.sh DIR: Debian's static x86-64 user emulator as DIR/qemu/qemu-x86_64, by checksum. On the host, through its proxy; only the container runs it.
set -euo pipefail
cd "$1"; mkdir -p qemu/unpacked; [ ! -x qemu/qemu-x86_64 ] || exit 0; F=qemu-user_10.0.13+ds-0+deb13u1_arm64.deb
curl -fsS -o qemu/qemu-user.deb "https://deb.debian.org/debian/pool/main/q/qemu/$F"; echo "c73711af02b97cd5e2667e735d9c06890c57165517110ca4e646c95a7083158d  qemu/qemu-user.deb" | sha256sum -c
dpkg-deb -x qemu/qemu-user.deb qemu/unpacked; cp qemu/unpacked/usr/bin/qemu-x86_64 qemu/qemu-x86_64.part; mv qemu/qemu-x86_64.part qemu/qemu-x86_64
