#!/bin/bash
# Build the fcvm fleet AMIs in the fcvm-fleet account (design: docs/fleet/ARCHITECTURE.md,
# "Hosts and capacity" and "EC2 tiles"). Runs where the account's Terraform role can be
# assumed, with its credentials in the environment. The builders have no SSH (the fleet's
# security group admits TCP 443 only): everything goes through SSM Run Command, and files
# reach them through presigned S3 URLs, since Ubuntu's images carry no AWS CLI.
#
#   build-ami.sh launch host|tile|renders   launch a builder, print its instance id
#   build-ami.sh push   <id>                copy fleet/ami to /opt/fleet-ami on the builder
#   build-ami.sh env    <id> K=V...         write /var/lib/fleet-ami/env (read by the phases)
#   build-ami.sh start  <id> <script> <phase>   run a phase detached (logs in /var/log/fleet-ami)
#   build-ami.sh wait   <id> <phase>        wait for <phase>.done or .failed, print the log tail
#   build-ami.sh sh     <id> <command>      run a command and print its output
#   build-ami.sh reboot <id>                reboot and wait until SSM answers from the new boot
#   build-ami.sh image  <id> <name>         create the AMI (instance reboots), wait until available
#   build-ami.sh put-url <key>              presigned PUT URL for s3://<assets>/<key> (6 h)
#   build-ami.sh get-url <key>              presigned GET URL for s3://<assets>/<key> (6 h)
#
# Environment: REGION (default us-west-2), SUBNET (default: the fleet subnet in <REGION>a),
# BASE_AMI (launch from an earlier fleet AMI instead of Ubuntu 24.04, to revise it).
set -euo pipefail
REGION=${REGION:-us-west-2}   # off the staging fleet's region and quota (us-east-1)
HERE=$(cd "$(dirname "$0")" && pwd)
ACCOUNT=$(aws sts get-caller-identity --query Account --output text)
BUCKET=fcvm-fleet-assets-$ACCOUNT
A() { aws --region "$REGION" "$@"; }
S3REGION=${S3REGION:-us-east-2}   # the asset bucket is in the home region
S3() { aws --region "$S3REGION" "$@"; }
say() { echo "build-ami: $*" >&2; }
now() { date +%s; }
# A builder is a G instance: in the wall's host region (us-east-1) it goes through the wall's reserve.
# shellcheck source=../tools/g-admission.sh
. "$HERE/../tools/g-admission.sh"

ubuntu_ami() { A ssm get-parameter --name "/aws/service/canonical/ubuntu/server/24.04/stable/current/${1:-amd64}/hvm/ebs-gp3/ami-id" --query Parameter.Value --output text; }
subnet() {
  [ -n "${SUBNET:-}" ] && { echo "$SUBNET"; return; }
  A ec2 describe-subnets --filters Name=tag:Name,Values="fcvm-fleet-${REGION}${AZ_SUFFIX:-a}" --query 'Subnets[0].SubnetId' --output text
}
sg() { A ec2 describe-security-groups --filters Name=group-name,Values=fcvm-fleet --query 'SecurityGroups[0].GroupId' --output text; }

