use clap::{Args, Parser, Subcommand, ValueEnum};
use clap_complete::Shell;

#[derive(Parser, Debug)]
#[command(
    name = "fcvm",
    version,
    about = "Podman container runner with microVM isolation (Firecracker or Cloud Hypervisor)"
)]
pub struct Cli {
    /// Running as a subprocess (disables timestamp and level in logs)
    #[arg(long, global = true)]
    pub sub_process: bool,

    #[command(subcommand)]
    pub cmd: Commands,
}

/// A path that may be empty, which the parser clap picks for a path refuses.
fn path_or_empty() -> impl clap::builder::TypedValueParser<Value = std::path::PathBuf> {
    use clap::builder::TypedValueParser;
    clap::builder::OsStringValueParser::new().map(std::path::PathBuf::from)
}

#[derive(Subcommand, Debug)]
pub enum Commands {
    /// List running VMs
    Ls(LsArgs),
    /// Print the directories this binary keeps its state and data in
    Paths(PathsArgs),
    /// Podman-compatible container operations
    Podman(Box<PodmanArgs>),
    /// Snapshot operations (create, serve, run, export)
    Snapshot(SnapshotArgs),
    /// Manage stored snapshots (list, delete, prune)
    Snapshots(SnapshotsArgs),
    /// Execute a command in a running VM
    Exec(ExecArgs),
    /// Print a VM's balloon target and size as one JSON line; with MIB, set the target first
    Balloon(BalloonArgs),
    /// Host-side GPU pool operations: scrub a GPU's memory between VMs, show quarantines
    Gpu(GpuArgs),
    /// Setup kernel and rootfs (kernel ~15MB download, rootfs ~10GB creation, takes 5-10 minutes)
    Setup(SetupArgs),
    /// Run HTTP/WebSocket API server for ComputeSDK integration
    Serve(ServeArgs),
    /// Generate shell completions
    Completions(CompletionsArgs),
    /// The GPU wall's control plane: coordinator and host agent (docs/fleet/ARCHITECTURE.md)
    Fleet(FleetArgs),
    /// Raw VMs: a guest that runs no fc-agent (Windows), booted from UEFI firmware
    Vm(VmArgs),
    /// A pool of rootless network namespaces that restored clones run in, one after another
    Netpool(NetpoolArgs),
    /// Hold VMs' connections while the VMs move between hosts
    Proxy(ProxyArgs),
}

// ============================================================================
// Proxy Command (connections that outlast a VM's host)
// ============================================================================

#[derive(Args, Debug)]
pub struct ProxyArgs {
    #[command(subcommand)]
    pub cmd: ProxyCommands,
}

#[derive(Subcommand, Debug)]
pub enum ProxyCommands {
    /// Serve the hosts of VMs started with --proxy until SIGTERM or SIGINT. It can be stopped and
    /// started again, or another version in its place: the VMs' connections wait. Needs
    /// CAP_NET_ADMIN and net.ipv4.ip_forward=1.
    Serve(ProxyServeArgs),
    /// Make the certificates: an authority in DIR, and in DIR/proxy and DIR/HOST what the proxy
    /// and each host need. Run again with the same DIR, it adds hosts.
    Certs(ProxyCertsArgs),
    /// Free the addresses of VMs that have ended, or that will not come back.
    Forget(ProxyForgetArgs),
}

#[derive(Args, Debug)]
pub struct ProxyServeArgs {
    /// Where hosts connect
    #[arg(long, value_name = "ADDRESS:PORT", default_value = "0.0.0.0:7443")]
    pub listen: std::net::SocketAddr,

    /// The directory with the proxy's certificate, its key and the authority whose hosts it
    /// serves (cert.pem, key.pem, ca.pem), as `fcvm proxy certs` makes one.
    #[arg(long, value_name = "DIR", env = "FCVM_PROXY_TLS")]
    pub proxy_tls: std::path::PathBuf,

    /// Where the VMs' documents are, one small file each, which say who may run a VM: a directory
    /// or s3://BUCKET/PREFIX. All the proxies of a VM share it.
    #[arg(long, value_name = "DIR|s3://...")]
    pub store: std::path::PathBuf,

    /// The addresses of the VMs. Route them to this machine, or use --nat.
    #[arg(long, value_name = "ADDRESS/BITS", default_value = "100.64.0.0/16")]
    pub network: crate::proxy::Network,

    /// Have the VMs reach others from this machine's address, and their --publish ports be on
    /// it: on 127.0.0.1, or on the address given with the port. For a proxy that is alone.
    #[arg(long)]
    pub nat: bool,

    /// The longest packet that the VMs send and get: no longer than the network takes
    #[arg(long, value_name = "BYTES", default_value_t = 1500, value_parser = clap::value_parser!(u32).range(1280..=65535))]
    pub mtu: u32,

    /// The name server for the VMs. Without it the first IPv4 one of /etc/resolv.conf that is not
    /// on this machine's loopback.
    #[arg(long, value_name = "ADDRESS")]
    pub resolver: Option<std::net::Ipv4Addr>,

    /// The TUN device to make, which also names the packet filter table
    #[arg(long, value_name = "NAME", default_value = "fcvm-proxy")]
    pub device: String,

    /// The routing table for the VMs' addresses. A route's metric says how good this proxy's way
    /// to the VM is, the lower the better.
    #[arg(long, value_name = "NUMBER", default_value_t = 118, value_parser = clap::value_parser!(u8).range(1..=252))]
    pub route_table: u8,
}

#[derive(Args, Debug)]
pub struct ProxyForgetArgs {
    /// Where the VMs' documents are, as the proxies have it
    #[arg(long, value_name = "DIR|s3://...")]
    pub store: std::path::PathBuf,

    /// VMs to forget, by address. One that has not ended needs --force.
    #[arg(value_name = "ADDRESS", required_unless_present = "ended")]
    pub addresses: Vec<std::net::Ipv4Addr>,

    /// Forget every VM that has ended
    #[arg(long, conflicts_with_all = ["addresses", "force"])]
    pub ended: bool,

    /// Forget VMs that have not ended. One that still runs loses its network for good, and no
    /// snapshot of it can go on with its connections.
    #[arg(long)]
    pub force: bool,
}

#[derive(Args, Debug)]
pub struct ProxyCertsArgs {
    pub dir: std::path::PathBuf,

    /// A host to make a certificate for; repeat it for several
    #[arg(long = "host", value_name = "NAME", default_value = "host")]
    pub hosts: Vec<String>,
}

// ============================================================================
// Netpool Command (recycled rootless network namespaces)
// ============================================================================

#[derive(Args, Debug)]
pub struct NetpoolArgs {
    #[command(subcommand)]
    pub cmd: NetpoolCommands,
}

#[derive(Subcommand, Debug)]
pub enum NetpoolCommands {
    /// Build SLOTS namespaces and lend them to this user's rootless clones in this data
    /// directory until SIGTERM or SIGINT. A clone takes one when one is free and builds its
    /// own otherwise. One with a published port takes one only under --rootless-stack tun,
    /// and only when all its published ports are TCP.
    Serve(NetpoolServeArgs),
    /// Print the running pool's namespaces by state and its counters as one JSON line
    Stats,
}

#[derive(Args, Debug)]
pub struct NetpoolServeArgs {
    /// Namespaces the pool keeps. Each is a holder process and a network namespace with a
    /// bridge and the VMM's TAP, whether lent or not, and its way out: a pasta process and
    /// its TAP, or with --rootless-stack tun a TUN device, whose forwarder the clone a
    /// namespace is lent to runs.
    #[arg(long)]
    pub slots: usize,

    /// Keep this many namespaces free, whatever is lent: each one lent is replaced, up to
    /// --slots in all, and one given back is destroyed when more than twice as many are free.
    /// Without it all --slots are built at the start and kept.
    #[arg(long)]
    pub ready: Option<usize>,

    /// What carries the pool's namespaces out (`RootlessStack`). A clone takes a pooled
    /// namespace only when it runs on the same stack: under `fcvm snapshot run
    /// --rootless-stack tun`, a pool started with tun.
    #[arg(long, value_enum, default_value_t = RootlessStack::Pasta, env = "FCVM_ROOTLESS_STACK")]
    pub rootless_stack: RootlessStack,

    /// Seconds a stopping pool takes to destroy its namespaces. It destroys them in
    /// batches, 50 ms apart, each batch as large as finishing within this needs, and
    /// whatever is left when it has passed at once. A pool killed before it finishes leaves
    /// every namespace it still has to the kernel in one batch.
    #[arg(
        long,
        default_value_t = crate::netpool::server::STOP_BUDGET_SECS,
        value_parser = clap::value_parser!(u64).range(..=crate::netpool::server::MAX_STOP_BUDGET_SECS)
    )]
    pub stop_budget_secs: u64,

    /// Wait for a pool that already serves this data directory to stop, then serve. Without
    /// it a second pool exits with an error.
    #[arg(long)]
    pub wait: bool,
}

// ============================================================================
// Vm Command (raw VMs: no container, no fc-agent)
// ============================================================================

#[derive(Args, Debug)]
pub struct VmArgs {
    #[command(subcommand)]
    pub cmd: VmCommands,
}

#[derive(Subcommand, Debug)]
pub enum VmCommands {
    /// Boot a raw VM from UEFI firmware and a disk image, on Cloud Hypervisor, in a
    /// namespace with no route out. Healthy when its agent has acknowledged the clock and
    /// Remote Desktop answers through rdp.sock; `fcvm exec` refuses it.
    Run(VmRunArgs),
    /// Internal: a raw VM's helper in its namespace (the RDP relay and the clock line)
    #[command(hide = true)]
    NsHelper(NsHelperArgs),
}

/// The guest a raw VM runs. One value today; the flag says what the disk holds.
#[derive(Copy, Clone, Eq, PartialEq, Debug, ValueEnum)]
pub enum RawGuest {
    /// Windows (Server 2025), which needs the Hyper-V enlightenments and an x86_64 host
    Windows,
}

impl From<RawGuest> for crate::state::types::Guest {
    fn from(guest: RawGuest) -> Self {
        match guest {
            RawGuest::Windows => crate::state::types::Guest::Windows,
        }
    }
}

impl VmRunArgs {
    /// The guest port Remote Desktop listens on unless `--health-port` says otherwise.
    pub const DEFAULT_HEALTH_PORT: u16 = 3389;
}

#[derive(Args, Debug)]
pub struct VmRunArgs {
    /// VM name (required)
    #[arg(long)]
    pub name: String,

    /// UEFI firmware the VM boots (Cloud Hypervisor's CLOUDHV.fd)
    #[arg(long, value_name = "PATH")]
    pub firmware: std::path::PathBuf,

    /// Raw disk image the guest boots from. The VM runs on its own reflink copy, so the
    /// image must be on the same btrfs filesystem as fcvm's data directory.
    #[arg(long, value_name = "PATH")]
    pub disk: std::path::PathBuf,

    /// vCPUs, or "unlimited" to use all host CPUs (max: 32)
    #[arg(long, default_value = "2", value_parser = parse_cpu)]
    pub cpu: u8,

    /// Memory in MiB, or "unlimited" to use all host memory
    #[arg(long, default_value = "4096", value_parser = parse_mem)]
    pub mem: u32,

    /// What the disk holds
    #[arg(long, value_enum)]
    pub guest: RawGuest,

    /// Guest TCP port the health probe asks for an RDP connection confirm
    #[arg(long, default_value_t = VmRunArgs::DEFAULT_HEALTH_PORT)]
    pub health_port: u16,

    /// Balloon device target MiB. If not specified, no balloon device is configured.
    #[arg(long)]
    pub balloon: Option<u32>,

    /// Network mode. A raw VM supports only its default, rootless: a user and network
    /// namespace with no pasta and no route out. Remote Desktop is reached through the
    /// VM's `rdp.sock` in its data directory; no port is published.
    #[arg(long, value_enum, default_value_t = NetworkMode::Rootless)]
    pub network: NetworkMode,
}

#[derive(Args, Debug)]
pub struct NsHelperArgs {
    /// The file naming the VM's current generation (`<vm id>-b<boot>`), read for every
    /// clock line connection and expected in the guest's acknowledgement
    #[arg(long, value_name = "PATH")]
    pub generation_file: std::path::PathBuf,

    /// Unix socket to listen on; each connection is relayed to the guest's RDP port
    #[arg(long, value_name = "PATH")]
    pub rdp_socket: std::path::PathBuf,

    /// Guest TCP port the relay connects to
    #[arg(long, default_value_t = 3389)]
    pub rdp_port: u16,

    /// Where the guest's acknowledgement of the generation is written
    #[arg(long, value_name = "PATH")]
    pub ack_file: std::path::PathBuf,
}

// ============================================================================
// Fleet Command
// ============================================================================

#[derive(Args, Debug)]
pub struct FleetArgs {
    #[command(subcommand)]
    pub cmd: FleetCommand,
}

#[derive(Subcommand, Debug)]
pub enum FleetCommand {
    /// Run the coordinator: the fleet state, the browser WebSocket and the agents
    Coord(Box<FleetCoordArgs>),
    /// Run the agent on a GPU host: one fcvm GPU VM per assigned slot
    Agent(Box<FleetAgentArgs>),
    /// Join a region's tile streams into one stream (POST /layout, GET /frames)
    Aggregate(Box<FleetAggregateArgs>),
    /// Serve the phones' web proxy: HTTPS CONNECT to the browser's allowed names only
    PhoneWebProxy(FleetPhoneWebProxyArgs),
    /// Run a Lambda tile: the lane image's Lambda runtime, the renderer and its tunnel
    LambdaTile(Box<FleetLambdaTileArgs>),
    /// Run pages mode's host module without a coordinator or viewers, and record what it
    /// measures
    RendersBench(Box<FleetRendersBenchArgs>),
    /// Wait for a pages-mode module to go, then remove everything it made
    #[command(hide = true)]
    RendersReap(FleetRendersReapArgs),
    /// Serve a pages-mode module's renders and screenshots to viewers, fed on standard input
    #[command(hide = true)]
    RendersFrames(FleetRendersFramesArgs),
    /// Print the nftables rules an agent with a potato ring loads, for the image's checks to load
    #[command(hide = true)]
    GuestRules(FleetGuestRulesArgs),
    /// Run the `?mode=starts` Solari split-flap demo server (serves /starts/v1 and /starts/audit)
    StartsDemo(Box<FleetStartsDemoArgs>),
}

#[derive(Args, Debug)]
pub struct FleetGuestRulesArgs {
    /// The prefix the agent would give its VMs addresses of
    #[arg(long)]
    pub ipv6_prefix: String,
}

#[derive(Args, Debug)]
pub struct FleetStartsDemoArgs {
    /// Loopback address to serve `/starts/v1` (WebSocket), `/starts/audit` (NDJSON) and
    /// `/healthz` on without TLS
    #[arg(long, default_value = "127.0.0.1:8090")]
    pub listen: String,

    /// Target verified starts per second in Ping mode
    #[arg(long, default_value_t = 1000)]
    pub rate: u32,

    /// Base snapshot tag containing `starts-guest` listening on vsock port 5000.
    /// Omit with `--image` (builds `starts-base` on first start) or `--sim-unix-sock` (tests).
    #[arg(long)]
    pub snapshot: Option<String>,

    /// OCI image containing `starts-guest` (`make starts-image`); when `--snapshot` is omitted,
    /// starts-demo boots one VM on startup to create the `starts-base` snapshot in the store
    #[arg(long)]
    pub image: Option<String>,

    /// Pause microVM launches while zero WebSocket viewers are connected to `/starts/v1`
    #[arg(long, default_value_t = false)]
    pub idle_pause: bool,

    /// Fleet wildcard TLS certificate JSON (`tls.json`: `{"cert","key"}`), reloaded every 2 s
    #[arg(long)]
    pub tls_file: Option<std::path::PathBuf>,

    /// Public TLS listen address(es) serving `/starts/v1`, `/starts/audit`, and `/healthz`
    #[arg(long = "tls-listen")]
    pub tls_listen: Vec<String>,

    /// Comma-separated FCVM_DATA_DIR btrfs stores to shard clones across
    #[arg(long, value_delimiter = ',')]
    pub stores: Vec<std::path::PathBuf>,

    /// Dedicated FCVM_DATA_DIR store for Mode 2 stateful snapshot-restore lineages
    #[arg(long)]
    pub remember_store: Option<std::path::PathBuf>,

    /// Optional tmpfs directory passed to `fcvm snapshot create --memory-dir` in Remember mode
    /// so stateful lineage snapshots write memory in RAM with zero btrfs transaction commits
    #[arg(long)]
    pub remember_memory_dir: Option<std::path::PathBuf>,

    /// Max concurrent in-flight clones per store (admission control). By default the stores
    /// share 32 + CPUs / 2 slots on arm64, at most 128 (4 stores of 20 on 96 CPUs, of 32 on
    /// 192), and 128 on x86_64
    #[arg(long)]
    pub max_inflight_per_store: Option<usize>,

    /// Run a namespace pool (`fcvm netpool serve --slots N`) in each store, so a start takes a
    /// recycled namespace instead of building one. A `--remember-store` of its own gets one of
    /// at most twice the VMs Remember admits. 0 runs none.
    #[arg(long, default_value_t = 0)]
    pub netpool_slots: usize,

    /// Per-VM lease deadline in ms enforced by the host worker
    #[arg(long, default_value_t = 5000)]
    pub lease_ms: u64,

    /// Optional Unix socket of a host `starts-guest` process for non-KVM end-to-end tests
    #[arg(long, hide = true)]
    pub sim_unix_sock: Option<std::path::PathBuf>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum FleetAggregateCodec {
    /// H.264 through the ffmpeg CLI (decode; libx264 encode)
    Ffmpeg,
    /// Uncompressed pictures (tests)
    Raw,
}

/// A repeated option takes its last value: the coordinator passes the broadcast's defaults,
/// then the operator's `--broadcast-arg` overrides.
#[derive(Args, Debug)]
#[command(args_override_self = true)]
pub struct FleetAggregateArgs {
    /// Loopback address to serve /frames, /layout (POST), /stats and /healthz on without TLS
    #[arg(long)]
    pub listen: String,

    /// Height of the whole image in pixels; the region is encoded at its share of it
    #[arg(long, default_value_t = 1080)]
    pub image_height: u32,

    #[arg(long, value_enum, default_value_t = FleetAggregateCodec::Ffmpeg, hide = true)]
    pub codec: FleetAggregateCodec,

    /// ffmpeg binary
    #[arg(long, default_value = "ffmpeg")]
    pub ffmpeg: String,

    /// libx264 constant rate factor of the region stream
    #[arg(long, default_value_t = 20)]
    pub crf: u32,

    /// libx264 preset
    #[arg(long, default_value = "veryfast")]
    pub preset: String,

    /// Bitrate cap of the region stream, kbit/s
    #[arg(long, default_value_t = 20000)]
    pub maxrate_kbps: u32,

    /// Query added to every tile subscription
    #[arg(long, default_value = "q=hi")]
    pub tile_query: String,

    /// How long past a slot's time the region waits for late tiles, ms
    #[arg(long, default_value_t = 150)]
    pub late_ms: u64,

    /// Initial layout (JSON), instead of waiting for POST /layout
    #[arg(long)]
    pub layout: Option<std::path::PathBuf>,

    /// Also serve /frames and /healthz with TLS on this address, for browsers (repeatable).
    /// /layout and /stats are served on --listen only.
    #[arg(long = "tls-listen", requires = "tls_file")]
    pub tls_listen: Vec<String>,

    /// The certificate of --tls-listen: a JSON object {"cert", "key"} (PEM), the file the
    /// agent writes for its renderers; read again every 2 s
    #[arg(long, requires = "tls_listen")]
    pub tls_file: Option<std::path::PathBuf>,

