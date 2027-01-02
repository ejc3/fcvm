# Moving a VM without closing its connections: `fcvm proxy`

A VM that moves to another host keeps its memory, and its half of every TCP connection is in there.
It loses its connections because its address changes with the host. `fcvm proxy` gives the VM an
address that does not change. The VM's packets go over mutual TLS to a proxy, which sends them on
from that address, and whatever comes back goes to the host the VM is on at that moment.

```
  peers <--IP--> fcvm proxy <--mTLS--> host A   (the VM runs here)
                            <--mTLS--> host B   (then here)
```

Peers see a VM that does not answer for a moment. TCP then sends again what was lost. This holds
for connections the VM opened and for connections others opened to it. The proxy keeps no
connections, so you can restart or upgrade it while VMs run, and you can run several.

With `--nat`, described first, the proxy machine's kernel does keep track of connections. They
outlast a restart of the proxy, but not a reboot of its machine.

## One proxy on one machine

Make the certificates once, on a machine you trust:

```bash
fcvm proxy certs tls --host a --host b
```

Copy `tls/proxy` to the proxy's machine, `tls/a` to host A and `tls/b` to host B. Keep the
authority's key, `tls/ca.key`, where it is. To add a host later, run the command again in the same
place with only the new name.

On the machine that does not move, as root:

```bash
echo net.ipv4.ip_forward=1 > /etc/sysctl.d/90-fcvm-proxy.conf && sysctl --system
fcvm proxy serve --nat --proxy-tls tls/proxy --store /var/lib/fcvm-proxy
```

