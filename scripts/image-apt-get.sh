#!/bin/sh
# apt-get for the container images the tests build (Containerfile.nested,
# Containerfile.pjdfstest, Containerfile.vsock-integrity): refresh the package index,
# then run `apt-get <arguments>`, and do both again when the pair fails, up to
# IMAGE_APT_TRIES times in all (3), IMAGE_APT_RETRY_S (10) seconds times the attempt
# number apart.
#
# A test that needs one of these images builds it when the runner has no copy, so a
# mirror error during that build fails the test before any VM starts. On 2026-11-19 both
# arm64 Host-Root lanes of one run on main failed test_nested_l2_nfs that way (#2189):
#   E: Failed to fetch http://ports.ubuntu.com/ubuntu-ports/pool/main/n/nginx/
#      nginx-common_1.24.0-2ubuntu7.20_all.deb  404  Not Found
# The index named a file the mirror did not serve. apt's own Acquire::Retries does not
# retry a 404, and an install retried against the same index asks for the same file, so
# each try starts with a fresh `apt-get update`. The rootfs package download does the
# same with its own copy of this loop (`apt_retry`, src/setup/rootfs.rs, #1202): that
# script is part of the rootfs's content hash, so it does not source this file.
#
# Usage, in a Containerfile whose build context is the repository root:
#   COPY scripts/image-apt-get.sh /usr/local/bin/image-apt-get
#   RUN image-apt-get install -y --no-install-recommends <packages> && rm -rf /var/lib/apt/lists/*
# APT_GET and IMAGE_APT_RETRY_S exist for tests/test_ci_workflow_coverage.rs.
set -u

apt_get=${APT_GET:-apt-get}
tries=${IMAGE_APT_TRIES:-3}
retry_s=${IMAGE_APT_RETRY_S:-10}

if [ "$#" -eq 0 ]; then
    echo "usage: image-apt-get <apt-get arguments>" >&2
    exit 2
fi

attempt=1
while :; do
    if "$apt_get" -o Acquire::Retries=3 update && "$apt_get" -o Acquire::Retries=3 "$@"; then
        exit 0
    else
        status=$?
    fi
    if [ "$attempt" -ge "$tries" ]; then
        echo "image-apt-get: apt-get $* failed $attempt times; last status $status" >&2
        exit "$status"
    fi
    echo "image-apt-get: apt-get $* failed (attempt $attempt of $tries, status $status);" \
        "refreshing the index in $((attempt * retry_s)) s" >&2
    sleep $((attempt * retry_s))
    attempt=$((attempt + 1))
done
