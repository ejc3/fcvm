#!/usr/bin/env bash
# Print the trust class of this CI run: nothing outside CI, "main" for a run of
# the default branch (or a tag), "pr" for everything else.
#
# A self-hosted runner outlives its jobs, so whatever a job writes to a path
# keyed only by the checkout (the cargo target directory, the ghcr layer cache)
# is read by the next job. A pull_request job runs code from the PR, so what it
# writes must not be read by a job that has write tokens or environment secrets
# (push to main, kernels.yml, the fleet viewer smoke). Each class keeps its own
# warm cache; a class is never keyed per branch.
#
# Anything this script cannot place as a trusted event on main is "pr": an
# unknown event, a push to another branch and a workflow_dispatch on a branch
# all run code that main has not reviewed.
set -euo pipefail

event="${GITHUB_EVENT_NAME:-}"
ref="${GITHUB_REF:-}"

if [ -z "$event" ]; then
	exit 0
fi

case "$event" in
	push | workflow_dispatch | workflow_run | schedule | release | merge_group)
		case "$ref" in
			refs/heads/main | refs/tags/*)
				echo main
				exit 0
				;;
		esac
		;;
esac
echo pr
