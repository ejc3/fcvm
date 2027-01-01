// Whether the Wall has an AWS half now: EC2 or Lambda GPUs beside fcvm's.

import { EC2_COMPARISON } from "./flags.ts";
import type { FleetState } from "./protocol.ts";

/**
 * Awake or waking, the coordinator says: an AWS tile, or a rectangle for that half. Asleep it
 * places nothing on either side, so the switch says.
 */
export function hasAwsHalf(st: FleetState, comparison: boolean = EC2_COMPARISON): boolean {
  if (st.layout.ec2 !== undefined || st.tiles.some((t) => t.half !== "fcvm")) return true;
  return st.fleet.power.state === "asleep" && comparison;
}
