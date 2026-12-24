// The ground the renderer draws: world.h's terrain with gullies, rock layers and trees added,
// baked into textures around the camera.
//
// The textures are a clipmap: level l has RELIEF_N x RELIEF_N texels of RELIEF_S0 * 2^l km, centred
// near the camera and addressed modulo RELIEF_N, so moving the camera bakes only the strips that
// come into range. A texel's value depends on its world position and level alone, and the level a
// point is read from depends on its distance to the camera alone, so every tile of the wall reads
// the same ground.
//
// Gullies' spurs, rock and trees stand up to RELIEF_RISE_KM above surface_h (tests/test_host.cpp).
#pragma once
#include "world.h"

#ifndef RELIEF_N
#define RELIEF_N 2048
#endif
#ifndef RELIEF_LEVELS
#define RELIEF_LEVELS 15
#endif
#ifndef RELIEF_S0
#define RELIEF_S0 0.00025f  // km: level 0 has 25 cm texels
#endif
#define RELIEF_SNAP 32         // a level's centre moves in steps of this many texels
#define RELIEF_REACH (RELIEF_N * 0.5f - 2 * RELIEF_SNAP)  // texels from the camera a level is read to
#define RELIEF_BLOCK 128       // a level that starts empty is baked in squares of this many texels
#define RELIEF_RISE_KM 0.2f

HD float relief_texel(int level) { return RELIEF_S0 * (float)(1 << level); }

// How far (km) an eye ray looks for ground from `alt` km up. Below about 10 km the horizon is
// inside 360 km and haze hides what lies past it; from higher up, to the horizon and the mountains
// that stand behind it.
HD float march_reach(float alt) {
  float hz = sqrtf(2.0f * PLANET_R * fmaxf(alt, 0.0f)) + 300.0f;
  return hz > 660.0f ? hz : 360.0f;
}
// The coarsest level a frame reads: the rays' reach and the shadows cast from beyond it. (A
// reflection goes 80 km on, from water that lies no further than the horizon.)
HD int relief_top(float alt) {
  int l = 0;
  while (l < RELIEF_LEVELS - 1 && relief_texel(l) * RELIEF_REACH < march_reach(alt) + 60.0f) l++;
  return l;
}

struct Ground {
  float h;       // the ground, km above sea level, without trees
  float water;   // the water's level there (terrain_from)
  float canopy;  // trees above the ground, km
  float flow;    // 0 on spurs .. 1 along gullies
  float forest;  // 0..1: how much of the ground trees cover
  float tint;    // -1..1: one value per tree
  float crag;    // how far broken rock stands out of its face, -0.2..0.6
  float up;      // the up component of the slope's normal, gullies included
};

HD uint32_t relief_hash(int x, int y, uint32_t k) {
  uint32_t h = (uint32_t)x * 0x9E3779B1u ^ (uint32_t)y * 0x85EBCA77u ^ k * 0xC2B2AE3Du;
  h ^= h >> 15; h *= 0x2C1B3C6Du; h ^= h >> 12; h *= 0x297A2D39u; h ^= h >> 15;
  return h;
}
HD float relief_u(uint32_t h) { return (float)(h & 0xFFFFu) * (1.0f / 65535.0f); }

// fbm of the octaves (from `lam` km, halving) that texels of s km can carry, each fading in.
HD float fbm_fine(V2 q, float lam, int oct, float s, const V4* tab) {
  float a = 0.0f, amp = 0.5f;
  V2 p = q * (1.0f / lam) + v2(5.3f, 2.1f);
  for (int i = 0; i < oct && lam > 1.5f * s; i++) {
    a += amp * smoothstepf(1.5f * s, 3.5f * s, lam) * noise(p, tab);
    amp *= 0.68f;
    lam *= 0.5f;
    p = oct_step(p);
  }
  return a;
}

// Creased fbm (sharp crests, 0..~1) of the octaves texels of s km can carry.
HD float crag_fine(V2 q, float lam, int oct, float s, const V4* tab) {
  float a = 0.0f, amp = 0.5f, w = 1.0f;
  V2 p = q * (1.0f / lam) + v2(1.9f, 6.4f);
  for (int i = 0; i < oct && lam > 1.5f * s; i++) {
    float n = 1.0f - fabsf(noise(p, tab)) * 1.7f;
    n = n * fabsf(n);
    a += amp * smoothstepf(1.5f * s, 3.5f * s, lam) * w * (n - 0.35f);
    w = sat(0.5f + 0.9f * n);
    amp *= 0.68f;
    lam *= 0.5f;
    p = oct_step(p);
  }
  return a;
}