    /// Also push the stream to a live ingest (the broadcast): the name of the environment
    /// variable that holds the ingest URL (`rtmps://<endpoint>:443/app/<stream key>`), so
    /// the key stays off the command line
    #[arg(long)]
    pub push_url_env: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum FleetTextCheck {
    /// Claude Haiku on Amazon Bedrock (needs --text-check-model and --text-check-region)
    Bedrock,
    /// No text check: every viewer word is refused
    None,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum FleetEc2 {
    /// No EC2 tiles: the EC2 half stays dark
    None,
    /// Fake EC2 instances that come up after a delay and render nothing (dark tiles)
    Fake,
    /// Real EC2 instances from the tile launch template (--ec2-template)
    Aws,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum FleetLambda {
    /// No Lambda tiles: every AWS tile is an EC2 tile
    None,
    /// Lambda Managed Instances functions running the lane image (fleet/PROTOCOL.md,
    /// "Lambda tile")
    Aws,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum FleetLease {
    /// Take a state object that has no lease, as a coordinator without --lease does: for the
    /// first start with a lease, with no other task beside it
    Hold,
    /// Refuse a state object that has no lease: its writer may still run
    Standby,
}

#[derive(Args, Debug)]
pub struct FleetCoordArgs {
    /// Address to serve the browser WebSocket (/live) and /healthz on, e.g. 127.0.0.1:20000
    #[arg(long, env = "FLEET_COORD_LISTEN")]
    pub listen: String,

    /// Command that starts an agent speaking the agent protocol on its stdin and stdout,
    /// e.g. "fcvm fleet agent --stdio ..." or "ssh gpu-host fcvm fleet agent --stdio ...".
    /// Split like a shell would. Repeatable.
    #[arg(long = "agent-cmd")]
    pub agent_cmds: Vec<String>,

    /// Keep the state in this JSON file (rewritten atomically) and resume from it
    #[arg(long, conflicts_with = "state_bucket")]
    pub state_file: Option<std::path::PathBuf>,

    /// Keep the state as an S3 object in this bucket instead (read at start, rewritten
    /// whole after changes and at shutdown)
    #[arg(long, env = "FLEET_STATE_BUCKET")]
    pub state_bucket: Option<String>,

    /// The state object's key
    #[arg(long, env = "FLEET_STATE_KEY", default_value = "state.json")]
    pub state_key: String,

    /// The state bucket's region (default: AWS_REGION)
    #[arg(long, env = "FLEET_STATE_REGION")]
    pub state_region: Option<String>,

    /// Hold the state object under a lease, and while another coordinator holds it stand by:
    /// answer --dns-listen from the stored state, pass --listen's connections on to the holder,
    /// and do nothing else until the holder releases it (SIGTERM) or has not written it for 45 s
    /// (docs/fleet/ARCHITECTURE.md, "Two coordinators and the lease"). There is no environment
    /// variable for it: a release from before the lease ignores a variable and would act beside
    /// the holder, and refuses to start with an argument it does not know. Needs --state-bucket,
    /// and --trust-cf-connecting-ip, since a connection passed on comes from the standby's address
    #[arg(
        long,
        value_enum,
        requires = "state_bucket",
        requires = "trust_cf_connecting_ip",
        conflicts_with = "agent_cmds"
    )]
    pub lease: Option<FleetLease>,

    /// The S3 endpoint of --state-bucket (tests)
    #[arg(long, requires = "state_bucket", hide = true)]
    pub state_endpoint: Option<String>,

    /// How viewer text is checked before it enters the scene
    #[arg(long, value_enum, default_value_t = FleetTextCheck::None)]
    pub text_check: FleetTextCheck,

    /// Bedrock model id (or inference profile id) for the text check
    #[arg(long, env = "FLEET_TEXT_CHECK_MODEL")]
    pub text_check_model: Option<String>,

    /// AWS region of the text check's Bedrock endpoint
    #[arg(long, env = "FLEET_TEXT_CHECK_REGION")]
    pub text_check_region: Option<String>,

    /// The most tiles per half
    #[arg(long, default_value_t = 100)]
    pub max_tiles: usize,

    /// Places on the fcvm side (at most --max-tiles): with fewer live fcvm GPUs the rest are
    /// dark tiles, with more the side has one place per GPU. GPUs that connected hosts run
    /// phones on (the agent's --phones) come off this count. With --ec2-tiles it sizes the
    /// two sides.
    #[arg(long, default_value_t = 8)]
    pub fcvm_tiles: usize,

    /// Where EC2 tiles come from
    #[arg(long, value_enum, default_value_t = FleetEc2::None)]
    pub ec2: FleetEc2,

    /// A browser origin (scheme://host[:port]) allowed to open /live besides the
    /// coordinator's own. Repeatable. Other cross-origin WebSockets are refused with 403.
    #[arg(long = "allowed-origin")]
    pub allowed_origins: Vec<String>,

    /// Run the EC2 half's aggregator, its plain listener (its layout, stats and a stream for
    /// the coordinator) on this loopback address. Browsers reach it with --ec2-aggregate-tls at
    /// its published names, or at --ec2-aggregate-url
    #[arg(long)]
    pub ec2_aggregate_listen: Option<String>,

    /// The EC2 half's aggregator frame WebSocket as browsers reach it without published names:
    /// its loopback address for one on this machine (a local run), or a proxy in front of it
    #[arg(long, requires = "ec2_aggregate_listen")]
    pub ec2_aggregate_url: Option<String>,

    /// Serve the EC2 half's aggregator to browsers with TLS (the --tls-secret certificate)
    /// on port 443 of the coordinator task's own addresses, read on ECS (the task metadata
    /// for IPv6, EC2 DescribeNetworkInterfaces for the public IPv4 address), and name them
    /// `agg-ec2-<token>` in --dns-subzone
    #[arg(long, requires_all = ["ec2_aggregate_listen", "tls_secret", "dns_subzone"])]
    pub ec2_aggregate_tls: bool,

    /// Where the coordinator keeps the certificate file of --ec2-aggregate-tls
    #[arg(long, default_value = "/run/fcvm-fleet/tls")]
    pub ec2_aggregate_tls_dir: std::path::PathBuf,

    /// Extra argument for the EC2 half's aggregator. Repeatable.
    #[arg(long = "aggregate-arg", allow_hyphen_values = true)]
    pub aggregate_args: Vec<String>,

    /// Run the broadcast (one composite of the whole wall pushed to a live ingest, Amazon
    /// IVS): its aggregator's layout and stats listener, a loopback address. Needs --broadcast-secret or
    /// --broadcast-file. The aggregator runs while the image has a tile.
    #[arg(long)]
    pub broadcast_listen: Option<String>,

    /// The broadcast's settings in Secrets Manager (--secrets-region): JSON
    /// {"ingest_url": "rtmps://<endpoint>:443/app/<stream key>", ...}
    #[arg(long, requires = "broadcast_listen", conflicts_with = "broadcast_file")]
    pub broadcast_secret: Option<String>,

    /// The broadcast's settings in a file (the same JSON as --broadcast-secret)
    #[arg(long, requires = "broadcast_listen")]
    pub broadcast_file: Option<std::path::PathBuf>,

    /// With a broadcast, how many viewers hold a seat (direct or aggregated streams); a
    /// viewer that connects while every seat is held watches the broadcast only. 500 is the
    /// measured capacity of the wall as deployed (fleet/renderer/README.md, "Viewers per
    /// renderer"), and the most a tile streams to (`MAX_SEATS`, fleet/PROTOCOL.md "Stream
    /// limits"). Without a broadcast every viewer is seated.
    #[arg(long, env = "FLEET_DIRECT_CAPACITY", default_value_t = 500)]
    pub direct_capacity: usize,

    /// Extra argument for the broadcast aggregator, after its defaults
    /// (fleet/PROTOCOL.md, "Broadcast"). Repeatable.
    #[arg(long = "broadcast-arg", allow_hyphen_values = true)]
    pub broadcast_args: Vec<String>,

    /// The owner's race cadence: relaunch every tile this many seconds after the last race.
    /// Viewers cannot change it.
    #[arg(long, env = "FLEET_RACE_EVERY")]
    pub race_every: Option<u64>,

    /// After any race, `restart_now` is refused for everyone for this many seconds
    #[arg(long, default_value_t = 60)]
    pub restart_cooldown: u64,

    /// Seed of the directed camera's path
    #[arg(long, default_value_t = 1)]
    pub camera_seed: u64,

    /// Key per-client limits by the CF-Connecting-IP header (set by Cloudflare in front of
    /// the coordinator); without this flag, by the connection's peer address
    #[arg(long)]
    pub trust_cf_connecting_ip: bool,

    /// Key a request Cloudflare Access admitted with a service token by its x-fleet-viewer-ip
    /// header: the staging page's Worker forwards every viewer with one token. Only behind a
    /// tunnel whose connector requires Access (access.required), which verifies the
    /// Cf-Access-Jwt-Assertion this reads; anywhere a request can arrive without that check, a
    /// caller could choose the address it is limited by
    #[arg(long)]
    pub access_viewer_address: bool,

    /// Verify Cloudflare Access tokens (Cf-Access-Jwt-Assertion) with this team's published keys
    /// (`<team>.cloudflareaccess.com`) instead of trusting the connector that admitted them.
    /// Needs --access-aud or --agent-access-aud
    #[arg(long, env = "FLEET_ACCESS_TEAM_DOMAIN")]
    pub access_team_domain: Option<String>,

    /// An Access application audience (AUD tag) a /live token may be for. A /live request with
    /// a valid token for one is verified for Turnstile, and with --access-viewer-address only
    /// such a token from a service token sets the viewer address. Repeatable
    #[arg(
        long,
        env = "FLEET_ACCESS_AUD",
        value_delimiter = ',',
        requires = "access_team_domain"
    )]
    pub access_aud: Vec<String>,

    /// An Access application audience an /agent token must be for: with it, /agent needs a
    /// valid service-token JWT for one of these. Repeatable
    #[arg(
        long,
        env = "FLEET_AGENT_ACCESS_AUD",
        value_delimiter = ',',
        requires = "access_team_domain"
    )]
    pub agent_access_aud: Vec<String>,

    /// Cloudflare Turnstile secret: a connection must pass `verify` before it joins (counts
    /// as a viewer or an arrival), takes a seat or sends an intent. Without it, or
    /// --turnstile-secret-id, no verification is asked for (staging, local runs, tests)
    #[arg(
        long,
        env = "FLEET_TURNSTILE_SECRET",
        hide_env_values = true,
        requires = "turnstile_site_key",
        conflicts_with = "turnstile_secret_id"
    )]
    pub turnstile_secret: Option<String>,

    /// The Turnstile site key and secret from Secrets Manager (a secret name or ARN, read in
    /// --secrets-region): JSON with the keys FLEET_TURNSTILE_SITE_KEY and
    /// FLEET_TURNSTILE_SECRET. The coordinator does not start when it cannot read it
    #[arg(long, env = "FLEET_TURNSTILE_SECRET_ID")]
    pub turnstile_secret_id: Option<String>,

    /// The Turnstile site key the page's widget uses, sent in each connection's hello
    #[arg(long, env = "FLEET_TURNSTILE_SITE_KEY", requires = "turnstile_secret")]
    pub turnstile_site_key: Option<String>,

    /// Decoder for the poster frame (`raw` for tests)
    #[arg(long, value_enum, default_value_t = FleetAggregateCodec::Ffmpeg, hide = true)]
    pub poster_codec: FleetAggregateCodec,

    /// Wall tiles that may be lent to visitors at once (default: 2 or a tenth of the
    /// tiles, rounded up, whichever is smaller)
    #[arg(long)]
    pub max_borrowed: Option<usize>,

    /// A GPU host launch template (`<region>:<name>`, repeatable; several in a region are
    /// one request's pools). With any, the coordinator launches the GPU hosts itself: spot
    /// first in each region in turn, on demand in each region in turn at once when spot is
    /// refused for capacity, and terminates them after --idle-scale-down seconds with no
    /// active viewer. The regions are preferences, in the order their first template is
    /// given.
    #[arg(
        long = "host-template",
        env = "FLEET_HOST_TEMPLATES",
        value_delimiter = ','
    )]
    pub host_templates: Vec<crate::fleet::coord::hosts::Regional>,

    /// A subnet GPU hosts may launch in (`<region>:<subnet id>`, repeatable); every region
    /// with a --host-template needs at least one
    #[arg(
        long = "host-subnet",
        env = "FLEET_HOST_SUBNETS",
        value_delimiter = ','
    )]
    pub host_subnets: Vec<crate::fleet::coord::hosts::Regional>,

    /// A launch template of pages mode's host (`<region>:<name>`, repeatable, one region).
    /// With any, the coordinator runs one such CPU host while the fleet is awake, as it runs
    /// the GPU hosts: spot first, on demand when spot is refused for capacity (at most one),
    /// none while the fleet sleeps. Its instances are tagged `Purpose=fcvm-fleet-renders`.
    #[arg(
        long = "renders-template",
        env = "FLEET_RENDERS_TEMPLATES",
        value_delimiter = ','
    )]
    pub renders_templates: Vec<crate::fleet::coord::hosts::Regional>,

    /// A subnet pages mode's host may launch in (`<region>:<subnet id>`, repeatable); the
    /// region of the --renders-template needs at least one
    #[arg(
        long = "renders-subnet",
        env = "FLEET_RENDERS_SUBNETS",
        value_delimiter = ','
    )]
    pub renders_subnets: Vec<crate::fleet::coord::hosts::Regional>,

    /// A launch template of the Starts host (`<region>:<name>`, repeatable, one region). With
    /// any, the coordinator runs one such CPU host while a visible viewer shows Starts mode
    /// and 120 s longer, on spot only: the GPU hosts serve the mode until it does and
    /// whenever spot is refused. Its instances are tagged `Purpose=fcvm-fleet-starts`.
    #[arg(
        long = "starts-template",
        env = "FLEET_STARTS_TEMPLATES",
        value_delimiter = ','
    )]
    pub starts_templates: Vec<crate::fleet::coord::hosts::Regional>,

    /// A subnet the Starts host may launch in (`<region>:<subnet id>`, repeatable); the
    /// region of the --starts-template needs at least one
    #[arg(
        long = "starts-subnet",
        env = "FLEET_STARTS_SUBNETS",
        value_delimiter = ','
    )]
    pub starts_subnets: Vec<crate::fleet::coord::hosts::Regional>,

    /// A host the coordinator does not launch whose agent dials it (the agent's --host name,
    /// repeatable). Needed beside any --host-template, --renders-template or --starts-template,
    /// with which every other dialing host must be an instance the coordinator launched. The
    /// name is all that is checked, so protect /agent with --agent-access-aud
    #[arg(long = "fixed-host", env = "FLEET_FIXED_HOSTS", value_delimiter = ',')]
    pub fixed_hosts: Vec<String>,

    /// Sleep with no active viewer (no tiles, every VM stopped) and wake for the next one,
    /// on hosts the coordinator does not launch (a fixed host, a test box). Implied by any
    /// --host-template, --renders-template or --starts-template.
    #[arg(long)]
    pub sleep_when_idle: bool,

    /// GPU hosts while the fleet is awake, in all host regions together. Above 1, a host
    /// that gets a spot interruption notice is replaced at the notice, and the fcvm side
    /// re-tiles across the GPUs that render when a host drains or is not yet back, instead of
    /// keeping dark places for it
    #[arg(long, env = "FLEET_AWAKE_HOSTS", default_value_t = 1)]
    pub awake_hosts: u32,

    /// How a region's GPU hosts are placed across its availability zones: `none` (one
    /// request for the shortfall, EC2 picks the subnets) or `az` (one host per request, into
    /// a zone no live host of the region is in, while the region has a --host-subnet in one)
    #[arg(long, env = "FLEET_HOST_SPREAD", value_enum, default_value_t = crate::fleet::coord::hosts::HostSpread::None)]
    pub host_spread: crate::fleet::coord::hosts::HostSpread,

    /// Most on-demand GPU hosts the fleet runs, all regions together (spot's fallback)
    #[arg(
        long,
        env = "FLEET_HOST_ON_DEMAND_MAX",
        default_value_t = 8,
        value_parser = clap::value_parser!(u32).range(0..=8)
    )]
    pub host_on_demand_max: u32,

    /// Seconds with no active viewer before the fleet scales down
    #[arg(long, default_value_t = 600)]
    pub idle_scale_down: u64,

    /// Seconds without a new viewer before the fleet scales down, even while pages stay
    /// connected (a new connection, not a reconnect, or a page's Wake button). 0 turns it off.
    #[arg(long, env = "FLEET_SLEEP_WITHOUT_NEW_VIEWER", default_value_t = 3600)]
    pub sleep_without_new_viewer: u64,

    /// Seconds of --sleep-without-new-viewer that must remain for a connected page that
    /// becomes active (shown again, or reconnecting) to wake a sleeping fleet. With less
    /// left the page's Wake button wakes it.
    #[arg(long, env = "FLEET_MIN_WAKE_REMAINING", default_value_t = 600)]
    pub min_wake_remaining: u64,

    /// The most the fleet may spend in one UTC day, in USD. The coordinator meters what the
    /// fleet's GPU hosts, pages mode's host and EC2 tiles cost (spot at the spot price, on
    /// demand at the on-demand rate) and, at this less 15 minutes of the current burn, sleeps
    /// the fleet until 00:00 UTC: no wake or claim wakes it. Needs a fleet that sleeps
    /// (--host-template, --renders-template or --sleep-when-idle) and instances to meter
    /// (--host-template, --renders-template or --ec2 aws). Off without it.
    #[arg(long, env = "FLEET_DAILY_SPEND_USD")]
    pub daily_spend_usd: Option<f64>,

    /// On-demand rates the spend meter uses, `<instance type>=<USD per hour>`, comma
    /// separated, over its built-in rates for the fleet's instance types (us-east-1 list
    /// prices). Spot instances are priced at their current spot price. A host group launches
    /// only types this table prices.
    #[arg(long, env = "FLEET_SPEND_RATES", value_delimiter = ',')]
    pub spend_rates: Vec<String>,

    /// Weekly UTC windows in which the fleet stays awake with no viewers, comma separated,
    /// each `<Mon..Sun> HH:MM-HH:MM` (`Sat 17:00-23:00,Sun 17:00-21:00`; an end at or before
    /// the start is on the next day). Inside one the fleet wakes at once and does not sleep for
    /// want of viewers; the time is charged to --daily-spend-usd, and a spent budget still
    /// sleeps it until 00:00 UTC. Needs a fleet that sleeps (--host-template or
    /// --sleep-when-idle).
    #[arg(long, env = "FLEET_WARM_HOURS", value_delimiter = ',')]
    pub warm_hours: Vec<fleet_core::warm::Window>,

    /// Seconds a viewer watches an empty sky, after the last word has left it, before the
    /// wall writes a line of GPU history itself. 0 turns it off.
    #[arg(long, env = "FLEET_HISTORY_IDLE", default_value_t = 60)]
    pub history_idle: u64,

    /// Operator endpoint (POST /quarantine/release) on this address, which must be loopback
    /// (127.0.0.0/8 or ::1): it has no authentication. Off without it.
    #[arg(long)]
    pub admin_listen: Option<String>,

    /// EC2 tiles the EC2 side runs; one without an instance is a dark tile. At most 40, the
    /// EC2 launches viewers may cause in 10 minutes, so a race of every tile fits
    #[arg(long, default_value_t = 8, value_parser = parse_ec2_tiles)]
    pub ec2_tiles: usize,

    /// Regions to launch EC2 tiles in, tried in order (comma separated)
    #[arg(long, env = "FLEET_REGIONS", value_delimiter = ',')]
    pub ec2_regions: Vec<String>,

    /// The EC2 tile launch template (one-time spot)
    #[arg(long, default_value = "fcvm-fleet-tile-x86_64")]
    pub ec2_template: String,

    /// An on-demand tile launch template, tried when every region refuses spot capacity
    #[arg(long)]
    pub ec2_on_demand_template: Option<String>,

    /// Keep up to this many EC2 tile instances stopped when the fleet sleeps, and start
    /// them at the next wake instead of launching (needs --ec2-pool-template)
    #[arg(long, default_value_t = 0, requires = "ec2_pool_template")]
    pub ec2_pool: usize,

    /// The tile launch template cold launches use while --ec2-pool is above 0: one whose
    /// instances can be stopped (persistent spot that stops on interruption, or on demand)
    #[arg(long)]
    pub ec2_pool_template: Option<String>,

    /// The subnets (one per AZ) to launch EC2 tiles in, per region, tried in order before
    /// the next region: `<region>:<subnet>[,<subnet>...]`, repeatable (FLEET_EC2_SUBNETS:
    /// entries separated by spaces). A region without any launches in the template's subnet.
    #[arg(long, env = "FLEET_EC2_SUBNETS", value_delimiter = ' ')]
    pub ec2_subnets: Vec<String>,

    /// The security group of a tile's interface in each region with --ec2-subnets:
    /// `<region>:<group id>`, repeatable (FLEET_EC2_SECURITY_GROUPS: entries separated by
    /// spaces)
    #[arg(long, env = "FLEET_EC2_SECURITY_GROUPS", value_delimiter = ' ')]
    pub ec2_security_group: Vec<String>,

    /// Where Lambda tiles come from. With `aws`, --lambda-tiles of the AWS half's
    /// --ec2-tiles places are Lambda tiles, and the coordinator's port 443 routes by server
    /// name: their tunnel, their viewers, and the EC2 aggregator (needs --ec2-aggregate-tls)
    #[arg(long, value_enum, default_value_t = FleetLambda::None)]
    pub lambda: FleetLambda,

    /// How many of the AWS half's --ec2-tiles places are Lambda tiles (at most all of them)
    #[arg(long, default_value_t = 0)]
    pub lambda_tiles: usize,

    /// The region the Lambda tiles' functions run in
    #[arg(long, env = "FLEET_LAMBDA_REGION", default_value = "us-east-1")]
    pub lambda_region: String,

    /// The lane image the functions run, by digest: `<repository>@sha256:<hex>`. A tag is
    /// refused; fleet/lambda/release.py keeps the selected digests in the repository
    #[arg(long, env = "FLEET_LAMBDA_IMAGE")]
    pub lambda_image: Option<String>,

    /// The functions' execution role (ARN)
    #[arg(long, env = "FLEET_LAMBDA_ROLE")]
    pub lambda_role: Option<String>,

    /// The Lambda Managed Instances capacity provider (ARN) the functions run on
    #[arg(long, env = "FLEET_LAMBDA_CAPACITY_PROVIDER")]
    pub lambda_capacity_provider: Option<String>,
    /// This fleet's name, tagged on its EC2 tiles at launch (`Fleet=<name>`). At start and
    /// shutdown the coordinator terminates the tiles tagged with it, so two fleets in one
    /// account (staging and production) need different names.
    #[arg(long, env = "FLEET_NAME", default_value = "stage")]
    pub fleet_name: String,

    /// The fleet's DNS zone: the certificate's (`*.<zone>`, with --tls-scope zone), the EC2
    /// tiles' health name (`ec2-<n>.<zone>`, with --tls-scope zone), and the parent of
    /// --dns-subzone
    #[arg(long, default_value = "fcvm.dev")]
    pub dns_zone: String,

    /// The Cloudflare token for --dns-zone, in this Secrets Manager secret: the certificate
    /// renewal writes its DNS-01 records with it
    #[arg(long)]
    pub dns_token_secret: Option<String>,

    /// The zone's Cloudflare id (default: looked up by name)
    #[arg(long)]
    pub dns_zone_id: Option<String>,
    /// Name launches in this subzone of --dns-zone (`<label>.<subzone>`) and serve it as
    /// its authoritative DNS server: a name answers from the moment it is published. The
    /// parent zone delegates the subzone with NS records and no DS record. Without it,
    /// launches are not named and tiles show the URLs their agents report.
    #[arg(long, requires_all = ["dns_subzone_ns", "dns_listen"])]
    pub dns_subzone: Option<String>,

    /// The subzone's nameserver names (comma separated), as the parent's NS records name them
    #[arg(long, value_delimiter = ',')]
    pub dns_subzone_ns: Vec<String>,

    /// Where the subzone's DNS server listens, UDP and TCP (a high port: the load balancer
    /// in front maps port 53 to it)
    #[arg(long)]
    pub dns_listen: Option<std::net::SocketAddr>,

    /// UDP responses per second per source prefix (/24, /56); past it, every second one is
    /// sent truncated and the rest are dropped
    #[arg(long, default_value_t = 200)]
    pub dns_rate_limit: u32,

    /// Keep the wildcard certificate in this secret renewed (30 days before expiry, ACME
    /// DNS-01: through the DNS token with --tls-scope zone, through the subzone's own DNS
    /// server with --tls-scope subzone)
    #[arg(long)]
    pub tls_secret: Option<String>,

    /// What the --tls-secret certificate covers. `zone`: `*.<zone>`, `<zone>` and, with
    /// --dns-subzone, `*.<subzone>`, its DNS-01 records written in --dns-zone with
    /// --dns-token-secret. `subzone`: `*.<subzone>` only, its DNS-01 record answered by this
    /// coordinator's DNS server for --dns-subzone, with no Cloudflare token (--dns-token-secret
    /// is refused). The EC2 tiles' health name is then `ec2-<n>.<subzone>`
    #[arg(long, value_enum, default_value_t = crate::fleet::coord::cert::TlsScope::Zone)]
    pub tls_scope: crate::fleet::coord::cert::TlsScope,

    /// The ACME directory (default: Let's Encrypt production)
    #[arg(long)]
    pub acme_directory: Option<String>,

    /// Region of the fleet's secrets (default: AWS_REGION)
    #[arg(long)]
    pub secrets_region: Option<String>,

    /// ffmpeg binary for the poster frame (decode, then JPEG)
    #[arg(long, default_value = "ffmpeg")]
    pub ffmpeg: String,
}

#[derive(Args, Debug)]
#[command(group(clap::ArgGroup::new("transport").required(true).args(["stdio", "dial"])))]
pub struct FleetAgentArgs {
    /// Speak the agent protocol on stdin and stdout (the coordinator runs this agent)
    #[arg(long)]
    pub stdio: bool,

    /// Dial the coordinator's agent WebSocket (e.g. wss://<api host>/agent) and keep
    /// reconnecting; the VMs keep running while it is away
    #[arg(long)]
    pub dial: Option<String>,

    /// Secrets Manager secret holding the Cloudflare Access service token for --dial
    /// (JSON with client_id and client_secret), read with the instance role
    #[arg(long, requires = "dial")]
    pub access_secret: Option<String>,

    /// Region of --access-secret (default: the instance's region)
    #[arg(long)]
    pub secret_region: Option<String>,

    /// The fleet's wildcard certificate secret, handed to every renderer (written into
    /// --tls-dir and mapped into each VM)
    #[arg(long, group = "tls")]
    pub tls_secret: Option<String>,

    /// The certificate as a local file in the secret's format (`{"cert", "key",
    /// "scene_token"}`), instead of --tls-secret: a host checked with a throwaway CA of its
    /// own (fleet/tools/viewer-acceptance.sh). Read again every hour, as the secret is.
    #[arg(long, group = "tls")]
    pub tls_file: Option<std::path::PathBuf>,

    /// Where the renderers' certificate files are kept on the host
    #[arg(long, default_value = crate::fleet::agent::tls::HOST_DIR)]
    pub tls_dir: std::path::PathBuf,

    /// Name the host by its EC2 instance id (from the instance metadata service)
    #[arg(long, conflicts_with = "host")]
    pub host_from_imds: bool,

    /// Host name reported to the coordinator (default: the system host name)
    #[arg(long)]
    pub host: Option<String>,

    /// Renderer container image every slot runs
    #[arg(long)]
    pub image: String,

    /// First host port; the slot on GPU index i publishes the renderer on base + i
    #[arg(long, env = "FLEET_AGENT_BASE_PORT")]
    pub base_port: u16,

    /// Host address the renderer ports are published on
    #[arg(long, default_value = "127.0.0.1")]
    pub publish_ip: String,

    /// Host name or address browsers use to reach the published ports (default: --publish-ip)
    #[arg(long)]
    pub frame_host: Option<String>,