ssm_send() { # id, command[, delivery timeout s] -> command id
  local params; params=$(jq -nc --arg c "$2" '{commands: [$c], executionTimeout: ["7200"]}')
  A ssm send-command --instance-ids "$1" --document-name AWS-RunShellScript --parameters "$params" \
    --timeout-seconds "${3:-600}" --query Command.CommandId --output text
}
ssm_sh() { # id, command: wait and print stdout and stderr; exit with its status
  # A status read that fails is not "Pending". On 2026-11-18 every read of a part upload that had
  # already succeeded failed, and a loop that took each failure for Pending waited two hours. The
  # call is bounded by the command's own lifetime (delivery 600 s plus execution 7200 s), and
  # SSM_STATUS_FAILURES reads that fail in a row end it with the last error (the first few seconds
  # after send-command can answer InvocationDoesNotExist).
  # Only stdout is the status: the CLI can write a warning to stderr on a successful call.
  local cid st err failed=0 end
  cid=$(ssm_send "$1" "$2") || return 1
  end=$(($(now) + 7860))
  err=$(mktemp)
  while :; do
    if st=$(A ssm get-command-invocation --command-id "$cid" --instance-id "$1" --query Status --output text 2>"$err"); then
      failed=0
      case "$st" in Pending|InProgress|Delayed) ;; *) break ;; esac
    else
      failed=$((failed + 1))
      [ "$failed" -lt "${SSM_STATUS_FAILURES:-20}" ] || {
        echo "ssm_sh: $failed status reads of $cid failed in a row: $(tail -n 1 "$err")" >&2; rm -f "$err"; return 1; }
    fi
    [ "$(now)" -lt "$end" ] || { echo "ssm_sh: $cid is still ${st:-unread} after its lifetime" >&2; rm -f "$err"; return 1; }
    sleep "${SSM_POLL:-3}"
  done
  rm -f "$err"
  A ssm get-command-invocation --command-id "$cid" --instance-id "$1" --query '[StandardOutputContent,StandardErrorContent]' --output text
  [ "$st" = Success ]
}
# within END ARGS...: aws in REGION, killed at END (epoch seconds); fails once END has passed.
within() { local t=$(($1 - $(now))); shift; [ "$t" -gt 0 ] || return 1; timeout "$t" aws --region "$REGION" "$@"; }
# ssm_try ID COMMAND SECONDS: ssm_sh that gives up after SECONDS. A command the agent never
# picks up (an instance that did not come back from a reboot) stays Pending until its delivery
# timeout, and ssm_sh waits all of it. Every AWS call is bounded by the time left, and output
# that arrives after it is refused.
ssm_try() {
  local cid st out params end=$(($(now) + $3))
  params=$(jq -nc --arg c "$2" '{commands: [$c], executionTimeout: ["7200"]}')
  cid=$(within "$end" ssm send-command --instance-ids "$1" --document-name AWS-RunShellScript \
    --parameters "$params" --timeout-seconds 30 --query Command.CommandId --output text) || return 1
  while :; do
    st=$(within "$end" ssm get-command-invocation --command-id "$cid" --instance-id "$1" --query Status --output text 2>/dev/null) || st=Pending
    case "$st" in Pending|InProgress|Delayed) [ "$(now)" -lt "$end" ] || return 1; sleep 1 ;; *) break ;; esac
  done
  [ "$st" = Success ] || return 1
  out=$(within "$end" ssm get-command-invocation --command-id "$cid" --instance-id "$1" \
    --query StandardOutputContent --output text) || return 1
  [ "$(now)" -lt "$end" ] || return 1
  printf '%s\n' "$out"
}
wait_ssm() {
  for _ in $(seq 1 120); do
    [ "$(A ssm describe-instance-information --filters Key=InstanceIds,Values="$1" --query 'InstanceInformationList[0].PingStatus' --output text 2>/dev/null)" = Online ] && return 0
    sleep 10
  done
  echo "SSM never came online on $1" >&2; return 1
}

# Pages mode's host type: the only type `launch renders` starts.
RENDERS_TYPE=m8gd.metal-24xl

