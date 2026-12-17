// The clouds: their shape, the volume it is read from, and the march through them.
//
// Compiled by nvcc in render.cu and by g++ in the host tests, which draw views with it
// (tests/test_host.cpp). The includer defines, before including it: `cP` (FrameParams),
// `cG.noise` and `cloud_tex(q)` (the volume at q, wrapping, trilinear), and after it the two
// lights declared below.
#pragma once
#include "params.h"
#include "world.h"

#define CLOUD_N 128
#define CLOUD_BASE 2.7f

__device__ __noinline__ V3 sky_lookup(V3 d);       // the sky's light from direction d
__device__ __forceinline__ V3 sun_at(V3 p);        // the sun's light reaching p, before shadows

__device__ __forceinline__ float phase_hg(float c, float g) {
  float k = 1.0f + g * g - 2.0f * g * c;
  return (1.0f - g * g) / (4.0f * PI_F * k * sqrtf(k));
}

// Unit "up" at p (radial direction from the planet centre).
__device__ __forceinline__ V3 up_at(V3 p) { return normalize(v3(p.x, p.y + PLANET_R, p.z)); }

// Distance along d from o to the sphere of altitude hs (largest root), or -1.
__device__ float sphere_far(V3 o, V3 d, float hs) {
  V3 oc = v3(o.x, o.y + PLANET_R, o.z);
  float b = dot(oc, d);
  float ho = alt_flat(o);
  float c = (ho - hs) * (2.0f * PLANET_R + ho + hs);
  float disc = b * b - c;
  if (disc < 0.0f) return -1.0f;
  return -b + sqrtf(disc);
}
// Nearest positive root, or -1.
__device__ float sphere_near(V3 o, V3 d, float hs) {
  V3 oc = v3(o.x, o.y + PLANET_R, o.z);
  float b = dot(oc, d);
  float ho = alt_flat(o);
  float c = (ho - hs) * (2.0f * PLANET_R + ho + hs);
  float disc = b * b - c;
  if (disc < 0.0f) return -1.0f;
  float s = sqrtf(disc);
  float t0 = -b - s, t1 = -b + s;
  if (t0 > 0.0f) return t0;
  if (t1 > 0.0f) return t1;
  return -1.0f;
}

// ---------------------------------------------------------------- shape

// 0 for fair-weather cumulus (tops at 5.6 km) .. 1 for towering cumulus (9.6 km).
__device__ __forceinline__ float cloud_towers() { return (cP.cloud_top - 5.6f) * 0.25f; }

// Towering weather: how much a column at coverage cov towers (0..1). The
// cells where coverage is strongest grow into towers; the rest stay
// fair-weather cumulus.
__device__ __forceinline__ float cloud_tw(float cov) { return cloud_towers() * smoothstepf(0.35f, 0.75f, cov); }
// The height at which the volume is read: the layer's own height for
// fair-weather cumulus, stretched in a tower so its cells rise with it
// instead of stacking into separate tiers.
__device__ __forceinline__ float cloud_vh(float h, float tw) { return CLOUD_BASE + (h - CLOUD_BASE) / (1.0f + 0.7f * tw); }

// Coverage (where clouds form, fixed to the ground) at wp, and a warp for the
// volume lookup from the same noise's second octave (its value and slope): the volume
// tiles every CLOUD_TILE_KM, which reads as a lattice of identical puffs from
// high up, so its lookup is shifted by a field that changes over ~20 km.
__device__ __forceinline__ float cloud_cov(V2 wp, V2* warp) {
  V2 p = wp + v2(31.7f, 4.1f);
  V3 n1 = noised(p, cG.noise), n2 = noised(oct_step(p), cG.noise);
  *warp = v2(0.45f * n2.x, 0.11f * (n2.y - n2.z));
  float cov = (0.5f * n1.x + 0.25f * n2.x) * 0.5f + 0.5f;  // fbm(p, 2) * 0.5 + 0.5
  // the weather's cover moves the threshold: 0.5 is the default sky, 0 leaves
  // only the strongest cells, 1 nearly closes the gaps
  float lo = 0.27f + 0.5f * (0.5f - cP.cloud_cover);
  return smoothstepf(lo, lo + 0.37f, cov) * 0.97f;
}