With `--nat` the VMs go out from the proxy machine's own address, and their published ports are on
that machine. A proxy needs root (or `CAP_NET_ADMIN`), `/dev/net/tun` and `nft`, and no KVM. `--store` is
the directory with one small file per VM, which says which host may run it. Put it on a disk that
survives a reboot, where only the proxy can read it. ([Two proxies](#two-proxies) can keep these
files in S3.)

The proxy takes an IPv4 prefix for the VMs (`--network`, 100.64.0.0/16 unless you say otherwise),
routing table 118 (`--route-table`), an IP rule of priority 5400 and an nftables table with the name
of its device (`--device`). Nothing else may use them. A route that drops the prefix, and the rule,
stay when the proxy ends.

Hosts connect to port 7443 (`--listen`). Let only the VM hosts reach it.

## Run a VM and move it

On host A:

```bash
fcvm podman run --name web --network rootless --publish 0.0.0.0:8080:80 \
    --proxy proxy.example:7443 --proxy-tls tls/a nginx:alpine
```

Port 8080 of the proxy's machine now reaches the VM. Without an address, a published port is on
the proxy machine's 127.0.0.1, as it is on the VM's host without a proxy. An address and port can belong
to one VM at a time.

Save the VM on host A. This stops it there:

```bash
fcvm snapshot create web --tag web-1 --move
```

Then restore it on host B:

```bash
fcvm snapshot run --snapshot web-1 --name web \
    --proxy proxy.example:7443 --proxy-tls tls/b
```

Host B needs the same type of CPU and the same fcvm as host A, and the snapshot. fcvm's data
directory must be at the same path on both hosts (`fcvm paths` prints it). Either the hosts share
their snapshot store, or you copy it:

```bash
fcvm snapshot export web-1 --output web-1.tar.zst      # on A
fcvm snapshot import --input web-1.tar.zst             # on B
```

You can set `FCVM_PROXY` (several proxies separated by commas) and `FCVM_PROXY_TLS` instead of the
two options.

## Move it often

A VM that moves again and again does not have to be copied whole each time. Give every host the
first `--move` snapshot, and from then on send only what the VM changed since.

On every host, keep that snapshot's memory ready. The command prints a path and runs until you stop
it:

```bash
fcvm snapshot hold web-1        # {"memory_base":"/proc/.../fd/..."}
```

Each host has a path of its own, which is `<PATH>` below.

Start the VM on it on host B, in place of the restore above. Save it from another terminal with
`--overlay`. The new snapshot is the directory `snapshots/web-2` in fcvm's data directory, which is
`/mnt/fcvm-btrfs` unless you changed it. Copy it to a place of its own on host A, which is `<DIR>`
below:

```bash
fcvm snapshot run --snapshot web-1 --memory-base <PATH> --name web \
    --proxy proxy.example:7443 --proxy-tls tls/b
fcvm snapshot create web --tag web-2 --move --overlay
```

On host A, install it on the first snapshot and start it:

```bash
fcvm snapshot import --overlay <DIR> --on web-1 --tag web-2
fcvm snapshot run --snapshot web-2 --memory-base <PATH> --name web \
    --proxy proxy.example:7443 --proxy-tls tls/a
```

Every later move is the same with a new tag. An overlay holds everything changed since `web-1`, so
it needs none of the overlays before it.

## Upgrade the proxy

Stop it and start the new version with the same options. The hosts connect again by themselves, and
connections go on. A restore also waits for a proxy, for about 30 seconds. If the two versions do not
understand each other, the VM has no network until a proxy is back that does: the hosts go on trying.

With systemd, let it restart a proxy that hangs as well. Give it the options you use, such as
`--nat`:

```ini
[Service]
Type=notify
ExecStart=/usr/local/bin/fcvm proxy serve --proxy-tls /etc/fcvm-proxy --store /var/lib/fcvm-proxy
Restart=always
WatchdogSec=3
```

## Two proxies

Two proxies on two machines let a VM's connections survive the loss of one. `--nat` is for a proxy
that is alone. Without it, each VM has an address from `--network` (100.64.0.0/16 by default) that
is routed on your network. Prepare both machines as above and run the same command on each:

```bash
fcvm proxy serve --proxy-tls tls/proxy --store s3://BUCKET/fcvm-proxy --network 100.64.0.0/16
```

- **Give both proxies the same `--store`.** An S3 bucket is the simplest: `--store
  s3://BUCKET/PREFIX`.
  - `AWS_REGION` is the bucket's region. On EC2 you can leave it out if the bucket is in the
    machine's own region.
  - Credentials are those of the machine's or container's role, or `AWS_ACCESS_KEY_ID`,
    `AWS_SECRET_ACCESS_KEY` and, for temporary ones, `AWS_SESSION_TOKEN`. Files in `~/.aws` are not
    read. They must allow `s3:ListBucket` on the bucket, and `s3:GetObject` and `s3:PutObject` under
    the prefix. `fcvm proxy forget` needs `s3:DeleteObject` too.
  - No lifecycle rule may expire what is under the prefix.
  - Another service that speaks S3 can be named in `AWS_ENDPOINT_URL_S3` (`https://host:port`, with
    the bucket in the path). It must honour `If-Match` and `If-None-Match` on writes, and `If-Match`
    on deletes. The proxy tries the writes, and does not start if the service ignores the
    conditions.

  A directory works too, on a file system that both machines mount and that supports file locks
  between them, such as NFSv4 without `nolock` or `local_lock`.
- **Never give one proxy a copy of the store, and never put an old copy back**: two hosts could then
  run the same VM. A replica of a bucket is a copy, and so is an older version of an object. A host
  refuses a proxy whose store is another one, but it cannot tell a copy.
  While a proxy cannot reach the store, the tunnels it has go on, but no host can connect to it
  again and no VM can move through it. Do not restart or upgrade a proxy then: it does not start
  without the store.
- **Give every VM both proxies**: `--proxy one.example:7443 --proxy two.example:7443`. Its host
  keeps a tunnel to each, and turns to the other when one has been silent for about a second.
- **Announce the VMs' addresses to your routers.** Each proxy keeps a route for every VM in routing
  table 118 (`--route-table`), and the lower its metric, the better that proxy's way to the VM. Pass
  the metric on as the BGP attribute MED. With BIRD 2:

```
ipv4 table vms;
protocol device {}
protocol bfd { interface "eth0" { interval 100 ms; multiplier 3; }; }
protocol kernel {
  kernel table 118;
  learn;
  scan time 5;
  ipv4 { table vms; import where source = RTS_INHERIT && net.len = 32; export none; };
}
protocol bgp {
  local as 65001;
  neighbor 192.0.2.1 as 65000;
  bfd on;
  ipv4 {
    table vms;
    import none;
    export filter { bgp_med = krt_metric; accept; };
    next hop self;
  };
}
```

Give your routers a route that drops the prefix as well, for the time when no proxy announces a VM.
Otherwise they tell its peers that it is unreachable.

Both proxies need the same AS number, because routers compare MED only between routes from one
neighbouring AS.

Ports are on the VM's own address here, so `--publish` takes the same port twice and no address:
`--publish 80:80`. New TCP connections to other ports are dropped, and so are UDP packets to other
ports below 32768. **UDP ports from 32768 up are open** to whoever reaches the VM's address, because
the proxy cannot tell an answer from a question.

A firewall that follows connections must be where both directions of a connection pass, whichever
proxy carries it. Put it between the routers and the peers, not next to one proxy.

## What to expect

- **One host has the VM.** You can restore a `--move` snapshot on any host, and try again after a
  failure, until one restore has claimed the VM at the proxy, which is its last step before the
  guest runs. Every other one is refused, because the VM's connections have moved on.
  [`verify/MoveVerify`](../verify/MoveVerify/README.md) proves, in a model of the hosts, the proxies
  and the network, that no order of moves, crashes and retries loses, doubles or changes a byte of
  an established TCP connection that neither end has given up. It assumes hosts that keep to the
  protocol and a store that keeps what it has confirmed.
- **A host that dies can take the VM with it.** That is so while the VM runs, as without a proxy. It
  is also so if the host dies during `--move`, after it has stopped the VM and before it has
  published the snapshot, and if it dies during the restore, after it has claimed the VM: nobody can
  tell then whether the guest ran.
- **A `--move` that fails or is interrupted leaves the VM running** where it is, with its connections.
  The VM is stopped only when the snapshot is complete, and Ctrl-C is ignored from then on. If it
  cannot be resumed it is stopped, as with `--stop`. With `--consume-parent` a move that fails
  after it began to use up the parent's memory file stops the VM too.
- **A `--move` snapshot needs the proxy.** Restoring it without `--proxy` is refused. `--move` works
  with Firecracker, not with Cloud Hypervisor.
- **The published ports stay** those the VM was started with. `--publish` is refused when you
  restore a `--move` snapshot.
- **Any other snapshot** of a VM with `--proxy` is an ordinary one. A clone of it gets an address
  and connections of its own.
- **Peers have time limits.** The proxy has none, so a VM can be away for as long as its peers and
  programs wait.
- **Connections go on before a restore hook runs.** A hook cannot hold traffic back in a move.
- **UDP and ping.** The VM can use both, and what is sent while it is away is lost. Nobody can ping
  the VM.
- **It costs throughput.** Every packet passes through fcvm and TLS on the host and again at the
  proxy. Measure it for a VM that moves a lot of data.
- **IPv4 only.** The guest has IPv6 inside its host, and it goes nowhere else.
- **Name lookups** of a guest go to 10.0.2.3, and the proxy sends them on to the server of its
  `--resolver` option. Without it, that is the first IPv4 name server of the proxy's machine that is
  not on loopback (`/run/systemd/resolve/resolv.conf`, then `/etc/resolv.conf`). A guest can also
  ask that server by the server's real address (`--dns` on `fcvm podman run`). The proxy gives every
  answer from the server the source address 10.0.2.3, and the VM's host changes it back for a guest
  that asked the real address. What the host knows of the questions does not move with the VM. A UDP
  answer on its way during a move therefore reaches such a guest from 10.0.2.3, which it does not
  take, and a DNS connection over TCP to the real address can be reset. A UDP answer that comes in
  IP fragments reaches only a guest that asked 10.0.2.3. So does every answer if the host or the
  proxy is of an fcvm without this.
- **Packets longer than `--mtu`** (1500 by default) are refused the way a router refuses them, and
  the guest sends shorter ones.

A VM that ends gives up its address, but the address stays taken until you say so:

```bash
fcvm proxy forget --store /var/lib/fcvm-proxy --ended
```

With the store in S3, give `--store s3://BUCKET/PREFIX` and the same environment as the proxy's. For
a VM that was lost with its host, give its address and `--force`. A VM's file in the store is its
address with `.json`. The command prints each address it frees, and nothing if there is none. Be sure that it is lost: a VM that still runs loses its network for good,
and its `--move` snapshots cannot be restored.

`--proxy` needs `--network rootless` and runs on `--rootless-stack tun`. Options about the VM
host's own network (`--forward-localhost`, `--host-loopback-ports`, `--allow-host-metadata`,
`--publish-limit-per-source`, `--publish` with `/loopback`) are refused with `--proxy`, and so is a
snapshot that was made with `--forward-localhost` or a `/loopback` port.

