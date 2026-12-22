#!/bin/bash
# gpubox: a leased g4dn.metal (8 T4 on vfio-pci, fcvm built, gpu profile set up, renderer
# warmed) from the fleet's GPU host AMI, in the fcvm-fleet account, for one agent's GPU work.
# The image carries no Rust toolchain (the fleet's hosts run no cargo), so once a box is ready
# `up` and `wait` install the checkout's pinned one for the ubuntu user (rustup, then
# `rustup toolchain install` in /home/ubuntu/fcvm, which reads rust-toolchain.toml), skipped
# when ~/.cargo/bin/cargo exists. A failed install fails `up` and `wait`.
#
#   gpubox.sh up [--hours N] [--owner NAME] [--no-wait]
#                                  launch (spot, then on demand), wait until ready, print
#                                  "<instance id> <region>"; progress goes to stderr
#   gpubox.sh wait <id>            wait until ready: GPUs on vfio-pci and the store restored
#   gpubox.sh run <id> [-u] <cmd>  run a shell command as root (-u: as ubuntu, the fcvm user,
#                                  with VFIO's memlock and the user's runtime dir); prints
#                                  stdout and stderr, exits with the command's status
#   gpubox.sh copy <id>:<remote> <local>   copy a file off the box (through the asset bucket)
#   gpubox.sh copy <local> <id>:<remote>   copy a file onto the box
#   gpubox.sh extend <id> <hours>  move the lease end to <hours> from now
#   gpubox.sh down <id> [<region>] terminate exactly that instance
#   gpubox.sh list                 every gpubox in every gpubox region: id, region, state,
#                                  owner, lease end, market, launch time
#
# Region: GPUBOX_REGION, default us-west-2, where agents' boxes live so they never take the
# staging fleet's quota (the fleet runs in us-east-1). `up` launches from the newest host AMI in
# that region (the image factory builds in us-west-2 and copies each release to us-east-1, ejc3/aws
# fcvm-fleet-ami-pipeline.tf). The other commands find the
# box by id in us-west-2 or us-east-1 (GPUBOX_REGIONS); `down` also takes the region `up`
# printed, and then looks only there.
#
# Access is SSM Run Command only: the fleet's security group admits TCP 443 and nothing
# else, and stays that way. Output of one `run` is cut by SSM at 24,000 characters; write
# large output to a file and `copy` it. A command's limit is GPUBOX_TIMEOUT seconds (3600).
#
# The lease: every box powers itself off at its lease end (a systemd timer written at first
# boot) and powering off terminates it, so a forgotten box stops costing money then. Default
# 4 hours, at most 24; `extend` moves it. Only instances tagged Purpose=fcvm-fleet-gpubox are
# acted on, so the fleet's own hosts, groups and services are never touched.
#
# IPv6: the interface gets a delegated /80 and no address, so the first boot gives the host
# <prefix>::1 as its global address (tests that need the host to have one fail without it, #2201).
#
# Credentials: assumes fcvm-fleet-terraform (named in SSM /infra/fcvm-fleet, us-west-1) unless
# the environment already holds that role's credentials (or GPUBOX_USE_ENV=1 says to use them).
# That role may only drive gpuboxes, and a box runs as fcvm-fleet-gpubox, which reads the
# release artifacts and no secret (ejc3/aws#922): the fleet's host role reads its certificate
# and the agents' token, and a gpubox needs neither (its agent unit starts only with the
# agent.env a fleet host's boot writes).
# Quota (2026-11-07): G spot 192 vCPU and G on demand 384 in us-west-2 and in us-east-1, two
# and four g4dn.metal. In us-east-1, the staging region, they are shared with the wall's host and
# its on-demand tiles, and `up` there goes through the wall's reserve (g-admission.sh). In
# us-west-2 the image factory's builders share them, and there is no reserve.
set -euo pipefail
REGION=${GPUBOX_REGION:-us-west-2}
REGIONS=${GPUBOX_REGIONS:-us-west-2 us-east-1}
S3REGION=us-east-2
PURPOSE=fcvm-fleet-gpubox
TYPE=g4dn.metal