case "$1" in
launch)
  kind=$2
  case "$kind" in
    host) type=${TYPE:-g4dn.metal}; profile=fcvm-fleet-host; size=96; arch=amd64 ;;
    tile) type=${TYPE:-g4dn.xlarge}; profile=fcvm-fleet-tile; size=32; arch=amd64 ;;
    # Pages mode's host (fleet/ami/renders): the type it runs on, arm64, with the GPU host's
    # instance profile (store parts from the asset bucket). The root holds the checkout and the
    # packed store; its Kitesurf tree is the size no build has recorded yet, so it has room.
    renders) type=${TYPE:-$RENDERS_TYPE}; profile=fcvm-fleet-host; size=128; arch=arm64
      # It launches outside the wall's G reserve, so it is the renders host's type or nothing.
      [ "$type" = "$RENDERS_TYPE" ] || { say "$type is not the renders host type ($RENDERS_TYPE): nothing launched"; exit 2; } ;;
    *) echo "launch host|tile|renders" >&2; exit 2 ;;
  esac
  # A host builder gets an IPv6 prefix, as a fleet host does: build.sh's root warm-up
  # (warm-root.sh) launches a routed VM at an address in it.
  net="DeviceIndex=0,SubnetId=$(subnet),Groups=$(sg),AssociatePublicIpAddress=true,DeleteOnTermination=true"
  [ "$kind" = host ] && net="$net,Ipv6PrefixCount=1"
  vcpus=$(A ec2 describe-instance-types --instance-types "$type" --query 'InstanceTypes[0].VCpuInfo.DefaultVCpus' --output text)
  [[ "$vcpus" =~ ^[0-9]+$ ]] || { say "no vCPU count for $type"; exit 1; }
  ami=${BASE_AMI:-$(ubuntu_ami "$arch")}
  [[ "$ami" == ami-* ]] || { say "no base AMI"; exit 1; }
  image_in_region "$ami" || exit 1
  # A renders builder (RENDERS_TYPE, checked above) is a Standard instance: the wall's G reserve
  # and its ledger do not count it.
  if [ "$kind" = renders ] && [ "$type" = "$RENDERS_TYPE" ]; then
    admit_lock() { :; }; admit_held() { :; }; admit_unlock() { :; }; admit_abandon() { :; }
    room_for() { :; }; ledger_add() { :; }
  fi
  # shellcheck disable=SC2034  # read by g-admission.sh
  owner=ami-build-$kind GA_WHAT="$type builder"
  admit_lock || { say "no admission: the lock in s3://$BUCKET/$ADMIT_LOCK could not be taken"; exit 1; }
  trap admit_unlock EXIT
  room_for on-demand "$vcpus" || exit 1
  admit_held || { say "the admission lock was broken, or held too long to launch under it; nothing launched"; exit 1; }
  id=$(A ec2 run-instances --image-id "$ami" --instance-type "$type" \
    --network-interfaces "$net" --iam-instance-profile Name=$profile \
    --metadata-options HttpTokens=required,HttpPutResponseHopLimit=1,HttpEndpoint=enabled \
    --block-device-mappings "[{\"DeviceName\":\"/dev/sda1\",\"Ebs\":{\"VolumeSize\":$size,\"VolumeType\":\"gp3\",\"DeleteOnTermination\":true}}]" \
    --tag-specifications "ResourceType=instance,Tags=[{Key=Name,Value=fcvm-fleet-ami-builder-$kind},{Key=Purpose,Value=fcvm-fleet-ami-build},$ADMISSION_TAG]" \
    --query 'Instances[0].InstanceId' --output text) ||
    { admit_abandon; say "run-instances failed in $REGION; the admission lock is kept until stale in case it launched"; exit 1; }
  ledger_add "$id" on-demand "$vcpus" || { A ec2 terminate-instances --instance-ids "$id" >/dev/null || admit_abandon; say "$id's admission could not be recorded: terminated it, or kept the lock until stale if that failed"; exit 1; }
  admit_unlock; trap - EXIT
  echo "$id"
  A ec2 wait instance-running --instance-ids "$id" >&2
  wait_ssm "$id" >&2
  ;;
push)
  key=ami-build/$(date -u +%Y%m%dT%H%M%S)-fleet-ami.tgz
  tar -C "$HERE/.." -czf - ami | S3 s3 cp - "s3://$BUCKET/$key" --only-show-errors
  url=$(S3 s3 presign "s3://$BUCKET/$key" --expires-in 3600)
  ssm_sh "$2" "rm -rf /opt/fleet-ami && mkdir -p /opt && curl -fsS '$url' | tar -xz -C /opt && mv /opt/ami /opt/fleet-ami && ls /opt/fleet-ami"
  ;;
env)
  id=$2; shift 2
  body=$(printf '%s\n' "$@" | sed "s/'/'\\\\''/g; s/^\([A-Z_]*\)=\(.*\)$/\1='\2'/")
  ssm_sh "$id" "mkdir -p /var/lib/fleet-ami && umask 077 && cat > /var/lib/fleet-ami/env <<'XEOF'
$body
XEOF
cut -d= -f1 /var/lib/fleet-ami/env"
  ;;