## Security

- **A host certificate is access to the proxy's network.** Whoever has one and its key can send
  traffic from a VM address and publish ports. With `--nat` a port can be any of the proxy machine's,
  one that a program there uses already included. Give certificates only to hosts you trust.
- **Keep `--store` to the proxies.** Whoever can read it and has a host certificate can take over or
  end any VM's connections.
- **VMs cannot connect to the proxy's machine itself**, nor to link-local addresses such as a cloud's
  metadata service. The exception is a link-local name server given as `--resolver`, on port 53. A
  name server on the proxy's own machine is out of reach, so give another. The VMs reach everything
  else that the machine routes to, and the other VMs of the same proxies at their published ports.
- **A certificate cannot be revoked.** If one leaks, make a new authority in a new directory, give
  the proxies and every host their new certificates, and restart them.
- **Keep snapshots private.** With a host certificate, a `--move` snapshot is enough to take the VM's
  connections over, until one restore has claimed it.

## Try it on one machine

`make proxy-lab` builds two VM hosts, two proxies, a router and a client in network namespaces, with
real VMs, BIRD and a firewall in front of the client. It needs `sudo`, and the packages `bird2`,
`nftables`, `iproute2`, `podman` and `gcc`. It moves VMs, restarts, kills and hangs proxies, cuts
links and drops packets, and fails if a connection breaks or a byte is lost.