say() { echo "gpubox: $*" >&2; }
die() { say "$*"; exit 1; }
A() { aws --region "$REGION" "$@"; }
now() { date +%s; }

# Already the fleet's role (a caller that assumed it): use those credentials.
if [ -n "${AWS_SESSION_TOKEN:-}" ] && aws sts get-caller-identity --query Arn --output text 2>/dev/null | grep -q ':assumed-role/fcvm-fleet-terraform/'; then
  GPUBOX_USE_ENV=1
fi
if [ "${GPUBOX_USE_ENV:-}" != 1 ]; then
  p=$(aws ssm get-parameter --region us-west-1 --name /infra/fcvm-fleet --query Parameter.Value --output text)
  unset AWS_ACCESS_KEY_ID AWS_SECRET_ACCESS_KEY AWS_SESSION_TOKEN
  c=$(aws sts assume-role --role-arn "$(jq -r .terraform_role <<<"$p")" --role-session-name "gpubox-${USER:-agent}" \
        --duration-seconds 3600 --query Credentials --output json)
  AWS_ACCESS_KEY_ID=$(jq -r .AccessKeyId <<<"$c")
  AWS_SECRET_ACCESS_KEY=$(jq -r .SecretAccessKey <<<"$c")
  AWS_SESSION_TOKEN=$(jq -r .SessionToken <<<"$c")
  export AWS_ACCESS_KEY_ID AWS_SECRET_ACCESS_KEY AWS_SESSION_TOKEN
  unset p c
fi
ACCOUNT=$(aws sts get-caller-identity --query Account --output text)
BUCKET=fcvm-fleet-assets-$ACCOUNT

# The live release's host image in REGION, unless GPUBOX_AMI names one: the publisher's record of
# the release's ids in every region (SSM /fcvm-fleet/ami-release-copies), else the release itself
# (/fcvm-fleet/ami-release, which names us-east-1), both in us-east-1. Nothing else: a validated
# image is not necessarily released (a publication can fail after tagging it), and a factory
# candidate never is. A release-gate drill is restricted to staging: its ordinary predecessor
# is used instead, and a drill copy record is ignored. Only one predecessor is inspected.
# Prints nothing when neither names an available image there.
host_ami() {
  local id q selection drill_filter
  [ -n "${GPUBOX_AMI:-}" ] && { echo "$GPUBOX_AMI"; return; }
  # An older release or copy record can identify a drill by source alone. Retain earlier
  # sources when the image publisher rebuilds the two drills on a new release.
  drill_filter='def drill:
    ((.build_id // "") | startswith("reviewed-release-gate-drill:") or startswith("reviewed-no-agent-drill:"))
    or .source_sha == "7457a0ff977a3471f4e8a2502b8248417576f737"
    or .source_sha == "c3831f6c43313e36db9ef461df87d6620755c6b4"
    or .source_sha == "415ea4bdcfee38f17f6222a2f2f1f1905ebeceff"
    or .source_sha == "df10f45d90593abdb70b564f1fb44042ce2144fc";'
  for q in "/fcvm-fleet/ami-release-copies .images[\$r].host" "/fcvm-fleet/ami-release .host_amis[\$r].x86_64"; do
    selection='select(drill | not)'
    if [ "${q%% *}" = /fcvm-fleet/ami-release ]; then
      selection='if drill then
        select((.generation | type) == "number") | . as $active | .previous |
        select(type == "object" and (.generation | type) == "number" and .generation < $active.generation)
        else . end | select(drill | not)'
    fi
    id=$(aws --region us-east-1 ssm get-parameter --name "${q%% *}" --query Parameter.Value --output text 2>/dev/null \
      | jq -r --arg r "$REGION" "$drill_filter $selection | ${q#* } // empty" 2>/dev/null || true)
    if [[ "$id" =~ ^ami-[0-9a-f]{17}$ ]] && [ "$(A ec2 describe-images --image-ids "$id" --query 'Images[0].State' --output text 2>/dev/null || true)" = available ]; then
      echo "$id"; return
    fi
  done
}

# Refuse anything that is not a gpubox: the fleet's hosts and tiles carry other Purpose tags.
# check_box ID [REGION]: find the box in REGION, or else in the first of REGIONS that has it,
# and act in that region from then on.
check_box() {
  local purpose r where=${2:-$REGIONS}
  for r in $where; do
    purpose=$(aws --region "$r" ec2 describe-instances --instance-ids "$1" --query "Reservations[0].Instances[0].Tags[?Key=='Purpose']|[0].Value" --output text 2>/dev/null) \
      || continue
    [ "$purpose" = "$PURPOSE" ] || die "$1 is not a gpubox (Purpose=$purpose); refusing"
    REGION=$r
    return 0
  done
  die "no instance $1 in $where"
}

ssm() { # id, command: print output, return the command's exit status
  local cid st code
  cid=$(A ssm send-command --instance-ids "$1" --document-name AWS-RunShellScript \
        --parameters "$(jq -nc --arg c "$2" --arg t "${GPUBOX_TIMEOUT:-3600}" '{commands:[$c], executionTimeout:[$t]}')" \
        --timeout-seconds 600 --query Command.CommandId --output text) \
    || { say "$1 took no command (SSM may not reach it yet: gpubox.sh wait $1)"; return 1; }
  while :; do
    st=$(A ssm get-command-invocation --command-id "$cid" --instance-id "$1" --query Status --output text 2>/dev/null || echo Pending)
    case "$st" in Pending|InProgress|Delayed) sleep 2 ;; *) break ;; esac
  done
  A ssm get-command-invocation --command-id "$cid" --instance-id "$1" --output json \
    | jq -r '.StandardOutputContent, (.StandardErrorContent | select(. != "") | "--- stderr ---\n" + .)' | sed '${/^$/d}'
  code=$(A ssm get-command-invocation --command-id "$cid" --instance-id "$1" --query ResponseCode --output text)
  [ "$st" = Success ] || say "command $st (exit $code)"
  return "$([ "$code" -ge 0 ] 2>/dev/null && echo "$code" || echo 1)"
}