    /// Run each slot's VM in fcvm's routed mode at `<prefix>::<GPU index + 2>` and report
    /// that address (the coordinator writes it to `slot-<n>.<zone>`).
    #[arg(long, conflicts_with = "ipv6_prefix_from_imds")]
    pub ipv6_prefix: Option<String>,

    /// Take the IPv6 prefix delegated to the instance's primary interface from IMDS.
    #[arg(long)]
    pub ipv6_prefix_from_imds: bool,

    /// Report frame URLs as `wss://<slot id>.<zone>/frames` (the slot's DNS name and the
    /// renderer's TLS port) instead of the publish address.
    #[arg(long)]
    pub frame_zone: Option<String>,

    /// Publish each slot's renderer TLS port (443 in the VM) on --publish-ip at this base
    /// plus the GPU index (hosts whose VMs are not routed); with --frame-zone the frame URL
    /// names the port.
    #[arg(long)]
    pub tls_publish_base: Option<u16>,

    /// The host's public IPv4 address, reported for every slot whose TLS port is published
    /// (--tls-publish-base) so the coordinator names it `<label>-v4.<zone>`: one address per
    /// host, on 443, where the agent's IPv4 front (on --publish-ip, which must be IPv4) routes
    /// each name to its place's own port. Read from IMDS (`public-ipv4`, the address EC2
    /// assigns at launch).
    #[arg(long, requires = "tls_publish_base")]
    pub public_ipv4_from_imds: bool,

    /// GPUs to use instead of the vfio-pci inventory: <sbdf>=<name>,...
    #[arg(long)]
    pub gpus: Option<String>,

    /// VMs this host runs at once (default: one per GPU)
    #[arg(long)]
    pub capacity: Option<usize>,

    /// fcvm binary that runs the VMs (default: this executable)
    #[arg(long)]
    pub fcvm: Option<std::path::PathBuf>,

    /// Extra argument for every `fcvm podman run`, before the image. Repeatable.
    #[arg(long = "fcvm-arg", allow_hyphen_values = true)]
    pub fcvm_args: Vec<String>,

    /// EC2 metadata base URL to poll for spot interruption notices (IMDSv2), e.g.
    /// http://169.254.169.254
    #[arg(long)]
    pub spot_notice_url: Option<String>,

    /// Seconds a relaunch may take from fcvm start to the renderer's first frame
    #[arg(long, default_value_t = 300)]
    pub start_timeout_secs: u64,

    /// Run this host's aggregator, its plain listener on this port of loopback: it joins the
    /// host's tiles into one stream
    #[arg(long)]
    pub aggregate_port: Option<u16>,

    /// Extra argument for the aggregator (`fcvm fleet aggregate`). Repeatable.
    #[arg(long = "aggregate-arg", allow_hyphen_values = true)]
    pub aggregate_args: Vec<String>,

    /// Serve the aggregator's stream to browsers with TLS (the --tls-secret certificate):
    /// on this port of --publish-ip, reported with the host's public IPv4 address
    /// (--public-ipv4-from-imds), and with an IPv6 prefix on port 443 of `<prefix>::1`,
    /// which the agent adds to the host's default IPv6 interface. The coordinator names
    /// both (`agg-<host>-<token>`).
    #[arg(long, requires_all = ["aggregate_port", "tls"])]
    pub aggregate_tls_port: Option<u16>,

    /// A file the host's boot writes once its store is mounted; its modification time is
    /// reported in the hello (the wake's `store_ready` phase)
    #[arg(long)]
    pub store_ready_file: Option<std::path::PathBuf>,

    /// Scrub each standby GPU with `<fcvm> gpu scrub <sbdf>` before reporting it ready; a
    /// failed scrub quarantines the GPU
    #[arg(long)]
    pub scrub: bool,

    /// sysfs root for the GPU inventory and VFIO group lookup (tests)
    #[arg(long, default_value = "/sys", hide = true)]
    pub sysfs_root: std::path::PathBuf,

    /// Potato mode: run up to N CPU-only player VMs (fleet/potato; docs/fleet/ARCHITECTURE.md,
    /// "Potato mode"). With the host's IPv6 prefix (--ipv6-prefix or --ipv6-prefix-from-imds)
    /// every player has its own address in it. Without one the players run rootless, each with
    /// its ball port on the host's loopback, at the ports after the other places' (--base-port).
    #[arg(long, default_value_t = 0)]
    pub potato_players: u32,

    /// Potato mode: the ring's CPU allotment. A player that is not asleep (awake, waking,
    /// booting, or going to sleep until its save has finished and its fcvm has exited) holds
    /// one CPU, and the agent never has more than this many such players: a wake that finds
    /// none free waits for one. At least 3: one player holds the ball, one is saving and one
    /// must be waking. Where the agent runs in a delegated systemd unit with the cpuset
    /// controller (`Delegate=yes`, `DelegateSubgroup=`), the players' VMs and the fcvm
    /// commands that save and restore them are also confined to this many host CPUs.
    #[arg(long, default_value_t = 8)]
    pub potato_cpus: u32,

    /// The potato player image (`make potato-image`)
    #[arg(long, default_value = "localhost/fcvm-potato:fleet")]
    pub potato_image: String,

    /// Memory of each potato player VM, in MiB
    #[arg(long, default_value_t = 256)]
    pub potato_mem: u32,

    /// Where a sleeping potato player's memory is kept (`snapshot create --memory-dir`): a
    /// tmpfs, so a sleep commits no btrfs transaction and a wake reads the memory from RAM.
    /// It takes each sleeping player's memory size there, and is lost on a reboot, as the
    /// players are. Empty: keep the memory in the snapshot directory on the store.
    #[arg(
        long,
        default_value = "/dev/shm/fcvm-potato",
        value_parser = path_or_empty()
    )]
    pub potato_sleep_memory_dir: std::path::PathBuf,

    /// The most sleeping players' memory may take in --potato-sleep-memory-dir, in MiB,
    /// counting one --potato-mem for each player whose last sleep is there and one for each
    /// sleep in flight; a sleep that would go over it keeps its memory on the store. 0: twice
    /// the players' memory (--potato-players times --potato-mem), room for every player's
    /// sleep and for each one's next while the earlier is still held. The agent empties the
    /// directory when it starts, and keeps every sleep on the store if fcvm would refuse it.
    #[arg(long, default_value_t = 0)]
    pub potato_sleep_memory_cap_mib: u64,

    /// Phones mode: run Android phones on the last N GPUs of the inventory instead of
    /// renderers (needs --phone-image, --phone-aosp, --phone-emulator and --phone-apk)
    #[arg(long, default_value_t = 0, requires_all = ["phone_image", "phone_aosp", "phone_emulator", "phone_apk"])]
    pub phones: usize,

    /// The phone container image (fleet/phone)
    #[arg(long)]
    pub phone_image: Option<String>,

    /// The Android system image and tools built from AOSP source (scripts/phone/aosp.sh
    /// --root-path), mapped read-only at /android
    #[arg(long)]
    pub phone_aosp: Option<std::path::PathBuf>,

    /// The emulator built from source (scripts/phone/emulator.sh --path), mapped read-only
    /// at /emu
    #[arg(long)]
    pub phone_emulator: Option<std::path::PathBuf>,

    /// The app every phone runs (Robot Park, scripts/phone/app.sh); its directory is mapped
    /// read-only at /work
    #[arg(long)]
    pub phone_apk: Option<std::path::PathBuf>,

    /// A warm snapshot of a running phone (`fcvm snapshot create --gpu-warm` of a phone
    /// launched as this agent launches one): each phone is a clone of it on its own GPU
    /// (flow B, about 6 s to the app's first frame) instead of a cold boot
    #[arg(long)]
    pub phone_snapshot: Option<String>,

    /// The phones' web browser (scripts/phone/browser.sh --apk-path), in the directory of
    /// --phone-apk: each phone has it open on www.nvidia.com behind Robot Park, its only way
    /// out the phone web proxy this agent serves on the host's loopback
    /// (docs/fleet/ARCHITECTURE.md, "The browser")
    #[arg(long, requires = "phone_apk")]
    pub phone_browser_apk: Option<std::path::PathBuf>,

    /// Windows mode: run N disposable Windows sandboxes on this x86_64 host, each a clone of
    /// one gold snapshot of an idle logged-on desktop (docs/fleet/windows-sandboxes.md);
    /// needs --windows-image
    #[arg(long, default_value_t = 0, requires = "windows_image")]
    pub windows: u32,

    /// The Windows image directory fleet/windows/build-image.sh made (disk.raw, CLOUDHV.fd,
    /// sandbox-password, manifest.json)
    #[arg(long)]
    pub windows_image: Option<std::path::PathBuf>,

    /// The bridge container image (fleet/windows/bridge), one per sandbox on the host
    #[arg(long, default_value = "localhost/fcvm-windows-bridge:fleet")]
    pub windows_bridge_image: String,

    /// Where the agent keeps each image's gold desktop reference
    #[arg(long, default_value = "/mnt/fcvm-btrfs/windows-fleet")]
    pub windows_state_dir: std::path::PathBuf,

    /// fcvm's snapshot directory, where a gold snapshot made before is found
    #[arg(long, default_value = "/mnt/fcvm-btrfs/snapshots")]
    pub windows_snapshot_dir: std::path::PathBuf,

    /// The gold desktop is idle once its VM uses under this share of one core on average over
    /// 20 s (the gold VM of the fleet's image measured 0.14 to 0.17 once its desktop settled)
    #[arg(long, default_value_t = 0.25)]
    pub windows_idle_cpu: f64,

    /// podman, which runs the bridges (tests)
    #[arg(long, default_value = "podman", hide = true)]
    pub windows_podman: std::path::PathBuf,

    /// Minecraft mode: run N Pumpkin servers on this host, each a clone of one gold snapshot of
    /// a server with its world loaded and its bots joined (docs/fleet/minecraft.md). With an IPv6
    /// prefix each server runs in fcvm's routed mode at its own address; without one it runs in
    /// rootless mode, published on --publish-ip at the port after the GPUs' and the sandboxes'
    #[arg(long, default_value_t = 0)]
    pub minecraft: u32,

    /// The tile image (make minecraft-image), in the podman store of the user the agent runs as
    #[arg(long, default_value = "localhost/fcvm-minecraft:fleet")]
    pub minecraft_image: String,

    /// Each server VM's memory, MiB
    #[arg(long, default_value_t = 1024)]
    pub minecraft_mem: u32,

    /// Each server VM's vCPUs
    #[arg(long, default_value_t = 1)]
    pub minecraft_cpus: u32,

    /// Bots in each server
    #[arg(long, default_value_t = 3)]
    pub minecraft_bots: u32,

    /// The snapshot directory of the fcvm the agent runs, where the gold snapshot and the forks
    /// are made [default: `snapshots` in the data directory, which FCVM_DATA_DIR sets]
    #[arg(long)]
    pub minecraft_snapshot_dir: Option<std::path::PathBuf>,

    /// Restore every server from this gold snapshot, made before by an agent (its `<tag>` folder
    /// and `<tag>.minecraft.json` in --minecraft-snapshot-dir), and make none: the host then
    /// needs neither podman nor the tile image
    #[arg(
        long,
        value_name = "TAG",
        requires = "minecraft",
        conflicts_with_all = [
            "minecraft_image", "minecraft_mem", "minecraft_cpus", "minecraft_bots",
        ]
    )]
    pub minecraft_snapshot: Option<String>,

    /// Pages mode: run pages mode's host module (`fcvm fleet renders-bench`'s) while the
    /// coordinator orders it to (docs/fleet/ARCHITECTURE.md, "Pages mode"). The agent must run
    /// in a subgroup of a delegated systemd unit, as renders-bench must, and not as root, so it
    /// takes no IPv6 prefix (--frames-ipv6 names the frame socket's address).
    #[arg(long, requires = "renders_args", conflicts_with_all = ["ipv6_prefix", "ipv6_prefix_from_imds"])]
    pub renders: bool,

    /// Pages mode: one of the module's options, as `fcvm fleet renders-bench` takes it
    /// (`--renders-arg=--corpus=/srv/corpus`). Repeatable. `--levels`, `--seconds`,
    /// `--overlay-text` and `--overlay-transform` are the benchmark's and are refused: under
    /// the agent the coordinator's orders say when to render and what overlay to serve.
    #[arg(long = "renders-arg", allow_hyphen_values = true, requires = "renders")]
    pub renders_args: Vec<String>,

    /// Pages mode: the frame socket's IPv6 address, already on one of the host's interfaces
    /// (a unit run as root puts it there before the agent). The agent only binds it
    #[arg(long, requires_all = ["renders", "tls"], conflicts_with = "frames_ipv6_from_imds")]
    pub frames_ipv6: Option<std::net::Ipv6Addr>,

    /// Pages mode: the frame socket's IPv6 address is `<prefix>::1` of the IPv6 prefix IMDS
    /// gives the instance's primary interface, already on the host, as --frames-ipv6
    #[arg(long, requires_all = ["renders", "tls"])]
    pub frames_ipv6_from_imds: bool,

    /// Starts mode: OCI image containing `starts-guest` (`make starts-image`). When set, the
    /// agent supervises `fcvm fleet starts-demo` behind the host's IPv4 SNI front and IPv6
    /// address, pausing VM launches whenever zero viewers are connected.
    #[arg(long, requires = "starts_rate")]
    pub starts_image: Option<String>,

    /// Starts mode: target verified starts/s on this host when a viewer is connected. The host
    /// image says what its host can do.
    #[arg(long, requires = "starts_image", value_parser = clap::value_parser!(u32).range(1..))]
    pub starts_rate: Option<u32>,

    /// Starts mode: this host runs only the Starts demo and offers nothing of the wall's (no
    /// GPU, phone, sandbox, server or potato player), which its hello says
    #[arg(long, requires = "starts_image", conflicts_with = "renders")]
    pub starts_only: bool,

    /// Starts mode: host-local HTTP health port (`starts-demo --listen`)
    #[arg(long, default_value_t = 20310)]
    pub starts_port: u16,

    /// Starts mode: tmpfs directory for Remember mode snapshot memory (`--remember-memory-dir`)
    #[arg(
        long,
        default_value = "/dev/shm/fcvm-starts",
        value_parser = path_or_empty()
    )]
    pub starts_memory_dir: std::path::PathBuf,
}

/// `fcvm fleet phone-web-proxy`: the phones' web proxy on its own (a warm phone's bake and
/// `make phone-test` run it; an agent with phones runs it itself)
#[derive(Args, Debug)]
pub struct FleetPhoneWebProxyArgs {
    /// Address to listen on; phones reach it through `--forward-localhost`
    #[arg(long, default_value = "127.0.0.1:3128")]
    pub listen: std::net::SocketAddr,
}

/// `fcvm fleet renders-bench`: pages mode's host module ("One VM per page") on its own. It
/// must run in a subgroup of a delegated systemd unit (`Delegate=yes` with
/// `DelegateSubgroup=`), because each side runs in a cpuset of its own. The fleet agent runs
/// the same module with these options (`fcvm fleet agent --renders --renders-arg ...`).
#[derive(Args, Debug, Clone)]
pub struct FleetRendersBenchArgs {
    /// Where the records go: renders.jsonl, samples.jsonl, report.json, summary.json, logs
    #[arg(long)]
    pub out: std::path::PathBuf,
    /// Scratch for the run (certificates, name files, injected bytes): a directory of the
    /// module's own, removed at its start and at its end
    #[arg(long)]
    pub run_dir: std::path::PathBuf,
    /// A file the module writes its stage to, by rename, as it starts and stops
    #[arg(long)]
    pub status_file: Option<std::path::PathBuf>,
    /// The repository's bench/chromium (the replay, the drivers, the worker)
    #[arg(long)]
    pub bench: std::path::PathBuf,
    /// The captured pages the replays serve
    #[arg(long)]
    pub corpus: std::path::PathBuf,
    /// The pages to render, in the wall's order (comma separated)
    #[arg(long, value_delimiter = ',', required = true)]
    pub urls: Vec<String>,
    /// The snapshot every clone is restored from
    #[arg(long)]
    pub snapshot_tag: String,
    /// The snapshot is made from this image when it is absent (`fcvm podman prepare`), with
    /// these vCPUs and memory, on 2 MiB pages unless `--hugepages false`
    #[arg(long, default_value = "localhost/chromium-bench-req")]
    pub image: String,
    #[arg(long, default_value_t = 4)]
    pub vcpus: u32,
    #[arg(long, default_value_t = 1024)]
    pub mem_mib: u32,
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    pub hugepages: bool,
    /// How the memory server fills clone memory
    #[arg(long, default_value = "minor")]
    pub uffd_mode: String,
    /// A Kitesurf build: `src` (the repository) and `tools/node-*/bin`
    #[arg(long)]
    pub kitesurf: Option<std::path::PathBuf>,
    /// The engine bundle to serve (default: `<kitesurf>/dist`)
    #[arg(long)]
    pub kitesurf_dist: Option<std::path::PathBuf>,
    /// Host CPUs of the fcvm side, the engines and the harness
    #[arg(long, default_value = "0-39")]
    pub cpus_fcvm: String,
    #[arg(long, default_value = "40-79")]
    pub cpus_engines: String,
    #[arg(long, default_value = "80-95")]
    pub cpus_harness: String,
    /// The most clones in flight, and the most engines (one engine per render in flight);
    /// 0 leaves a side out
    #[arg(long, default_value_t = 40)]
    pub max_fcvm: u32,
    #[arg(long, default_value_t = 48)]
    pub max_engines: u32,
    /// Hold these renders in flight (fcvm,engines) and run no search
    #[arg(long, value_delimiter = ',')]
    pub levels: Option<Vec<u32>>,
    /// Start an engine again, between renders, once its anonymous memory passes this; 0
    /// never does
    #[arg(long, default_value_t = 4096)]
    pub recycle_mib: u64,
    /// Replay processes behind each side's address
    #[arg(long, default_value_t = 4)]
    pub replay_procs: u32,
    /// Harness CPUs each side's replay is confined to, the rest being the drivers'. 0 (the
    /// default) confines nothing below the harness set: the replays and the drivers share
    /// it, as each side shares its own
    #[arg(long, default_value_t = 0)]
    pub replay_cpus: u32,
    /// The replays' addresses and ports. The fcvm side's also answers DNS for the clones.
    #[arg(long, default_value = "127.0.0.1")]
    pub replay_addr_fcvm: std::net::Ipv4Addr,
    #[arg(long, default_value = "127.0.0.3")]
    pub replay_addr_engines: std::net::Ipv4Addr,
    #[arg(long, default_value_t = 80)]
    pub replay_http_port: u16,
    #[arg(long, default_value_t = 443)]
    pub replay_tls_port: u16,
    #[arg(long, default_value_t = 53)]
    pub replay_dns_port: u16,
    /// The first engine's port on 127.0.0.1; engine N listens on this plus N
    #[arg(long, default_value_t = 28800)]
    pub engine_port_base: u16,
    /// The CSS viewport both renderers are given
    #[arg(long, default_value = "1280x720")]
    pub viewport: String,
    /// The longest one render may take, in seconds
    #[arg(long, default_value_t = 30)]
    pub timeout_s: u32,
    /// The trailing window of the wall's figures, in seconds
    #[arg(long, default_value_t = 30)]
    pub window_s: u32,
    /// Stop after this many seconds of rendering; 0 runs until a signal
    #[arg(long, default_value_t = 0)]
    pub seconds: u64,
    /// A text and a transform put into every page, as a visitor's would be
    #[arg(long)]
    pub overlay_text: Option<String>,
    #[arg(long)]
    pub overlay_transform: Option<String>,
    /// Values for the Setup lists that the module cannot read itself (`side.name=value`)
    #[arg(long = "setup")]
    pub setup: Vec<String>,
    /// Serve the frame socket (fleet/PROTOCOL.md, "The frame socket") without TLS on this
    /// address: for host-local readers and the host checks (repeatable)
    #[arg(long)]
    pub frames_listen: Vec<String>,
    /// Serve the frame socket with TLS on this address (repeatable), with the certificate in
    /// --frames-tls-file (`tls.json`, the renderers' file)
    #[arg(long = "frames-tls-listen", requires = "frames_tls_file")]
    pub frames_tls_listen: Vec<String>,
    /// Serve the frame socket with TLS on this address behind the host's IPv4 front: only this
    /// host's own connections, each beginning with a PROXY protocol v2 header naming its viewer
    /// (repeatable)
    #[arg(long = "frames-proxied-listen", requires = "frames_tls_file")]
    pub frames_proxied_listen: Vec<String>,
    /// The IPv4 front's token for the proxied listeners: the agent's, never an option
    #[arg(skip)]
    pub frames_front_token: Option<crate::fleet::renders::wire::FrontToken>,
    #[arg(long)]
    pub frames_tls_file: Option<std::path::PathBuf>,
    /// The frame socket's admission keys for a module run on its own: a file with a JSON list of
    /// 32-byte keys in hex. Under the agent the coordinator's keys are used, and this is refused
    #[arg(long)]
    pub frames_admit_file: Option<std::path::PathBuf>,
    /// The coordinator's admission keys as they change: the agent's, never an option
    #[arg(skip)]
    pub frames_keys: Option<tokio::sync::watch::Receiver<crate::fleet::renders::frames::FrameKeys>>,
    /// Wait at this stage until the module is ended: the host checks' option
    /// (renders_teardown_check.py, renders_agent_check.py). Under the agent, an order to stop
    /// or the end of the connection ends a module held at a stage of its start (`cgroups` to
    /// `workers`); one held at `start`, `running` or `stopping` is ended only with the agent's
    /// process, whose end lets the reaper remove everything
    #[arg(long, hide = true)]
    pub hold_at: Option<String>,
}

/// `fcvm fleet renders-reap`: started by the module, which holds the other end of
/// `--watch-fd`
#[derive(Args, Debug)]
pub struct FleetRendersReapArgs {
    #[arg(long)]
    pub watch_fd: i32,
    /// The run directory's lock, flocked by the module and inherited by this process.
    /// Without it the reaper takes the lock itself and refuses to sweep while it is held.
    #[arg(long)]
    pub lock_fd: Option<i32>,
    #[arg(long = "cgroup")]
    pub cgroup: Vec<std::path::PathBuf>,
    #[arg(long)]
    pub run_dir: std::path::PathBuf,
    #[arg(long)]
    pub snapshot_tag: String,
    #[arg(long, default_value_t = 20000)]
    pub deadline_ms: u64,
    #[arg(long)]
    pub report: Option<std::path::PathBuf>,
}

/// `fcvm fleet renders-frames`: started by a pages-mode module, which feeds it on standard
/// input and whose end of input ends it
#[derive(Args, Debug)]
pub struct FleetRendersFramesArgs {
    /// The module's image store (`<run dir>/shots`)
    #[arg(long)]
    pub store: std::path::PathBuf,
    /// Serve without TLS on this address (repeatable)
    #[arg(long)]
    pub listen: Vec<String>,
    /// Serve with TLS on this address (repeatable)
    #[arg(long = "tls-listen", requires = "tls_file")]
    pub tls_listen: Vec<String>,
    /// Serve with TLS on this address behind the IPv4 front (repeatable)
    #[arg(long = "proxied-listen", requires = "tls_file")]
    pub proxied_listen: Vec<String>,
    /// The certificate file (`tls.json`), read again every 2 s
    #[arg(long)]
    pub tls_file: Option<std::path::PathBuf>,
}

/// `fcvm fleet lambda-tile`: a Lambda tile's runtime (fleet/PROTOCOL.md, "Lambda tile").
/// The coordinator sets every value in the function's configuration.
#[derive(Args, Debug)]
pub struct FleetLambdaTileArgs {
    /// The tile's slot, `lam-<n>`
    #[arg(long, env = "FLEET_TILE_SLOT")]
    pub slot: String,

    /// The generation this function version runs
    #[arg(long, env = "FLEET_TILE_GENERATION")]
    pub generation: u64,

