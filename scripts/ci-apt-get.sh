#!/usr/bin/env bash
# apt-get for self-hosted CI jobs: wait for another apt process to release its lock instead
# of failing on it, and fetch from the primary Ubuntu archive when the runner's regional EC2
# mirror refuses requests.
#
# A self-hosted runner is a freshly booted instance, and its boot-time apt can still hold a
# lock when the first job starts. On 2026-09-13 Host-arm64 on #921 was assigned 74 s after
# its runner launched and failed in "Install dependencies" with
#   E: Could not get lock /var/lib/dpkg/lock-frontend. It is held by process 3180 (apt)
#
# DPkg::Lock::Timeout makes `apt-get install` wait for the dpkg frontend lock. It does not
# cover the lists lock that `apt-get update` takes. Measured with each lock held by another
# process:
#   install                              rc=100 in 0.0 s
#   install -o DPkg::Lock::Timeout=30    waited, rc=0 in 11.4 s
#   update                               rc=100 in 0.8 s
#   update  -o DPkg::Lock::Timeout=30    rc=100 in 0.8 s
# So the timeout is passed for the frontend lock, and a failure that reports a held lock is
# retried until APT_LOCK_WAIT seconds have passed. Each attempt is one whole apt-get run, so
# there is no window between checking a lock and taking it.
#
# The regional mirror (<region>.ec2.archive.ubuntu.com, or .ec2.ports. on arm64) answered
# 503 Service Unavailable for hours at a time: 23 failed x64 jobs from 2026-11-19 to
# 2026-11-24 (#2184), in three windows of 1.5 to 7 hours. A failure whose output has an HTTP
# 5xx status in apt's format ("503  Service Unavailable") is tried APT_FETCH_TRIES times in
# all, APT_FETCH_RETRY_S, then twice that, and so on apart. If it still fails, the
# runner's sources are copied to a directory of the job's own with the regional host
# replaced by archive.ubuntu.com (ports.ubuntu.com), apt-get update runs against that copy,
# and the command runs again against it, with the same bounded tries. /etc/apt is not
# changed. The copy is kept in $RUNNER_TEMP, so every later call in the same job uses the
# primary archive too: its package lists are the ones that copy's update fetched.
#
# Any other failure, a lock still held at the deadline, a refusal with no regional mirror to
# replace, or a refusal from the primary archive after its tries returns apt-get's own exit
# status.
#
# Usage: scripts/ci-apt-get.sh <apt-get arguments>
# APT_GET, SUDO, APT_ETC, APT_LOCK_RETRY_S and APT_FETCH_RETRY_S exist for
# tests/test_ci_workflow_coverage.rs.
set -uo pipefail

wait_s=${APT_LOCK_WAIT:-600}
retry_s=${APT_LOCK_RETRY_S:-5}
fetch_tries=${APT_FETCH_TRIES:-3}
fetch_retry_s=${APT_FETCH_RETRY_S:-20}
apt_etc=${APT_ETC:-/etc/apt}
apt_get=${APT_GET:-apt-get}
sudo_cmd=${SUDO-sudo}

out=$(mktemp) || exit 1
own_fallback=
if [ -n "${RUNNER_TEMP:-}" ]; then
  fallback="$RUNNER_TEMP/ci-apt-get-primary-archive"
else
  fallback=$(mktemp -d) || exit 1
  rmdir "$fallback"
  own_fallback=1
fi
trap 'rm -f "$out"; [ -z "$own_fallback" ] || rm -rf "$fallback"' EXIT
deadline=$((SECONDS + wait_s))
mirror_opts=()

# One apt-get command, retried while another process holds an apt lock. Its output is in $out.
run_apt() {
  local attempt=0 left rc
  while :; do
    attempt=$((attempt + 1))
    left=$((deadline - SECONDS))
    [ "$left" -gt 0 ] || left=1
    $sudo_cmd "$apt_get" -o DPkg::Lock::Timeout="$left" "${mirror_opts[@]}" "$@" 2>&1 | tee "$out"
    rc=${PIPESTATUS[0]}
    [ "$rc" -eq 0 ] && return 0
    if grep -qE '^E: Could not get lock ' "$out" && [ "$SECONDS" -lt "$deadline" ]; then
      echo "ci-apt-get: attempt $attempt found an apt lock held by another process; retrying in ${retry_s}s ($((deadline - SECONDS))s left)" >&2
      sleep "$retry_s"
      [ "$SECONDS" -lt "$deadline" ] || return "$rc"
      continue
    fi
    return "$rc"
  done
}

# apt prints an HTTP error as "<code>  <reason>", two spaces apart, in its Err: and
# "E: Failed to fetch" lines.
refused() {
  grep -qE '[[:space:]]5[0-9]{2}  [A-Z]' "$out"
}

use_primary_archive() {
  mirror_opts=(-o "Dir::Etc::sourcelist=$fallback/sources.list"
               -o "Dir::Etc::sourceparts=$fallback/sources.list.d")
}

# Copy the runner's sources with the regional EC2 mirror replaced by the primary archive.
# Fails when no source names a regional mirror.
make_primary_archive_sources() {
  local tmp f
  tmp=$(mktemp -d "$fallback.XXXXXX") || return 1
  mkdir "$tmp/sources.list.d"
  : > "$tmp/sources.list"
  [ ! -f "$apt_etc/sources.list" ] || cp "$apt_etc/sources.list" "$tmp/sources.list"
  for f in "$apt_etc"/sources.list.d/*.list "$apt_etc"/sources.list.d/*.sources; do
    [ -f "$f" ] && cp "$f" "$tmp/sources.list.d/"
  done
  if ! grep -rqE '://[a-z0-9-]+\.ec2\.(archive|ports)\.ubuntu\.com/' "$tmp"; then
    rm -rf "$tmp"
    return 1
  fi
  sed -i -E 's#://[a-z0-9-]+\.ec2\.(archive|ports)\.ubuntu\.com/#://\1.ubuntu.com/#g' \
    "$tmp/sources.list" "$tmp"/sources.list.d/*
  chmod 755 "$tmp"
  mv -T "$tmp" "$fallback"
}

is_update=
for a in "$@"; do [ "$a" = update ] && is_update=1; done

# An earlier call in this job moved to the primary archive: stay there.
need_update=
if [ -d "$fallback" ]; then
  use_primary_archive
  [ -e "$fallback/updated" ] || need_update=1
fi

tries=0
while :; do
  rc=0
  if [ -n "$need_update" ] && [ -z "$is_update" ]; then
    run_apt update || rc=$?
    [ "$rc" -ne 0 ] || { touch "$fallback/updated"; need_update=; }
  fi
  if [ "$rc" -eq 0 ]; then
    run_apt "$@" || rc=$?
    if [ "$rc" -eq 0 ]; then
      [ -z "$is_update" ] || [ ${#mirror_opts[@]} -eq 0 ] || touch "$fallback/updated"
      exit 0
    fi
  fi
  refused || exit "$rc"
  tries=$((tries + 1))
  if [ "$tries" -lt "$fetch_tries" ]; then
    echo "ci-apt-get: try $tries of $fetch_tries was refused by the mirror with a 5xx status; retrying in $((fetch_retry_s * tries))s" >&2
    sleep "$((fetch_retry_s * tries))"
    continue
  fi
  if [ ${#mirror_opts[@]} -eq 0 ] && make_primary_archive_sources; then
    echo "ci-apt-get: the regional mirror refused $tries tries; using the primary Ubuntu archive for the rest of this job ($fallback)" >&2
    use_primary_archive
    need_update=1
    tries=0
    continue
  fi
  exit "$rc"
done