# The pinned toolchain for the ubuntu user, from the checkout's rust-toolchain.toml. The fleet's
# host image has none on purpose, so a gpubox gets it here and the fleet's hosts stay without.
# Only the rustup bootstrap is skipped when cargo exists: the proxy appears before the pinned
# toolchain is downloaded, so a retry after a failed download must still install it (rustup
# makes that a no-op when it is there).
TOOLCHAIN_INSTALL='if sudo -u ubuntu -H test -x /home/ubuntu/.cargo/bin/cargo; then echo "rustup already installed"; else
  sudo -u ubuntu -H bash -c "set -euo pipefail
    curl --proto =https --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain none"
fi
sudo -u ubuntu -H bash -c "set -euo pipefail
  cd /home/ubuntu/fcvm && /home/ubuntu/.cargo/bin/rustup toolchain install"'

wait_ready() {
  local t0=$1 id=$2 st
  until [ "$(A ssm describe-instance-information --filters Key=InstanceIds,Values="$id" --query 'InstanceInformationList[0].PingStatus' --output text 2>/dev/null)" = Online ]; do
    [ "$(A ec2 describe-instances --instance-ids "$id" --query 'Reservations[0].Instances[0].State.Name' --output text)" = running ] \
      || [ "$(A ec2 describe-instances --instance-ids "$id" --query 'Reservations[0].Instances[0].State.Name' --output text)" = pending ] \
      || die "$id is no longer running"
    sleep 5
  done
  say "SSM online after $(( $(now) - t0 )) s"
  while :; do
    st=$(ssm "$id" "systemctl is-active fcvm-fleet-vfio.service fcvm-fleet-store.service | paste -sd' '" 2>/dev/null | head -1 || true)
    case "$st" in
      "active active") break ;;
      *failed*) ssm "$id" "journalctl -u fcvm-fleet-vfio -u fcvm-fleet-store --no-pager -o cat | tail -20" >&2 || true; die "$id: boot units failed ($st)" ;;
    esac
    sleep 10
  done
  local gpus tc0
  gpus=$(ssm "$id" "wc -l < /run/fcvm-fleet/gpus")
  tc0=$(now)
  ssm "$id" "$TOOLCHAIN_INSTALL" >&2 \
    || die "$id: installing the Rust toolchain failed (output above); the box is up but make targets that build will not work. Retry with: gpubox.sh wait $id"
  say "ready after $(( $(now) - t0 )) s: $gpus GPUs on vfio-pci, store restored, Rust toolchain in $(( $(now) - tc0 )) s"
}

