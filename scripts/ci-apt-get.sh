#!/usr/bin/env bash
# apt-get for CI jobs, self-hosted and GitHub-hosted: wait for another apt process to release its lock instead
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
# retried until APT_LOCK_WAIT seconds have passed (600 by default, 120 when RUNNER_ENVIRONMENT is
# github-hosted: a hosted image has no boot-time apt, so a try that waits that long is stuck). Each attempt is one whole apt-get run, so
# there is no window between checking a lock and taking it.
#
# The regional mirror (<region>.ec2.archive.ubuntu.com, or .ec2.ports. on arm64, or
# azure.archive.ubuntu.com, listed in /etc/apt/apt-mirrors.txt, on a GitHub-hosted runner) answered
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
# apt-get update exits 0 when an index fetch was refused, with W: lines, so an update that
# reports a 5xx counts as refused too. The primary archive's package lists are kept in the
# copy's own directory (Dir::State::lists), so its update neither removes the regional
# mirror's lists from /var/lib/apt/lists nor loses its own to a later system update.
#
# A fetch can also be too slow instead of refused. Twice on 2026-12-22 a GitHub-hosted job
# spent its whole 20 minute limit in `apt-get install ... ffmpeg`: "Fleet Web reads" in run
# 50983502983 attempt 1 and "Fleet Renderer" in run 51113405896 attempt 1. In both, `apt-get
# update` was healthy (Fetched 14.8 MB in 2s), and then the install's downloads from
# azure.archive.ubuntu.com ran at about 50 kB/s without ever stopping: 8998 kB in 3m 6s,
# 13.6 MB in 4m 35s, 5851 kB in 2m, 72 of the 90 packages in 20 minutes. It was a slow
# transfer, not a stall, so apt's own idle timeout never fired. apt's http method has no
# minimum-speed option (Acquire::http::Dl-Limit only caps the speed), so each try is run
# under timeout(1) instead. Healthy durations, from passing jobs on 2026-12-22:
#   hosted `apt-get update`     14.8 to 14.9 MB in 1 to 2 s; the whole step 5 to 16 s
#   self-hosted `update`        42.1 MB in 5 s
#   hosted install downloads    29.5 MB in 1 s; 62.8 to 63.4 MB in 1 to 2 s, and once 10 s
#                               (6.3 MB/s), the worst seen
# APT_UPDATE_LIMIT_S (120) and APT_DOWNLOAD_LIMIT_S (180) are 12 to 18 times those worst
# cases, and at the 50 kB/s above they let 6 to 9 MB through, so the throttled mirror trips
# them and a healthy one does not. A try that hits the limit after it started fetching (apt
# had printed a Get: line) is a slow mirror. One slow try is enough on the regional mirror,
# because the two incidents never recovered within 20 minutes: the job moves to the primary
# archive the same way a 5xx does. The primary archive gets APT_SLOW_TRIES (2) tries, then the
# script exits 124 with a message instead of waiting out the job. A limit that passes before
# any fetch began is not a slow mirror: apt was most likely waiting for the dpkg lock, whose wait
# counts against the limit, so that try is retried like a held lock, until APT_LOCK_WAIT.
# timeout's SIGKILL after 15 s (status 137) is treated as its 124.
# Acquire::http::Timeout and Acquire::https::Timeout are set to 30 s (default 120) so a stalled
# connection ends a try sooner as well.
#
# Killing apt must never leave dpkg half configured, so only the download is limited. An
# `install` runs twice: `apt-get --download-only install ...` under the limit, which writes
# archives and never runs dpkg (a kill leaves only partial files that the next run discards),
# then the real install without a limit, which finds every archive in the cache. `update` is
# limited as a whole: it only downloads lists into a partial directory. A command that already
# downloads only (--download-only, -d) runs once, under the same limit. Commands that only print
# or simulate (--print-uris, -s) are not split and have no limit. 0 turns a limit off.
#
# When the job moves to the primary archive, the *.deb files in the directory given with
# -o Dir::Cache::archives= are removed: apt takes a file already there on its size alone, and
# the caller verified them against the plan of the archive it has just left.
#
# Any other failure, a lock still held at the deadline, a refusal with no regional mirror to
# replace, or a refusal from the primary archive after its tries returns apt-get's own exit
# status (100 when the primary archive's update never succeeded and the command never ran; an
# update of the caller's own that warned on every try keeps its 0, as before).
#
# Usage: scripts/ci-apt-get.sh <apt-get arguments>
# APT_GET, SUDO, APT_ETC, APT_LOCK_RETRY_S, APT_FETCH_RETRY_S and the limits exist for
# tests/test_ci_workflow_coverage.rs.
set -uo pipefail