start)
  # The phase clears its own markers too, but only once it runs; until then `wait` would
  # read the previous run's (a repeated phase, or a builder from a BASE_AMI).
  # One phase at a time. The start takes /var/lib/fleet-ami/phase.lock on fd 9 and keeps it
  # through clearing the markers and the launch; the detached wrapper inherits fd 9 and holds the
  # lock until its phase exits, and runs the phase with fd 9 closed so nothing the phase leaves
  # running keeps it. A start while it is held fails and touches no marker. A phase outlives the
  # run that started it, and on 2026-11-16 a resumed build started prep again beside the first:
  # both ran update-grub, one removed grub.cfg.new while the other installed it, grub.cfg was
  # left empty, and the builder never booted again.
  ssm_sh "$2" "install -d /var/lib/fleet-ami; exec 9>/var/lib/fleet-ami/phase.lock; flock -n 9 || { echo 'a phase is already running on this builder; wait for it'; exit 1; }; rm -f /var/lib/fleet-ami/$4.done /var/lib/fleet-ami/$4.failed; cd /opt/fleet-ami && nohup setsid bash -c 'bash \"\$0\" \"\$1\" 9>&-' $3 $4 > /dev/null 2>&1 < /dev/null & echo started $4"
  ;;
wait)
  id=$2; ph=$3
  while :; do
    st=$(ssm_sh "$id" "cd /var/lib/fleet-ami; if [ -e $ph.done ]; then echo done; elif [ -e $ph.failed ]; then echo failed; else echo running; fi" 2>/dev/null | head -1 || echo unknown)
    case "$st" in "done"|"failed") break ;; esac
    sleep 30
  done
  ssm_sh "$id" "tail -40 /var/log/fleet-ami/$ph.log" || true
  echo "phase $ph: $st"
  [ "$st" = "done" ]
  ;;
sh) ssm_sh "$2" "$3" ;;
reboot)
  # A g4dn.metal's warm reboot runs the machine's firmware again: 15 minutes from the request
  # to the new boot, measured on 2026-11-07 (15m01s and 15m14s), during which EC2 reports the
  # system status check "impaired" for several minutes. That is the reboot, not a failure:
  # the step waits it out, every probe bounded, and fails only at REBOOT_WAIT.
  old=$(ssm_try "$2" "cat /proc/sys/kernel/random/boot_id" 300 | head -1)
  [[ "$old" =~ ^[0-9a-f-]{36}$ ]] || { say "no boot id from $2 before the reboot; nothing rebooted"; exit 1; }
  A ec2 reboot-instances --instance-ids "$2"
  t0=$(now)
  sleep "${REBOOT_SETTLE:-60}"
  end=$((t0 + ${REBOOT_WAIT:-1800}))
  sys=""
  while [ "$(now)" -lt "$end" ]; do
    cap=$(($(now) + 30)); [ "$cap" -le "$end" ] || cap=$end
    s=$(within "$cap" ec2 describe-instance-status --instance-ids "$2" --include-all-instances \
      --query 'InstanceStatuses[0].SystemStatus.Status' --output text 2>/dev/null || true)
    [ "$s" != "$sys" ] && [ -n "$s" ] && { say "$2's system status: $s after $(($(now) - t0)) s"; sys=$s; }
    left=$((end - $(now))); [ "$left" -le 60 ] || left=60
    new=$(ssm_try "$2" "cat /proc/sys/kernel/random/boot_id" "$left" | head -1 || true)
    [[ "$new" =~ ^[0-9a-f-]{36}$ ]] && [ "$new" != "$old" ] && { say "new boot after $(($(now) - t0)) s"; echo "rebooted"; exit 0; }
    left=$((end - $(now))); [ "$left" -le 15 ] || left=15
    [ "$left" -le 0 ] || sleep "$left"
  done
  say "no new boot on $2 within ${REBOOT_WAIT:-1800} s of the reboot (system status: ${sys:-unknown})"; exit 1
  ;;
image)
  # Publish only the guard actually installed on this builder, checked against
  # this recipe's bundled implementation. SSM failure exits before CreateImage.
  guard_sha=$(sha256sum "$HERE/common/cve-2026-98432-mitigation.py")
  guard_sha=${guard_sha%% *}
  [[ "$guard_sha" =~ ^[0-9a-f]{64}$ ]] || { echo "invalid guard digest" >&2; exit 1; }
  unit_hashes=""
  for unit_file in "$HERE/host/fcvm-fleet-agent.service" "$HERE/host/fcvm-fleet-store.service" \
                   "$HERE/tile/fcvm-fleet-renderer.service" "$HERE/tile/fcvm-fleet-nginx.service" \
                   "$HERE/renders/fcvm-fleet-renders-agent.service" "$HERE/renders/fcvm-fleet-starts-agent.service"; do
    unit_sha=$(sha256sum "$unit_file"); unit_sha=${unit_sha%% *}
    [[ "$unit_sha" =~ ^[0-9a-f]{64}$ ]] || { echo "invalid unit digest" >&2; exit 1; }
    unit_hashes+=" ${unit_file##*/}=$unit_sha"
  done
  ssm_sh "$2" "python3 - '$guard_sha' $unit_hashes <<'FLEET_GUARD_PROOF'
