# shellcheck shell=bash
# Step times of a build.sh phase (fleet/ami/README.md, "Continuous image factory"), sourced by
# host/, tile/ and renders/build.sh. Each case arm opens with `step <name>` and marks every later
# boundary the same way; the names are fixed in the script, so the file holds no text of the log:
#
#   STEP <name> start=<unix s> seconds=<n>[ failed]
#   PHASE <phase> start=<unix s> seconds=<n> exit=<n>
#
# The first step starts when the phase does, each later one where the one before it ends, and the
# phase's EXIT trap closes the last (`steps_end`), so the steps' seconds add up to the phase's.
# A step still open when the phase fails is written with its time so far and marked failed.
# pipeline_guest.py export-steps checks every line against this grammar and the phase's names
# (PHASE_STEPS) before it uploads the file.

# steps_start: empties $S/$PHASE.steps (a builder from a base image keeps the previous build's).
steps_start() {
  STEPS_FILE=$S/$PHASE.steps
  STEP_NAME=
  PHASE_AT=$EPOCHSECONDS
  STEP_AT=$PHASE_AT
  : > "$STEPS_FILE"
}

# step NAME: ends the open step, if any, and opens NAME.
step() {
  local now=$EPOCHSECONDS
  if [ -n "$STEP_NAME" ]; then
    echo "STEP $STEP_NAME start=$STEP_AT seconds=$((now - STEP_AT))" >> "$STEPS_FILE"
    STEP_AT=$now
  fi
  STEP_NAME=$1
}

# steps_end RC: from the EXIT trap. Writes nothing to standard output, whose last line is the
# phase's own last word.
steps_end() {
  local now=$EPOCHSECONDS mark=
  [ -n "${STEPS_FILE:-}" ] || return 0
  [ "$1" = 0 ] || mark=" failed"
  if [ -n "$STEP_NAME" ]; then
    echo "STEP $STEP_NAME start=$STEP_AT seconds=$((now - STEP_AT))$mark" >> "$STEPS_FILE"
  fi
  echo "PHASE $PHASE start=$PHASE_AT seconds=$((now - PHASE_AT)) exit=$1" >> "$STEPS_FILE"
  STEPS_FILE=
}
