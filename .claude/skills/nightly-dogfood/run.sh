#!/bin/bash
# Starts the nightly dogfood session (SKILL.md) headless, from the box's crontab, always as main has it:
#
#   30 10,11 * * * git -C $HOME/fcvm fetch -q origin main && bash -c "$(git -C $HOME/fcvm show origin/main:.claude/skills/nightly-dogfood/run.sh)"
#
# Both hours fire so that 03:30 Pacific is met in summer and winter time; the other one exits here. DOGFOOD_NOW=1 runs
# it at any hour. One run at a time (a lock). The session works in its own worktree, reset to origin/main, and writes
# to /mnt/fcvm-btrfs/fcvm-dogfood/<Pacific date>/<UTC start time>/: session.jsonl (the transcript), session.err,
# run.log and machines (one line per instance the session launched: `pbox <slot> <instance id>` or `gpubox <instance id> <region>`).
# Whatever is listed there and still running when the session ends is taken down here, so a timeout cannot leave a box
# billing.
#
# The session's inference goes through the box's claude-master server, as the box's interactive sessions do
# (`claude-master connect`, which holds the subscription logins and moves between them). /etc/zsh/zshenv names the server
# for zsh only, and cron runs bash, so it is read from zsh here; no address is written in the repository. On its own login
# the session hit that login's weekly limit at its first request (2026-11-21: a 429 three seconds in) and the night never
# started. DOGFOOD_ROOT overrides the output folder.
set -u
[ "$(TZ=America/Los_Angeles date +%H)" = 03 ] || [ "${DOGFOOD_NOW:-}" = 1 ] || exit 0
root=${DOGFOOD_ROOT:-/mnt/fcvm-btrfs/fcvm-dogfood}
out=$root/$(TZ=America/Los_Angeles date +%F)/$(date -u +%H%M%S)
mkdir -p "$out" || { echo "cannot create $out" >&2; exit 1; }
log() { echo "$(date -u +%FT%TZ) $*" >>"$out/run.log"; }
exec 9>"$root/.lock" || { log "not started: cannot open the lock file"; exit 1; }
flock -n 9
case $? in
  0) ;;
  1) log "another run holds the lock"; exit 0 ;;
  *) log "not started: flock failed"; exit 1 ;;
esac
repo=$HOME/fcvm wt=$HOME/src/fcvm-dogfood
export PATH=$HOME/.local/bin:$HOME/.cargo/bin:/usr/local/bin:$PATH
fail() { log "not started: $1"; exit 1; }
git -C "$repo" fetch -q origin main || fail "fetch"
# The worktree is this job's alone: whatever an interrupted night left in it is thrown away. Before anything resets it,
# it must be a real directory (not a symlink) that git lists as a worktree of $repo at exactly that path.
if [ -e "$wt" ] || [ -L "$wt" ]; then
  [ -d "$wt" ] && [ ! -L "$wt" ] || fail "$wt is not a plain directory"
  git -C "$repo" worktree list --porcelain | grep -qxF "worktree $wt" || fail "$wt is not a worktree of $repo"
  # git's list can hold a stale entry for a path another clone now occupies: ask the directory itself as well.
  [ "$(git -C "$wt" rev-parse --show-toplevel 2>/dev/null)" = "$wt" ] || fail "$wt is not its own worktree root"
  [ "$(cd "$wt" && realpath "$(git rev-parse --git-common-dir)")" = "$(realpath "$repo/.git")" ] || fail "$wt does not belong to $repo"
  git -C "$wt" checkout -q -f --detach origin/main && git -C "$wt" clean -qfd || fail "reset of $wt"
else
  git -C "$repo" worktree add -q --detach "$wt" origin/main || fail "worktree add"
fi
cd "$wt" || fail "cd"
[ "$(git rev-parse HEAD)" = "$(git rev-parse origin/main)" ] && [ -z "$(git status --porcelain)" ] || fail "$wt is not a clean origin/main"
export DOGFOOD_RUN_DIR=$out
# gpuboxes stay off the staging fleet's region and quota (us-east-1), whatever the caller's environment says.
export GPUBOX_REGION=us-west-2
# One pbox owner for the session and the cleanup below. pbox's default owner is the host plus the Claude session id,
# and `pbox down` refuses a box another owner tagged, so the cleanup (outside the session) was refused on every box.
export PBOX_OWNER="$(hostname)/dogfood-$(basename "$(dirname "$out")")-$(basename "$out")"
# claude -p stops background agents 10 minutes after the session's last turn; the 6 h timeout bounds the wait instead.
export CLAUDE_CODE_PRINT_BG_WAIT_CEILING_MS=0
: >"$out/machines"
zsh_env() { zsh -c "print -r -- \${$1-}" 2>/dev/null; }
server=${TCLAUDE_INFERENCE_SERVER:-$(zsh_env TCLAUDE_INFERENCE_SERVER)}
master=${TCLAUDE_CLAUDE_MASTER:-$(zsh_env TCLAUDE_CLAUDE_MASTER)}
launch=(claude) via="the box's own login"
if [ -n "$server" ] && [ -n "$master" ]; then
  launch=("$master" connect --server "$server" --dir "$HOME/.config/claude-master" --) via=claude-master
fi
log "start $(git rev-parse --short HEAD) via $via"
timeout -k 5m 6h "${launch[@]}" -p "/nightly-dogfood" --permission-mode bypassPermissions \
  --output-format stream-json --verbose </dev/null >"$out/session.jsonl" 2>"$out/session.err"
status=$?
# Why a session ended in error, as its last line says it (a usage limit, an API error), so run.log tells a night that never
# started from one that ran.
why=""
[ "$status" = 0 ] || why=$(tail -n 1 "$out/session.jsonl" 2>/dev/null | jq -r 'select(.is_error == true) | .result // empty' 2>/dev/null | head -c 200)
log "exit $status${why:+: $why}"
# Take down what the session launched and left running. Only instances the session recorded, by id.
while read -r kind a b; do
  case $kind in
    # `--instance` makes pbox act only while the slot still holds that instance.
    pbox) pbox down "$a" --instance "$b" >>"$out/run.log" 2>&1 && log "pbox down $a ($b)" || log "pbox down $a ($b) refused or failed" ;;
    # gpubox.sh assumes the fleet account's role itself, so the id and its region are handed to it rather than to a bare
    # aws call. A line without a region makes it look for the id in every gpubox region.
    gpubox) bash fleet/tools/gpubox.sh down "$a" ${b:+"$b"} >>"$out/run.log" 2>&1 && log "gpubox down $a ${b:-}" || log "gpubox down $a ${b:-} failed" ;;
  esac
done <"$out/machines"
exit $status