# BEGIN IMAGE GUARD PROOF
import ast
import hashlib
import json
from pathlib import Path
import re
import subprocess
import sys

def need(value, message):
    if not value:
        raise SystemExit(message)

def output(arguments):
    return subprocess.check_output(arguments, text=True, stderr=subprocess.DEVNULL, timeout=60)

def configuration(unit, expected_sha, allow_guard_dropin=False):
    settings = dict(line.split('=', 1) for line in output(['systemctl', 'show', unit,
        '--property=ExecStart', '--property=DropInPaths', '--property=FragmentPath',
        '--property=NeedDaemonReload', '--property=Requires', '--property=After']).splitlines() if '=' in line)
    canonical = '/etc/systemd/system/' + unit
    need(settings.get('FragmentPath') == canonical and settings.get('NeedDaemonReload') == 'no',
         'fleet unit fragment is overridden or stale')
    fragment = Path(canonical)
    need(fragment.is_file() and not fragment.is_symlink()
         and hashlib.sha256(fragment.read_bytes()).hexdigest() == expected_sha, 'fleet unit differs from verified recipe')
    dropins = settings.get('DropInPaths', '').split()
    if dropins:
        name = canonical + '.d/10-ip-options-guard.conf'
        need(allow_guard_dropin and dropins == [name], 'untrusted fleet unit drop-in')
        overlay = Path(name)
        need(overlay.is_file() and not overlay.is_symlink()
             and overlay.read_bytes() == ('[Unit]\nRequires=' + service + '\nAfter=' + service + '\n').encode(),
             'fleet unit drop-in changes more than guard dependencies')
    return settings

guard = Path('/usr/local/sbin/cve-2026-98432-mitigation')
service = 'cve-2026-98432-mitigation.service'
sources = dict(value.split('=', 1) for value in sys.argv[2:])
need(set(sources) == {'fcvm-fleet-agent.service', 'fcvm-fleet-store.service',
                      'fcvm-fleet-renderer.service', 'fcvm-fleet-nginx.service',
                      'fcvm-fleet-renders-agent.service', 'fcvm-fleet-starts-agent.service'}
     and all(re.fullmatch('[0-9a-f]{64}', value) for value in sources.values()), 'recipe unit digests are missing')
need(guard.is_file() and not guard.is_symlink(), 'installed guard is missing or unsafe')
implementation = guard.read_bytes()
need(hashlib.sha256(implementation).hexdigest() == sys.argv[1], 'installed guard digest differs')
units = [ast.literal_eval(node.value) for node in ast.parse(implementation).body if isinstance(node, ast.Assign)
         and any(isinstance(target, ast.Name) and target.id == 'UNIT' for target in node.targets)]
need(len(units) == 1 and isinstance(units[0], str), 'verified helper has no canonical boot unit')
proof = json.loads(output([str(guard), '--check']))
need(proof.get('status') == 'PASS' and all(proof.get(key) is True for key in
     ('inet_prerouting', 'inet_output', 'bridge_prerouting')), 'runtime guard check failed')
