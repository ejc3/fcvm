import { describe, expect, it } from "vitest";
import { McGait } from "../minecraft-gait.ts";
import type { ScenePlayer } from "../minecraft3d.ts";

const bot = (x: number, z = 0, yaw = 0, name = "fcvm_bot1"): ScenePlayer => ({ name, x, y: 130, z, yaw, bot: true, driven: false, stride: 0 });

describe("a figure between two messages", () => {
  it("glides to where it was last said to be, and its legs swing on the way and stop when it stands", () => {
    const g = new McGait();
    expect(g.step("w1", [bot(0)], 0, false)).toEqual([bot(0)]);
    let last = 0;
    let swing = 0;
    let t = 0;
    // a walk of 4.3 blocks a second, said ten times a second, drawn thirty times
    for (; t < 3000; t += 33) {
      const [p] = g.step("w1", [bot((Math.floor(t / 100) * 100 * 4.3) / 1000)], t, false);
      expect(p!.x).toBeGreaterThanOrEqual(last);
      expect(p!.x - last).toBeLessThan(0.4);
      last = p!.x;
      swing = Math.max(swing, Math.abs(p!.stride));
    }
    expect(swing).toBeGreaterThan(0.4);
    expect(swing).toBeLessThan(0.8);
    for (let k = 0; k < 60; k++, t += 33) g.step("w1", [bot(12)], t, false);
    const [stood] = g.step("w1", [bot(12)], t, false);
    expect(stood!.x).toBeCloseTo(12, 3);
    expect(Math.abs(stood!.stride)).toBeLessThan(0.01);
  });

  it("is where it was said to be, standing, when the view stands still or it did not walk there", () => {
    const g = new McGait();
    g.step("w1", [bot(0)], 0, false);
    expect(g.step("w1", [bot(1)], 100, true)).toEqual([bot(1)]);
    g.step("w1", [bot(1)], 200, false);
    expect(g.step("w1", [bot(40)], 233, false)).toEqual([bot(40)]);
  });

  it("turns the short way round", () => {
    const g = new McGait();
    g.step("w1", [bot(0, 0, 3)], 0, false);
    const [p] = g.step("w1", [bot(0, 0, -3)], 60, false);
    expect(p!.yaw).toBeGreaterThan(3);
    expect(p!.yaw).toBeLessThan(3.3);
  });

  it("keeps each player's own walk, and forgets one that left", () => {
    const g = new McGait();
    g.step("w1", [bot(0), bot(5, 0, 0, "b")], 0, false);
    const [a, b] = g.step("w1", [bot(1), bot(5, 0, 0, "b")], 50, false);
    expect(a!.x).toBeGreaterThan(0);
    expect(b!.x).toBe(5);
    g.step("w1", [bot(1)], 100, false);
    expect(g.step("w1", [bot(1), bot(6, 0, 0, "b")], 150, false)[1]!.x).toBe(6);
  });

  it("starts afresh in another world: a player of the same name did not walk there from the last one", () => {
    const g = new McGait();
    g.step("w1", [bot(0)], 0, false);
    expect(g.step("w2", [bot(3)], 33, false)).toEqual([bot(3)]);
  });
});
