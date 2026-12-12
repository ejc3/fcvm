#!/bin/bash
# instate.sh: the campaign box's EC2 state, through a local forwarder to the proxy.
cd "$(dirname "$(readlink -f "$0")")"; source box.env
P=$(python3 -c 'import socket;s=socket.socket();s.bind(("127.0.0.1",0));print(s.getsockname()[1])'); C=~/.config/claude-master
PX=$(sed -nE 's#^https?://##p' <<<"${HTTPS_PROXY:-$https_proxy}" | sed 's#/$##')
socat TCP-LISTEN:$P,bind=127.0.0.1,fork OPENSSL:$PX,cafile=$C/ca.pem,cert=$C/client.pem,key=$C/client.key,verify=1 2>/dev/null & S=$!
sleep 1
HTTPS_PROXY=http://127.0.0.1:$P NO_PROXY=169.254.169.254,localhost,127.0.0.1 timeout 60 aws ec2 describe-instances --region $REGION --instance-ids $ID --query 'Reservations[].Instances[].State.Name' --output text
kill $S
