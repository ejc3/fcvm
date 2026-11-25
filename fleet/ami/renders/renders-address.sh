#!/bin/bash
# Pages mode's frame socket addresses (fcvm-fleet-renders-address.service), as root before the
# agent, which runs as the build user and so cannot add an address: <prefix>::1 of the IPv6
# prefix EC2 delegates to the primary interface (the address fcvm's agent would give a GPU
# host's aggregator), put on the default IPv6 route's interface, and the instance's private IPv4
# address, which the agent's IPv4 front and the frame socket's IPv4 port bind (0.0.0.0 would
# take port 443 from the module's replays on 127.0.0.1 and 127.0.0.3). Written for the agent's
# unit as RENDERS_ADDRESS_ARGS. Fails, and so keeps the agent from starting, when IMDS gives no
# prefix or no private address or the host has no default IPv6 route.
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
prefix=$(imds "network/interfaces/macs/$mac/ipv6-prefix" | head -n 1)
private=$(imds local-ipv4)
[ -n "$prefix" ] || { echo "IMDS gives the primary interface no IPv6 prefix (Ipv6PrefixCount)" >&2; exit 1; }
[ -n "$private" ] || { echo "IMDS gives no private IPv4 address" >&2; exit 1; }
address=$(python3 -c 'import ipaddress, sys; print(ipaddress.ip_network(sys.argv[1], strict=False).network_address + 1)' "$prefix")
iface=$("$IP" -6 route show default | awk '{ for (i = 1; i < NF; i++) if ($i == "dev") { print $(i + 1); exit } }')
[ -n "$iface" ] || { echo "the host has no default IPv6 route to put $address on" >&2; exit 1; }
"$IP" -6 addr replace "$address/128" dev "$iface" nodad
mkdir -p "$(dirname "$OUT")"
printf 'RENDERS_ADDRESS_ARGS="--publish-ip %s --public-ipv4-from-imds --frames-ipv6 %s"\n' "$private" "$address" > "$OUT.tmp"
chmod 0644 "$OUT.tmp"
mv "$OUT.tmp" "$OUT"
echo "frame socket on [$address]:443 ($iface) and $private"
