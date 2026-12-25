// The mock's machines (PROTOCOL.md, "Machine reports"): made-up facts and readings that move, so
// the line and the panel can be seen and tested with no fleet. The wall and the phones run on the
// GPU hosts, every other mode on one Arm host.

import type { MachineHost, MachinesMsg } from "../core/index.ts";

export interface MockMachinesInput {
  now: number;
  /** Which report this is: the readings move with it. */
  step: number;
  /** The GPU hosts that have slots now: which host of the fleet each is (from 1), and how many. */
  gpuHosts: { host: number; slots: number }[];
  /** The modes the Arm host runs, with the VMs of each. */
  cpuModes: { mode: string; vms: number | null }[];
  phones: number;
  /** The keys of the hosts listed as serving Starts (`/mock/starts-hosts`). */
  startsKeys: string[];
}

/** A value near `mid` that moves with `step`. */
const wave = (mid: number, swing: number, step: number) => Math.round((mid + swing * Math.sin(step / 2)) * 10) / 10;

export function mockMachines(m: MockMachinesInput): MachinesMsg {
  const hosts: MachineHost[] = [];
  for (const [i, gpu] of m.gpuHosts.entries()) {
    // A host's key and readings stay its own when another host leaves the list.
    const step = m.step + 3 * (gpu.host - 1);
    hosts.push({
      key: `a${String(gpu.host - 1).padStart(11, "0")}`,
      modes: [{ mode: "wall", vms: gpu.slots }, ...(m.phones > 0 && i === 0 ? [{ mode: "phones", vms: m.phones }] : [])],
      instance_type: "g4dn.metal",
      cpu_model: "Intel Xeon Platinum 8259CL",
      cpus: 96,
      mem_total_mib: 393216,
      arch: "x86_64",
      gpus: 8,
      gpu_name: "Tesla T4",
      kernel: "6.12.0-example",
      reading: { at: m.now, cpu_pct: wave(34, 11, step), mem_used_mib: 98304 + 512 * (step % 8), load1: wave(31, 6, step), net_rx_bps: 2_400_000 + 1000 * step, net_tx_bps: 48_000_000 + 100_000 * (step % 10), gpu_pct: wave(62, 15, step) },
    });
  }
  if (m.cpuModes.length > 0) {
    hosts.push({
      key: "b00000000000",
      modes: m.cpuModes,
      instance_type: "c7g.metal",
      cpu_model: "AWS Graviton3",
      cpus: 64,
      mem_total_mib: 131072,
      arch: "aarch64",
      gpus: null,
      gpu_name: null,
      kernel: "6.18.0-example",
      reading: { at: m.now, cpu_pct: wave(57, 18, m.step), mem_used_mib: 40960 + 256 * (m.step % 16), load1: wave(38, 9, m.step), net_rx_bps: 310_000 + 500 * m.step, net_tx_bps: 5_200_000 + 10_000 * (m.step % 10), gpu_pct: null },
    });
  }
  for (const h of hosts) {
    if (m.startsKeys.includes(h.key) && !h.modes.some((x) => x.mode === "starts")) h.modes.push({ mode: "starts", vms: null });
  }
  return { type: "machines", at: m.now, hosts };
}