// The cloud body: two octaves of the volume, the second rotated and scaled by
// a non-integer factor so the two do not repeat together.
__device__ __forceinline__ float cloud_base(V3 p, float h, V2 w, V3* qo) {
  V3 q = v3((p.x + cP.wind.x) * (1.0f / CLOUD_TILE_KM) + w.x, h * (1.0f / 6.0f),
            (p.z + cP.wind.y) * (1.0f / CLOUD_TILE_KM) + w.y);
  *qo = q;
  V3 r = v3(0.8f * q.x - 0.6f * q.z, q.y * 2.0f, 0.6f * q.x + 0.8f * q.z);
  return 0.7f * cloud_tex(q) + 0.3f * cloud_tex(v3(r.x * 2.71f + 0.17f, r.y, r.z * 2.71f + 0.41f));
}

// Test for the coarse march: false only where cloud_density is zero (it skips
// the height profile and the detail erosion, which only remove density).
__device__ __noinline__ bool cloud_maybe(V3 p) {
  float h = alt_flat(p);
  float h01 = (h - CLOUD_BASE) * (1.0f / (cP.cloud_top - CLOUD_BASE));
  if (h01 <= 0.0f || h01 >= 1.0f) return false;
  V2 w;
  float cov = cloud_cov(v2(p.x, p.z) * (1.0f / 42.0f), &w);
  if (cov <= 0.01f) return false;
  V3 q;
  return cloud_base(p, cloud_vh(h, cloud_tw(cov)), w, &q) > 1.0f - cov;
}

__device__ __noinline__ float cloud_density(V3 p, bool detail) {
  float h = alt_flat(p);
  float h01 = (h - CLOUD_BASE) * (1.0f / (cP.cloud_top - CLOUD_BASE));
  if (h01 <= 0.0f || h01 >= 1.0f) return 0.0f;
  V2 w;
  float cov = cloud_cov(v2(p.x, p.z) * (1.0f / 42.0f), &w);  // where clouds form; fixed to the ground
  if (cov <= 0.01f) return 0.0f;
  // two octaves of the volume for the body: cells of ~3.5 and ~1.3 km
  V3 q;
  float tw = cloud_tw(cov);
  float base = cloud_base(p, cloud_vh(h, tw), w, &q);
  // coverage picks where the volume is cloud; the height profile then gives
  // flat bases and lets denser cores rise higher, so tops round into towers
  // instead of every cloud being cut into a lens by one height threshold
  float d0 = (base - (1.0f - cov)) / fmaxf(cov, 1e-3f);
  if (d0 <= 0.0f) return 0.0f;
  // (hs: height as a fraction of the fair-weather layer's depth; a tower
  // stretches the profile up to 2.4 times, to the towering layer's top)
  float hs = (h - CLOUD_BASE) * (1.0f / (5.6f - CLOUD_BASE)) / (1.0f + 1.4f * tw);
  float d = d0 * smoothstepf(0.0f, 0.15f, h - CLOUD_BASE) * smoothstepf(1.0f, 0.55f, hs + 0.6f * (1.0f - sat(d0 * 1.6f)));
  if (d <= 0.0f) return 0.0f;
  if (detail) {
    // erode the edges with finer noise: billows at the top, wisps below
    V3 q2 = v3(q.x * 9.0f + 0.31f, q.y * 7.0f, q.z * 9.0f + 0.57f);
    V3 q3 = v3(q.x * 31.0f + 0.71f, q.y * 23.0f, q.z * 31.0f + 0.13f);
    float det = 0.65f * cloud_tex(q2) + 0.35f * cloud_tex(q3);
    float e = 0.65f * mixf(1.0f - det, det, sat(hs * 2.5f)) * (1.0f - 0.35f * sat(d));
    d = (d - e) / (1.0f - e);
    if (d <= 0.0f) return 0.0f;
  }
  // The remap above rises slowly where coverage is high: a deep region of thin
  // cloud, which seen from inside or near the layer read as a uniform fog
  // bank (it took kilometres of 30 m steps to become opaque). Density
  // saturates at a quarter of it, so cloud bodies get surfaces and shading,
  // and the square keeps a soft fringe where the eroded edge thins out (a
  // linear ramp made every lump a hard surface lit in flat patches).
  float x = sat(d * 4.0f);
  return x * x * 60.0f;  // extinction per km
}