    /// The tunnel credential the coordinator minted for this slot and generation
    #[arg(long, env = "FLEET_TILE_CREDENTIAL", hide_env_values = true)]
    pub credential: String,

    /// The coordinator's tunnel endpoint, `host[:port]` (port 443 by default)
    #[arg(long, env = "FLEET_TILE_TUNNEL")]
    pub tunnel: String,

    /// The certificate secret (JSON with `cert`, `key` and `scene_token`), as an EC2 tile reads it
    #[arg(
        long,
        env = "FLEET_TLS_SECRET",
        default_value = "fcvm-fleet/tls-wildcard"
    )]
    pub tls_secret: String,

    /// The certificate secret's region
    #[arg(long, env = "FLEET_SECRET_REGION", default_value = "us-east-2")]
    pub tls_secret_region: String,

    /// Where the certificate and scene token files are written (the environment's /tmp)
    #[arg(long, env = "FLEET_TILE_STATE_DIR", default_value = "/tmp/fleet-tile")]
    pub state_dir: std::path::PathBuf,

    /// The renderer's command line
    #[arg(
        long,
        env = "FLEET_TILE_RENDERER",
        default_value = "/usr/local/bin/fleet-renderer"
    )]
    pub renderer: String,

    /// The renderer's HTTP port on loopback
    #[arg(long, default_value_t = 8080)]
    pub http_port: u16,

    /// The renderer's TLS port on loopback (above 1023: the environment's user binds no
    /// privileged port)
    #[arg(long, default_value_t = 8443)]
    pub tls_port: u16,

    /// Invocations served at once
    #[arg(long, default_value_t = 2)]
    pub workers: usize,
}

// ============================================================================
// Setup Command
// ============================================================================

#[derive(Args, Debug)]
pub struct SetupArgs {
    /// Generate default config file at ~/.config/fcvm/rootfs-config.toml and exit
    #[arg(long)]
    pub generate_config: bool,

    /// With --generate-config, write the config beside this binary (`build-config/`), which
    /// this binary reads before the user-wide one, instead of ~/.config/fcvm
    #[arg(long, requires = "generate_config")]
    pub build_config: bool,

    /// Overwrite existing config when using --generate-config
    #[arg(long, requires = "generate_config")]
    pub force: bool,

    /// Path to custom rootfs config file
    #[arg(long)]
    pub config: Option<String>,

    /// Setup a kernel profile (e.g., "nested" for nested virtualization)
    /// Profiles are defined in rootfs-config.toml under [kernel_profiles.*]
    #[arg(long)]
    pub kernel_profile: Option<String>,

    /// Build kernels locally instead of downloading from releases
    /// (use if download fails or you've modified kernel sources)
    #[arg(long)]
    pub build_kernels: bool,

    /// Rebuild the profile kernel from source, skipping the release download.
    /// `--build-kernels` only builds after a download FAILS, so it cannot
    /// refresh content whose release is still published. Requires
    /// --kernel-profile.
    #[arg(long, requires = "kernel_profile")]
    pub force_build_kernels: bool,

    /// Override rootfs filesystem type from kernel profile config (for testing).
    #[arg(long, value_enum, hide = true)]
    pub rootfs_type: Option<RootfsType>,

    /// Install kernel as the host kernel and configure GRUB.
    /// Requires --kernel-profile flag. After setup, reboot to activate.
    #[arg(long, requires = "kernel_profile")]
    pub install_host_kernel: bool,

    /// Build the Cloud Hypervisor backend binary from the [cloud_hypervisor]
    /// config (repo + branch), content-addressed under assets_dir/cloud-hypervisor/.
    /// CH is an optional VMM backend (`--hypervisor cloud-hypervisor`), so it is
    /// built on demand rather than on every setup.
    #[arg(long)]
    pub cloud_hypervisor: bool,

    /// Build every pinned Firecracker (for the profiles whose kernels are published) and the
    /// pinned Cloud Hypervisor from source, never from a published build, and write each binary
    /// and a manifest.json of their names, commits, architecture, libc and SHA-256 to this
    /// directory, then exit. vmm.yml publishes what this writes.
    #[arg(long, value_name = "DIR")]
    pub vmm_artifacts: Option<String>,

    /// Make the default profile's runtime assets (the released kernel, pasta, the pinned
    /// Firecracker with its confinement filters, the fc-agent initrd) and write them, with
    /// this fcvm, its fc-agent, the config and a MANIFEST of SHA-256 sums, to this directory
    /// as a self-contained bundle for an image that runs VMs without running setup, then
    /// exit. No rootfs is made. The config is copied as it was read, so a consumer points its
    /// assets_dir at DIR/assets; pasta's and Firecracker's names carry the build's libc tag,
    /// which MANIFEST records and the consumer's libc must match. runner-bundle.yml publishes
    /// what this writes.
    #[arg(long, value_name = "DIR", conflicts_with = "vmm_artifacts")]
    pub runner_bundle: Option<String>,

    /// Only make the tmpfs directory the data directory's owner keeps VM states in
    /// (/run/fcvm-<uid>) and install the tmpfiles.d rule that makes it at every boot
    /// (/etc/tmpfiles.d/fcvm-<uid>.conf; remove that file to undo). Needs root. A full
    /// setup run as root does this too. Without it a user's VM states are kept in the
    /// data directory, where starts are slower.
    #[arg(long)]
    pub runtime_dir: bool,
}

// ============================================================================
// Serve Command
// ============================================================================

#[derive(Args, Debug)]
pub struct ServeArgs {
    /// Port to listen on
    #[arg(long, default_value_t = 8090)]
    pub port: u16,

    /// Start every sandbox with `--no-snapshot`: a cold boot that neither restores from
    /// nor creates the snapshot cache. By default each sandbox is an
    /// `fcvm podman run` that restores from the cache when its snapshot exists.
    #[arg(long)]
    pub no_snapshot: bool,

    /// Seconds a sandbox create waits for the sandbox to become healthy. A create that is not
    /// healthy by then stops the sandbox and returns 500.
    #[arg(
        long,
        default_value_t = DEFAULT_CREATE_TIMEOUT_SECS,
        value_parser = clap::value_parser!(u64).range(1..)
    )]
    pub create_timeout: u64,

    /// Keep this many network namespaces built and free, so that a create takes one instead
    /// of building it (`fcvm netpool serve`). By default twice the host's CPUs, at most 128. 0 keeps none, and so does --no-snapshot,
    /// since only a restored sandbox takes one.
    #[arg(long)]
    pub ready_networks: Option<usize>,

    /// Do not record write sets. By default, the first time a sandbox starts from a snapshot that
    /// has none, the server restores the snapshot once more in the background to record which
    /// memory pages a starting VM writes, so that later sandboxes start faster.
    #[arg(long)]
    pub no_record_write_sets: bool,

    /// What carries the sandboxes' traffic out of their namespaces (`RootlessStack`): tun
    /// (default), fcvm's own forwarder with no pasta process, or pasta.
    #[arg(long, value_enum, default_value_t = RootlessStack::Tun, env = "FCVM_ROOTLESS_STACK")]
    pub rootless_stack: RootlessStack,

    /// Who pulls each sandbox's registry image: guest (default) or host, as in
    /// `fcvm podman run --pull`. With host, the pull and the conversion of an image's first
    /// create count toward --create-timeout
    #[arg(long, value_enum, default_value_t = PullSide::Guest)]
    pub pull: PullSide,
}

/// Default for `fcvm serve --create-timeout`.
pub const DEFAULT_CREATE_TIMEOUT_SECS: u64 = 120;

// ============================================================================
// Completions Command
// ============================================================================

#[derive(Args, Debug)]
pub struct CompletionsArgs {
    /// Shell to generate completions for
    #[arg(value_enum)]
    pub shell: Shell,
}

// ============================================================================
// Podman Commands
// ============================================================================

#[derive(Args, Debug)]
pub struct PodmanArgs {
    #[command(subcommand)]
    pub cmd: PodmanCommands,
}

#[derive(Subcommand, Debug)]
pub enum PodmanCommands {
    /// Run a container in a microVM (Firecracker or Cloud Hypervisor)
    Run(RunArgs),
    /// Build and verify the healthy startup snapshot, then reap the disposable VM
    ///
    /// Takes the same arguments as `run`. On a cache miss it boots one disposable VM,
    /// waits for the container to report healthy, installs a full memory+disk snapshot,
    /// reaps every host resource, and prints one JSON line naming the installed
    /// generation. On a hit it verifies that generation and prints the same line without
    /// booting. Nothing else is left running.
    ///
    /// The snapshot is keyed by the content of these arguments. `--tag` installs it under
    /// a name you choose so `fcvm snapshot serve` and `fcvm snapshot run` can address it,
    /// and marks it a user snapshot so `fcvm snapshots prune` keeps it. `--force` rebuilds
    /// content whose cache key did not change.
    Prepare(PrepareArgs),
}

/// `podman prepare` takes every `podman run` argument plus the two that only make
/// sense for a build-and-exit command: where to install the result, and whether to
/// rebuild one that is already installed.
#[derive(Args, Debug)]
pub struct PrepareArgs {
    /// Install the startup snapshot under this name instead of the content-addressed
    /// cache key, and mark it a user snapshot so `fcvm snapshots prune` keeps it.
    /// The name is an ordinary snapshot name: `fcvm snapshot serve <tag>`,
    /// `fcvm snapshot run --snapshot <tag>`, `fcvm snapshots ls` and
    /// `fcvm snapshots delete <tag>` all address it the same way they address a
    /// `fcvm snapshot create --tag` snapshot. A tag holding a different image or VM
    /// shape is rebuilt, so the result always matches the arguments you passed.
    #[arg(long)]
    pub tag: Option<String>,

    /// Rebuild even when the installed generation already matches these arguments.
    /// Needed when the content changed without the cache key changing, e.g. a remote
    /// image reference repointed to a new digest.
    #[arg(long)]
    pub force: bool,

    /// Seconds to wait for the disposable VM's container to become healthy
    /// before giving up. The default fits images that start serving quickly;
    /// workloads that import a large image or warm caches before their health
    /// check passes need more. Not part of the snapshot's cache key.
    #[arg(long, default_value_t = 600)]
    pub ready_timeout: u64,

    /// Do not record a working set for the snapshot. By default a prepare whose snapshot
    /// has none restores it once through a memory server and tears the clone down, so
    /// the first restore that follows replays a recorded set instead of faulting every
    /// page in on demand.
    #[arg(long)]
    pub no_record_working_set: bool,

    /// Allocate and map all of the VM's memory on the host before the VM starts, so the
    /// guest does not wait for it page by page. Use it for a VM that writes most of its
    /// memory, on a host whose free memory is not in large blocks. The VM then takes all of
    /// `--mem` from the start. Needs a Firecracker whose version says `prefault`. No effect
    /// on a prepare that restores a cached pre-start snapshot. Not part of the snapshot's
    /// cache key.
    #[arg(long)]
    pub prefault_memory: bool,

    #[command(flatten)]
    pub run: RunArgs,
}

/// The memory of a `podman run` guest given no `--mem` whose kernel profile names no
/// `default_mem_mib`, in MiB.
pub const DEFAULT_MEM_MIB: u32 = 1024;

#[derive(Args, Debug)]
pub struct RunArgs {
    /// VM name (required)
    #[arg(long)]
    pub name: String,

    /// vCPUs, or "unlimited" to use all host CPUs (default: 2, max: 32)
    #[arg(long, default_value = "2", value_parser = parse_cpu)]
    pub cpu: u8,

    /// Memory in MiB, or "unlimited" to use all host memory (default: 1024, or the kernel
    /// profile's `default_mem_mib`: 2048 for `--kernel-profile nested`)
    #[arg(long, value_parser = parse_mem)]
    pub mem: Option<u32>,

    /// Enable 2MB hugepage-backed VM memory for improved TLB performance.
    /// Requires pre-allocated hugepage pool on the host.
    /// Memory size (--mem) must be divisible by 2 when using hugepages.
    /// Snapshot restore uses UFFD page fault handler automatically.
    #[arg(long)]
    pub hugepages: bool,

    /// Minimum free space on root filesystem (default: 10G).
    /// Disk is expanded after CoW copy if free space is below this threshold.
    #[arg(long, default_value = "10G")]
    pub rootfs_size: String,

    /// Override the guest DNS server. Written to the guest's resolv.conf at
    /// boot, so it is baked into any snapshot taken from this VM. Rootless
    /// guests reach host loopback services via the pasta gateway 10.0.2.2,
    /// so `--dns 10.0.2.2` points the guest at a DNS server bound on host
    /// 127.0.0.1 (the corpus replay benchmark arm). Naming the gateway also
    /// stops pasta claiming the guest's port 53 for the host's own resolver,
    /// which would otherwise send those queries somewhere else entirely
    /// (src/network/pasta.rs, resolver_is_pasta_gateway).
    #[arg(long)]
    pub dns: Option<String>,

    /// Volume mapping(s): HOST:GUEST[:ro] (repeat for multiple).
    /// With :ro the map is read-only in the guest OS and the container and
    /// follows the host's files; without it the guest keeps the size and mtime
    /// of files it has cached.
    #[arg(long, action = clap::ArgAction::Append)]
    pub map: Vec<String>,

    /// Use portable inode numbering for FUSE volumes: the guest sees inode numbers derived
    /// from file paths instead of the server's own, the same on every machine. Snapshots
    /// restore the guest's inodes by path either way.
    #[arg(long)]
    pub portable_volumes: bool,

    /// Extra disk(s): HOST_PATH:GUEST_MOUNT[:ro] (repeat for multiple)
    /// Disks appear as /dev/vdb, /dev/vdc, etc. in order specified.
    /// Mounted at GUEST_MOUNT in both VM and container.
    /// Read-only disks (:ro) can be used with snapshots/clones.
    /// Read-write disks block snapshot/clone operations.
    /// Example: --disk /data.raw:/data --disk /scratch.raw:/scratch:ro
    #[arg(long, action = clap::ArgAction::Append)]
    pub disk: Vec<String>,

    /// Create disk image from directory: HOST_DIR:GUEST_MOUNT[:ro]
    /// Creates an ext4 image from HOST_DIR contents and mounts at GUEST_MOUNT.
    /// Image is stored in VM's data directory and cleaned up on exit.
    /// The snapshot cache is keyed on a read-only HOST_DIR's content, so a changed
    /// directory never restores an older image.
    /// Example: --disk-dir ./mydata:/data:ro
    #[arg(long, action = clap::ArgAction::Append)]
    pub disk_dir: Vec<String>,

    /// Read-only host image over virtio-pmem with DAX: HOST_IMAGE:GUEST_MOUNT:ro
    /// (repeat for multiple). Devices appear as /dev/pmem0, /dev/pmem1, ... in order
    /// and are mounted at GUEST_MOUNT in both VM and container with -o ro,noload,dax=always.
    /// The image's file data stays out of guest RAM and the memory snapshot, and
    /// clones share it through the host page cache. The image must be an ext4
    /// filesystem with 4 KiB blocks (mkfs.ext4 -b 4096), its length a multiple of
    /// 2 MiB, and it cannot be on tmpfs, ramfs, hugetlbfs, FUSE, NFS, SMB or 9p, where
    /// fcvm cannot see a write to it, or on overlayfs, which hides the filesystem that
    /// holds it.
    /// fcvm copies each content of the image into <data_dir>/pmem once, named by the
    /// SHA-256 of its bytes, so two paths with the same bytes, or an image touched without
    /// a change, share one copy and one snapshot: a reflink when that directory is on the
    /// image's filesystem and the filesystem shares extents (btrfs, XFS with reflink),
    /// otherwise a copy of the image's non-zero blocks that keeps it sparse. It hashes and
    /// copies under a read lease, which the kernel grants only to the image's owner or
    /// root and refuses while a process has the image open for writing; a run that opens
    /// it for writing meanwhile makes the run fail, and waits for the copy to finish. An
    /// image whose inode, length, modification and change time were recorded at least
    /// 2 s after its last change is not read again. VMs, snapshots and clones map the
    /// copy: writes to HOST_IMAGE after a run starts never reach them, and the next run
    /// copies the new content. Copies are not deleted yet.
    /// Firecracker only.
    /// Example: --pmem /data/cache.ext4:/mnt/cache:ro
    #[arg(long, action = clap::ArgAction::Append)]
    pub pmem: Vec<String>,

