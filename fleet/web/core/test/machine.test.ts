import { describe, expect, it } from "vitest";
import {
  byteRate,
  initialState,
  machineName,
  machinesReceived,
  boardKey, machineView,
  NO_MACHINES,
  parseServerMsg,
  reduce,
  sparkPoints,
  type MachineHost,
  type Tile,
} from "../index.ts";

const T = 1_000_000;

const host = (over: Partial<MachineHost> = {}): MachineHost => ({
  key: "aaaaaaaaaaaa",
  modes: [{ mode: "wall", vms: 8 }],
  instance_type: "g4dn.metal",
  cpu_model: "Intel Xeon",
  cpus: 96,
  mem_total_mib: 393216,
  arch: "x86_64",
  gpus: 8,
  gpu_name: "Tesla T4",
  kernel: "6.12.1-example",
  reading: { at: T, cpu_pct: 12.4, mem_used_mib: 98304, load1: 3.52, net_rx_bps: 1_250_000, net_tx_bps: 900, gpu_pct: 61 },
  ...over,
});

const view = (hosts: MachineHost[], now = T + 1000, mode: "wall" | "starts" = "wall", tiles: Tile[] = []) =>
  machineView({ machines: machinesReceived(NO_MACHINES, hosts), mode, tiles, now });

describe("the machine line and panel", () => {
  it("names the machine in plain words", () => {
    expect(machineName(host())).toBe("g4dn.metal: 96 CPUs, 384 GiB, 8 Tesla T4 GPUs");
    expect(machineName(host({ instance_type: null, gpus: 0 }))).toBe("96 CPUs, 384 GiB");
    expect(machineName(host({ instance_type: null, cpus: null, mem_total_mib: null, gpus: null }))).toBeNull();
  });

  it("shows the meters and facts a report carries, and no others", () => {
    const v = view([host()])!;
    expect(v.line).toBe("g4dn.metal: 96 CPUs, 384 GiB, 8 Tesla T4 GPUs");
    expect(v.lineCpu).toBe("CPU 12%");
    const [row] = v.rows;
    expect(row!.meters.map((m) => [m.label, m.text])).toEqual([
      ["CPU", "12%"],
      ["Memory", "96 GiB of 384 GiB"],
      ["GPU", "61%"],
    ]);
    expect(Object.fromEntries(row!.facts.map((f) => [f.label, f.value]))).toEqual({
      "Load, last minute": "3.5",
      "Network in": "1.3 MB/s",
      "Network out": "900 B/s",
      "This demo's VMs here": "8",
      Processor: "Intel Xeon",
      "Linux kernel": "6.12.1-example",
    });
    expect(row!.stale).toBeNull();
    const bare = view([
      host({ cpu_model: null, arch: "aarch64", kernel: null, modes: [{ mode: "wall", vms: null }], reading: { at: T, cpu_pct: null, mem_used_mib: null, load1: null, net_rx_bps: null, net_tx_bps: null, gpu_pct: null } }),
    ])!;
    expect(bare.lineCpu).toBeNull();
    expect(bare.rows[0]!.meters).toEqual([]);
    expect(bare.rows[0]!.facts).toEqual([{ label: "Processor", value: "Arm64" }]);
  });

  it("shows nothing for a mode with no reporting host", () => {
    expect(view([])).toBeNull();
    expect(view([host()], T, "starts")).toBeNull();
  });

  it("says how old a stale reading is, and how long there has been none", () => {
    expect(view([host()], T + 15_000)!.rows[0]!.stale).toBe("Read 15 s ago");
    expect(view([host()], T + 15_000)!.lineCpu).toBe("CPU 12%, read 15 s ago");
    // The coordinator stopped sending the reading: the age is from the last one the page had.
    const had = machinesReceived(NO_MACHINES, [host()]);
    const gone = machinesReceived(had, [host({ reading: null })]);
    const v = machineView({ machines: gone, mode: "wall", now: T + 40_000 })!;
    expect(v.rows[0]!.stale).toBe("No reading for 40 s");
    expect(v.rows[0]!.meters).toEqual([]);
    expect(v.lineCpu).toBe("No reading for 40 s");
    // A host never read has nothing to say about age.
    expect(view([host({ reading: null })])!.rows[0]!.stale).toBeNull();
  });

  it("shows no reading older than 20 s, whether or not another message came", () => {
    // The coordinator's connection dropped after this one: the page still has it.
    const kept = view([host()], T + 20_000)!.rows[0]!;
    expect(kept.meters.length).toBeGreaterThan(0);
    const v = view([host()], T + 21_000)!;
    expect(v.lineCpu).toBe("No reading for 21 s");
    expect(v.rows[0]!.cpu).toBeNull();
    expect(v.rows[0]!.meters).toEqual([]);
    expect(v.rows[0]!.facts.map((f) => f.label)).toEqual(["This demo's VMs here", "Processor", "Linux kernel"]);
  });

  it("names the machine that serves the Starts board, of those that run it", () => {
    const starts = [{ mode: "starts", vms: null }];
    const hosts = [
      host({ key: "gpu", modes: starts }),
      host({ key: "own", modes: starts, instance_type: "c7g.metal", cpus: 64, mem_total_mib: 131072, gpus: null, gpu_name: null }),
    ];
    const line = (serving: string) => machineView({ machines: machinesReceived(NO_MACHINES, hosts), mode: "starts", serving, now: T })?.line ?? null;
    expect(line("gpu")).toBe("g4dn.metal: 96 CPUs, 384 GiB, 8 Tesla T4 GPUs");
    expect(line("own")).toBe("c7g.metal: 64 CPUs, 128 GiB");
    // The serving host has sent no report: nothing, rather than the other machine.
    expect(line("unreported")).toBeNull();
  });

  it("names no Starts machine when the board's host is none of those listed", () => {
    const starts = [{ mode: "starts", vms: null }];
    const machines = machinesReceived(NO_MACHINES, [host({ key: "gpu", modes: starts }), host({ key: "own", modes: starts })]);
    const line = (serving: string | null | undefined) => machineView({ machines, mode: "starts", serving, now: T })?.line ?? null;
    const listed = [{ host: "a", key: "gpu" }, { host: "b", key: "own" }];
    expect(boardKey(listed, "b")).toBe("own");
    // Its host drains or lost its agent while the stream is still open: it is listed no more.
    expect(line(boardKey(listed, "gone"))).toBeNull();
    // A coordinator from before `key` says nothing of which: every Starts machine is named.
    expect(line(boardKey([{ host: "a" }, { host: "b" }], "a"))).toMatch(/^2 machines/);
  });

  it("gives a row to each of several machines", () => {
    const v = view([
      host(),
      host({ key: "bbbbbbbbbbbb", reading: { ...host().reading!, cpu_pct: 40 } }),
      host({ key: "cccccccccccc", instance_type: "c7g.metal", cpus: 64, mem_total_mib: 131072, gpus: 0 }),
    ])!;
    expect(v.rows).toHaveLength(3);
    expect(v.line).toBe("3 machines: 2 × g4dn.metal: 96 CPUs, 384 GiB, 8 Tesla T4 GPUs; c7g.metal: 64 CPUs, 128 GiB");
    expect(v.lineCpu).toBe("CPU 12 to 40%");
    expect(view([host(), host({ key: "bbbbbbbbbbbb" })])!.line).toBe("2 machines, each g4dn.metal: 96 CPUs, 384 GiB, 8 Tesla T4 GPUs");
  });

  it("names the wall's other half only from the tiles the state has", () => {
    const tile = (half: "ec2" | "lambda", vm: string | null, gpu: string | null) => ({ half, vm, gpu: gpu === null ? null : { name: gpu } }) as unknown as Tile;
    const tiles = [tile("ec2", "a", "Tesla T4"), tile("ec2", "b", "Tesla T4"), tile("ec2", null, null), tile("lambda", "c", null)];
    expect(view([host()], T, "wall", tiles)!.also).toEqual(["2 EC2 GPU instances (Tesla T4)", "1 AWS Lambda function"]);
    expect(view([host({ modes: [{ mode: "starts", vms: null }] })], T, "starts", tiles)!.also).toEqual([]);
  });

  it("keeps a few minutes of CPU readings, once each", () => {
    let s = NO_MACHINES;
    for (let i = 0; i < 70; i++) s = machinesReceived(s, [host({ reading: { ...host().reading!, at: T + i * 5000, cpu_pct: i } })]);
    s = machinesReceived(s, [host({ reading: { ...host().reading!, at: T + 69 * 5000, cpu_pct: 99 } })]);
    expect(s.history["aaaaaaaaaaaa"]!.cpu).toHaveLength(60);
    expect(s.history["aaaaaaaaaaaa"]!.cpu.at(-1)).toBe(69);
    expect(machinesReceived(s, []).history).toEqual({});
    expect(sparkPoints([50])).toBe("");
    expect(sparkPoints([0, 100], 3)).toBe("50.00,100.00 100.00,0.00");
  });

  it("writes network speed in decimal units", () => {
    expect([byteRate(999), byteRate(45_000), byteRate(12_000_000), byteRate(3_200_000_000)]).toEqual(["999 B/s", "45 KB/s", "12 MB/s", "3.2 GB/s"]);
  });
});

describe("the machines message", () => {
  const message = { type: "machines", at: T, hosts: [{ key: "aaaaaaaaaaaa", modes: [{ mode: "starts" }], cpus: 4 }] };

  it("is parsed with what it leaves out as unknown", () => {
    const m = parseServerMsg(JSON.stringify(message));
    expect(m.type === "machines" && m.hosts[0]).toMatchObject({ cpus: 4, instance_type: null, reading: null, modes: [{ mode: "starts", vms: null }] });
    expect(() => parseServerMsg(JSON.stringify({ type: "machines", at: T, hosts: [{ modes: [] }] }))).toThrow(/key/);
  });

  it("is kept by the store", () => {
    const s = reduce(initialState(), { type: "message", text: JSON.stringify(message), at: 1 });
    expect(s.machines.hosts).toHaveLength(1);
    expect(s.protocolErrors).toBe(0);
  });
});
