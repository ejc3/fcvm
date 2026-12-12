#!/bin/bash
# Usage: seccomp-allow-vsock.sh UPSTREAM_PROFILE OUT
#
# Writes podman's default seccomp profile without its two AF_VSOCK rules, so a container may
# open an AF_VSOCK socket, as it could under noble's podman 4.9 (a workload reaches the host
# through --vsock-dir that way). Podman 6 answers socket(AF_VSOCK) with EPERM in its default
# profile, and uses that profile when /usr/share/containers/seccomp.json is absent.
#
# The two rules, and nothing else, change:
#   - the socket rule that returns EPERM when args[0] masked-equals AF_VSOCK (40) is removed;
#   - the CAP_AUDIT_WRITE socket rule that allows args[0] != AF_VSOCK loses that argument.
# Input that is not exactly one JSON document, an OUT that is a directory, any other count of
# either rule, or any other socket rule naming AF_VSOCK, fails the script
# with no output, so a podman bump either regenerates the same change or stops the build.
set -euo pipefail
[ $# -eq 2 ] || { echo "usage: $0 UPSTREAM_PROFILE OUT" >&2; exit 2; }
in=$1 out=$2
tmp=$(mktemp "$out.XXXXXX")
trap 'rm -f "$tmp"' EXIT
jq -s '
  if length != 1 then error("expected one JSON profile, found \(length) documents") else .[0] end
  | def socket_rule: (.names | index("socket")) != null;
  def names_vsock: any(.args[]?; .index == 0 and (.value == 40 or .valueTwo == 40));
  def vsock_eperm:
    socket_rule and .action == "SCMP_ACT_ERRNO" and .errnoRet == 1
    and .args == [{"index": 0, "value": 4294967295, "valueTwo": 40, "op": "SCMP_CMP_MASKED_EQ"}];
  def audit_write_allow:
    socket_rule and .action == "SCMP_ACT_ALLOW" and .includes == {"caps": ["CAP_AUDIT_WRITE"]}
    and .args == [{"index": 0, "value": 40, "valueTwo": 0, "op": "SCMP_CMP_NE"}];
  ([.syscalls[] | select(vsock_eperm)] | length) as $eperm
  | ([.syscalls[] | select(audit_write_allow)] | length) as $allow
  | ([.syscalls[] | select(socket_rule and names_vsock)] | length) as $naming
  | if $eperm == 1 and $allow == 1 and $naming == 2 then
      .syscalls |= map(if vsock_eperm then empty elif audit_write_allow then .args = [] else . end)
    else
      error("expected one AF_VSOCK EPERM rule, one CAP_AUDIT_WRITE rule excluding AF_VSOCK and no other socket rule naming AF_VSOCK; found \($eperm), \($allow) and \($naming) socket rules naming it")
    end
' "$in" > "$tmp"
mv -T -- "$tmp" "$out"
trap - EXIT