    /// Pass a host PCI device, such as a GPU, through to the VM: its address
    /// (SSSS:BB:DD.F or BB:DD.F, as `lspci -D` prints it). Repeat for more than one.
    /// The device must be bound to vfio-pci and its /dev/vfio group open to this
    /// user. Needs --kernel-profile gpu (Firecracker with the PCI transport).
    /// The VM boots and is snapshotted without the device, and the device is
    /// attached when the VM is restored from that snapshot, so GPU and non-GPU runs
    /// share one snapshot. A VM with a passthrough device cannot be snapshotted.
    /// Not with --balloon or --pmem, whose memory handling pinned DMA memory forbids.
    #[arg(long, action = clap::ArgAction::Append, value_name = "PCI_ADDRESS",
          conflicts_with_all = ["balloon", "pmem"])]
    pub gpu: Vec<String>,

    /// Share directory via NFS: HOST_DIR:GUEST_MOUNT[:ro]
    /// Starts NFS server on host, VM mounts via network.
    /// Requires NFS kernel support (use --kernel-profile nested or --build-kernels).
    /// Example: --nfs /data:/mnt/data:ro
    #[arg(long, action = clap::ArgAction::Append)]
    pub nfs: Vec<String>,

    /// Environment vars KEY=VALUE (repeat for multiple; values may contain commas)
    #[arg(long, action = clap::ArgAction::Append)]
    pub env: Vec<String>,

    /// Labels KEY=VALUE for tagging VMs (repeat for multiple)
    #[arg(long, action = clap::ArgAction::Append)]
    pub label: Vec<String>,

    /// Command to run inside container
    ///
    /// Example: --cmd "nginx -g 'daemon off;'"
    #[arg(long)]
    pub cmd: Option<String>,

    /// Publish host ports to guest
    /// Grammar: [HOSTIP:]HOSTPORT:GUESTPORT[/PROTO], comma-separated or repeated.
    /// An IPv6 HOSTIP goes in brackets: [::]:80:80 listens on every host address.
    /// Rootless and routed networking listen on HOSTIP, or on the VM's own loopback
    /// address (config.network.loopback_ip in `fcvm ls --json`) when there is none.
    /// Bridged networking always listens on the VM's veth address and rejects an
    /// IPv6 HOSTIP.
    /// A TCP mapping ending in /loopback (8080:80/loopback, 127.0.0.1:8080:80/tcp/loopback)
    /// reaches its guest service as a loopback client, 127.0.0.1, for a service that
    /// trusts loopback clients. Rootless and routed only, on a host loopback address or
    /// none, since every client of the mapping gets that trust.
    #[arg(long, action = clap::ArgAction::Append, value_delimiter=',')]
    pub publish: Vec<String>,

    /// Routed networking and the rootless TUN stack (`--rootless-stack tun`), which relay
    /// published TCP ports through fcvm: refuse a client of a published port, by closing it
    /// without a byte, while its source holds N connections on this VM's published ports. A
    /// source is an IPv4 address or an IPv6 /64. Loopback, private (10/8, 172.16/12,
    /// 192.168/16, 100.64/10, fc00::/7) and link-local sources are not counted: they are this
    /// host's own relays. The guest sees every relayed client come from the relay, so it
    /// cannot count them itself. Not part of any snapshot key. The other modes ignore it.
    #[arg(long, value_name = "N", value_parser = clap::value_parser!(u32).range(1..))]
    pub publish_limit_per_source: Option<u32>,

    /// Balloon device target MiB. If not specified, no balloon device is configured.
    /// Whether a device exists is part of the snapshot key and the target is not:
    /// a run restored from a snapshot has its own target set before the guest resumes.
    /// That needs a guest kernel with the virtio balloon driver; without one, use
    /// --no-snapshot.
    /// A startup snapshot (--health-check) is kept per target.
    /// `fcvm balloon` reads and changes the target of a running VM.
    #[arg(long)]
    pub balloon: Option<u32>,

    /// Turn on free page reporting on the balloon device: the guest reports the
    /// memory it has freed and the host takes it back, without the balloon target
    /// changing. Needs --balloon (--balloon 0 attaches a device that holds no
    /// memory) and Firecracker, and is not supported with --hugepages.
    /// The guest has to accept the feature. One booted with init_on_free=1 or with
    /// page poisoning does not, its balloon device then never comes up, and the run
    /// fails.
    /// Part of the snapshot key: a restored VM keeps the setting its device was
    /// booted with, so runs with and without the flag do not share snapshots.
    #[arg(long)]
    pub free_page_reporting: bool,

    /// Size in KiB of the blocks that a guest with --free-page-reporting gives back: a
    /// power of two from 4 to 2048. Default: the guest kernel's, 2048.
    /// A guest frees most of its memory in pieces smaller than 2 MiB, so small blocks
    /// give back more. Each block takes the host a call, and blocks that are not next to
    /// each other split the VMM's mapping of guest memory (vm.max_map_count).
    /// Part of the snapshot key, and a restored VM keeps it.
    #[arg(long, value_name = "KIB", requires = "free_page_reporting", value_parser = parse_reporting_block)]
    pub free_page_reporting_kib: Option<u32>,

    /// Queues of each drive (default: one per vCPU). Firecracker serves a queue on a thread of
    /// its own, one request at a time, so with one queue every read of a drive waits for the
    /// read before it. More queues let that many vCPUs read at once, which helps a guest that
    /// reads data its host has not cached. No more than --cpu.
    /// Each drive costs one host thread per queue.
    /// Firecracker only: a Cloud Hypervisor VM, and one on a Firecracker whose --version does
    /// not say block-queues, has one queue and is refused more.
    /// Part of the snapshot key: the guest finds its queues at boot, so a restored VM keeps
    /// the number it was booted with.
    #[arg(long, value_parser = clap::value_parser!(u16).range(1..=32))]
    pub drive_queues: Option<u16>,

    /// Network mode: bridged (requires sudo) or rootless (no sudo)
    #[arg(long, value_enum, default_value_t = NetworkMode::Rootless)]
    pub network: NetworkMode,

    /// What carries a rootless VM's traffic out of its namespace: pasta (default), or tun,
    /// fcvm's own forwarder with no pasta (see `RootlessStack`). Only --network rootless
    /// reads it. Not part of the snapshot key: the guest's addresses, routes and MTU are
    /// the same under both, so a snapshot made under one restores under the other.
    #[arg(long, value_enum, default_value_t = RootlessStack::Pasta, env = "FCVM_ROOTLESS_STACK")]
    pub rootless_stack: RootlessStack,

    /// Give this rootless VM an address of its own at the `fcvm proxy serve` at HOST:PORT, which
    /// it keeps when it moves to another host, and its connections with it (`snapshot create
    /// --move`). Repeat it for several proxies of the same VMs, any one of which is enough. All
    /// of the guest's traffic goes through a proxy, and its --publish ports are there.
    #[arg(
        long,
        value_name = "HOST:PORT",
        env = "FCVM_PROXY",
        value_delimiter = ',',
        requires = "proxy_tls"
    )]
    pub proxy: Vec<String>,

    /// The directory with this host's certificate for --proxy, its key and the authority
    /// (cert.pem, key.pem, ca.pem), as `fcvm proxy certs` makes one.
    #[arg(long, value_name = "DIR", env = "FCVM_PROXY_TLS")]
    pub proxy_tls: Option<std::path::PathBuf>,

    /// VMM backend: firecracker (default) or cloud-hypervisor (#632).
    #[arg(long, value_enum, default_value_t = Hypervisor::Firecracker)]
    pub hypervisor: Hypervisor,

    /// Routable IPv6 prefix for routed mode VM addressing: CIDR notation for
    /// a delegated subnet of any length up to /120 (e.g.
    /// 2803:6086:9892:947b:1feb:1cca:2:0/112), or a bare 4-group /64
    /// shorthand (e.g. 2803:6084:7058:46f6). Each VM gets a unique address
    /// inside the subnet via NDP proxy. When set, MASQUERADE is skipped (the
    /// prefix is directly routable). When not set, a /64 is auto-detected
    /// from host interfaces. Also read from FCVM_IPV6_PREFIX, for a host whose
    /// own addresses are not a routable /64: every routed run there needs it.
    /// The other network modes ignore it, and their snapshot keys do not include it.
    #[arg(long, env = "FCVM_IPV6_PREFIX")]
    pub ipv6_prefix: Option<String>,

    /// The VM's IPv6 address in routed mode, instead of one derived from its random VM
    /// id. It must lie inside the prefix in use (--ipv6-prefix, FCVM_IPV6_PREFIX or the
    /// detected /64) and must not be the prefix's address 0 or 1. An address another
    /// live VM holds is refused. Only valid with --network routed. Not part of any
    /// snapshot key: a VM restored from a snapshot takes the address it is given.
    #[arg(long, value_name = "ADDR")]
    pub ipv6_address: Option<std::net::Ipv6Addr>,

    /// HTTP health check URL. If not specified, health is based on container running status.
    /// The probe is plain HTTP for the URL's port, path and query, and the URL hostname is
    /// sent as the Host header.
    /// Rootless mode connects to the guest address from inside the VM's network namespace.
    /// Routed mode connects to the guest address from inside the VM's named namespace.
    /// Bridged mode connects from the host to the VM's own veth address, which the guest
    /// holds in a VM that booted and which forwards to the guest in a restored VM.
    /// Only http:// URLs: an https:// one is refused, since the probe would speak plain HTTP
    /// to a TLS port.
    /// Example: --health-check http://myapp.example.com/status
    #[arg(long, value_parser = parse_health_check)]
    pub health_check: Option<String>,

    /// Take a startup snapshot of the running container at its first Healthy, and restore
    /// one when it exists, so an identical later run starts with the container already
    /// running instead of starting it with `podman run`. Without --health-check, Healthy is
    /// the container's start (or its image's HEALTHCHECK). Off by default: every run
    /// restored from the snapshot shares whatever the container made when it started
    /// (keys, IDs, random seeds, a registration with a server). `fcvm serve` passes it.
    #[arg(long)]
    pub startup_snapshot: bool,

    /// Timeout in seconds for HTTP health check requests. Default: 5.
    #[arg(long, default_value = "5")]
    pub health_check_timeout: u64,

    /// A command the guest runs inside the container after every restore of this VM's
    /// snapshot, before the clone is published: `timeout -k 5 45 sh -c <CMD>` as the
    /// container's user (the image needs sh and timeout). It runs last in the restore,
    /// after the stale sockets are retired and the network, NFS shares and egress proxy
    /// are back, with new inbound connections still gated: the command can reach out,
    /// and no published-port client reaches the clone before it is done. A failure, or
    /// the command outliving its 45 s (the guest gives up on the whole hook at 60 s),
    /// keeps the clone unpublished and fails the restore. A restore whose container is not
    /// running (the pre-start snapshot's, taken before it exists) skips it. Recorded in the
    /// VM's state and the snapshot's metadata, not in the snapshot cache key. For state a
    /// process cannot carry across a snapshot, such as service-discovery data as old as
    /// the snapshot.
    /// Example: --on-restore 'curl -sf http://[::1]:8088/sr-resubscribe-tiers'
    #[arg(long)]
    pub on_restore: Option<String>,

    /// The guest kernel's transparent huge page mode (`always`, `madvise` or `never`);
    /// without it the guest keeps its kernel's own. A clone's memory is a copy-on-write
    /// view of its snapshot, and under `always` one write into a large anonymous mapping
    /// makes a whole 2 MiB page private to that clone. Applied at boot and at every
    /// restore of this VM's snapshots, not part of the snapshot cache key; recorded in
    /// the snapshot's metadata, which `snapshot run` inherits.
    #[arg(long, value_name = "MODE", value_parser = ["always", "madvise", "never"])]
    pub guest_thp: Option<String>,

    /// Run container as USER:GROUP (e.g., --user 1000:1000)
    /// Equivalent to podman run --userns=keep-id on the host
    #[arg(long)]
    pub user: Option<String>,

    /// Forward specific localhost ports to the host gateway via TCP proxy.
    /// Enables containers to reach host-only services via localhost, on 127.0.0.1 and ::1.
    /// The port is opened to the guest on both of the host's loopback addresses: with
    /// routed networking the host side dials 127.0.0.1, and ::1 when that is refused, so
    /// a host service bound to either is reached. Rootless networking reaches 127.0.0.1
    /// only.
    /// Supported with rootless and routed networking (not bridged).
    /// Comma-separated port list, e.g., --forward-localhost 1421,9099
    #[arg(long, value_delimiter = ',')]
    pub forward_localhost: Vec<u16>,

    /// Limit the guest to these ports of the host's loopback, TCP and UDP, comma-separated
    /// (e.g. 8080,9000; an empty string allows none). It reaches them at 10.0.2.2 and
    /// fd00::2 as before; every other port there, and every other address of this host's
    /// network namespace, is refused, whatever the guest's root sends. Addresses outside it
    /// stay reachable, a containerized host's parent machine and its other containers too.
    /// Without the option nothing is refused. Needs --rootless-stack tun. Name a
    /// --forward-localhost port here too, and 53 for --dns 10.0.2.2. A snapshot of the VM
    /// records the limit, and `snapshot run` applies it; it is not part of the pre-start
    /// snapshot's key.
    #[arg(long, value_name = "PORTS")]
    pub host_loopback_ports: Option<crate::network::HostLoopbackPorts>,

    /// Let a rootless guest connect to this host's instance metadata service (169.254.169.254
    /// and fd00:ec2::254) through fcvm's egress proxy, which refuses it otherwise. The service
    /// gives whoever asks the credentials of the host's role.
    #[arg(long)]
    pub allow_host_metadata: bool,

    /// Run container in privileged mode (allows mknod, device access, etc.)
    /// Use for POSIX compliance tests that need full filesystem capabilities
    #[arg(long)]
    pub privileged: bool,

    /// Keep two `crun exec` waiting in the container for the next commands, so that a plain
    /// `fcvm exec` in it does not pay for starting one. For a root container. The waiting
    /// processes are in the container, and in the VM's snapshots. `fcvm serve` passes it.
    #[arg(long, env = "FCVM_READY_EXEC")]
    pub ready_exec: bool,

    /// Keep STDIN open even if not attached
    #[arg(short, long)]
    pub interactive: bool,

    /// Allocate a pseudo-TTY
    #[arg(short, long)]
    pub tty: bool,

    /// Debug fc-agent with strace (output to /tmp/fc-agent.strace in guest)
    /// Useful for diagnosing fc-agent startup issues
    #[arg(long)]
    pub strace_agent: bool,

    /// Run setup if kernel/rootfs are missing (takes 5-10 minutes on first run)
    /// Without this flag, fcvm will fail if setup hasn't been run
    #[arg(long)]
    pub setup: bool,

    /// Custom kernel path (overrides default kernel from setup)
    #[arg(long)]
    pub kernel: Option<String>,

    /// Kernel profile to use (e.g., "nested" for nested virtualization)
    /// Must be set up first with: fcvm setup --kernel-profile <name>
    #[arg(long)]
    pub kernel_profile: Option<String>,

    /// Directory for vsock socket (default: the VM's runtime directory, `<runtime>/vm/<v>`)
    /// Use this to create a predictable socket path for external listeners.
    /// Example: --vsock-dir /tmp/myvm creates /tmp/myvm/vsock.sock
    #[arg(long)]
    pub vsock_dir: Option<String>,

    /// Disable automatic snapshot cache (bypass snapshot lookup and creation).
    /// By default, fcvm creates snapshots after container image pull for fast subsequent launches.
    #[arg(long)]
    pub no_snapshot: bool,

    /// Use non-blocking writes for container stdout/stderr on the host side.
    /// Without this flag, a slow or broken pipe reader (e.g., `fcvm ... | slow-consumer`)
    /// backpressures the entire output pipeline into the container, potentially deadlocking
    /// FUSE-based services like configerator_fuse. With this flag, output that can't be
    /// written immediately is dropped, keeping the container healthy at the cost of lost logs.
    #[arg(long)]
    pub non_blocking_output: bool,

    /// Override rootfs filesystem type from kernel profile config (for testing).
    /// Normally driven by rootfs_type in kernel profile config.
    #[arg(long, value_enum, hide = true)]
    pub rootfs_type: Option<RootfsType>,

    /// Image delivery mode for localhost and --pull host images (default: auto-detect from kernel profile).
    /// overlay: pre-built overlay storage (instant), btrfs: pre-built btrfs image (instant),
    /// archive: docker archive via podman load (slow).
    #[arg(long, value_enum)]
    pub image_mode: Option<ImageMode>,

    /// Who pulls a registry image. guest: podman in the VM pulls it onto the VM's own disk.
    /// host: the host's podman pulls it, only when it does not have it, and the VM gets it as
    /// it gets a localhost/ image; in overlay mode on Firecracker VMs can then share its pages.
    /// host needs podman and skopeo on the host, and keeps the image in podman's store and in
    /// fcvm's image-cache/. No effect on a localhost/ image, docker-archive: or podman-store:
    #[arg(long, value_enum, default_value_t = PullSide::Guest)]
    pub pull: PullSide,

    /// Container image (e.g., nginx:alpine or localhost/myimage), or docker-archive:FILE for
    /// one saved to a file, or podman-store:FILE for an ext4 image of a podman store that holds
    /// one image. The two files need no podman on the host
    pub image: String,

    /// Command and arguments to run in container (alternative to --cmd)
    /// Example: fcvm podman run --name foo --network bridged alpine:latest sh -c "echo hello"
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pub command_args: Vec<String>,

    /// Internal (not a CLI flag): cold-boot from this captured disk instead of the
    /// content-addressed base rootfs. Set by the disk-only clone dispatcher.
    #[arg(skip)]
    pub rootfs_override: Option<std::path::PathBuf>,

    /// Internal (not a CLI flag): attach this pre-built read-only image device
    /// (overlay additionalImageStore / docker archive) instead of exporting one.
    /// Set by the disk-only clone dispatcher from snapshot metadata so the captured
    /// container's image layers stay reachable.
    #[arg(skip)]
    pub image_disk_override: Option<std::path::PathBuf>,

    /// Internal (not a CLI flag): the devices `pmem` names once each image is in the
    /// pmem store, with the image each was copied from. podman run sets it when it
    /// resolves `pmem`, and the disk-only clone and reboot dispatchers set it from
    /// snapshot metadata; `pmem` then holds exactly these devices' specs.
    #[arg(skip)]
    pub pmem_devices: Vec<crate::state::types::PmemDevice>,

    /// Internal (not a CLI flag): what `disk` and `disk_dir` resolved to for the
    /// snapshot key, set once by podman run before it computes the key. A read-only
    /// `--disk-dir` is built from the private copy named here, not from HOST_DIR.
    #[arg(skip)]
    pub resolved_extra_disks: Option<crate::storage::disk_dir::ResolvedExtraDisks>,

    /// Disable swap for this VM: memory.swap.max=0 on the VM's own cgroup, which fcvm
    /// enters before it starts anything (see `FCVM_CGROUP_PARENT`). Guest memory is then
    /// never swapped; under pressure the kernel evicts file cache instead. Needs root, or an
    /// unprivileged start in a cgroup delegated to its user, on a cgroup2 host where the
    /// memory controller can be enabled for the VM's cgroup; fcvm refuses to start without
    /// it. Not part of any snapshot key.
    #[arg(long)]
    pub no_swap: bool,

    /// Confine this VM's VMM: no capabilities, none regained by its exec, no_new_privs,
    /// no core dumps, and a syscall allowlist per thread. A syscall outside the allowlist
    /// kills the VMM, and the guest with it; FCVM_CONFINE_SECCOMP=log records such
    /// syscalls instead, to check a workload before enforcing (DESIGN.md, "Confining
    /// the VMM"). It does not yet restrict files or sockets; later layers do. Rootless mode,
    /// the Firecracker backend and the default Firecracker build only, on a kernel with
    /// Landlock ABI 9 or later; a start that cannot be confined is refused, never run
    /// unconfined. The host's `[confine] mode = "required"` (or FCVM_CONFINE=required)
    /// confines every start. Not part of any snapshot key.
    #[arg(long)]
    pub confine: bool,
}

impl RunArgs {
    /// The queues of each drive when there are more than one. The podman launch sets
    /// `drive_queues` from `--drive-queues` or the default before anything reads it
    /// (`podman::default_drive_queues`).
    pub fn several_drive_queues(&self) -> Option<u16> {
        self.drive_queues.filter(|count| *count > 1)
    }

    /// The guest's memory in MiB. The podman launch sets `mem` from `--mem` or the kernel
    /// profile's default before anything reads it (`podman::resolve_mem`).
    pub fn mem_mib(&self) -> u32 {
        self.mem.unwrap_or(DEFAULT_MEM_MIB)
    }
}

// ============================================================================
// Snapshot Commands
// ============================================================================

#[derive(Args, Debug)]
pub struct SnapshotArgs {
    #[command(subcommand)]
    pub cmd: SnapshotCommands,
}

#[derive(Subcommand, Debug)]
pub enum SnapshotCommands {
    /// Create snapshot from a running VM
    Create(SnapshotCreateArgs),
    /// Serve snapshot memory for cloning
    Serve(SnapshotServeArgs),
    /// Run a clone from a snapshot
    Run(Box<SnapshotRunArgs>),
    /// Keep the memory of a snapshot on this host, for `snapshot run --memory-base`
    Hold(SnapshotHoldArgs),
    /// Write down which pages of its snapshot's memory a VM on held memory used
    ///
    /// The list is kept in the snapshot's directory, and an archive of the snapshot carries it. A VM
    /// that `snapshot run --memory-base` starts on the snapshot, or on an overlay on it, then has the
    /// pages that this one wrote before it runs, and gets the listed pages of zeros while it starts,
    /// which costs it their size in memory of its own.
    /// The VM runs with `snapshot run --memory-base`. Record it once, when it has done what the next
    /// ones do first. Of a VM that was made from an overlay, the list goes to the snapshot that the
    /// overlay is on, and has the overlay's pages too. Prints one line of JSON that names the snapshot.
    PrefaultList(SnapshotPrefaultListArgs),
    /// Write most of an overlay's memory while the VM runs, for a shorter pause later
    ///
    /// Writes to DIR what the VM has changed by now in the memory of the snapshot that it was made from
    /// (`memory-ahead.runs`, `.zero` and `.pack`), and does not stop it. `snapshot create --overlay --ahead
    /// DIR` then saves only what changed since, and the two together are the overlay. Send these files to
    /// the other host first, and the rest of the overlay to the same directory there.
    ///
    /// A VM that `snapshot create --overlay` refuses is refused here too, and so is one whose memory
    /// comes from a memory server (`snapshot run --pid`).
    OverlayAhead(SnapshotOverlayAheadArgs),
    /// List running snapshot servers
    Ls,
    /// Write a snapshot as one archive, to a file or to stdout
    Export(SnapshotExportArgs),
    /// Write a snapshot as two files for an object store, for `snapshot run --from`
    Pack(SnapshotPackArgs),
    /// Install the snapshot in an archive that `snapshot export` wrote
    ///
    /// Installs the snapshot under the tag it was exported from, and the image disk and the
    /// pmem images it reads where this host lacks them.
    ///
    /// An archive is trusted as a snapshot made on this host is: its config names host paths
    /// a restored VM is given (mapped directories, the image disk), and an image disk it
    /// installs becomes this host's cached disk for that image. Import only archives whose
    /// exporter you would let create snapshots on this host.
    Import(SnapshotImportArgs),
    /// Say whether this fcvm can restore a snapshot, from its config.json alone
    ///
    /// Exits 0 when it can. Otherwise it exits 1 and says why: the snapshot's fc-agent speaks
    /// other versions of the protocols between guest and host, the snapshot is in another
    /// format, or it needs another host kernel or another Cloud Hypervisor build. Nothing else
    /// of the snapshot is read, so a host can ask this before it fetches an archive.
    Check(SnapshotCheckArgs),
    /// Internal: undoes what a memory snapshot create changed on its source VM if the create
    /// stops before reopening the source (`commands::snapshot_guard`)
    #[command(hide = true)]
    SourceGuard(SnapshotSourceGuardArgs),
}

/// The descriptors and VM a snapshot create hands its source guard
/// (`commands::snapshot_guard`). Only the create spawns it.
#[derive(Args, Debug)]
pub struct SnapshotSourceGuardArgs {
    /// The guard's end of the create's socket pair, inherited
    #[arg(long)]
    pub channel_fd: i32,
    /// A pidfd of the create process, inherited
    #[arg(long)]
    pub pidfd: i32,
    /// The create's per-VM snapshot lock (the same open file description), inherited
    #[arg(long)]
    pub lock_fd: i32,
    /// The source VM's id
    #[arg(long)]
    pub vm_id: String,
    /// The snapshot being created, for logs
    #[arg(long)]
    pub snapshot: String,
    /// The source VM's VMM
    #[arg(long, value_enum)]
    pub hypervisor: Hypervisor,
    /// The VMM's API socket
    #[arg(long)]
    pub api_socket: std::path::PathBuf,
    /// The guest's exec vsock socket; absent for a guest that runs no fc-agent
    #[arg(long)]
    pub vsock_socket: Option<std::path::PathBuf>,
    /// How long the VMM resume may take: a create killed during the save leaves the save
    /// running in the VMM, and the resume waits behind it
    #[arg(long)]
    pub resume_timeout_secs: u64,
    /// The create's token: it names a disk-only create's freeze cancel mark, which the
    /// guard's thaw writes, and a warm GPU create's park, which the guard's unpark cancels
    #[arg(long)]
    pub create_token: Option<String>,
}

#[derive(Args, Debug)]
pub struct SnapshotExportArgs {
    /// Snapshot name to export
    pub tag: String,

    /// Write the archive to FILE, which is replaced only once the whole archive is written
    /// and synced, and is readable by its owner alone (it holds the guest's memory). Without
    /// this the archive goes to stdout, which must not be a terminal.
    #[arg(long, value_name = "FILE")]
    pub output: Option<std::path::PathBuf>,

    /// Leave the data of the image disk out of the stream, for a reader that has it from an
    /// earlier export and puts it back in its place. `fcvm snapshot import` refuses the archive
    /// until that is done. DIGEST is the disk's `sha256` in the trailer
    /// of that archive. Fails before the first byte of the stream unless this host has exported
    /// the disk whole since it started, with that digest, and the disk is unchanged since.
    #[arg(long, value_name = "DIGEST", conflicts_with = "output")]
    pub without_image_disk: Option<String>,
}

#[derive(Args, Debug)]
pub struct SnapshotPackArgs {
    /// The snapshot
    pub tag: String,

    /// Write the files `data` and `manifest` to the directory DIR. Put both into the store as
    /// they are. The memory pages that VMs of the snapshot used so far
    /// (`snapshot serve` records them) are in front, in the order of their first use.
    #[arg(long, value_name = "DIR")]
    pub out: std::path::PathBuf,

    /// Put the disk pieces in FILE behind those pages. `snapshot run --record-disk-reads` writes it.
    #[arg(long, value_name = "FILE")]
    pub disk_reads: Option<std::path::PathBuf>,

    /// The size of a chunk that a starting VM uses, in KiB. A chunk is one request, and is
    /// checked before the VM gets any of it.
    #[arg(long, value_name = "KIB", default_value_t = 1024, value_parser = clap::value_parser!(u32).range(4..=16384))]
    pub front_chunk: u32,

    /// The size of every other chunk, in KiB
    #[arg(long, value_name = "KIB", default_value_t = 8192, value_parser = clap::value_parser!(u32).range(4096..=65536))]
    pub chunk: u32,
}

#[derive(Args, Debug)]
pub struct SnapshotPrefaultListArgs {
    /// The VM's name
    #[arg(conflicts_with = "pid", required_unless_present = "pid")]
    pub name: Option<String>,

    /// The PID of the VM's fcvm
    #[arg(long)]
    pub pid: Option<u32>,
}

#[derive(Args, Debug)]
pub struct SnapshotOverlayAheadArgs {
    /// The VM's name
    #[arg(conflicts_with = "pid", required_unless_present = "pid")]
    pub name: Option<String>,

    /// The PID of the VM's fcvm
    #[arg(long)]
    pub pid: Option<u32>,

    /// Where the files go. It is made if it is not there, and must not have such files yet.
    #[arg(long, value_name = "DIR")]
    pub dir: std::path::PathBuf,
}

#[derive(Args, Debug)]
pub struct SnapshotCheckArgs {
    /// The snapshot's config.json, or - for stdin
    #[arg(long, value_name = "FILE")]
    pub config: std::path::PathBuf,

    /// Also fail unless the version of the snapshot's Firecracker names FEATURE after
    /// `+fcvm.` (for example block-queues). May be repeated.
    #[arg(long, value_name = "FEATURE")]
    pub require_vmm_feature: Vec<String>,
}

#[derive(Args, Debug)]
pub struct SnapshotImportArgs {
    /// Read the archive from FILE. Without this the archive is read from stdin, which must
    /// not be a terminal. The snapshot is installed under the tag it was exported from, which
    /// must not exist here. The snapshot's large files are read at the same time, which a
    /// pipe does not allow.
    #[arg(long, value_name = "FILE")]
    pub input: Option<std::path::PathBuf>,

    /// Read the archive from a server on the Unix socket SOCKET, which answers an HTTP/1.1
    /// range request with the archive's bytes from an offset on. The snapshot's large files
    /// are read at the same time, each on a connection of its own.
    #[arg(long, value_name = "SOCKET", conflicts_with = "input")]
    pub input_socket: Option<std::path::PathBuf>,

    /// Install an archive that is already unpacked in DIR, by moving its files: DIR holds
    /// manifest.json, trailer.json, snapshot/ and external/ as the archive names them, each
    /// file whole. Nothing checks the files' bytes against the trailer's digests, so whoever
    /// unpacked them has to have. DIR has to be on the snapshot store's filesystem. The import
    /// takes the files out of it, also when it fails later, so DIR serves one import. A caller
    /// that fetches an archive in checked pieces can write each piece to its place with as many
    /// threads as it likes, where every other input is one stream per file. A disk with a table
    /// beside it (`<disk>.arriving`, see DESIGN.md) may still be filled while the VM runs.
    #[arg(long, value_name = "DIR", conflicts_with_all = ["input", "input_socket"])]
    pub input_dir: Option<std::path::PathBuf>,

    /// The memory image is not in DIR: snapshot/memory.runs is, in its place, and says which
    /// parts of the image are data (see DESIGN.md). Only `snapshot run --memory-from` restores
    /// such a snapshot, and whoever unpacked the archive sends the memory while the VM starts.
    #[arg(long, requires = "input_dir")]
    pub memory_arrives: bool,

    /// Install the overlay in DIR, the files of a snapshot that `snapshot create --overlay` made,
    /// on the snapshot that --on names. No disk is read or copied: its VMs get that snapshot's
    /// disks, so it runs only while that one is there. An overlay that was made on
    /// another snapshot is refused. DIR may have other files too, and is left as it is.
    #[arg(
        long,
        value_name = "DIR",
        requires_all = ["on", "tag"],
        conflicts_with_all = ["input", "input_socket", "input_dir"]
    )]
    pub overlay: Option<std::path::PathBuf>,

    /// The snapshot on this host that the overlay was made on
    #[arg(long, value_name = "SNAPSHOT", requires = "overlay")]
    pub on: Option<String>,

    /// The name to install the overlay under
    #[arg(long, requires = "overlay")]
    pub tag: Option<String>,

    /// Nobody needs the overlay's snapshot after a loss of power. Link the overlay's files instead
    /// of copying them, and do not sync anything. Files that no link leads to, because DIR is on
    /// another filesystem or is a btrfs subvolume, are copied. Nobody may write to the files in DIR
    /// again. BASE keeps its disks, so VMs of more than one overlay can run on it.
    #[arg(
        long,
        requires = "overlay",
        conflicts_with_all = ["input", "input_socket", "input_dir", "throwaway"]
    )]
    pub link: bool,

    /// This machine is thrown away after the overlay's VM. Do what --link does, and put the overlay
    /// on BASE's disks now and not when its VM starts: BASE and the other overlays on it have no
    /// disks after that, also when the import fails.
    #[arg(
        long,
        requires = "overlay",
        conflicts_with_all = ["input", "input_socket", "input_dir"]
    )]
    pub throwaway: bool,

    /// The id of the installed generation, for a caller that has recorded it.
    #[arg(skip)]
    pub generation: Option<uuid::Uuid>,
}

