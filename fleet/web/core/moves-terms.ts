// The network words of the moves page's line on HA, each with what it is and what it does in this demo (docs/proxy.md,
// "Two proxies" and "What to expect"; fleet/moves/machine/network for the timers).

export const MOVES_TERMS = {
  ha: { name: "High availability", text: "Two proxies can do the same job, so losing one does not cut the VM off." },
  slash32: { name: "/32", text: "A route for exactly one IPv4 address. Here it is the VM\u2019s private address, to which the router translates the public one." },
  bgp: { name: "Border Gateway Protocol", text: "Routers use it to tell each other which addresses they can reach. Each proxy uses it to tell the router that it can reach the VM." },
  as: { name: "Autonomous system", text: "A network under one operator, with a number. A router compares MED between routes from the same one, so both proxies use one number." },
  med: { name: "Multi-exit discriminator", text: "A number sent with a BGP route. The router prefers the lower one. It is lower at the proxy that the VM\u2019s host turned to last." },
  bfd: { name: "Bidirectional Forwarding Detection", text: "Each side sends a packet every 100 ms. When three in a row do not arrive, the router drops that proxy\u2019s route. Without BFD, BGP would wait up to 9 s." },
  mtls: { name: "Mutual TLS", text: "An encrypted connection in which both ends show a certificate, not only the server." },
  tunnel: { name: "Tunnel", text: "A connection that carries other packets inside it. The VM\u2019s packets cross from its host to a proxy this way, whatever network the host is on." },
  state: { name: "Connection state", text: "What a firewall or load balancer keeps for each open connection. The proxies keep none, so either can take over in the middle of one. The router keeps it." },
  cas: { name: "Compare-and-swap", text: "A write that succeeds only if the object has not changed since it was read. If two hosts try to claim the VM, one of them is refused." },
  ifmatch: { name: "If-Match", text: "The HTTP header that asks S3 for such a write. It carries the ETag of the object that was read." },
} as const satisfies Record<string, { name: string; text: string }>;

export type MovesTerm = keyof typeof MOVES_TERMS;
