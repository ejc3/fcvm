#!/bin/bash
# Pages mode's frame socket addresses (fcvm-fleet-renders-address.service), as root before the
# agent, which runs as the build user and so cannot add an address: <prefix>::1 of the IPv6
# prefix EC2 delegates to the primary interface (the address fcvm's agent would give a GPU
# host's aggregator), put on the default IPv6 route's interface, and the instance's private IPv4
# address, which the agent's IPv4 front and the frame socket's IPv4 port bind (0.0.0.0 would
# take port 443 from the module's replays on 127.0.0.1 and 127.0.0.3). Written for the agent's
# unit as RENDERS_ADDRESS_ARGS.
#
# Every value from the metadata service is checked before it is used, and written in its
# canonical form: the MAC address (it goes into a URL path), the prefix (a global unicast IPv6
# /80, the length EC2 delegates), the private IPv4 address (RFC 1918 or the shared address
# space of RFC 6598, both of which a VPC may use), and the interface name (the
# kernel's rules: 1 to 15 characters, no '/', no whitespace, not '.' or '..'). Anything else
# fails the unit, writing nothing, and so keeps the agent from starting; so do no prefix, no
# private address and no default IPv6 route.
set -euo pipefail
OUT=${OUT:-/run/fcvm-fleet-renders/address.env}
IP=${IP:-ip}
IMDS=http://169.254.169.254/latest

if [ -z "${IMDS_DIR:-}" ]; then
  TOKEN=$(curl -fsS -m 5 -X PUT -H 'X-aws-ec2-metadata-token-ttl-seconds: 60' "$IMDS/api/token")
fi
imds() {
  if [ -n "${IMDS_DIR:-}" ]; then cat "$IMDS_DIR/$1"; else curl -fsS -m 5 -H "X-aws-ec2-metadata-token: $TOKEN" "$IMDS/meta-data/$1"; fi
}

mac=$(imds mac)
[[ "$mac" =~ ^([0-9a-f]{2}:){5}[0-9a-f]{2}$ ]] || { echo "IMDS gives a MAC address that is not one" >&2; exit 1; }
prefix=$(imds "network/interfaces/macs/$mac/ipv6-prefix" | head -n 1)
private=$(imds local-ipv4)
# Prints the frame socket's IPv6 address and the private IPv4 address, canonical, or fails.
checked=$(python3 - "$prefix" "$private" <<'PY'
import ipaddress, sys
prefix, private = sys.argv[1], sys.argv[2]
try:
    net = ipaddress.IPv6Network(prefix, strict=True)
    v4 = ipaddress.IPv4Address(private)
except ValueError as e:
    sys.exit(f"IMDS gives no usable prefix and private address: {e}")
if net.prefixlen != 80 or not net.network_address.is_global or net.network_address.is_multicast:
    sys.exit(f"the delegated prefix {net} is not a global unicast /80")
# A VPC's CIDR may also be in the shared address space (RFC 6598), which is not is_private.
in_vpc = v4.is_private or v4 in ipaddress.IPv4Network("100.64.0.0/10")
if not in_vpc or v4.is_loopback or v4.is_link_local or v4.is_unspecified:
    sys.exit(f"the private address {v4} is not a private unicast address")
print(net.network_address + 1, v4)
PY
)
read -r address private <<< "$checked"
iface=$("$IP" -6 route show default | awk '{ for (i = 1; i < NF; i++) if ($i == "dev") { print $(i + 1); exit } }')
[ -n "$iface" ] || { echo "the host has no default IPv6 route to put $address on" >&2; exit 1; }
[[ "$iface" =~ ^[A-Za-z0-9_.-]{1,15}$ && "$iface" != "." && "$iface" != ".." ]] || {
  echo "the default IPv6 route's interface name is not one the kernel gives" >&2; exit 1; }
"$IP" -6 addr replace "$address/128" dev "$iface" nodad
mkdir -p "$(dirname "$OUT")"
printf 'RENDERS_ADDRESS_ARGS="--publish-ip %s --public-ipv4-from-imds --frames-ipv6 %s"\n' "$private" "$address" > "$OUT.tmp"
chmod 0644 "$OUT.tmp"
mv "$OUT.tmp" "$OUT"
echo "frame socket on [$address]:443 ($iface) and $private"