/// Keep the memory of a snapshot until this command is ended. No VM runs for it. It is read from the
/// snapshot's memory image, or taken from a sender when the snapshot was imported with
/// --memory-arrives. Once all of it is here, one line of JSON on stdout names it:
/// {"memory_base":PATH}.
#[derive(Args, Debug)]
pub struct SnapshotHoldArgs {
    /// The snapshot
    #[arg(required_unless_present = "from")]
    pub snapshot: Option<String>,

    /// Fetch a snapshot that is not on this host first, as `snapshot run --from` does. It gets
    /// installed under its tag, and `snapshot run --snapshot TAG --memory-base` starts VMs of it.
    #[arg(long, value_name = "FILE", conflicts_with_all = ["snapshot", "memory_from"])]
    pub from: Option<std::path::PathBuf>,

    /// How many connections `--from` fetches on
    #[arg(long, value_name = "N", requires = "from", default_value_t = 64)]
    pub fetch_connections: usize,

    /// Take the memory of a snapshot that was imported with --memory-arrives from whoever connects
    /// to the Unix socket SOCK, which must not exist before. The sender does what it does for
    /// `snapshot run --memory-from`.
    #[arg(long, value_name = "SOCK")]
    pub memory_from: Option<std::path::PathBuf>,
}

#[derive(Args, Debug)]
#[command(group = clap::ArgGroup::new("whole_memory").args(["full", "memory_dir"]).multiple(true))]
pub struct SnapshotCreateArgs {
    /// VM name to snapshot (mutually exclusive with --pid)
    #[arg(conflicts_with = "pid")]
    pub name: Option<String>,

    /// VM PID to snapshot (mutually exclusive with name)
    #[arg(long, conflicts_with = "name")]
    pub pid: Option<u32>,

    /// Optional: custom snapshot name (defaults to VM name)
    #[arg(long)]
    pub tag: Option<String>,

    /// Capture only the disk (no memory image). Clones cold-boot fresh from the
    /// captured disk instead of resuming via UFFD. See docs/disk-only-clone.html.
    #[arg(long)]
    pub disk_only: bool,

    /// Give the new snapshot the restore working set recorded for its parent, the snapshot
    /// this VM was restored from or last snapshotted to.
    ///
    /// A new snapshot has no working set, so its first restores fault in on demand every page
    /// the guest touches, until a clone records one. A snapshot of a restored clone is the
    /// parent's memory with the clone's writes merged in at the same offsets, so the parent's
    /// set names the same guest pages. The set only says which pages to copy; the bytes come
    /// from the new memory file. Each first-touch tier freezes after four covering recordings,
    /// so a new snapshot whose workload differs from its parent's keeps the parent's frozen
    /// tiers until its sidecar is deleted; unfrozen tiers take recordings on top.
    /// The parent's set does not name what its clones wrote into long stretches of free memory,
    /// because the kernel answers those touches and the memory server never hears of them. The
    /// new snapshot holds that data, and its first clone faults it in and records it.
    /// Firecracker memory snapshots only; a failure to inherit is logged and leaves the
    /// snapshot without a set.
    #[arg(long, conflicts_with = "disk_only")]
    pub inherit_working_set: bool,

    /// Do not restore the new snapshot once to record its page sets.
    ///
    /// Without this, a create whose parent has no write set restores the snapshot it has just
    /// published, waits for that clone to be healthy and stops it. That gives the snapshot a
    /// provisional write set, which only File-backend clones read, and adds the pages the
    /// clone faulted in to the restore working set. For a guest with tens of GiB in memory it
    /// takes minutes. Give this when the snapshot is exported (an archive carries no write
    /// set) or when its restores go through a memory server. The first clone that can record
    /// a set then records it.
    #[arg(long, conflicts_with = "disk_only")]
    pub no_probe: bool,

    /// Write the whole guest memory into a new memory file, even when the VM has a parent
    /// snapshot that a difference could be written over.
    ///
    /// Without it a VM that was restored from a snapshot, or snapshotted before, is saved as
    /// the pages it changed, written into a copy of the parent's memory file that shares the
    /// parent's extents. That is less to write when few pages changed, but each changed page
    /// goes to its own place in a shared extent, so a VM that changed many scattered pages can
    /// take longer to save that way than whole. A VM restored with `--no-dirty-tracking` has
    /// no record of what it changed, and its difference is every page it has in memory. Where
    /// its Firecracker can, such a VM is saved whole without this option too, if the store has
    /// room.
    /// The new snapshot shares no memory extents with the parent. Pages the VM never touched
    /// are read from the parent's memory file. With a Firecracker that cannot do that, a VM
    /// that is confined or has a balloon, or one restored from the file or from a memory server in minor mode,
    /// they are read through the VM's own memory during the save, with the VM paused.
    /// Cloud Hypervisor snapshots are always whole.
    #[arg(long, conflicts_with = "disk_only")]
    pub full: bool,

    /// Copy the guest's memory while the VM runs, and pause it only to write what changed since.
    ///
    /// Without it the VM is paused while its memory is written: all of it for a first snapshot,
    /// or what it changed since its parent. With it that is written in up to five rounds, each
    /// with what changed during the round before, and the pause writes the rest. The create as a
    /// whole takes longer and writes more. The guest's CPUs stop for a moment at the start of
    /// each round, and a guest that writes faster than the store takes it gains little.
    /// The VM has to track dirty pages (one started with `--no-snapshot` or restored with
    /// `--no-dirty-tracking` does not).
    /// Refused for a VM that is confined, on huge pages or runs with nested virtualization, for a
    /// clone that a memory server backs and that has no parent to write a difference over, and
    /// for a Firecracker that does not say `copy-ahead` in its version. Firecracker VMs only.
    #[arg(long, conflicts_with_all = ["disk_only", "full", "overlay", "gpu_warm", "memory_dir", "consume_parent"])]
    pub copy_ahead: bool,

    /// Save only what the VM changed in the snapshot it was made from, packed against it: its
    /// memory and its disks. No memory file is written, not even for a moment.
    ///
    /// The VM is paused until the pages that it has in memory are compared with that snapshot's
    /// memory file, and those that differ are packed. The new snapshot's directory has all that
    /// another host needs which has that snapshot (`snapshot import --overlay`). It is started on
    /// that snapshot's held memory only (`snapshot run --memory-base`), and no other can be an
    /// overlay on it. An overlay of a VM that was made from an overlay is on the same snapshot as
    /// that one, and has all that the two VMs changed. It does not need the first overlay, which may
    /// be deleted by then. Such a VM is saved with this option only.
    ///
    /// A VM with a balloon or on huge pages is refused, and so are one whose Firecracker does not
    /// say `mem-map` in its version, and one whose snapshot was deleted or made again, or has no
    /// disks any more (`snapshot import --throwaway`). Firecracker VMs only.
    #[arg(long, conflicts_with_all = ["disk_only", "full", "gpu_warm", "inherit_working_set", "memory_dir", "consume_parent"])]
    pub overlay: bool,

    /// DIR has what `snapshot overlay-ahead` wrote while the VM ran: pack only what the VM's memory has
    /// differently now. The new snapshot gets those files too, as links where it can, so it is whole
    /// without DIR. They are read and checked before the VM is paused. They may be old, or of another VM
    /// of the same snapshot: the save then has more to pack.
    #[arg(long, value_name = "DIR", requires = "overlay")]
    pub ahead: Option<std::path::PathBuf>,

    /// Nobody needs the overlay after a loss of power: do not flush its files to the disk. They are
    /// whole for every reader while this host runs, and after a crash of the host they can be empty.
    #[arg(long, requires = "overlay")]
    pub no_sync: bool,

    /// Snapshot a VM that has GPUs attached, with its CUDA processes' GPU memory in the
    /// snapshot (a "warm GPU snapshot").
    ///
    /// fc-agent checkpoints every process holding a GPU with NVIDIA's cuda-checkpoint, which
    /// copies its device memory into the process's memory and releases the GPU, stops
    /// nvidia-persistenced and removes the GPUs from the guest's PCI bus. fcvm then detaches
    /// them from Firecracker, takes the snapshot, attaches them again and has fc-agent
    /// restore the processes onto them, so the source VM keeps its GPUs; its CUDA processes
    /// are stopped for the duration. A clone must be restored with as many `--gpu`s as the
    /// source had, and its processes continue on them. The guest needs memory for the GPU
    /// state it holds.
    #[arg(long, conflicts_with = "disk_only")]
    pub gpu_warm: bool,

    /// Stop the VM after the snapshot: it stays paused once its memory and disks are saved,
    /// is never resumed, and its fcvm process is sent SIGTERM (SIGKILL after 30 s); the
    /// command returns once that process has exited. A VM put to sleep this way does nothing
    /// after its snapshot, so nothing it does is lost when it is restored. The VM is stopped
    /// also when the snapshot fails, since a failed snapshot can leave it paused. A clone
    /// refused because its restore is not acknowledged (see `--await-restore`), or a VM that
    /// `--overlay` cannot save, was not touched and is left running. Firecracker VMs only.
    #[arg(long, conflicts_with_all = ["disk_only", "gpu_warm"])]
    pub stop: bool,

    /// Stop the VM (`--stop`) and keep its connections for the host that restores the snapshot.
    /// For a VM started with `--proxy`. `snapshot run --proxy` of this snapshot takes them over,
    /// on any host the proxy serves, and it does so once: after the restored VM has sent
    /// anything, the snapshot's connections are in the past. TCP connections carry on, and what
    /// was lost on the way is sent again by the two ends.
    #[arg(long = "move", conflicts_with_all = ["disk_only", "gpu_warm"])]
    pub moves: bool,

    /// Give the memory file of the VM's parent snapshot back to the store while the new one is
    /// written, so that the store never holds both. For a store without room for two memory
    /// files of a large VM.
    ///
    /// The price: a save that fails half way costs the parent too. It cannot be restored any more
    /// from the moment the first part of it is given back, also when the create then fails or is
    /// killed, and every command that would restore it says so. Use it for a parent you can get
    /// again, and delete the parent afterwards. The save asks for less free space: the memory less
    /// what the parent gives back, and 8 GiB.
    ///
    /// Only with `--stop`, and with `--full` or `--memory-dir`. With `--full` the new snapshot holds
    /// every page itself, and the VM never asks its memory server for another one. Only a VM restored through fcvm's own
    /// memory server in copy mode can be consumed: `FCVM_FORCE_UFFD=1 FCVM_UFFD_MODE=copy fcvm
    /// snapshot run --snapshot TAG`. A restore the default way maps the snapshot's file, and
    /// is refused. The create refuses, gives nothing back and leaves the VM running when another
    /// clone or a memory server reads the parent's memory file, when a separate `snapshot
    /// serve` serves the VM, and where the memory file cannot be completed from the parent's;
    /// the error says why. It waits for an export of the parent.
    ///
    /// With `--memory-dir`, for a VM restored from a snapshot whose memory file is in that
    /// directory, as one that sleeps and wakes is: the pages the VM wrote are written over that
    /// file, which becomes the new snapshot's, under a new name. Nothing else is written, and no
    /// second file is held. The new snapshot can have the parent's name. A save that fails after
    /// the first page costs the parent, as above. Where the file cannot be written over, a whole
    /// new one is written, the parent stays as it was, and the log says why: a parent whose
    /// memory file is not in the directory or that anything else reads, a VM served by a memory
    /// server, one with a balloon or on huge pages, and a Firecracker that does not say `mem-map`
    /// in its version. `--full` asks for a new file, so it is refused with these two.
    #[arg(long, requires_all = ["stop", "whole_memory"], conflicts_with_all = ["disk_only", "gpu_warm"])]
    pub consume_parent: bool,

    /// How long to wait, in seconds, for the restore of a VM that was restored from a
    /// snapshot to be acknowledged, before refusing to snapshot it. The default refuses at
    /// once.
    ///
    /// A restored VM is snapshotted only once its guest has acknowledged the restore, which
    /// it does after it has retired the snapshot's connections, run the restore hook and
    /// opened its network gate. `snapshot run` records the acknowledgement on the VM's
    /// state (`restore_acknowledged` in `fcvm ls --json`) and then prints its restored
    /// record, so a caller that has read the record needs no wait: its create is taken, and
    /// runs once `snapshot run` has finished its own checks of the clone, which takes
    /// milliseconds and is given up on after 60 s. A caller that learns a
    /// clone is up from the clone itself (a port that answers) can be a few milliseconds
    /// ahead of the record and gives a wait here. The wait ends early when the restore
    /// fails, the VM's fcvm exits or its state is removed. A VM that was booted is never
    /// waited for.
    #[arg(long, value_name = "SECONDS", default_value_t = 0)]
    pub await_restore: u64,

    /// The VM `--stop` pinned (internal): the create refuses any other, so a VM that took the
    /// selector's name or PID after the pin is never snapshotted and left paused.
    #[arg(skip)]
    pub expect_vm_id: Option<String>,

    /// Write the snapshot's memory file in DIR, such as a tmpfs, rather than in the snapshot
    /// directory on the store. The snapshot is a full one, and its directory and disk
    /// directory are ordinary directories where the disks have few extents, so the create
    /// commits no btrfs transaction and a restore reads the memory from RAM.
    ///
    /// The snapshot's `memory.bin` is a symbolic link to a file of DIR named
    /// `fcvm-memory-<uuid>.bin`, and removing the snapshot directory through fcvm (a newer
    /// generation replacing it, or a failed create) removes that file too. The memory does
    /// not survive a reboot when DIR is a tmpfs, and it takes the guest's memory size in DIR
    /// for as long as the snapshot exists. Firecracker VMs only.
    #[arg(long, value_name = "DIR", conflicts_with_all = ["disk_only", "gpu_warm", "inherit_working_set"])]
    pub memory_dir: Option<std::path::PathBuf>,
}

#[derive(Args, Debug)]
pub struct SnapshotServeArgs {
    /// Snapshot name to serve
    pub snapshot_name: String,

    /// How guest memory pages reach the clones:
    ///
    /// - `copy` (default): MISSING faults on anonymous guest memory resolved with
    ///   UFFDIO_COPY. Lazy, but each clone gets a PRIVATE copy of every page it touches.
    /// - `minor`: clones map one shared (sealed, read-only) memfd MAP_PRIVATE and MINOR
    ///   faults are resolved with UFFDIO_CONTINUE. Clean pages have ONE physical copy
    ///   across all clones; guest writes take a normal copy-on-write fault into private
    ///   memory. For hugepage snapshots each clone additionally RESERVES its full guest
    ///   size from the hugepage pool at restore, so admission fails cleanly (ENOMEM)
    ///   instead of a running guest dying with SIGBUS when the pool runs dry.
    #[arg(long, value_name = "copy|minor", env = "FCVM_UFFD_MODE")]
    pub uffd_mode: Option<String>,

    /// Experimental. Copy mode only: bytes of the snapshot to materialise around each demand
    /// fault.
    ///
    /// A clone takes one userfaultfd round trip for every page it touches outside the
    /// recorded working set. With a granule of `BYTES`, the faulting page is served first,
    /// exactly as without the option, and the rest of its aligned granule is populated right
    /// after, so the neighbouring pages do not fault. A page the clone's balloon gave back is
    /// stepped over, and the guest's own touch of it is answered with zeros. The cost is
    /// memory: every page of a granule that the balloon has not given back becomes a private
    /// copy in the clone whether or not the guest touches it.
    ///
    /// Measured once, on a 128 GiB guest at 65536 (64 KiB): the first real page after a
    /// restore went from 518.4 s to 336.2 s, restore to healthy went from 2m23s to 4m07s, and
    /// the populate installed 17.5 million pages beyond the demanded ones, 14.5 for each fault,
    /// because right after a restore almost every granule held one demanded page. A recorded
    /// working set that already covered that page did better on both time and memory.
    ///
    /// Limitation: with the option on, a page that fault-around installed is never recorded,
    /// so the recorded working set holds about one demanded page per granule, from the few
    /// clones that record it, and
    /// replay never restores what fault-around would have installed. Record the working set
    /// with the option off.
    ///
    /// 0 (default) is off. Otherwise a power of two above the host page size, through 2097152.
    /// Not implemented for `--uffd-mode minor`, where a non-zero value is an error.
    #[arg(long, value_name = "BYTES", env = "FCVM_UFFD_FAULT_AROUND")]
    pub uffd_fault_around: Option<u64>,

    /// Threads this server's copy-mode clones replay their working set on: one pool, started
    /// when the first clone replays and shared by every clone (1 through 64; default the
    /// host's core count, up to 64).
    ///
    /// A large guest's recorded set is millions of runs a few pages long, so replay is bound
    /// by `UFFDIO_COPY` calls: one thread took 15 s to replay 9.0 GiB of a 128 GiB guest in
    /// 1.0 M runs, while the guest demand-faulted 479,129 pages replay had not reached. The
    /// handler keeps serving demand faults; the copies run on these threads. Minor mode
    /// replays on the handler alone.
    #[arg(long, value_name = "COUNT", env = "FCVM_UFFD_REPLAY_THREADS")]
    pub uffd_replay_threads: Option<u64>,

    /// Whether to record each clone's restore working set and replay it into the next one.
    ///
    /// - `on` (default): the pages a clone faults are recorded beside the snapshot and
    ///   bulk-populated into every later clone, so it does not trap for pages we already know
    ///   it will touch. A missing, stale or wrong record just means demand paging. In copy
    ///   mode the serve also asks the kernel to read the recorded pages into the page cache,
    ///   when it starts and when a clone connects, so replay does not read them from disk one
    ///   fault at a time. On a 128 GiB guest with a cold cache that took replay from 94.5 s
    ///   to 32.3 s, and to 22.3 s when the clone connected after the warm-up had finished.
    /// - `off`: no recording, no replay, no page cache warm-up. Every clone faults in every page
    ///   it touches.
    #[arg(long, value_name = "on|off", env = "FCVM_UFFD_PREFETCH")]
    pub uffd_prefetch: Option<String>,

    /// Seconds after a clone's UFFD handshake during which its demand faults are recorded
    /// into the snapshot's working set. Past the window the clone is served exactly as
    /// before but no longer recorded, so a long-lived clone cannot grow the hint into its
    /// lifetime footprint. 0 records nothing; replay of an existing hint is unaffected.
    /// Default: 300 (a safety bound pending empirical tuning, see issue #858).
    #[arg(long, value_name = "secs", env = "FCVM_UFFD_PREFETCH_RECORD_WINDOW")]
    pub uffd_prefetch_record_window: Option<u64>,

    /// The most of the recorded working set one clone replays, in MiB. The set is a union
    /// over clones and grows with the work clones do inside their recording window, and in
    /// copy mode every replayed page is a private copy in each clone, so this bounds that
    /// memory; the pages past it fault on demand. Default: no bound.
    #[arg(long, value_name = "MiB", env = "FCVM_UFFD_PREFETCH_MAX_MIB")]
    pub uffd_prefetch_max_mib: Option<u64>,

    /// Record and replay the working set of this workload only, in a sidecar of its own
    /// (`memory.bin.working-set@NAME`). Without a key every serve of the snapshot shares one
    /// set, and a workload whose clones live minutes adds pages that every short-lived clone
    /// of another serve then replays: on a 256 MiB guest, long-held clones grew the shared set
    /// from 8,883 to 17,249 pages, and 1 s clones replaying it at 500 starts/s went into direct
    /// reclaim. Give each workload's serve its own key. A new key starts empty, so its first
    /// clones fault on demand and record. NAME is 1 to 63 characters of lowercase letters,
    /// digits and '-', starting with a letter or a digit. Default: the shared, unkeyed set.
    #[arg(long, value_name = "NAME", env = "FCVM_UFFD_WORKING_SET_KEY")]
    pub working_set_key: Option<String>,

    /// Disable swap for the memory server: memory.swap.max=0 on its own cgroup, which
    /// fcvm enters before it maps the snapshot (see `FCVM_CGROUP_PARENT`). In minor mode
    /// this keeps the shared memfd every clone maps out of swap. Needs root, or an unprivileged
    /// start in a cgroup delegated to its user, on a cgroup2 host where the memory
    /// controller can be enabled for the server's cgroup; fcvm refuses to start without it.
    #[arg(long)]
    pub no_swap: bool,
}

/// The health check a restored clone monitors: `podman run --health-check` (None: the
/// container's start, or its image's healthcheck) and `--health-check-timeout`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RestoreHealthCheck {
    pub url: Option<String>,
    pub timeout_secs: u64,
}

#[derive(Args, Debug)]
pub struct SnapshotRunArgs {
    /// Serve process PID to clone from (UFFD mode - lazy on-demand paging)
    #[arg(long, conflicts_with = "snapshot")]
    pub pid: Option<u32>,

    /// Snapshot name to clone from, with no serve process. Hugepage and NV2 snapshots
    /// page in through an in-process UFFD server, and so does a snapshot whose guest
    /// reports free pages in more blocks than vm.max_map_count allows mappings; others
    /// map the memory file directly.
    #[arg(long, conflicts_with = "pid")]
    pub snapshot: Option<String>,

    /// Start a VM of a snapshot that is not on this host. FILE has the URLs of what `snapshot pack`
    /// wrote, {"manifest":URL,"data":URL}: any store will do that answers range requests, and a
    /// URL may carry its own signature. The VM runs while its memory and disks are fetched, what
    /// it waits for first. The snapshot gets installed under its tag, for this one VM.
    #[arg(long, value_name = "FILE", conflicts_with_all = ["pid", "snapshot", "memory_from", "memory_base", "record_disk_reads"])]
    pub from: Option<std::path::PathBuf>,

    /// How many connections `--from` fetches on
    #[arg(long, value_name = "N", requires = "from", default_value_t = 64)]
    pub fetch_connections: usize,

    /// Optional: custom name for cloned VM (auto-generated if not provided)
    #[arg(long)]
    pub name: Option<String>,

    /// What carries a rootless clone's traffic out of its namespace (`RootlessStack`):
    /// pasta (default) or tun. A snapshot restores under either, whichever it was made
    /// under. Ignored for a snapshot that is not rootless.
    #[arg(long, value_enum, default_value_t = RootlessStack::Pasta, env = "FCVM_ROOTLESS_STACK")]
    pub rootless_stack: RootlessStack,