// Stripes that run along `down` (a unit vector): each lattice cell carries a wave across the slope
// from its own point, blended by distance. Returns the wave (-1..1) and its slope across, per cell.
HD V2 gully_wave(V2 p, V2 down) {
  float fx = floorf(p.x), fy = floorf(p.y);
  V2 side = v2(-down.y, down.x);
  float c = 0.0f, s = 0.0f, wt = 0.0f;
  for (int j = -1; j <= 2; j++)
    for (int i = -1; i <= 2; i++) {
      int cx = (int)fx + i, cy = (int)fy + j;
      uint32_t h = relief_hash(cx, cy, 11u);
      V2 d = v2(p.x - (cx + 0.5f * relief_u(h)), p.y - (cy + 0.5f * relief_u(h >> 16)));
      float w = expf(-2.0f * dot(d, d));
      float ph = 6.2831853f * dot(d, side);
      c += w * cosf(ph);
      s += w * sinf(ph);
      wt += w;
    }
  return v2(c / wt, s / wt);
}

// Where trees grow (0..1): gentle ground above the shore and below the tree line, in stands.
HD float forest_at(V2 q, float h, float up, float flow, const V4* tab) {
  float v = fbm(q * 2.3f + v2(3.1f, 1.7f), 3, tab);
  float stands = fbm(q * 1.1f + v2(7.7f, 3.3f), 5, tab);
  float line = 1.0f - smoothstepf(0.95f, 1.35f, h + 0.35f * v - 0.12f * flow);
  return smoothstepf(-0.16f, 0.06f, stands + 0.10f * flow) * smoothstepf(0.70f, 0.80f, up) * line * smoothstepf(0.012f, 0.03f, h);
}

// Trees near q (km): the height of the tallest crown over q, and that tree's tint.
HD V2 trees_at(V2 q, float forest, float grow) {
  const float cell = 0.0085f;
  V2 g = q * (1.0f / cell);
  int gx = (int)floorf(g.x), gy = (int)floorf(g.y);
  float best = 0.0f, tint = 0.0f;
  for (int j = -1; j <= 1; j++)
    for (int i = -1; i <= 1; i++) {
      uint32_t h = relief_hash(gx + i, gy + j, 29u);
      uint32_t k = relief_hash(gx + i, gy + j, 31u);
      if (relief_u(k >> 8) > forest) continue;
      float u = relief_u(k);
      float size = (0.30f + 0.70f * u * (1.3f - 0.3f * u)) * grow;
      float tall = 0.021f * size, rad = 0.0038f * (0.75f + 0.5f * size);
      float dx = (g.x - (gx + i + relief_u(h))) * cell, dy = (g.y - (gy + j + relief_u(h >> 16))) * cell;
      float r = sqrtf(dx * dx + dy * dy) / rad;
      if (r >= 1.0f) continue;
      float c = tall * (1.0f - r * (1.25f - 0.25f * r));
      if (c > best) { best = c; tint = 2.0f * relief_u(k >> 16) - 1.0f; }
    }
  return v2(best, tint);
}

