// The network words of the moves page's line on HA, each with what it is and what it does in this demo (docs/proxy.md,
// "Two proxies" and "What to expect"; fleet/moves/machine/network for the timers).

export const MOVES_TERMS = {
  ha: { name: "HA", text: "High availability. Two proxies can do the same job, so losing one does not cut the VM off." },
  slash32: { name: "/32", text: "A route for exactly one IPv4 address. Here it is the VM\u2019s own address, which the router translates its public address to." },
  bgp: { name: "BGP", text: "Border Gateway Protocol. Routers use it to tell each other which addresses they can reach. Each proxy uses it to tell the router that it can reach the VM." },
  med: { name: "MED", text: "Multi-exit discriminator, a number sent with a BGP route. Of two routes from the same network, the router takes the one with the lower number." },
  bfd: { name: "BFD", text: "Bidirectional Forwarding Detection. A probe every 100 ms; three unanswered mean the neighbor is dead. It only detects: the second proxy is what makes this HA. BGP\u2019s own timer would take 9 s here." },
  tunnel: { name: "Tunnel", text: "A connection that carries other packets inside it. The VM\u2019s packets cross from its host to a proxy this way, whatever network the host is on." },
  mtls: { name: "mTLS", text: "Mutual TLS. An encrypted connection in which both ends show a certificate, not only the server." },
  state: { name: "Connection state", text: "What a firewall or load balancer remembers about each open connection. The proxies remember nothing, so one can take over from the other." },
  cas: { name: "Compare-and-swap", text: "A write that succeeds only if nobody has changed the object since it was read. If two hosts try to claim the VM, one of them is refused." },
  ifmatch: { name: "If-Match", text: "The HTTP header that asks S3 for a compare-and-swap. It names the version that was read." },
} as const satisfies Record<string, { name: string; text: string }>;

export type MovesTerm = keyof typeof MOVES_TERMS;