# A GitHub-hosted runner has no boot-time apt that holds a lock, so a try stopped before it
# fetched anything there is not a lock wait worth 10 minutes of a 20 minute job.
if [ "${RUNNER_ENVIRONMENT:-}" = github-hosted ]; then default_wait=120; else default_wait=600; fi
wait_s=${APT_LOCK_WAIT:-$default_wait}
retry_s=${APT_LOCK_RETRY_S:-5}
fetch_tries=${APT_FETCH_TRIES:-3}
fetch_retry_s=${APT_FETCH_RETRY_S:-20}
update_limit=${APT_UPDATE_LIMIT_S:-120}
download_limit=${APT_DOWNLOAD_LIMIT_S:-180}
slow_max=${APT_SLOW_TRIES:-2}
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
limit=0
slow=

# One apt-get command, retried while another process holds an apt lock. Its output is in $out.
run_apt() {
  local attempt=0 left rc
  while :; do
    attempt=$((attempt + 1))
    left=$((deadline - SECONDS))
    [ "$left" -gt 0 ] || left=1
    limited=()
    [ "$limit" = 0 ] || limited=(timeout --kill-after=15 "$limit")
    $sudo_cmd "${limited[@]}" "$apt_get" -o DPkg::Lock::Timeout="$left" \
      -o Acquire::http::Timeout=30 -o Acquire::https::Timeout=30 "${mirror_opts[@]}" "$@" 2>&1 | tee "$out"
    rc=${PIPESTATUS[0]}
    [ "$rc" -eq 0 ] && return 0
    if [ "$rc" -eq 124 ] || [ "$rc" -eq 137 ]; then
      rc=124
      if grep -q '^Get:' "$out"; then
        slow=1
        return "$rc"
      fi
      if [ "$SECONDS" -lt "$deadline" ]; then
        echo "ci-apt-get: attempt $attempt was stopped after ${limit}s before it began a fetch, most likely waiting for an apt lock; retrying in ${retry_s}s ($((deadline - SECONDS))s left)" >&2
        sleep "$retry_s"
        [ "$SECONDS" -lt "$deadline" ] || return "$rc"
        continue
      fi
      echo "ci-apt-get: apt-get was stopped after ${limit}s before it began a fetch, and the lock wait of ${wait_s}s is over; the mirror is not blamed" >&2
      return "$rc"
    fi
    if grep -qE '^E: Could not get lock ' "$out" && [ "$SECONDS" -lt "$deadline" ]; then
      echo "ci-apt-get: attempt $attempt found an apt lock held by another process; retrying in ${retry_s}s ($((deadline - SECONDS))s left)" >&2
      sleep "$retry_s"
      [ "$SECONDS" -lt "$deadline" ] || return "$rc"
      continue
    fi
    return "$rc"
  done
}

# Run the command with its time limits: `update` as a whole, `install` as a download-only
# step under the limit and then the install itself without one.
run_command() {
  local has_install= splittable=1 download_only= a
  for a in "$@"; do
    case "$a" in
      install) has_install=1 ;;
      --download-only | -d) download_only=1 ;;
      --print-uris | -s | --simulate | --just-print | --dry-run | --no-act) splittable= ;;
    esac
  done
  if [ -n "$is_update" ]; then
    limit=$update_limit run_apt "$@"
  elif [ -n "$has_install" ] && [ -n "$splittable" ] && [ -n "$download_only" ]; then
    limit=$download_limit run_apt "$@"
  elif [ -n "$has_install" ] && [ -n "$splittable" ] && [ "$download_limit" != 0 ]; then
    limit=$download_limit run_apt --download-only "$@" || return $?
    limit=0 run_apt "$@"
  else
    limit=0 run_apt "$@"
  fi
}

# apt prints an HTTP error as "<code>  <reason>", two spaces apart, in its Err: and
# "E: Failed to fetch" lines.
refused() {
  grep -qE '[[:space:]]5[0-9]{2}  [A-Z]' "$out"
}