    /// Give this rootless VM an address of its own at the `fcvm proxy serve` at HOST:PORT, which
    /// it keeps when it moves to another host, and its connections with it (`snapshot create
    /// --move`). Repeat it for several proxies of the same VMs, any one of which is enough. All
    /// of the guest's traffic goes through a proxy, and its --publish ports are there.
    #[arg(
        long,
        value_name = "HOST:PORT",
        env = "FCVM_PROXY",
        value_delimiter = ',',
        requires = "proxy_tls"
    )]
    pub proxy: Vec<String>,

    /// The directory with this host's certificate for --proxy, its key and the authority
    /// (cert.pem, key.pem, ca.pem), as `fcvm proxy certs` makes one.
    #[arg(long, value_name = "DIR", env = "FCVM_PROXY_TLS")]
    pub proxy_tls: Option<std::path::PathBuf>,

    /// Limit the clone to these ports of the host's loopback, as `podman run
    /// --host-loopback-ports` does, in place of the limit the snapshot recorded: this list is
    /// what the clone gets, wider or narrower. Without the option the clone gets the
    /// snapshot's limit, so a restore never drops or widens it unasked; the limit cannot be
    /// lifted. Needs --rootless-stack tun, for a recorded limit too.
    #[arg(long, value_name = "PORTS")]
    pub host_loopback_ports: Option<crate::network::HostLoopbackPorts>,

    /// Let a rootless clone connect to this host's instance metadata service, as `podman run
    /// --allow-host-metadata` does. The snapshot does not record it.
    #[arg(long)]
    pub allow_host_metadata: bool,

    /// Execute command in container after clone is healthy (like fcvm exec -c)
    #[arg(long)]
    pub exec: Option<String>,

    /// Disable KVM dirty page tracking, avoiding its logging overhead.
    /// Tradeoff: diff snapshots from this VM won't work. Note: file-backed
    /// clone memory is shared through the host page cache with tracking on
    /// OR off (measured in #632) — this flag does not change sharing.
    #[arg(long)]
    pub no_dirty_tracking: bool,

    /// Run the VM on the snapshot's own disk file, and leave the snapshot the copy. Reads
    /// then find what is already in this host's memory of that file, which after a
    /// `snapshot import` is the whole disk; a copy starts with nothing in memory. For a host
    /// that restores a snapshot once: a later restore gets the file that is not in memory.
    /// The VM keeps a copy, with a warning, while another command uses the snapshot, when
    /// another user owns the disk, or where the store cannot exchange the two files (btrfs
    /// with the snapshot in a subvolume of its own, where fcvm puts it when it can; overlayfs
    /// has none).
    #[arg(long, conflicts_with = "pid")]
    pub take_cached_disk: bool,

    /// Disable swap for this VM: memory.swap.max=0 on the VM's own cgroup, which fcvm
    /// enters before it starts anything (see `FCVM_CGROUP_PARENT`). Guest memory is then
    /// never swapped; under pressure the kernel evicts file cache instead. Needs root, or an
    /// unprivileged start in a cgroup delegated to its user, on a cgroup2 host where the
    /// memory controller can be enabled for the VM's cgroup; fcvm refuses to start without
    /// it. Not part of any snapshot key.
    #[arg(long)]
    pub no_swap: bool,

    /// Confine this VM's VMM: no capabilities, none regained by its exec, no_new_privs,
    /// no core dumps, and a syscall allowlist per thread. A syscall outside the allowlist
    /// kills the VMM, and the guest with it; FCVM_CONFINE_SECCOMP=log records such
    /// syscalls instead, to check a workload before enforcing (DESIGN.md, "Confining
    /// the VMM"). It does not yet restrict files or sockets; later layers do. Rootless mode,
    /// the Firecracker backend and the default Firecracker build only, on a kernel with
    /// Landlock ABI 9 or later; a start that cannot be confined is refused, never run
    /// unconfined. The host's `[confine] mode = "required"` (or FCVM_CONFINE=required)
    /// confines every start. Not part of any snapshot key.
    #[arg(long)]
    pub confine: bool,

    /// Place the clone's vsock control socket at DIR/vsock.sock instead of its
    /// runtime directory (predictable path for external tooling). The snapshot
    /// load points the vsock device here (Firecracker 1.16.0 and later); before
    /// that, the restore mount redirect retargets the embedded vsock directory here.
    #[arg(long)]
    pub vsock_dir: Option<String>,

    /// Publish the clone's ports on these host addresses and ports instead of the
    /// snapshot's. Grammar: [HOSTIP:]HOSTPORT:GUESTPORT[/PROTO][/loopback], comma-separated or
    /// repeated, as for `podman run --publish`. Each GUESTPORT/PROTO must be one the
    /// snapshot published. Bridged networking listens on the clone's veth address
    /// whatever HOSTIP says. Without this flag the clone inherits the snapshot's
    /// mappings. `--publish none` publishes nothing: no listener, no DNAT rule, no
    /// pasta forward. `none` cannot be combined with another spec.
    #[arg(long, action = clap::ArgAction::Append, value_delimiter = ',')]
    pub publish: Vec<String>,

    /// Routed networking and the rootless TUN stack (`--rootless-stack tun`), which relay
    /// published TCP ports through fcvm: refuse a client of a published port, by closing it
    /// without a byte, while its source holds N connections on the clone's published ports. A
    /// source is an IPv4 address or an IPv6 /64. Loopback, private (10/8, 172.16/12,
    /// 192.168/16, 100.64/10, fc00::/7) and link-local sources are not counted: they are this
    /// host's own relays. The guest sees every relayed client come from the relay, so it
    /// cannot count them itself. Not part of any snapshot key. The other modes ignore it.
    #[arg(long, value_name = "N", value_parser = clap::value_parser!(u32).range(1..))]
    pub publish_limit_per_source: Option<u32>,

    /// Serve a directory the snapshot mapped read-only from this host directory instead of
    /// the one it recorded. Grammar: HOST:GUEST:ro, as for `podman run --map`, repeated.
    /// Each GUEST must be a path the snapshot mapped read-only: the guest mounted it when
    /// it booted and the restore keeps that mount. A read-write map cannot be moved, since
    /// the guest treats the sizes and pages it cached from one as its own. Files the guest
    /// held open are found again by their path under the mount, so the new directory
    /// should hold the same tree. What the guest cached from the recorded directory it
    /// checks against the new one once the map's attribute timeout (1 s of guest time)
    /// passes, by each file's size and modification time, as it does when a host file
    /// changes under a running VM: a file whose size and mtime both match keeps the
    /// guest's cached pages. Use it to give a
    /// clone this host's copy of what the snapshot read from its own: certificates,
    /// credentials, a checkout. Without this flag the clone serves the recorded host
    /// directories.
    #[arg(long = "map", action = clap::ArgAction::Append)]
    pub map: Vec<String>,

    /// Routable IPv6 prefix to derive a routed clone's address from, in the forms
    /// `podman run --ipv6-prefix` takes. Without it the clone's address comes from the
    /// host's own /64, as for `podman run`. The prefix the snapshot was created under is
    /// never used: on another host, or after the host's routed prefix changed, the network
    /// no longer routes it here. Also read from FCVM_IPV6_PREFIX. Other network modes
    /// ignore it.
    #[arg(long, env = "FCVM_IPV6_PREFIX")]
    pub ipv6_prefix: Option<String>,

    /// The clone's IPv6 address, for a routed snapshot only: the guest's address is
    /// swapped to it on restore, instead of one derived from the clone's random VM id.
    /// The same rules as `podman run --ipv6-address` apply: inside the prefix in use,
    /// not its address 0 or 1, and not held by another live VM.
    #[arg(long, value_name = "ADDR")]
    pub ipv6_address: Option<std::net::Ipv6Addr>,

    /// This host's identity IPv6 address. The restored guest holds it on lo (and on
    /// eth0 outside routed mode) in place of the address it was booted with, the
    /// `HOST_IPV6` of `podman run --env`, before its restore hook runs. Without it
    /// the guest holds no host identity address. Also read from FCVM_HOST_IPV6.
    #[arg(long, value_name = "ADDR", env = "FCVM_HOST_IPV6")]
    pub host_ipv6: Option<std::net::Ipv6Addr>,

    /// Take the memory of a snapshot that was imported with --memory-arrives from whoever
    /// connects to the Unix socket SOCK. fcvm makes the socket once the VMM is there, and SOCK
    /// must not exist before. The guest runs while its memory arrives: a processor that touches
    /// a page before it is there waits for it. If the memory cannot arrive whole, the VM is
    /// killed and this command fails. DESIGN.md has the protocol.
    #[arg(long, value_name = "SOCK", requires = "snapshot")]
    pub memory_from: Option<std::path::PathBuf>,

    /// Run on memory that `snapshot hold` keeps on this host: FILE is what it printed. The VM
    /// maps it privately, so VMs share the pages none of them writes. The snapshot is the held
    /// one, or an overlay on it (`snapshot create --overlay`, `snapshot import --overlay`).
    /// --no-swap would not cover the held memory, which is not this VM's alone.
    #[arg(
        long,
        value_name = "FILE",
        requires = "snapshot",
        conflicts_with_all = ["memory_from", "no_swap"]
    )]
    pub memory_base: Option<std::path::PathBuf>,

    /// Have KVM map every page of the snapshot's list (`snapshot prefault-list`) for the VM before
    /// it runs, also those that were only read. Without this option the VM gets its copies of the
    /// pages that were written, and maps all pages itself. Where the host cannot do it (it takes
    /// x86_64 and KVM_PRE_FAULT_MEMORY, Linux 6.11), the VM starts as without the option.
    #[arg(
        long,
        requires = "memory_base",
        conflicts_with_all = ["from", "memory_from", "no_swap", "record_disk_reads"]
    )]
    pub prefault_map: bool,

    /// Write to the new file FILE which 4 MiB pieces of its disks the VM uses, one line of JSON
    /// for each piece at its first use: the disk as an archive of the snapshot names it, the
    /// piece's offset and length in it, and the time in milliseconds since 1970. At most 8,192
    /// pieces of a disk are listed. Whoever sends the snapshot to another host can send these
    /// pieces first. A VM with an image disk cannot be snapshotted then, and any other not before it
    /// has used all of its disk.
    #[arg(long, value_name = "FILE", conflicts_with_all = ["memory_from", "memory_base"])]
    pub record_disk_reads: Option<std::path::PathBuf>,

    // ========================================================================
    // Internal fields - not exposed via CLI, used for startup snapshot support
    // ========================================================================
    /// The health check the clone monitors (internal use only). Passed from podman run
    /// and prepare on a snapshot cache hit, because the URL is not in the pre-start key
    /// and the timeout is in no key, so the snapshot's recorded check may be another
    /// run's. None: the snapshot's recorded check.
    #[arg(skip)]
    pub health_check: Option<RestoreHealthCheck>,

    /// Install a `podman prepare` startup snapshot from this restore (internal use only).
    /// The clone is the prepare's disposable VM: it waits for Healthy, installs the
    /// snapshot at the prepare's target with the VM left paused, and is torn down.
    #[arg(skip)]
    pub prepare: Option<crate::commands::podman::PreparedRestore>,

    /// Base snapshot key for startup snapshot creation (internal use only).
    /// When set, a startup snapshot will be created after the VM becomes healthy.
    /// Its name is made from this key and `balloon`.
    #[arg(skip)]
    pub startup_snapshot_base_key: Option<String>,

    /// vCPUs (internal use only).
    /// Passed from podman run's --cpu when restoring from a snapshot.
    #[arg(skip)]
    pub cpu: Option<u8>,

    /// KEY=VALUE labels for the clone's state (internal use only).
    /// Passed from podman run's --label when restoring from a snapshot; labels are not in
    /// the snapshot key, so a cache hit takes the run's own.
    #[arg(skip)]
    pub label: Vec<String>,

    /// Memory in MiB (internal use only).
    /// Passed from podman run's --mem when restoring from a snapshot.
    #[arg(skip)]
    pub mem: Option<u32>,

    /// Balloon target in MiB (internal use only).
    /// Passed from podman run's --balloon when restoring from a snapshot cache hit.
    /// The restore sets it on the loaded VM before the guest resumes.
    #[arg(skip)]
    pub balloon: Option<u32>,

    /// Run the clone on this Firecracker binary instead of the one the snapshot
    /// recorded (or, for a snapshot that records none, its kernel profile's
    /// content-addressed build). FCVM_FIRECRACKER_BIN does not override a recorded
    /// binary; this flag does. This is how a locally built Firecracker (e.g. a fork
    /// branch under review) is exercised by clones; also passed internally from podman
    /// run's runtime config when restoring from a snapshot cache hit.
    #[arg(long, value_name = "PATH")]
    pub firecracker_bin: Option<String>,

    /// Extra Firecracker args (internal use only).
    /// Passed from podman run runtime config when restoring from a snapshot cache hit.
    #[arg(skip)]
    pub firecracker_args: Option<String>,

    /// Pass a host PCI device, such as a GPU, through to the restored VM (repeatable).
    /// The snapshot must have been made with --kernel-profile gpu (PCI transport) and
    /// without a balloon or pmem device; the device is attached before the VM resumes.
    #[arg(long, action = clap::ArgAction::Append, value_name = "PCI_ADDRESS")]
    pub gpu: Vec<String>,

    /// Whether hugepages are enabled (internal use only).
    /// Passed from podman run's --hugepages when restoring from a snapshot cache hit.
    #[arg(skip)]
    pub hugepages: Option<bool>,

    /// Whether to use non-blocking output on the host side (internal use only).
    /// Passed from podman run's --non-blocking-output when restoring from a snapshot.
    #[arg(skip)]
    pub non_blocking_output: bool,

    /// A command the guest runs inside the container after this restore, before the clone
    /// is published, instead of the one the snapshot recorded (see `podman run --on-restore`).
    /// `podman run` restoring its startup snapshot passes its own flag here.
    #[arg(long)]
    pub on_restore: Option<String>,

    /// Keep the guest's wall clock at the time of its snapshot instead of setting it to the
    /// host's. It runs on from there, and no chronyd corrects it: it stays behind by the time
    /// the VM was stopped, also while snapshots of the clone are made, until the guest
    /// reboots or a snapshot of it is restored without this option. For programs that would
    /// take a step of the clock for elapsed time. TLS and everything else that compares the
    /// clock with real time see the old time: certificates and tokens newer than the snapshot
    /// are not valid yet, expired ones still are, and files that the host shares have times in
    /// the future. Needs a snapshot with memory, made with an fcvm that has this option.
    #[arg(long)]
    pub hold_wall_clock: bool,

    /// What a missing `--on-restore` means. On the command line, the snapshot's recorded
    /// hook. For `podman run` restoring its startup snapshot, none: the hook is not in the
    /// snapshot cache key, so the snapshot may have been made by a run that gave a hook
    /// this run did not, and a hook the caller never named must not run in its clone.
    #[arg(skip = true)]
    pub inherit_recorded_hook: bool,

    /// Run as `snapshot create`'s probe: restore through a copy-mode memory server that
    /// records the snapshot's working set and tracks the clone's writes with userfaultfd
    /// write-protection, claim the write-set recording, publish the pages written as the
    /// generation's provisional write set, and stop once that is published and the clone is
    /// healthy.
    /// Refused when this restore would not record one. A serve's clone (`--pid`) never
    /// records one; `requires = "snapshot"` would not refuse it, because clap waives a
    /// requirement that conflicts with an argument given.
    #[arg(long, hide = true, conflicts_with = "pid")]
    pub write_set_probe: bool,

    /// Run as `serve`'s recording clone: wait for the claim of the generation's write set,
    /// record it, with what one command run in the container writes, and stop once that is over
    /// and the clone is healthy. A clone that has none to record stops at healthy.
    #[arg(long, hide = true, conflicts_with_all = ["pid", "write_set_probe"])]
    pub record_write_set: bool,

    /// The guest's transparent huge page mode for this clone, instead of the one the
    /// snapshot recorded (see `podman run --guest-thp`). Without either, the guest
    /// kernel's own mode.
    #[arg(long, value_name = "MODE", value_parser = ["always", "madvise", "never"])]
    pub guest_thp: Option<String>,
}

// ============================================================================
// GPU pool commands (host-side scrub and quarantine)
// ============================================================================

#[derive(Args, Debug)]
pub struct GpuArgs {
    #[command(subcommand)]
    pub cmd: GpuCommands,
}

#[derive(Subcommand, Debug)]
pub enum GpuCommands {
    /// Reset each GPU and wait until it reports its memory cleared, before the GPU
    /// goes to another VM. Run as root after the previous VM's Firecracker has
    /// exited. Prints one JSON line per GPU; a GPU whose scrub fails is quarantined
    /// (`--gpu` refuses it) until a later scrub succeeds. Exits 0 only if every GPU
    /// was scrubbed.
    Scrub(GpuScrubArgs),
    /// Print each GPU's record as one JSON line: scrubs, failures, quarantine
    Status(GpuStatusArgs),
    /// The pool of zeroed hugepage files GPU restores take their guest memory from
    /// (FCVM_HUGEPAGE_SPARES_DIR, default /dev/hugepages/fcvm-<uid>)
    Spares(GpuSparesArgs),
}

#[derive(Args, Debug)]
pub struct GpuSparesArgs {
    #[command(subcommand)]
    pub cmd: GpuSparesCommands,
}

#[derive(Subcommand, Debug)]
pub enum GpuSparesCommands {
    /// Create spares of MIB MiB on NODE until there are COUNT, while each leaves the host at
    /// least the floor of available memory
    Fill(GpuSparesFillArgs),
    /// Release spares, largest first, while available memory is below the floor
    Trim(GpuSparesTrimArgs),
    /// Print each node and size's spare count as one JSON line
    Status,
}

#[derive(Args, Debug)]
pub struct GpuSparesFillArgs {
    /// Guest memory size of each spare, in MiB (a multiple of 2)
    #[arg(long)]
    pub mib: u64,
    /// NUMA node the spares' memory is allocated on; any node when omitted
    #[arg(long)]
    pub node: Option<u32>,
    /// Spares to keep (default FCVM_HUGEPAGE_SPARES, else 1)
    #[arg(long)]
    pub count: Option<usize>,
    /// MiB of MemAvailable to leave the host (default FCVM_HUGEPAGE_SPARES_FLOOR_MIB, else
    /// the larger of 8 GiB and a tenth of memory)
    #[arg(long)]
    pub floor_mib: Option<u64>,
}

#[derive(Args, Debug)]
pub struct GpuSparesTrimArgs {
    /// MiB of MemAvailable to restore (default as for fill)
    #[arg(long)]
    pub floor_mib: Option<u64>,
}

#[derive(Args, Debug)]
pub struct GpuScrubArgs {
    /// GPU PCI addresses (SSSS:BB:DD.F or BB:DD.F), scrubbed in parallel
    #[arg(required = true, value_name = "PCI_ADDRESS")]
    pub gpus: Vec<String>,
    /// Seconds to wait for each of the GPU's boot and its memory clear
    #[arg(long, default_value_t = 5)]
    pub timeout_secs: u64,
}

#[derive(Args, Debug)]
pub struct GpuStatusArgs {
    /// GPU PCI addresses; every recorded GPU when none are given
    #[arg(value_name = "PCI_ADDRESS")]
    pub gpus: Vec<String>,
}

// ============================================================================
// Snapshots Management Commands (list, delete, prune stored snapshots)
// ============================================================================

#[derive(Args, Debug)]
pub struct SnapshotsArgs {
    #[command(subcommand)]
    pub cmd: SnapshotsCommands,
}

#[derive(Subcommand, Debug)]
pub enum SnapshotsCommands {
    /// List all stored snapshots
    Ls(SnapshotsLsArgs),
    /// Delete a specific snapshot
    Delete(SnapshotsDeleteArgs),
    /// Delete all system (auto-generated) snapshots
    Prune(SnapshotsPruneArgs),
}

#[derive(Args, Debug)]
pub struct SnapshotsLsArgs {
    /// Output in JSON format
    #[arg(long)]
    pub json: bool,

    /// Filter by type: user or system
    #[arg(long, value_enum)]
    pub filter: Option<SnapshotTypeFilter>,

    /// Filter by container image name
    #[arg(long)]
    pub image: Option<String>,

    /// Show accurate disk usage accounting for btrfs shared extents (slower)
    #[arg(long)]
    pub shared: bool,
}

#[derive(Args, Debug)]
pub struct SnapshotsDeleteArgs {
    /// Name of the snapshot to delete
    pub name: String,

    /// Force deletion without confirmation
    #[arg(short, long)]
    pub force: bool,
}

#[derive(Args, Debug)]
pub struct SnapshotsPruneArgs {
    /// Force deletion without confirmation
    #[arg(short, long)]
    pub force: bool,

    /// Delete ALL snapshots (including user-created ones)
    #[arg(long)]
    pub all: bool,

    /// Only delete snapshots matching this container image name
    #[arg(long)]
    pub image: Option<String>,
}

/// Filter for snapshot type in list command
#[derive(Copy, Clone, Eq, PartialEq, Debug, ValueEnum)]
pub enum SnapshotTypeFilter {
    /// User-created snapshots (via fcvm snapshot create)
    User,
    /// System-generated snapshots (auto-created cache)
    System,
}

// ============================================================================
// Shared Args
// ============================================================================
// Enums
// ============================================================================

/// Network mode for VM networking
#[derive(Copy, Clone, Eq, PartialEq, Debug, Default, ValueEnum)]
pub enum NetworkMode {
    /// Bridged networking using network namespaces (requires sudo)
    #[default]
    Bridged,
    /// True rootless networking using pasta (no sudo required)
    Rootless,
    /// Routed networking using veth + IPv6 routing (requires sudo, no NAT needed)
    Routed,
}

/// What carries a rootless VM's traffic out of its user and network namespace.
#[derive(Copy, Clone, Eq, PartialEq, Debug, Default, ValueEnum)]
pub enum RootlessStack {
    /// pasta, from the passt project, ends the guest's connections and opens its own on
    /// the host.
    #[default]
    Pasta,
    /// No pasta. fcvm relays guest TCP from listeners in the VM's namespace (over vsock to
    /// its egress proxy where the namespace cannot take it); every other packet the guest sends beyond its namespace (UDP, ICMP echo) is routed
    /// to a TUN device fcvm reads, and fcvm sends it from a socket on the host.
    Tun,
}

/// `--free-page-reporting-kib`: a block is 2^order guest pages of 4 KiB.
fn parse_reporting_block(value: &str) -> Result<u32, String> {
    match value.parse::<u32>() {
        Ok(kib) if is_reporting_block_kib(kib) => Ok(kib),
        _ => Err("must be a power of two from 4 to 2048".to_string()),
    }
}

/// Whether a guest can report free pages in blocks of `kib` KiB: one 4 KiB page up to 2 MiB.
pub(crate) fn is_reporting_block_kib(kib: u32) -> bool {
    kib.is_power_of_two() && (4..=2048).contains(&kib)
}

impl RootlessStack {
    /// What names it on the command line and in `FCVM_ROOTLESS_STACK`.
    pub fn name(self) -> &'static str {
        match self {
            RootlessStack::Pasta => "pasta",
            RootlessStack::Tun => "tun",
        }
    }
}

/// VMM backend selection (#632). Maps to [`crate::hypervisor::Backend`].
#[derive(Copy, Clone, Eq, PartialEq, Debug, Default, ValueEnum)]
pub enum Hypervisor {
    /// Firecracker (default).
    #[default]
    Firecracker,
    /// Cloud Hypervisor.
    CloudHypervisor,
}

impl From<Hypervisor> for crate::hypervisor::Backend {
    fn from(h: Hypervisor) -> Self {
        match h {
            Hypervisor::Firecracker => crate::hypervisor::Backend::Firecracker,
            Hypervisor::CloudHypervisor => crate::hypervisor::Backend::CloudHypervisor,
        }
    }
}

impl From<crate::hypervisor::Backend> for Hypervisor {
    fn from(b: crate::hypervisor::Backend) -> Self {
        match b {
            crate::hypervisor::Backend::Firecracker => Hypervisor::Firecracker,
            crate::hypervisor::Backend::CloudHypervisor => Hypervisor::CloudHypervisor,
        }
    }
}

/// Root filesystem type for the VM.
///
/// Controls whether the rootfs is ext4 (default) or btrfs.
/// Normally driven by the kernel profile config; this enum enables CLI override for testing.
#[derive(Copy, Clone, Eq, PartialEq, Debug, ValueEnum)]
pub enum RootfsType {
    /// Standard ext4 rootfs (default)
    Ext4,
    /// btrfs rootfs (converted from ext4 via btrfs-convert)
    Btrfs,
}

/// Who pulls a registry image (`--pull`).
#[derive(Copy, Clone, Eq, PartialEq, Debug, Default, ValueEnum)]
pub enum PullSide {
    /// The host's podman pulls it
    Host,
    /// Podman in the VM pulls it
    #[default]
    Guest,
}