lease_userdata() { # lease end, "YYYY-MM-DD HH:MM:SS"
  cat <<EOF
#!/bin/bash
# gpubox lease: power off (and so terminate) at the lease end.
cat > /etc/systemd/system/gpubox-lease.service <<'X'
[Unit]
Description=gpubox lease end: power off, which terminates the instance
[Service]
Type=oneshot
ExecStart=/usr/bin/systemctl poweroff
X
cat > /etc/systemd/system/gpubox-lease.timer <<'X'
[Unit]
Description=gpubox lease end
[Timer]
OnCalendar=$1 UTC
Persistent=true
AccuracySec=1s
[Install]
WantedBy=timers.target
X
systemctl daemon-reload
systemctl enable --now gpubox-lease.timer
EOF
  cat <<'EOF'
# gpubox host address: <prefix>::1 of the IPv6 prefix EC2 delegates to the interface. The box
# is launched with Ipv6PrefixCount=1, which gives the interface a prefix and no address, so the
# host had no global IPv6 address and tests that need one failed only here (#2201). A fleet host's
# agent puts the same address there for its aggregator (src/fleet/agent/addr.rs); fcvm never gives
# a VM a prefix's address 0 or 1.
t=$(curl -fsS -m 5 -X PUT -H 'X-aws-ec2-metadata-token-ttl-seconds: 300' http://169.254.169.254/latest/api/token)
imds() { curl -fsS -m 5 -H "X-aws-ec2-metadata-token: $t" "http://169.254.169.254/latest/meta-data/$1"; }
pfx=$(imds "network/interfaces/macs/$(imds mac)/ipv6-prefix" | head -1)
a=$(python3 -c 'import ipaddress,sys; print(ipaddress.ip_network(sys.argv[1], strict=False).network_address + 1)' "$pfx")
dev=""
for _ in $(seq 1 120); do
  dev=$(ip -6 route show default | awk '{for (i = 1; i < NF; i++) if ($i == "dev") {print $(i + 1); exit}}')
  [ -n "$dev" ] && break
  sleep 1
done
if [ -n "$a" ] && [ -n "$dev" ] && ip -6 addr replace "$a/128" dev "$dev" nodad; then
  echo "gpubox: host address $a on $dev"
else
  echo "gpubox: no host IPv6 address (prefix '$pfx', interface '$dev')" >&2
fi
EOF
}

# Admission through the wall's reserve: fleet/tools/g-admission.sh, which applies it only in the
# staging region (us-east-1); a box elsewhere takes no lock and writes no ledger entry.
# shellcheck disable=SC2034  # read by g-admission.sh
GA_WHAT=$TYPE
# shellcheck source=g-admission.sh
. "$(dirname "$0")/g-admission.sh"

case "${1:-}" in
up)
  shift; hours=4; owner=${GPUBOX_OWNER:-${USER:-agent}}; wait=1
  while [ $# -gt 0 ]; do
    case "$1" in
      --hours) hours=$2; shift 2 ;;
      --owner) owner=$2; shift 2 ;;
      --no-wait) wait=0; shift ;;
      *) die "unknown option $1" ;;
    esac
  done
  [[ "$hours" =~ ^[0-9]+$ ]] && [ "$hours" -ge 1 ] && [ "$hours" -le 24 ] || die "--hours must be 1 to 24"
  lease=$(date -u -d "+$hours hours" '+%Y-%m-%d %H:%M:%S')
  # Zones: GPUBOX_AZS, or those of the region that offer g4dn.metal, in order.
  AZS=${GPUBOX_AZS:-$(A ec2 describe-instance-type-offerings --location-type availability-zone \
    --filters Name=instance-type,Values=$TYPE --query 'InstanceTypeOfferings[].Location' --output text | tr '\t' '\n' | sed "s/^$REGION//" | sort | paste -sd' ')}
  [ -n "$AZS" ] || die "no zone in $REGION offers $TYPE"
  ami=$(host_ami); [ -n "$ami" ] || die "the release names no available host image in $REGION (its copy may still be pending); GPUBOX_AMI=<ami> picks one"
  image_in_region "$ami" || exit 1
  sg=$(A ec2 describe-security-groups --filters Name=group-name,Values=fcvm-fleet --query 'SecurityGroups[0].GroupId' --output text)
  ud=$(lease_userdata "$lease")
  t0=$(now); id=""
  errf=$(mktemp)
  admit_lock || die "no admission: the lock in s3://$BUCKET/$ADMIT_LOCK could not be taken"
  trap admit_unlock EXIT
  for market in spot on-demand; do
    room_for "$market" 96 || continue
    for az in $AZS; do
      subnet=$(A ec2 describe-subnets --filters Name=tag:Name,Values="fcvm-fleet-${REGION}${az}" --query 'Subnets[0].SubnetId' --output text)
      mo=(); [ "$market" = spot ] && mo=(--instance-market-options 'MarketType=spot,SpotOptions={SpotInstanceType=one-time,InstanceInterruptionBehavior=terminate}')
      admit_held || die "the admission lock was broken, or held too long to launch under it; nothing launched, run up again"
      if id=$(A ec2 run-instances --image-id "$ami" --instance-type $TYPE "${mo[@]}" \
          --instance-initiated-shutdown-behavior terminate \
          --network-interfaces "DeviceIndex=0,SubnetId=$subnet,Groups=$sg,AssociatePublicIpAddress=true,Ipv6PrefixCount=1,DeleteOnTermination=true" \
          --iam-instance-profile Name=fcvm-fleet-gpubox \
          --metadata-options HttpTokens=required,HttpPutResponseHopLimit=1,HttpEndpoint=enabled \
          --user-data "$ud" \
          --tag-specifications "ResourceType=instance,Tags=[{Key=Name,Value=gpubox-$owner},{Key=Purpose,Value=$PURPOSE},{Key=Owner,Value=$owner},{Key=LeaseUntil,Value=${lease/ /T}Z},{Key=Market,Value=$market},$ADMISSION_TAG]" \
          --query 'Instances[0].InstanceId' --output text 2>"$errf"); then
        break 2
      fi
      grep -q -E 'InsufficientInstanceCapacity|MaxSpotInstanceCountExceeded|VcpuLimitExceeded|SpotMaxPriceTooLow|Unsupported' "$errf" \
        || { cat "$errf" >&2; rm -f "$errf"; ga_staging || die "run-instances failed in $REGION"
             admit_abandon; die "run-instances failed in $REGION; the admission lock is kept until stale in case it launched"; }
      say "no $market $TYPE in ${REGION}${az}: $(grep -o -E '\(([A-Za-z]+)\)' "$errf" | head -1)"
      id=""
    done
  done
  rm -f "$errf"
  [ -n "$id" ] || die "no $TYPE capacity or quota in $REGION, spot or on demand$(ga_staging && echo ", that leaves the wall's host its room")"
  ledger_add "$id" "$market" 96 || { A ec2 terminate-instances --instance-ids "$id" >/dev/null || admit_abandon; die "$id's admission could not be recorded: terminated it, or kept the lock until stale if that failed"; }
  admit_unlock; trap - EXIT
  say "launched $id ($market, ${REGION}${az}, $ami), lease until $lease UTC"
  [ "$wait" = 0 ] || wait_ready "$t0" "$id"
  echo "$id $REGION"
  ;;