// The ground at q for texels of s km: no detail finer than the texels carry.
HD Ground relief_at(V2 q, float s, const V4* tab) {
  Ground g;
  Macro m = macro_direct(q, tab);
  int oct = 3;
  for (float l = 4.5f / 8.0f; l > 2.5f * s && oct < 13; l *= 0.5f) oct++;
  float h0 = terrain_from(q, m, oct, tab, &g.water);
  // the slope the gullies run down: of the ground at 100 m, without its finest detail
  float e = fmaxf(0.10f, s);
  int so = oct < 7 ? oct : 7;
  float hx1 = terrain_from(q + v2(e, 0), m, so, tab), hx0 = terrain_from(q - v2(e, 0), m, so, tab);
  float hz1 = terrain_from(q + v2(0, e), m, so, tab), hz0 = terrain_from(q - v2(0, e), m, so, tab);
  V2 grad = v2(hx1 - hx0, hz1 - hz0) * (0.5f / e);
  // no needles: what stands more than a crest's height over its surroundings is worn down
  float needle = fmaxf(terrain_from(q, m, so, tab) - 0.25f * (hx0 + hx1 + hz0 + hz1) - 0.30f * e, 0.0f);
  float land = smoothstepf(0.0f, 0.06f, h0);
  float cut = 0.0f, flow = 0.0f, fw = 0.0f, lam = 1.9f;
  V2 d = grad;
  // bent and uneven, so ribs do not line up
  V2 qg = q + v2(noise(q * 2.9f, tab), noise(q * 2.9f + v2(31.0f, 7.0f), tab)) * 0.10f + v2(noise(q * 11.0f, tab), noise(q * 11.0f + v2(13.0f, 3.0f), tab)) * 0.022f;
  for (int i = 0; i < 8 && lam > 2.0f * s; i++) {
    float sl = length(d);
    float k = smoothstepf(0.10f, 0.55f, sl) * land;
    // the finest gullies fade in over the levels that can carry them
    k *= smoothstepf(2.0f * s, 4.5f * s, lam) * (1.0f - 0.75f * smoothstepf(0.9f, 1.7f, sl)) * smoothstepf(0.03f, 0.0f, needle);
    if (k > 0.0f) {
      V2 down = d * (1.0f / fmaxf(sl, 1e-4f));
      V2 w = gully_wave(qg * (1.0f / lam) + v2(17.3f * i, 9.1f * i), down);
      float c = 0.5f - 0.5f * w.x;               // 0 on the spur, 1 in the gully
      float cs = sqrtf(c * c * 0.35f + c * 0.65f);  // a sharper spur, a rounder gully
      float amp = (i == 0 ? 0.055f : 0.10f) * lam * k * (0.55f + 0.75f * sat(0.5f + noise(qg * (0.37f / lam), tab)));
      cut += amp * (cs - 0.64f);  // about its mean, so tops the gullies fade out toward do not stand up as stubs
      float t = 0.5f * w.y * 6.2831853f * amp / lam;
      d = d + v2(-down.y, down.x) * (-t);
      flow += c * k * lam;
      fw += lam;
    } else {
      fw += lam;
    }
    lam *= 0.53f;
  }
  g.flow = fw > 0.0f ? sat(1.6f * flow / fw) : 0.0f;
  float h = h0 - cut - 0.9f * needle;
  // rock: broken faces on steep ground. The noise is laid on the face
  // (across it and up it), not on the map, where a cliff would stretch it into smears.
  float dl = length(d), steep = smoothstepf(0.42f, 0.85f, dl) * land;
  g.crag = 0.0f;
  if (steep > 0.0f) {
    float wx = d.x * d.x / (dl * dl);
    wx = smoothstepf(0.3f, 0.7f, wx);
    float c = 0.0f;
    if (wx > 0.0f) c += wx * crag_fine(v2(q.y, 0.8f * h + 0.35f * q.x), 0.16f, 9, s, tab);
    if (wx < 1.0f) c += (1.0f - wx) * crag_fine(v2(q.x, 0.8f * h + 0.35f * q.y), 0.16f, 9, s, tab);
    g.crag = c * steep;
    h += steep * 0.045f * c;
  }
  h += 0.0016f * land * crag_fine(q, 0.014f, 6, s, tab);  // tussocks, scrub and stones
  g.h = h;
  g.up = 1.0f / sqrtf(1.0f + dot(d, d));
  g.forest = forest_at(q, h, g.up, g.flow, tab);
  if (h < g.water + 0.002f) g.forest = 0.0f;
  g.canopy = 0.0f;
  g.tint = 0.0f;
  if (g.forest > 0.01f) {
    float dens = g.forest * (0.55f + 0.55f * sat(0.62f + 1.1f * noise(q * 26.0f, tab)));  // clearings
    float fine = smoothstepf(0.0065f, 0.003f, s);  // texels that can carry a crown
    // farther out the crowns are a rough layer of their mean height
    float rough = 0.0065f * g.forest * (1.0f + 0.8f * noise(q * 95.0f, tab) * smoothstepf(0.02f, 0.006f, s));
    V2 t = fine > 0.0f ? trees_at(q, dens, 0.72f + 0.28f * sat(0.5f + 1.2f * noise(q * 9.0f, tab))) : v2(0.0f, 0.0f);
    g.canopy = mixf(rough, t.x, fine);
    g.tint = t.y * fine;
  }
  return g;
}