// Optical depth from p toward the sun through the cloud layer.
__device__ float cloud_light_od(V3 p, int n) {
  const float steps[6] = {0.08f, 0.18f, 0.4f, 0.8f, 1.2f, 1.2f};
  float od = 0.0f, s = 0.0f;
  for (int k = 0; k < n; k++) {
    float ds = steps[k];
    s += ds;
    od += cloud_density(p + cP.sun_dir * (s - 0.5f * ds), k < 2) * ds;
  }
  return od;
}

// ---------------------------------------------------------------- march

struct CloudOut {
  V3 L;
  float T;
  float depth;  // transmittance-weighted distance
};

// March the cloud layer along o + d*s, s in [0, tmax].
// Several orders of scattering of sunlight that crossed optical depth od to
// reach a point, each softer and less directional (c: cosine between the view
// ray and the sun). Clouds and the skywriting smoke share it. Each order is
// a dual-lobe Henyey-Greenstein phase (a strong forward lobe for the silver
// lining, a weak back lobe), and the later orders reach deeper (b), so the
// inside of a cloud keeps a gradient of light instead of one flat shade
// wherever the sun's path is opaque.
#define CLOUD_ORDERS 4
// The phase of each order for cosine c, weighted by its share (constant
// along a ray, so a march takes it once).
__device__ __forceinline__ void cloud_phases(float c, float* ph) {
  float a = 1.0f, g = 1.0f;
  for (int o2 = 0; o2 < CLOUD_ORDERS; o2++) {
    ph[o2] = a * mixf(phase_hg(c, 0.85f * g), phase_hg(c, -0.25f * g), 0.35f);
    a *= 0.5f; g *= 0.5f;
  }
}
__device__ __forceinline__ float cloud_scatter_ph(const float* ph, float od) {
  float S = 0.0f, b = 1.0f;
  for (int o2 = 0; o2 < CLOUD_ORDERS; o2++) {
    S += __expf(-od * b) * ph[o2];
    b *= 0.35f;
  }
  return S;
}
__device__ __forceinline__ float cloud_scatter(float c, float od) {
  float ph[CLOUD_ORDERS];
  cloud_phases(c, ph);
  return cloud_scatter_ph(ph, od);
}

// Optical depth from p up through the cloud above it: how much of the sky's
// light reaches p. It darkens the underside of every lump against its top.
__device__ __forceinline__ float cloud_up_od(V3 p) {
  V3 u = up_at(p);
  return cloud_density(p + u * 0.12f, false) * 0.2f + cloud_density(p + u * 0.45f, false) * 0.5f;
}

// How the march moves along a ray: coarse steps while cloud_maybe says there is no cloud, and
// fine steps from one coarse step before the place where it says there may be.
struct CloudWalk {
  float s;       // where the next sample is taken
  float start;   // the march starts here
  float walked;  // sampled finely up to here; far below `start` while nothing was
  float coarse;  // the coarse step
  bool fine;
  int empty;     // fine samples without cloud, in a row
};

HD CloudWalk cloud_walk(float start, float coarse, float jitter) {
  return {start + jitter * coarse, start, -1e30f, coarse, false, 0};
}

HD void walk_coarse(CloudWalk& w) { w.s += w.coarse; }

// There may be cloud at `s`: back up one coarse step and walk in finely, from a jittered
// start (where the back-up stops at `start`, every pixel would start at the same distance and
// the flat bases would show the steps). What was walked finely already is not walked again:
// cloud_maybe is true over kilometres that hold no cloud, and a ray that covered those twice
// used up its fine steps before it reached the cloud behind them. A ray just above the
// horizon crosses 45 km of the layer in long coarse steps and one just below it a few km in
// short ones, so the clouds there were cut off at the horizon.
HD void walk_in(CloudWalk& w, float jitter) {
  float back = w.s - w.coarse;
  if (back < w.walked) w.s = w.walked;
  else w.s = fmaxf(w.start, back) + jitter * clampf(0.02f * w.s, 0.06f, 0.8f);
  w.fine = true;
  w.empty = 0;
}

// A fine step of `ds` past a sample that was in cloud or not; after five in a row that were
// not, coarse steps again.
HD void walk_fine(CloudWalk& w, float ds, bool cloud) {
  w.empty = cloud ? 0 : w.empty + 1;
  if (w.empty > 4) w.fine = false;
  w.s += ds;
  w.walked = w.s;
}