wait) check_box "$2"; wait_ready "$(now)" "$2" ;;
run)
  id=$2; shift 2; check_box "$id"
  if [ "${1:-}" = -u ]; then
    shift
    q=$(printf '%q' "$*")
    ssm "$id" "prlimit --memlock=unlimited:unlimited sudo -u ubuntu -H XDG_RUNTIME_DIR=/run/user/\$(id -u ubuntu) bash -lc $q"
  else
    ssm "$id" "$*"
  fi
  ;;
copy)
  src=$2; dst=$3; key=gpubox/$(date +%s)-$$-$RANDOM
  if [[ "$src" == i-*:* ]]; then
    id=${src%%:*}; remote=${src#*:}; check_box "$id"
    put=$(python3 -c 'import boto3,sys; print(boto3.client("s3",region_name=sys.argv[1]).generate_presigned_url("put_object",Params={"Bucket":sys.argv[2],"Key":sys.argv[3]},ExpiresIn=3000))' "$S3REGION" "$BUCKET" "$key")
    ssm "$id" "curl -fsS --retry 3 -X PUT --upload-file $(printf '%q' "$remote") '$put'" >/dev/null || die "upload from $id failed"
    aws --region "$S3REGION" s3 cp --only-show-errors "s3://$BUCKET/$key" "$dst"
  elif [[ "$dst" == i-*:* ]]; then
    id=${dst%%:*}; remote=${dst#*:}; check_box "$id"
    aws --region "$S3REGION" s3 cp --only-show-errors "$src" "s3://$BUCKET/$key"
    get=$(aws --region "$S3REGION" s3 presign "s3://$BUCKET/$key" --expires-in 3000)
    ssm "$id" "curl -fsS --retry 3 -o $(printf '%q' "$remote") '$get'" >/dev/null || { aws --region "$S3REGION" s3 rm --only-show-errors "s3://$BUCKET/$key"; die "download to $id failed"; }
  else
    die "copy <id>:<remote> <local> | copy <local> <id>:<remote>"
  fi
  aws --region "$S3REGION" s3 rm --only-show-errors "s3://$BUCKET/$key"
  ;;
extend)
  id=$2; hours=$3; check_box "$id"
  [[ "$hours" =~ ^[0-9]+$ ]] && [ "$hours" -ge 1 ] && [ "$hours" -le 24 ] || die "hours must be 1 to 24"
  lease=$(date -u -d "+$hours hours" '+%Y-%m-%d %H:%M:%S')
  ssm "$id" "sed -i 's/^OnCalendar=.*/OnCalendar=$lease UTC/' /etc/systemd/system/gpubox-lease.timer && systemctl daemon-reload && systemctl restart gpubox-lease.timer && systemctl list-timers gpubox-lease.timer --no-pager | sed -n 2p" >&2
  A ec2 create-tags --resources "$id" --tags "Key=LeaseUntil,Value=${lease/ /T}Z"
  say "lease until $lease UTC"
  ;;
down)
  id=$2; check_box "$id" "${3:-}"
  A ec2 terminate-instances --instance-ids "$id" --query 'TerminatingInstances[0].CurrentState.Name' --output text >&2
  ;;
list)
  for r in $REGIONS; do
    aws --region "$r" ec2 describe-instances --filters Name=tag:Purpose,Values=$PURPOSE Name=instance-state-name,Values=pending,running,stopping,shutting-down \
      --query "Reservations[].Instances[].[InstanceId,State.Name,Tags[?Key=='Owner']|[0].Value,Tags[?Key=='LeaseUntil']|[0].Value,Tags[?Key=='Market']|[0].Value,LaunchTime]" --output text \
      | awk -F '\t' -v r="$r" 'NF {$1 = $1 OFS r; print}' OFS='\t'
  done
  ;;
*) sed -n '2,/^set -euo pipefail$/p' "$0" | sed '$d'; exit 2 ;;
esac