for family, hooks in (('inet', ('prerouting', 'output')), ('bridge', ('prerouting',))):
    items = json.loads(output(['nft', '-j', 'list', 'table', family, 'cve_2026_98432']))['nftables']
    chains = [item['chain'] for item in items if 'chain' in item]
    rules = [item['rule'] for item in items if 'rule' in item]
    need(len(chains) == len(rules) == len(hooks), 'unexpected guard chains or rules')
    protocol = {'meta': {'key': 'l4proto'}} if family == 'inet' else {'payload': {'protocol': 'ip', 'field': 'protocol'}}
    expected = [{'match': {'op': '==', 'left': protocol, 'right': 'tcp'}},
                {'match': {'op': '>', 'left': {'payload': {'protocol': 'ip', 'field': 'hdrlength'}}, 'right': 5}},
                {'drop': None}]
    for hook in hooks:
        definition = next((chain for chain in chains if chain.get('name') == hook), {})
        need(all(definition.get(key) == value for key, value in
             (('family', family), ('table', 'cve_2026_98432'), ('type', 'filter'),
              ('hook', hook), ('prio', -310), ('policy', 'accept'))), 'guard hook is ineffective')
        matching = [rule for rule in rules if rule.get('chain') == hook]
        need(len(matching) == 1 and matching[0].get('family') == family
             and matching[0].get('table') == 'cve_2026_98432', 'guard rule is missing or ambiguous')
        # nft omits redundant family matches: the IPv4 payload itself scopes this
        # rule to IPv4. Counters may change, but no additional restriction is valid.
        actual = [entry for entry in matching[0]['expr'] if set(entry) != {'counter'}]
        need(actual == expected, 'guard packet predicates differ')
need(output(['systemctl', 'is-enabled', service]).strip() == 'enabled', 'guard boot unit is not enabled')
settings = configuration(service, hashlib.sha256(units[0].encode()).hexdigest())
command = r'\{ path=' + re.escape(str(guard)) + r' ; argv\[\]=' + re.escape(str(guard))
need(re.fullmatch(command + r' --load ; ignore_errors=no ; [^{}]* \}', settings.get('ExecStart', '')),
     'guard boot command differs')
# The image is exactly one family: the GPU host, the EC2 tile, or the renders host (which shares
# the GPU host's store unit and carries an agent for each of its two roles). Any other set of
# loaded units is incomplete or ambiguous.
families = (('fcvm-fleet-agent.service', 'fcvm-fleet-store.service'),
            ('fcvm-fleet-renderer.service', 'fcvm-fleet-nginx.service'),
            ('fcvm-fleet-renders-agent.service', 'fcvm-fleet-starts-agent.service', 'fcvm-fleet-store.service'))
names = sorted({unit for family in families for unit in family})
loaded = {unit for unit in names
          if output(['systemctl', 'show', unit, '--property=LoadState', '--value']).strip() == 'loaded'}
need(loaded, 'no fleet services installed')
matching = [family for family in families if set(family) == loaded]
need(len(matching) == 1, 'incomplete or ambiguous fleet services')
selected = matching[0]
for unit in selected:
    settings = configuration(unit, sources[unit], allow_guard_dropin=True)
    need(all(service in settings.get(key, '').split() for key in ('Requires', 'After')),
         'fleet service lacks mandatory guard ordering')
print('fleet image guard publication proof passed')
# END IMAGE GUARD PROOF
FLEET_GUARD_PROOF"
  ami=$(A ec2 create-image --instance-id "$2" --name "$3" --description "fcvm fleet: $3" \
    --tag-specifications "ResourceType=image,Tags=[{Key=Name,Value=$3},{Key=Purpose,Value=fcvm-fleet},{Key=GuardHelperSHA256,Value=$guard_sha}]" \
      "ResourceType=snapshot,Tags=[{Key=Name,Value=$3},{Key=Purpose,Value=fcvm-fleet},{Key=GuardHelperSHA256,Value=$guard_sha}]" \
    --query ImageId --output text)
  echo "$ami"
  for _ in $(seq 1 120); do
    st=$(A ec2 describe-images --image-ids "$ami" --query 'Images[0].State' --output text)
    [ "$st" = available ] && exit 0
    [ "$st" = failed ] && { echo "image $ami failed" >&2; exit 1; }
    sleep 30
  done
  echo "image $ami not available after an hour" >&2; exit 1
  ;;
put-url)
  python3 -c 'import boto3,sys; print(boto3.client("s3",region_name=sys.argv[1]).generate_presigned_url("put_object",Params={"Bucket":sys.argv[2],"Key":sys.argv[3]},ExpiresIn=21600))' "$S3REGION" "$BUCKET" "$2"
  ;;
get-url) S3 s3 presign "s3://$BUCKET/$2" --expires-in 21600 ;;
*) sed -n 2,22p "$0"; exit 2 ;;
esac