struct Surface {
  V3 albedo;    // of what grows or lies on it
  float rock;   // how light the rock under that is, 1 its usual tone
  float green;  // above 0 it is covered, below it is bare rock
  float snow;   // the snow line (km) below which it is bare
};

// The material of ground g at q.
HD Surface relief_surface(V2 q, const Ground& g, float s, const V4* tab) {
  float h = g.h, up = g.up;
  float v = fbm(q * 2.3f + v2(3.1f, 1.7f), 3, tab);
  float w = noise(q * 7.0f, tab);
  float fd = fbm_fine(q, 0.35f, 9, s, tab), fe = fbm_fine(q + v2(3.1f, 5.7f), 0.012f, 5, s, tab);
  // rock: warm low down, grey high up, faintly banded; dark and wet along gullies
  float bed = noise(v2(h * 38.0f + 1.5f * v, 0.5f * w), tab);
  float rock = (1.0f + 0.18f * bed + 0.55f * fd + 0.4f * fe + 0.9f * g.crag) * (1.0f - 0.35f * g.flow);
  float scree = 1.27f * (1.0f + 0.35f * fd + 0.6f * fe);
  rock = mixf(rock, scree, smoothstepf(0.62f, 0.74f, up) * (0.35f + 0.65f * g.flow) * 0.8f);
  // vegetation: dry grass on spurs, lush in gullies, heath toward the snow
  V3 grass = mix(v3(0.150f, 0.138f, 0.070f), v3(0.068f, 0.094f, 0.036f), sat(0.42f + 0.8f * v + 0.7f * g.flow));
  V3 heath = v3(0.165f, 0.115f, 0.060f);
  V3 veg = mix(grass, v3(0.128f, 0.134f, 0.064f), smoothstepf(0.6f, 1.2f, h + 0.2f * v) * (1.0f - 0.6f * g.flow));
  veg = mix(veg, heath, smoothstepf(0.05f, 0.40f, v + 0.35f * w - 0.25f * g.flow) * smoothstepf(0.6f, 1.2f, h) * 0.8f);
  veg = veg * (1.0f + 0.55f * fd + 0.7f * fe);
  float score = up - 0.795f + 0.06f * w + 0.26f * fd + 0.05f * g.flow - 0.35f * g.crag - 0.6f * smoothstepf(1.5f, 2.0f, h + 0.35f * v - 0.15f * g.flow);
  Surface m;
  m.albedo = veg;
  float sand = smoothstepf(0.0045f, 0.0015f, h - g.water + 0.002f * w + 0.003f * fd) * smoothstepf(0.8f, 0.93f, up);
  m.albedo = mix(m.albedo, v3(0.30f, 0.265f, 0.205f) * (1.0f + 0.4f * fe), sand);
  // trees: dark conifers, some lighter; the ground between crowns is in their shade already
  float crown = g.forest > 0.01f ? mixf(g.forest, smoothstepf(0.0008f, 0.003f, g.canopy), smoothstepf(0.0065f, 0.003f, s)) : 0.0f;
  V3 leaf = mix(v3(0.040f, 0.064f, 0.026f), v3(0.086f, 0.104f, 0.038f), sat(0.45f + 0.45f * g.tint + 0.5f * v));
  m.albedo = mix(m.albedo, leaf * (1.0f + 0.5f * fd), crown);
  m.rock = fmaxf(rock, 0.05f);
  m.green = fmaxf(fminf(score, 0.4f), -0.4f) + 0.5f * fmaxf(sand, crown);
  // snow lies in gullies first, and does not hold on faces
  m.snow = h + 0.4f * v + 0.45f * (up - 0.7f) + 0.35f * (g.flow - 0.4f) + 0.45f * fd - 1.6f * (1.0f - smoothstepf(0.58f, 0.72f, up + 0.05f * w + 0.22f * fd - 0.5f * g.crag)) - 0.25f * crown;
  m.albedo = v3(fmaxf(m.albedo.x, 0.01f), fmaxf(m.albedo.y, 0.01f), fmaxf(m.albedo.z, 0.008f));
  return m;
}
