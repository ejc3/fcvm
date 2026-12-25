import { describe, expect, it } from "vitest";
import { FIGURE_LAYER, FIGURE_PARTS, layer, LAYERS, MATERIAL_FACES, TEX, TEX_LEVELS, textureLevels } from "../minecraft-textures.ts";
import { MATERIAL_COLORS, MATERIALS } from "../minecraft.ts";

const levels = textureLevels();
/** The mean colour of a layer at full size, over the pixels that are there. */
const mean = (l: number): [number, number, number] => {
  const sum = [0, 0, 0, 0];
  const holes = levels[0]!.slice(l * TEX * TEX * 4, (l + 1) * TEX * TEX * 4);
  const holed = holes.some((v, i) => i % 4 === 3 && v === 0);
  for (let i = 0; i < holes.length; i += 4) {
    if (holed && holes[i + 3] === 0) continue;
    for (let c = 0; c < 3; c++) sum[c]! += holes[i + c]!;
    sum[3]!++;
  }
  return [sum[0]! / sum[3]!, sum[1]! / sum[3]!, sum[2]! / sum[3]!];
};
const share = (level: number, l: number, size: number, f: (a: number) => boolean) => {
  let k = 0;
  for (let i = 0; i < size * size; i++) if (f(levels[level]![(l * size * size + i) * 4 + 3]!)) k++;
  return k / (size * size);
};

describe("the block textures", () => {
  it("name a drawn layer for the top, the side and the underside of every material the tile can send", () => {
    expect(Object.keys(MATERIAL_FACES).sort()).toEqual([...MATERIALS].sort());
    for (const m of MATERIALS) {
      const f = MATERIAL_FACES[m];
      for (const name of [f.top, f.side, f.bottom, ...(f.kinds ?? [])]) expect(LAYERS, `${m}: ${name}`).toContain(name);
      if (f.shape === "cross") expect(f.kinds?.length, m).toBeGreaterThan(0);
    }
    // a face's layer has seven bits (unpackFace)
    expect(LAYERS.length).toBeLessThanOrEqual(128);
    expect(() => layer("marble")).toThrow("no texture marble");
  });

  it("have no layer nothing uses", () => {
    const used = new Set(MATERIALS.flatMap((m) => [MATERIAL_FACES[m].top, MATERIAL_FACES[m].side, MATERIAL_FACES[m].bottom, ...(MATERIAL_FACES[m].kinds ?? [])]));
    const figures = LAYERS.slice(FIGURE_LAYER, FIGURE_LAYER + FIGURE_PARTS.length * 3);
    expect(figures).toEqual(FIGURE_PARTS.flatMap((p) => [`${p}_front`, `${p}_side`, `${p}_top`]));
    expect(LAYERS.filter((l) => !used.has(l) && !figures.includes(l))).toEqual([]);
  });

  it("differ between top, side and underside where a block's do", () => {
    for (const m of ["grass", "snow", "path", "mushroom"] as const) {
      const f = MATERIAL_FACES[m];
      expect(new Set([f.top, f.side, f.bottom]).size, m).toBe(3);
      expect(f.bottom).toBe("dirt");
    }
    expect(MATERIAL_FACES.wood.top).not.toBe(MATERIAL_FACES.wood.side);
    // podzol and mycelium are ground, not plants
    expect(MATERIAL_FACES.mushroom.shape).toBe("cube");
  });

  it("look like the material's own colour on the maps, so a cell of the field and its 3D tile agree", () => {
    MATERIALS.forEach((m, i) => {
      if (m === "glass" || m === "flower") return; // a pane's frame and a flower's head say nothing of its colour
      const v = Number.parseInt(MATERIAL_COLORS[i]!.slice(1), 16);
      const c = mean(layer(MATERIAL_FACES[m].top));
      const off = Math.hypot(c[0] - ((v >> 16) & 255), c[1] - ((v >> 8) & 255), c[2] - (v & 255));
      expect(off, `${m}: ${c.map(Math.round).join()} for ${MATERIAL_COLORS[i]}`).toBeLessThan(75);
    });
  });

  it("are the same every time, and no two are alike", () => {
    expect(textureLevels().map((l) => l.join()).join() === levels.map((l) => l.join()).join()).toBe(true);
    const seen = new Set(LAYERS.filter((n) => !/^(plain|body|arm|leg)_/.test(n)).map((n) => levels[0]!.slice(layer(n) * 1024, (layer(n) + 1) * 1024).join()));
    expect(seen.size).toBe(LAYERS.filter((n) => !/^(plain|body|arm|leg)_/.test(n)).length);
  });

  it("come in every size down to one pixel, each a smaller copy of the last", () => {
    expect(levels).toHaveLength(TEX_LEVELS);
    levels.forEach((l, k) => expect(l.length).toBe(LAYERS.length * (TEX >> k) ** 2 * 4));
    // the last pixel of a layer is about its mean colour
    for (const name of ["grass_top", "stone", "leaves", "wool_red"]) {
      const px = levels[TEX_LEVELS - 1]!.slice(layer(name) * 4, layer(name) * 4 + 3);
      const c = mean(layer(name));
      expect(Math.hypot(px[0]! - c[0], px[1]! - c[1], px[2]! - c[2]), name).toBeLessThan(20);
    }
  });

  it("have holes in leaves, plants and glass, and a far tree is not thinner than a near one", () => {
    const leaves = layer("leaves");
    const near = share(0, leaves, 16, (a) => a >= 128);
    expect(near).toBeGreaterThan(0.6);
    expect(near).toBeLessThan(0.95);
    for (const k of [1, 2, 3, 4]) expect(share(k, leaves, TEX >> k, (a) => a >= 128), `size ${TEX >> k}`).toBeGreaterThanOrEqual(near);
    for (const n of ["tall_grass", "flower_red", "crop", "glass"]) expect(share(0, layer(n), 16, (a) => a === 0), n).toBeGreaterThan(0.4);
    // a solid block has none, whatever its size; what is not 255 there is its own light
    for (const n of ["grass_top", "stone", "planks", "wool_white"]) for (let k = 0; k < TEX_LEVELS; k++) expect(share(k, layer(n), TEX >> k, (a) => a === 255), `${n} ${k}`).toBe(1);
    expect(share(0, layer("lava"), 16, (a) => a < 80)).toBe(1);
  });

  it("keep the picture's own colour under its holes, so an edge blended with a hole is not black", () => {
    for (const n of ["tall_grass", "flower_red", "crop", "glass"]) {
      const c = mean(layer(n));
      levels.forEach((l, k) => {
        const size = TEX >> k;
        for (let i = 0; i < size * size; i++) {
          const o = (layer(n) * size * size + i) * 4;
          expect(l[o]! + l[o + 1]! + l[o + 2]!, `${n} ${size} ${i}`).toBeGreaterThan((c[0] + c[1] + c[2]) * 0.25);
        }
      });
    }
  });

  it("leave a figure's shirt to the figure's own colour, and its skin, hair and trousers not", () => {
    expect(share(0, layer("body_front"), 16, (a) => a === 0)).toBeGreaterThan(0.6);
    expect(share(0, layer("arm_side"), 16, (a) => a === 0)).toBeGreaterThan(0.3);
    for (const n of ["head_front", "head_side", "head_top", "leg_front"]) expect(share(0, layer(n), 16, (a) => a === 255), n).toBe(1);
  });
});
