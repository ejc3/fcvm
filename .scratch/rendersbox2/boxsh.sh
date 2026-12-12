#!/bin/bash
# boxsh.sh CMD: run CMD on the campaign's box.
source "$(dirname "$(readlink -f "$0")")/box.env"
exec timeout ${T:-120} ssh -i "$HOME/.ssh/dev_hop" -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR -o ConnectTimeout=10 -o BatchMode=yes ubuntu@"$IP" "$1"