__device__ __noinline__ CloudOut march_clouds(V3 o, V3 d, float tmax, int N, float jitter, bool cheap) {
  CloudOut out{v3(0.0f), 1.0f, 0.0f};
  float ho = alt_flat(o);
  float ta, tb;
  if (ho < CLOUD_BASE) {
    ta = sphere_near(o, d, CLOUD_BASE);
    if (ta < 0.0f) return out;
    tb = sphere_near(o, d, cP.cloud_top);
  } else if (ho > cP.cloud_top) {
    ta = sphere_near(o, d, cP.cloud_top);
    if (ta < 0.0f) return out;
    float tbase = sphere_near(o, d, CLOUD_BASE);
    tb = tbase > 0.0f ? tbase : sphere_far(o, d, cP.cloud_top);
  } else {
    ta = 0.0f;
    float t1 = sphere_near(o, d, cP.cloud_top), t2 = sphere_near(o, d, CLOUD_BASE);
    tb = (t2 > 0.0f && (t1 < 0.0f || t2 < t1)) ? t2 : t1;
  }
  if (tb < 0.0f) tb = ta + 30.0f;
  tb = fminf(tb, tmax);
  tb = fminf(tb, ta + 45.0f);
  float fade_start = 70.0f + 1.5f * fmaxf(ho - cP.cloud_top, 0.0f);  // seen from high up, clouds are far but not grazing
  if (ta >= tb || ta > 160.0f + 2.0f * fmaxf(ho, 0.0f)) return out;
  // Two step sizes: coarse through empty air (the shape only), fine inside
  // clouds, 2% of the distance (120 to 800 m), so the
  // eroded edges are sampled at their own scale at any distance. A uniform
  // step over the whole segment (up to 1 km) averaged the edge detail away,
  // which made distant clouds smooth gray lenses.
  float seg = tb - ta;
  float ds_c = fmaxf(seg / N, 0.15f);
  float c = dot(d, cP.sun_dir);
  V3 amb_top = sky_lookup(v3(0, 1, 0)) * 1.1f;
  V3 amb_bot = sky_lookup(normalize(v3(0.3f, 0.15f, 0.2f))) * 0.5f;
  float wsum = 0.0f, dsum = 0.0f;
  CloudWalk w = cloud_walk(ta, ds_c, jitter);
  int lit_age = 0;
  float od = 0.0f, odu = 0.0f;
  float ph[CLOUD_ORDERS];
  cloud_phases(c, ph);
  const float tstep = 1.0f + 0.6f * cloud_towers();
  const int max_fine = cheap ? 40 : 64;  // fine steps; coarse steps are bounded by the segment
  int nfine = 0;
  for (int k = 0; k < N + max_fine + 2 && w.s < tb && nfine < max_fine; k++) {
    const float s = w.s;
    V3 p = o + d * s;
    if (!w.fine) {
      if (cloud_maybe(p)) walk_in(w, jitter);
      else walk_coarse(w);
      continue;
    }
    float ds = cheap ? fmaxf(0.06f, 0.012f * s) : cP.hq ? clampf(0.015f * s, 0.12f, 0.6f) : clampf(0.02f * s, 0.12f, 0.8f);
    ds *= tstep;  // towers: a deeper layer, crossed in longer steps
    nfine++;
    float sig = cloud_density(p, !cheap && out.T > 0.15f);
    if (s > fade_start) sig *= __expf(-(s - fade_start) * (1.0f / 40.0f));
    walk_fine(w, ds, sig > 0.0f);
    if (sig <= 0.0f) continue;
    // the light march is the expensive part; inside a cloud it changes
    // slowly, so take it on every fourth fine step
    if (lit_age++ % (cP.hq ? 2 : 4) == 0) {
      od = cloud_light_od(p, cP.hq ? 5 : 4);
      odu = cloud_up_od(p);
    }
    // several orders of scattering, each softer and less directional
    float S = cloud_scatter_ph(ph, od);
    // "powder": the rim of a lump with no cloud between it and the sun lacks
    // the light scattered out of the cloud behind it, so lumps facing the sun
    // get darker outlines; looking toward the sun the silver lining wins
    float powder = 1.0f - 0.5f * __expf(-2.0f * od) * sat(0.8f - 0.8f * c);
    // sky light from above, through the cloud over this point, plus the
    // horizon and the ground below
    V3 amb = amb_top * (0.12f + 0.88f * __expf(-0.08f * odu)) + amb_bot * 0.35f;
    V3 Lin = sun_at(p) * (S * 4.0f * PI_F * 0.55f * powder) + amb;
    float st = __expf(-sig * ds);
    V3 Sint = Lin * (1.0f - st);
    out.L += Sint * out.T;
    wsum += out.T * (1.0f - st);
    dsum += out.T * (1.0f - st) * s;
    out.T *= st;
    // nearly opaque: the rest of the cloud adds what this step's light would,
    // and the march ends (cheaper than walking on to T < 0.03)
    if (out.T < (cP.hq ? 0.01f : 0.1f)) {
      out.L += Lin * out.T;
      wsum += out.T;
      dsum += out.T * s;
      out.T = 0.0f;
      break;
    }
  }
  out.depth = wsum > 0.0f ? dsum / wsum : ta;
  return out;
}