# Remove the *.deb files of the archives directory named on the command line.
drop_restored_archives() {
  local a dir= f
  for a in "$@"; do
    case "$a" in Dir::Cache::archives=*) dir=${a#Dir::Cache::archives=} ;; esac
  done
  [ -n "$dir" ] || return 0
  for f in "$dir"/*.deb; do
    [ -e "$f" ] || continue
    $sudo_cmd rm -f "$f"
  done
}

use_primary_archive() {
  mirror_opts=(-o "Dir::Etc::sourcelist=$fallback/sources.list"
               -o "Dir::Etc::sourceparts=$fallback/sources.list.d"
               -o "Dir::State::lists=$fallback/lists")
}

# Copy the runner's sources with the regional EC2 mirror replaced by the primary archive.
# Fails when no source names a regional mirror.
make_primary_archive_sources() {
  local tmp f
  tmp=$(mktemp -d "$fallback.XXXXXX") || return 1
  mkdir -p "$tmp/sources.list.d" "$tmp/lists/partial"
  : > "$tmp/sources.list"
  [ ! -f "$apt_etc/sources.list" ] || cp "$apt_etc/sources.list" "$tmp/sources.list"
  for f in "$apt_etc"/sources.list.d/*.list "$apt_etc"/sources.list.d/*.sources; do
    [ -f "$f" ] && cp "$f" "$tmp/sources.list.d/"
  done
  if ! grep -rqE '://[a-z0-9-]+\.(ec2\.|azure\.)?(archive|ports)\.ubuntu\.com/|mirror\+file:/etc/apt/apt-mirrors\.txt' "$tmp"; then
    rm -rf "$tmp"
    return 1
  fi
  # arm64 and the other non-x86 architectures are on ports.ubuntu.com, under /ubuntu-ports/.
  case "${APT_ARCH:-$(dpkg --print-architecture 2>/dev/null)}" in
    amd64 | i386 | '') list_mirror=http://archive.ubuntu.com/ubuntu/ ;;
    *) list_mirror=http://ports.ubuntu.com/ubuntu-ports/ ;;
  esac
  sed -i -E -e 's#://[a-z0-9-]+\.(ec2\.|azure\.)?(archive|ports)\.ubuntu\.com/#://\2.ubuntu.com/#g' \
    -e "s#mirror\\+file:/etc/apt/apt-mirrors\\.txt#$list_mirror#g" \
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

# apt-get update exits 0 when an index fetch was refused, printing W: lines, so an update is
# done only when it exited 0 and reported no 5xx.
updated_ok() {
  [ "$1" -eq 0 ] && ! refused
}

tries=0
slow_tries=0
while :; do
  rc=0
  slow=
  if [ -n "$need_update" ] && [ -z "$is_update" ]; then
    limit=$update_limit run_apt update || rc=$?
    if updated_ok "$rc"; then
      touch "$fallback/updated"
      need_update=
    elif [ "$rc" -eq 0 ]; then
      rc=100  # the command has not run: a refused update here can never end in success
    fi
  fi
  if [ "$rc" -eq 0 ]; then
    run_command "$@" || rc=$?
    if [ -n "$is_update" ] && updated_ok "$rc"; then
      [ ${#mirror_opts[@]} -eq 0 ] || touch "$fallback/updated"
      exit 0
    fi
    [ -n "$is_update" ] || [ "$rc" -ne 0 ] || exit 0
  fi
  if [ -n "$slow" ]; then
    host=$(sed -n 's#^Get:[0-9]* https\{0,1\}://\([^/ ]*\).*#\1#p' "$out" | tail -1)
    slow_tries=$((slow_tries + 1))
    if [ ${#mirror_opts[@]} -eq 0 ] && make_primary_archive_sources; then
      echo "ci-apt-get: a fetch from ${host:-the mirror} did not finish within the time limit (apt-get was stopped, no package was unpacked); using the primary Ubuntu archive for the rest of this job ($fallback)" >&2
      use_primary_archive
      drop_restored_archives "$@"
      need_update=1
      tries=0
      slow_tries=0
      continue
    fi
    if [ "$slow_tries" -lt "$slow_max" ]; then
      echo "ci-apt-get: try $slow_tries of $slow_max from ${host:-the mirror} did not finish within the time limit; trying again" >&2
      continue
    fi
    echo "ci-apt-get: $slow_tries tries from ${host:-the mirror} did not finish within the time limit, and there is no other archive to move to; giving up" >&2
    exit "$rc"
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
    drop_restored_archives "$@"
    need_update=1
    tries=0
    continue
  fi
  exit "$rc"
done