/// Image delivery mode for localhost container images.
///
/// Controls how pre-built container images are delivered to the guest VM.
/// Auto-detected from kernel profile if not specified.
#[derive(Copy, Clone, Eq, PartialEq, Debug, ValueEnum)]
pub enum ImageMode {
    /// Pre-built overlay storage image mounted as additionalImageStore (read-only, instant)
    Overlay,
    /// Pre-built btrfs storage image with real subvolumes, reflink-copied as graphroot (read-write, instant)
    Btrfs,
    /// Docker archive loaded via podman at boot (slow, works with any storage driver)
    Archive,
}

// ============================================================================
// Ls Command
// ============================================================================

#[derive(Args, Debug)]
pub struct LsArgs {
    /// Output in JSON format
    #[arg(long)]
    pub json: bool,

    /// Print the directory this data directory's VM states and namespace pool are in
    /// since this boot, and nothing else. Fails when it has none: no VM was started in
    /// this boot. For scripts and benchmarks, which must not build that path themselves
    #[arg(long, conflicts_with_all = ["json", "pid"])]
    pub runtime_dir: bool,

    /// Filter by fcvm process PID
    #[arg(long)]
    pub pid: Option<u32>,
}

// ============================================================================
// Paths Command
// ============================================================================

#[derive(Args, Debug)]
pub struct PathsArgs {
    /// Print one JSON object instead of one `name<TAB>path` line per directory
    #[arg(long)]
    pub json: bool,
}

// ============================================================================
// Exec Command
// ============================================================================

#[derive(Args, Debug)]
pub struct ExecArgs {
    /// VM PID to exec into (mutually exclusive with name)
    #[arg(long, conflicts_with = "name")]
    pub pid: Option<u32>,

    /// Execute in the VM instead of inside the container
    #[arg(long)]
    pub vm: bool,

    /// Execute inside container (default, mutually exclusive with --vm)
    #[arg(short, long)]
    pub container: bool,

    /// Keep STDIN open even if not attached
    #[arg(short, long)]
    pub interactive: bool,

    /// Allocate a pseudo-TTY
    #[arg(short, long)]
    pub tty: bool,

    /// Suppress log output (auto-enabled with -t)
    #[arg(short, long)]
    pub quiet: bool,

    /// Set an environment variable for the command: KEY=VALUE, or KEY alone to
    /// pass this process's value. Repeatable; overrides --env-file
    #[arg(short, long = "env", value_name = "KEY[=VALUE]")]
    pub env: Vec<String>,

    /// Read environment variables from a file of KEY=VALUE lines. `#` starts a
    /// comment, and KEY alone passes this process's value. Repeatable
    #[arg(long = "env-file", value_name = "FILE")]
    pub env_file: Vec<std::path::PathBuf>,

    /// Working directory for the command
    #[arg(short, long, value_name = "DIR")]
    pub workdir: Option<String>,

    /// User, and optionally group, to run the command as: names or numbers
    #[arg(short, long, value_name = "USER[:GROUP]")]
    pub user: Option<String>,

    /// Give the command extended capabilities inside the container. A --vm
    /// command already runs as the guest's root
    #[arg(long, conflicts_with = "vm")]
    pub privileged: bool,

    /// Start the command and return at once, printing one identifier line
    #[arg(short, long)]
    pub detach: bool,

    /// VM name to exec into (mutually exclusive with --pid)
    #[arg(long, conflicts_with = "pid")]
    pub name: Option<String>,

    /// Command and arguments to execute
    #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
    pub command: Vec<String>,
}

// ============================================================================
// Balloon Command
// ============================================================================

#[derive(Args, Debug)]
pub struct BalloonArgs {
    /// PID of the fcvm process that runs the VM (mutually exclusive with --name)
    #[arg(long, conflicts_with = "name", required_unless_present = "name")]
    pub pid: Option<u32>,

    /// Name of the VM (mutually exclusive with --pid)
    #[arg(long, conflicts_with = "pid")]
    pub name: Option<String>,

    /// New balloon target in MiB. Without it the command only reports. The VM
    /// needs a balloon device, which is attached only at boot with
    /// `fcvm podman run --balloon`
    pub mib: Option<u32>,
}

/// Parse --mem value: either an integer (MiB) or "unlimited" (all host memory).
fn parse_mem(s: &str) -> Result<u32, String> {
    if s.eq_ignore_ascii_case("unlimited") {
        crate::host_memory_mib()
            .ok_or_else(|| "failed to read host memory from /proc/meminfo".to_string())
    } else {
        s.parse::<u32>().map_err(|_| {
            format!(
                "invalid --mem value '{}': expected integer (MiB) or 'unlimited'",
                s
            )
        })
    }
}

/// Parse --cpu value: either an integer or "unlimited" (all host CPUs, capped at 32).
fn parse_health_check(s: &str) -> Result<String, String> {
    crate::health::parse_health_check_url(s)
        .map(|_| s.to_string())
        .map_err(|e| format!("{e:#}"))
}

/// `--ec2-tiles`: at most the viewers' EC2 launch budget, so a viewer's race (one launch per
/// EC2 tile) can fit it once the window clears.
fn parse_ec2_tiles(s: &str) -> Result<usize, String> {
    let n: usize = s
        .parse()
        .map_err(|_| format!("invalid --ec2-tiles value '{s}': expected an integer"))?;
    let budget = fleet_core::apply::EC2_LAUNCH_BUDGET;
    if n > budget {
        return Err(format!(
            "--ec2-tiles {n} is more than the {budget} EC2 launches viewers may cause in 10 minutes, so no race could ever start"
        ));
    }
    Ok(n)
}

fn parse_cpu(s: &str) -> Result<u8, String> {
    if s.eq_ignore_ascii_case("unlimited") {
        let cpus = std::thread::available_parallelism()
            .map(|n| n.get().min(32) as u8)
            .unwrap_or(2);
        Ok(cpus)
    } else {
        s.parse::<u8>().map_err(|_| {
            format!(
                "invalid --cpu value '{}': expected integer or 'unlimited'",
                s
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    /// Parse a `fcvm podman run` command line and return the RunArgs.
    fn parse_run(extra: &[&str]) -> RunArgs {
        let mut argv = vec!["fcvm", "podman", "run", "--name", "test"];
        argv.extend_from_slice(extra);
        let cli = Cli::try_parse_from(argv).expect("CLI should parse");
        match cli.cmd {
            Commands::Podman(podman) => match podman.cmd {
                PodmanCommands::Run(run) => run,
                PodmanCommands::Prepare(_) => panic!("expected `podman run` command"),
            },
            _ => panic!("expected `podman run` command"),
        }
    }

    fn parse_prepare(extra: &[&str]) -> PrepareArgs {
        let mut argv = vec!["fcvm", "podman", "prepare"];
        argv.extend_from_slice(extra);
        let cli = Cli::try_parse_from(argv).expect("prepare CLI should parse");
        let Commands::Podman(podman) = cli.cmd else {
            panic!("expected podman command");
        };
        let PodmanCommands::Prepare(args) = podman.cmd else {
            panic!("expected podman prepare command");
        };
        args
    }

    /// An overlay is a save of its own kind, and an import of its own kind.
    #[test]
    fn overlay_flags_go_with_what_they_need_only() {
        let accepts =
            |args: &[&str]| Cli::try_parse_from([&["fcvm", "snapshot"], args].concat()).is_ok();
        assert!(accepts(&["create", "vm", "--overlay"]));
        assert!(accepts(&["create", "vm", "--overlay", "--stop"]));
        for other in [
            "--disk-only",
            "--full",
            "--gpu-warm",
            "--inherit-working-set",
        ] {
            assert!(!accepts(&["create", "vm", "--overlay", other]), "{other}");
        }
        assert!(!accepts(&[
            "create",
            "vm",
            "--overlay",
            "--memory-dir",
            "/dev/shm"
        ]));
        assert!(accepts(&["create", "--pid", "1", "--overlay", "--no-sync"]));
        assert!(!accepts(&["create", "--pid", "1", "--no-sync"]));
        let import = ["import", "--overlay", "/d", "--on", "base", "--tag", "t"];
        assert!(accepts(&import));
        assert!(!accepts(&import[..5]), "without a tag");
        assert!(
            !accepts(&[&import[..3], &import[5..]].concat()),
            "without a base"
        );
        assert!(!accepts(&["import", "--tag", "t"]));
        for how in ["--link", "--throwaway"] {
            assert!(accepts(&[&import[..], &[how]].concat()));
            assert!(!accepts(&["import", how, "--input", "/f"]));
        }
        assert!(!accepts(
            &[&import[..], &["--link", "--throwaway"]].concat()
        ));
        // clap asks for no --overlay when an argument that conflicts with it is there.
        for input in ["--input", "--input-socket", "--input-dir"] {
            let whole = [
                "import",
                "--throwaway",
                input,
                "/f",
                "--on",
                "b",
                "--tag",
                "t",
            ];
            assert!(!accepts(&whole), "{input}");
        }
        assert!(!accepts(&[&import[..], &["--input", "/f"]].concat()));
        assert!(!accepts(&[&import[..], &["--input-dir", "/f"]].concat()));
    }

    /// `--health-check https://...` is refused when the command is parsed: the probe is plain
    /// HTTP, and it used to send that to port 443, where the VM read unhealthy with nothing
    /// naming the cause (#958).
    #[test]
    fn a_health_check_url_that_is_not_http_is_refused_at_parse_time() {
        for command in ["run", "prepare"] {
            let refused = Cli::try_parse_from([
                "fcvm",
                "podman",
                command,
                "--name",
                "web",
                "--health-check",
                "https://web.internal/ready",
                "nginx:alpine",
            ])
            .err()
            .unwrap_or_else(|| panic!("podman {command} accepted an https health check"))
            .to_string();
            assert!(refused.contains("plain HTTP"), "{command}: {refused}");
        }
    }

    /// A Starts rate of none is no rate: the launcher would run at 1 and the pages be told 0.
    #[test]
    fn a_starts_rate_of_zero_is_refused_at_parse_time() {
        let parse = |rate: &str| {
            let argv = [
                "fcvm",
                "fleet",
                "agent",
                "--stdio",
                "--image",
                "wall",
                "--base-port",
                "9000",
                "--starts-image",
                "starts",
            ];
            Cli::try_parse_from(argv.into_iter().chain(["--starts-rate", rate]))
        };
        assert!(parse("1").is_ok(), "{:?}", parse("1").err());
        let refused = parse("0").expect_err("a rate of 0 was taken").to_string();
        assert!(refused.contains("--starts-rate"), "{refused}");
    }

    /// A stop budget the pool's clock cannot add to an instant is refused at parse time.
    #[test]
    fn a_netpool_stop_budget_beyond_the_maximum_is_refused_at_parse_time() {
        let parse = |budget: &str| {
            Cli::try_parse_from([
                "fcvm",
                "netpool",
                "serve",
                "--slots",
                "1",
                "--stop-budget-secs",
                budget,
            ])
        };
        assert!(parse("30").is_ok());
        assert!(parse(&u64::MAX.to_string()).is_err());
    }

    #[test]
    fn prepare_accepts_the_run_configuration_shape() {
        let args = parse_prepare(&[
            "--name",
            "prepared-web",
            "--cpu",
            "4",
            "--health-check",
            "http://web.internal/ready",
            "nginx:alpine",
        ]);

        assert_eq!(args.run.name, "prepared-web");
        assert_eq!(args.run.cpu, 4);
        assert_eq!(args.run.image, "nginx:alpine");
        assert_eq!(
            args.run.health_check.as_deref(),
            Some("http://web.internal/ready")
        );
        assert_eq!(args.tag, None);
        assert!(!args.force);
    }

    /// `--tag` and `--force` have to reach `prepare` alongside the run configuration,
    /// including the trailing container command that `RunArgs` collects.
    #[test]
    fn prepare_accepts_a_tag_and_a_forced_rebuild() {
        let args = parse_prepare(&[
            "--name",
            "golden",
            "--tag",
            "cb-req-golden",
            "--force",
            "localhost/chromium-bench",
            "sh",
            "-c",
            "entry.sh",
        ]);

        assert_eq!(args.tag.as_deref(), Some("cb-req-golden"));
        assert!(args.force);
        assert_eq!(args.run.image, "localhost/chromium-bench");
        assert_eq!(args.run.command_args, vec!["sh", "-c", "entry.sh"]);
    }

    /// --ipv6-prefix is bound to FCVM_IPV6_PREFIX on every command that takes it. The
    /// binding is read off the command definition: this crate's tests do not set
    /// variables in their own process (`test_env`).
    #[test]
    fn ipv6_prefix_is_bound_to_an_environment_variable() {
        use clap::CommandFactory;
        let cli = Cli::command();
        let podman = cli
            .find_subcommand("podman")
            .expect("the podman command exists");
        for name in ["run", "prepare"] {
            let command = podman
                .find_subcommand(name)
                .unwrap_or_else(|| panic!("podman {name} exists"));
            let prefix = command
                .get_arguments()
                .find(|arg| arg.get_id() == "ipv6_prefix")
                .unwrap_or_else(|| panic!("podman {name} takes --ipv6-prefix"));
            assert_eq!(
                prefix.get_env(),
                Some(std::ffi::OsStr::new("FCVM_IPV6_PREFIX")),
                "podman {name}"
            );
        }
        let run = cli
            .find_subcommand("snapshot")
            .and_then(|snapshot| snapshot.find_subcommand("run"))
            .expect("snapshot run exists");
        let prefix = run
            .get_arguments()
            .find(|arg| arg.get_id() == "ipv6_prefix")
            .expect("snapshot run takes --ipv6-prefix");
        assert_eq!(
            prefix.get_env(),
            Some(std::ffi::OsStr::new("FCVM_IPV6_PREFIX")),
            "snapshot run"
        );
    }

    #[test]
    fn env_value_with_comma_is_not_split() {
        let run = parse_run(&["--env", "FLAGS=a,b", "nginx:alpine"]);
        assert_eq!(run.env, vec!["FLAGS=a,b"]);
    }

    #[test]
    fn repeated_env_flags_append() {
        let run = parse_run(&["--env", "A=1", "--env", "B=2", "nginx:alpine"]);
        assert_eq!(run.env, vec!["A=1", "B=2"]);
    }

    #[test]
    fn label_and_map_values_with_commas_are_not_split() {
        let run = parse_run(&[
            "--label",
            "notes=a,b",
            "--map",
            "/host/dir,with-comma:/guest",
            "nginx:alpine",
        ]);
        assert_eq!(run.label, vec!["notes=a,b"]);
        assert_eq!(run.map, vec!["/host/dir,with-comma:/guest"]);
    }

    #[test]
    fn publish_and_forward_localhost_split_on_commas() {
        let run = parse_run(&[
            "--publish",
            "8080:80,8443:443",
            "--forward-localhost",
            "1421,9099",
            "nginx:alpine",
        ]);
        assert_eq!(run.publish, vec!["8080:80", "8443:443"]);
        assert_eq!(run.forward_localhost, vec![1421u16, 9099]);
    }

    /// An empty --potato-sleep-memory-dir keeps the sleeping players' memory with their snapshots.
    ///
    /// RED BEFORE THE FIX: "a value is required for '--potato-sleep-memory-dir'".
    #[test]
    fn the_players_sleep_memory_directory_may_be_empty() {
        let argv = [
            "fcvm",
            "fleet",
            "agent",
            "--stdio",
            "--host",
            "h",
            "--image",
            "i",
            "--base-port",
            "21000",
            "--potato-players",
            "4",
            "--potato-sleep-memory-dir",
            "",
        ];
        let cli = Cli::try_parse_from(argv).unwrap_or_else(|e| panic!("{e}"));
        let Commands::Fleet(fleet) = cli.cmd else {
            panic!("expected `fleet` command");
        };
        let FleetCommand::Agent(agent) = fleet.cmd else {
            panic!("expected `fleet agent` command");
        };
        assert!(agent.potato_sleep_memory_dir.as_os_str().is_empty());
    }

    /// Parse a `fcvm balloon` command line.
    fn parse_balloon(extra: &[&str]) -> Result<BalloonArgs, clap::Error> {
        let mut argv = vec!["fcvm", "balloon"];
        argv.extend_from_slice(extra);
        Cli::try_parse_from(argv).map(|cli| match cli.cmd {
            Commands::Balloon(args) => args,
            _ => panic!("expected `balloon` command"),
        })
    }

    /// `fcvm balloon` names exactly one VM, by --pid or by --name.
    #[test]
    fn balloon_names_one_vm_by_pid_or_by_name() {
        let by_pid = parse_balloon(&["--pid", "4242"]).unwrap();
        assert_eq!((by_pid.pid, by_pid.name.as_deref()), (Some(4242), None));
        let by_name = parse_balloon(&["--name", "web"]).unwrap();
        assert_eq!((by_name.pid, by_name.name.as_deref()), (None, Some("web")));

        let both = parse_balloon(&["--pid", "4242", "--name", "web"])
            .expect_err("--pid and --name were accepted together");
        assert_eq!(
            both.kind(),
            clap::error::ErrorKind::ArgumentConflict,
            "{both}"
        );
        let neither = parse_balloon(&[]).expect_err("a command that names no VM was accepted");
        assert_eq!(
            neither.kind(),
            clap::error::ErrorKind::MissingRequiredArgument,
            "{neither}"
        );
    }

    /// MIB is optional: without it the command reports, with it it sets first.
    #[test]
    fn balloon_mib_is_optional() {
        let report = parse_balloon(&["--pid", "4242"]).expect("a report needs no MIB");
        assert_eq!(report.mib, None);
        assert_eq!(
            parse_balloon(&["--name", "web", "96"]).unwrap().mib,
            Some(96)
        );
        assert_eq!(
            parse_balloon(&["96", "--pid", "4242"]).unwrap().mib,
            Some(96)
        );
        let not_a_size = parse_balloon(&["--pid", "4242", "lots"])
            .expect_err("a MIB that is not a number was accepted");
        assert_eq!(
            not_a_size.kind(),
            clap::error::ErrorKind::ValueValidation,
            "{not_a_size}"
        );
    }

    /// Parse a `fcvm snapshot run` command line and return the SnapshotRunArgs.
    fn parse_snapshot_run(extra: &[&str]) -> SnapshotRunArgs {
        let mut argv = vec!["fcvm", "snapshot", "run", "--snapshot", "golden"];
        argv.extend_from_slice(extra);
        let cli = Cli::try_parse_from(argv).expect("CLI should parse");
        let Commands::Snapshot(snapshot) = cli.cmd else {
            panic!("expected snapshot command");
        };
        let SnapshotCommands::Run(run) = snapshot.cmd else {
            panic!("expected `snapshot run` command");
        };
        *run
    }

    /// A clone of a memory server shares the snapshot with the server, which holds its lock
    /// for as long as it runs, so the disk could never be taken.
    #[test]
    fn take_cached_disk_is_off_and_not_for_a_served_clone() {
        assert!(!parse_snapshot_run(&[]).take_cached_disk);
        assert!(parse_snapshot_run(&["--take-cached-disk"]).take_cached_disk);
        let served = [
            "fcvm",
            "snapshot",
            "run",
            "--pid",
            "42",
            "--take-cached-disk",
        ];
        assert_eq!(
            Cli::try_parse_from(served).unwrap_err().kind(),
            clap::error::ErrorKind::ArgumentConflict
        );
    }

    #[test]
    fn snapshot_run_publish_takes_the_podman_run_grammar() {
        let run = parse_snapshot_run(&[
            "--publish",
            "[::]:80:80,[::]:443:443",
            "--publish",
            "127.0.0.1:8080:80/tcp",
        ]);
        assert_eq!(
            run.publish,
            vec!["[::]:80:80", "[::]:443:443", "127.0.0.1:8080:80/tcp"]
        );
        assert!(parse_snapshot_run(&[]).publish.is_empty());
    }

    /// `--publish-limit-per-source` on both commands that publish, and never 0, which would
    /// refuse every client.
    #[test]
    fn publish_limit_per_source_parses_on_run_and_snapshot_run() {
        let run = parse_run(&["--publish-limit-per-source", "32", "nginx:alpine"]);
        assert_eq!(run.publish_limit_per_source, Some(32));
        assert_eq!(parse_run(&["nginx:alpine"]).publish_limit_per_source, None);
        let clone = parse_snapshot_run(&["--publish-limit-per-source", "32"]);
        assert_eq!(clone.publish_limit_per_source, Some(32));
        assert_eq!(parse_snapshot_run(&[]).publish_limit_per_source, None);
        for argv in [
            &[
                "fcvm",
                "podman",
                "run",
                "--name",
                "t",
                "--publish-limit-per-source",
                "0",
                "x",
            ][..],
            &[
                "fcvm",
                "snapshot",
                "run",
                "--snapshot",
                "g",
                "--publish-limit-per-source",
                "0",
            ][..],
        ] {
            assert!(Cli::try_parse_from(argv).is_err(), "{argv:?}");
        }
    }

    /// `snapshot create`'s write-set probe (`snapshot run --write-set-probe`, hidden) restores a
    /// named snapshot, never a serve's clone.
    #[test]
    fn the_write_set_probe_restores_a_named_snapshot() {
        assert!(parse_snapshot_run(&["--write-set-probe"]).write_set_probe);
        assert!(!parse_snapshot_run(&[]).write_set_probe);
        assert!(Cli::try_parse_from([
            "fcvm",
            "snapshot",
            "run",
            "--pid",
            "1",
            "--write-set-probe"
        ])
        .is_err());
    }

    /// --no-swap says that no guest memory is swapped, and it covers the VM's own cgroup only.
    #[test]
    fn a_vm_on_held_memory_does_not_promise_no_swap() {
        let run = ["fcvm", "snapshot", "run", "--snapshot", "s", "--no-swap"];
        assert!(Cli::try_parse_from(run).is_ok());
        let on_base = run.into_iter().chain(["--memory-base", "/proc/1/fd/3"]);
        let refused = Cli::try_parse_from(on_base).unwrap_err();
        assert_eq!(refused.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    /// The list of pages is for held memory. clap waives `requires` when an option given conflicts with
    /// the required one, so each option that conflicts with --memory-base would let --prefault-map pass
    /// and do nothing.
    #[test]
    fn prefault_map_takes_held_memory() {
        let run = [
            "fcvm",
            "snapshot",
            "run",
            "--snapshot",
            "s",
            "--prefault-map",
        ];
        let with = |more: &[&'static str]| Cli::try_parse_from(run.iter().chain(more));
        assert!(with(&["--memory-base", "/proc/1/fd/3"]).is_ok());
        for refused in [
            &[][..],
            &["--no-swap"],
            &["--memory-from", "/s.sock"],
            &["--record-disk-reads", "/reads"],
        ] {
            assert!(with(refused).is_err(), "{refused:?}");
        }
        let fetched = [
            "fcvm",
            "snapshot",
            "run",
            "--from",
            "/urls",
            "--prefault-map",
        ];
        assert!(Cli::try_parse_from(fetched).is_err());
    }

    /// #1079: `snapshot run` takes the prefix a routed clone's address is derived from.
    #[test]
    fn snapshot_run_takes_an_ipv6_prefix() {
        let run = parse_snapshot_run(&["--ipv6-prefix", "2001:db8:bbbb:2::/112"]);
        assert_eq!(run.ipv6_prefix.as_deref(), Some("2001:db8:bbbb:2::/112"));
    }

    #[test]
    fn dns_override_parses_on_run_and_prepare() {
        // The corpus replay arm points guests at a host-loopback DNS server
        // through the pasta gateway; the flag must reach both run and
        // prepare (goldens bake resolv.conf at boot).
        let run = parse_run(&["--dns", "10.0.2.2", "nginx:alpine"]);
        assert_eq!(run.dns.as_deref(), Some("10.0.2.2"));
        let prep = parse_prepare(&["--name", "t", "--dns", "10.0.2.2", "nginx:alpine"]);
        assert_eq!(prep.run.dns.as_deref(), Some("10.0.2.2"));
        assert_eq!(parse_run(&["nginx:alpine"]).dns, None);
    }
}