// ---------------------------------------------------------------- volume

__device__ float vhash3(int x, int y, int z, int period, uint32_t seed) {
  x = ((x % period) + period) % period;
  y = ((y % period) + period) % period;
  z = ((z % period) + period) % period;
  return u01(hash4((uint32_t)x, (uint32_t)y, (uint32_t)z, seed));
}
__device__ float vnoise3(V3 p, int period, uint32_t seed) {
  int ix = (int)floorf(p.x), iy = (int)floorf(p.y), iz = (int)floorf(p.z);
  float fx = p.x - ix, fy = p.y - iy, fz = p.z - iz;
  fx = fx * fx * (3 - 2 * fx); fy = fy * fy * (3 - 2 * fy); fz = fz * fz * (3 - 2 * fz);
  float a = 0;
  float c[8];
  for (int k = 0; k < 8; k++) c[k] = vhash3(ix + (k & 1), iy + ((k >> 1) & 1), iz + (k >> 2), period, seed);
  float x00 = mixf(c[0], c[1], fx), x10 = mixf(c[2], c[3], fx), x01 = mixf(c[4], c[5], fx), x11 = mixf(c[6], c[7], fx);
  a = mixf(mixf(x00, x10, fy), mixf(x01, x11, fy), fz);
  return a;
}
__device__ float worley3(V3 p, int period, uint32_t seed) {
  int ix = (int)floorf(p.x), iy = (int)floorf(p.y), iz = (int)floorf(p.z);
  float best = 1e9f;
  for (int dz = -1; dz <= 1; dz++)
    for (int dy = -1; dy <= 1; dy++)
      for (int dx = -1; dx <= 1; dx++) {
        int cx = ix + dx, cy = iy + dy, cz = iz + dz;
        V3 f = v3(vhash3(cx, cy, cz, period, seed), vhash3(cx, cy, cz, period, seed + 1), vhash3(cx, cy, cz, period, seed + 2));
        V3 d = v3(cx + f.x, cy + f.y, cz + f.z) - p;
        best = fminf(best, dot(d, d));
      }
  return sqrtf(best);
}

// The volume's value at one voxel.
__device__ float cloud_voxel(int x, int y, int z) {
  V3 p = v3((x + 0.5f) / CLOUD_N, (y + 0.5f) / CLOUD_N, (z + 0.5f) / CLOUD_N);
  // tileable value-noise fbm and inverted Worley at several frequencies
  float perlin = 0, amp = 0.5f, tot = 0;
  for (int o = 0; o < 5; o++) {
    int f = 4 << o;
    perlin += amp * vnoise3(p * (float)f, f, 11u + o);
    tot += amp;
    amp *= 0.5f;
  }
  perlin /= tot;
  float w1 = 1.0f - worley3(p * 4.0f, 4, 101u), w2 = 1.0f - worley3(p * 8.0f, 8, 202u), w3 = 1.0f - worley3(p * 16.0f, 16, 303u);
  float wf = w1 * 0.625f + w2 * 0.25f + w3 * 0.125f;
  // Perlin-Worley: billowy cells with soft noise between
  float pw = sat((perlin - (1.0f - wf)) / fmaxf(wf, 1e-3f));
  return sat(0.55f * wf + 0.6f * pw - 0.08f);
}
