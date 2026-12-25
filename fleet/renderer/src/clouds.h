// The clouds: their shape, the volume it is read from, and the march through them.
//
// Compiled by nvcc in render.cu and by g++ in the host tests, which draw views with it
// (tests/test_host.cpp). The includer defines, before including it: `cP` (FrameParams),
// `cG.noise`, `cloud_tex(q)` and `cloud_detail_tex(q)` (the volumes at q, wrapping, trilinear) and
// `cloud_map_tex(u, v)` (the map of cells, wrapping, bilinear), and after it the two lights
// declared below.
#pragma once
#include "params.h"
#include "world.h"

#define CLOUD_N 128           // voxels across each volume
#define CLOUD_VOL_KM 7.0f     // the billows' volume repeats every this many km
#define CLOUD_DET_KM 1.75f    // the detail volume
#define CLOUD_MAP_N 1024      // texels across the map of cells (CLOUD_TILE_KM)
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
//
// A cloud is a dome standing on the cloud base: a cell of the map (cloud_map_texel) whose
// strength exceeds what the coverage asks for, wider and taller the more it exceeds it. The
// domes' distance (km, positive inside, cloud_env) is pushed out and in by billows from two
// volumes, from 900 m down to 50 m across, which leaves the bulges and creases of a cumulus on
// top and a flat base below. Working in a distance lets the march cross empty air in steps as
// long as the distance to the next cloud.

#define CLOUD_BILLOW 0.75f   // km: how far the volume moves the surface, from crease to crown
#define CLOUD_DETAIL 0.20f   // the same for the detail volume
#define CLOUD_FINE 0.040f    // and for the detail volume read again, finer, near the eye
#define CLOUD_FINE_FREQ 4.6875f  // how much finer: whole repeats of it cross the map, where the wind starts over
#define CLOUD_SIGMA 60.0f    // extinction inside a cloud, per km

// 0 for fair-weather cumulus (tops at 5.6 km) .. 1 for towering cumulus (9.6 km).
__device__ __forceinline__ float cloud_towers() { return (cP.cloud_top - 5.6f) * 0.25f; }

// Towering weather: how much a column at coverage cov towers (0..1). The
// cells where coverage is strongest grow into towers; the rest stay
// fair-weather cumulus.
__device__ __forceinline__ float cloud_tw(float cov) { return cloud_towers() * smoothstepf(0.35f, 0.75f, cov); }

// Coverage (where clouds form, fixed to the ground) at p. It changes over ~20 km.
__device__ __forceinline__ float cloud_cov(V3 p3) {
  V2 p = v2(p3.x, p3.z) * (1.0f / 42.0f) + v2(31.7f, 4.1f);
  float cov = (0.5f * noise(p, cG.noise) + 0.25f * noise(oct_step(p), cG.noise)) * 0.5f + 0.5f;  // fbm(p, 2) * 0.5 + 0.5
  // the weather's cover moves the threshold: 0.5 is the default sky, 0 leaves
  // only the strongest cells, 1 nearly closes the gaps
  float lo = 0.27f + 0.5f * (0.5f - cP.cloud_cover);
  return smoothstepf(lo, lo + 0.37f, cov) * 0.97f;
}

// The domes at one point.
struct CloudEnv {
  float d;      // km inside the dome (negative outside)
  float up;     // km from the point up to the dome's top
  float scale;  // how much of the billows' reach a dome of this size takes (0..1)
  float out;    // the same outward: none past a dome's foot, where bumps would float as lone balls
};
__device__ __forceinline__ CloudEnv cloud_env(V3 p, float h, float cov) {
  V4 m = cloud_map_tex((p.x + cP.wind.x) * (1.0f / CLOUD_TILE_KM), (p.z + cP.wind.y) * (1.0f / CLOUD_TILE_KM));
  float tw = cloud_tw(cov);
  float e = m.x - (1.0f - cov);
  tw *= smoothstepf(0.7f, 2.0f, m.y);  // the wide cells tower
  float R = m.y * (1.0f + 0.2f * tw);
  // the dome's height for its width, and never past the top of the layer
  float A = fminf(R * m.z * (1.0f + 1.3f * tw), cP.cloud_top - CLOUD_BASE - 0.45f);
  float y = fmaxf(h - CLOUD_BASE, 0.0f) / A;
  float q = e - y * y;
  CloudEnv c;
  c.d = R * (q > 0.0f ? 0.707f * q : 0.707f - sqrtf(0.5f - q));
  c.up = A * sqrtf(fmaxf(e, 0.0f)) - (h - CLOUD_BASE);
  c.scale = fminf(R * 0.75f, 1.0f);
  c.out = c.scale * smoothstepf(-0.06f, 0.22f, e);
  return c;
}

// The billows' reach outward, which bounds how far outside a dome its cloud can be.
__device__ __forceinline__ float cloud_reach(const CloudEnv& c) { return 0.4f * CLOUD_BILLOW * c.out; }

// The dome with the billows on it: km inside the cloud.
__device__ __forceinline__ float cloud_body(V3 p, float h, const CloudEnv& c) {
  V3 q = v3((p.x + cP.wind.x) * (1.0f / CLOUD_VOL_KM), h * (1.0f / CLOUD_VOL_KM), (p.z + cP.wind.y) * (1.0f / CLOUD_VOL_KM));
  float t = cloud_tex(q) - 0.6f;
  float d = c.d + t * CLOUD_BILLOW * (t > 0.0f ? c.out : 0.65f * c.scale);
  // the flat base, with a little of the billows left in it
  return fminf(d, (h - CLOUD_BASE) * 0.8f + 0.25f * (d - c.d));
}

// The detail volume on top of that; `fine` adds it once more at CLOUD_FINE_FREQ times the frequency.
__device__ __forceinline__ float cloud_eroded(V3 p, float h, float d, float scale, bool fine) {
  V3 q = v3((p.x + cP.wind.x) * (1.0f / CLOUD_DET_KM), h * (1.0f / CLOUD_DET_KM), (p.z + cP.wind.y) * (1.0f / CLOUD_DET_KM));
  float t = cloud_detail_tex(q);
  // billows on top, their inverse (torn, wispy) at the base
  float top = sat((h - CLOUD_BASE) * 3.0f);
  float e = mixf(0.58f - t, t - 0.58f, top) * CLOUD_DETAIL;
  if (fine) e += (cloud_detail_tex(v3(q.x * CLOUD_FINE_FREQ + 0.31f, q.y * CLOUD_FINE_FREQ, q.z * CLOUD_FINE_FREQ + 0.57f)) - 0.58f) * CLOUD_FINE;
  return d + e * (0.4f + 0.6f * scale);
}

// Extinction (per km) d km inside the cloud: it reaches its full value over 55 m at the crisp
// tops and over 125 m at the base, which thins out before it ends.
__device__ __forceinline__ float cloud_sigma(float d, float h) {
  float x = sat(d * mixf(8.0f, 18.0f, sat((h - CLOUD_BASE) * 2.5f)));
  return x * x * CLOUD_SIGMA;
}

// Extinction at p. Without `detail`, the body alone.
__device__ __noinline__ float cloud_density(V3 p, bool detail) {
  float h = alt_flat(p);
  if (h <= CLOUD_BASE || h >= cP.cloud_top) return 0.0f;
  float cov = cloud_cov(p);
  if (cov <= 0.01f) return 0.0f;
  CloudEnv c = cloud_env(p, h, cov);
  if (c.d < -cloud_reach(c) - (detail ? CLOUD_DETAIL : 0.0f)) return 0.0f;
  float d = cloud_body(p, h, c);
  if (detail) d = cloud_eroded(p, h, d, c.scale, true);
  return d > 0.0f ? cloud_sigma(d, h) : 0.0f;
}

// Optical depth from p toward the sun through the cloud layer, for a point of coverage cov. The
// near samples see the billows, whose creases the light does not reach; the far ones only the
// domes. `u` (0..1) moves each sample within its stretch, so the shadow of a lump has a soft edge
// and not one contour per sample.
__device__ __forceinline__ float cloud_light_od(V3 p, float cov, int n, float u) {
  const float steps[5] = {0.06f, 0.14f, 0.3f, 0.7f, 1.4f};
  float od = 0.0f, s = 0.0f;
  for (int k = 0; k < n; k++) {
    float ds = steps[k];
    V3 q = p + cP.sun_dir * (s + u * ds);
    s += ds;
    u += 0.618f;
    if (u >= 1.0f) u -= 1.0f;
    float h = alt_flat(q);
    if (h >= cP.cloud_top) break;
    if (h <= CLOUD_BASE) continue;
    CloudEnv c = cloud_env(q, h, cov);
    float d = c.d;
    if (k < 3) {
      if (d < -cloud_reach(c) - 0.5f * ds) continue;
      d = cloud_body(q, h, c);
      if (k == 0) d = cloud_eroded(q, h, d, c.scale, false);
    }
    // a sample stands for the ds around it: how much of it lies inside
    od += sat(d / ds + 0.5f) * ds;
  }
  return od * (0.5f * CLOUD_SIGMA);  // half: what scatters forward goes on toward the point
}

// ---------------------------------------------------------------- march

// The high ice cloud: a thin sheet at 9.5 km, streaked along the wind, seen from below or above
// as one crossing. Returns its light, and in *T what it lets through.
#define CIRRUS_KM 9.5f
__device__ __noinline__ V3 cirrus(V3 o, V3 d, float* T) {
  *T = 1.0f;
  float t = sphere_near(o, d, CIRRUS_KM);
  if (t < 0.0f || t > 260.0f) return v3(0.0f);
  V3 p = o + d * t;
  float u = (p.x + cP.wind.x) * (1.0f / CLOUD_TILE_KM), v = (p.z + cP.wind.y) * (1.0f / CLOUD_TILE_KM);
  // where there is any, over tens of km, and the streaks at two scales
  float where = noise(v2(p.x, p.z) * (1.0f / 55.0f) + v2(7.3f, 51.9f), cG.noise) * 0.5f + 0.5f;
  where = smoothstepf(0.35f, 0.85f, where + 0.3f * (cP.cloud_cover - 0.5f));
  if (where <= 0.0f) return v3(0.0f);
  float streak = cloud_map_tex(u, v).w * (0.45f + 0.55f * cloud_map_tex(u * 3.0f + 0.37f, v * 3.0f + 0.11f).w);
  float od = 0.55f * where * streak;
  // a longer path through it toward the horizon, and gone in the haze at the end
  od *= fminf(1.0f / fmaxf(fabsf(dot(d, up_at(p))), 0.12f), 4.0f) * smoothstepf(260.0f, 90.0f, t);
  if (od < 1e-3f) return v3(0.0f);
  float c = dot(d, cP.sun_dir);
  float ph = mixf(phase_hg(c, 0.75f), phase_hg(c, 0.0f), 0.55f);
  *T = __expf(-od);
  // (the last sun to reach it from below the horizon is a deep red that would outshine the dusk)
  V3 L = sun_at(p) * (ph * 4.0f * PI_F * 0.2f * smoothstepf(-0.06f, 0.04f, cP.sun_dir.y)) + (sky_lookup(v3(0, 1, 0)) + sky_lookup(d)) * 0.35f;
  return L * ((1.0f - *T) * smoothstepf(260.0f, 60.0f, t));
}

struct CloudOut {
  V3 L;
  float T;
  float depth;  // transmittance-weighted distance
};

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

// The segment of the ray o + d*s inside the cloud layer, up to tmax and 45 km of it.
__device__ __forceinline__ bool cloud_segment(V3 o, V3 d, float tmax, float ho, float* a, float* b) {
  float ta, tb;
  if (ho < CLOUD_BASE) {
    ta = sphere_near(o, d, CLOUD_BASE);
    if (ta < 0.0f) return false;
    tb = sphere_near(o, d, cP.cloud_top);
  } else if (ho > cP.cloud_top) {
    ta = sphere_near(o, d, cP.cloud_top);
    if (ta < 0.0f) return false;
    float tbase = sphere_near(o, d, CLOUD_BASE);
    tb = tbase > 0.0f ? tbase : sphere_far(o, d, cP.cloud_top);
  } else {
    ta = 0.0f;
    float t1 = sphere_near(o, d, cP.cloud_top), t2 = sphere_near(o, d, CLOUD_BASE);
    tb = (t2 > 0.0f && (t1 < 0.0f || t2 < t1)) ? t2 : t1;
  }
  if (tb < 0.0f) tb = ta + 30.0f;
  *a = ta;
  *b = fminf(fminf(tb, tmax), ta + 45.0f);
  return ta < *b && ta <= 160.0f + 2.0f * fmaxf(ho, 0.0f);
}

// March the cloud layer along o + d*s, s in [0, tmax], in at most N steps. Outside the clouds a
// step is as long as the distance to the nearest one, so the steps gather at the surfaces;
// `cheap` (reflections) leaves out the detail volume and takes longer steps.
__device__ __noinline__ CloudOut march_clouds(V3 o, V3 d, float tmax, int N, float jitter, bool cheap) {
  CloudOut out{v3(0.0f), 1.0f, 0.0f};
  float ho = alt_flat(o);
  float ta, tb;
  if (!cloud_segment(o, d, tmax, ho, &ta, &tb)) return out;
  float fade_start = 70.0f + 1.5f * fmaxf(ho - cP.cloud_top, 0.0f);  // seen from high up, clouds are far but not grazing
  float c = dot(d, cP.sun_dir);
  float wsum = 0.0f, dsum = 0.0f;
  float ph[CLOUD_ORDERS];
  V3 amb_top, amb_bot;
  bool lit = false;
  int age = 0;
  float od = 0.0f;
  const float pix = cheap ? 0.006f : cP.hq ? 0.002f : 0.003f;  // the finest step, for the distance
  const float least = cheap ? 0.08f : cP.hq ? 0.015f : 0.025f;
  // every step is scaled by the ray's own random number, so the rays of a pixel do not all
  // sample the same shells around a cloud
  const float grow = 4.0f / N;
  const float stretch = 0.75f + 0.5f * jitter;
  float s = ta + jitter * fmaxf(least, pix * ta);
  // coverage changes slowly: taken every 2 km from ta, and between those along a line (held
  // from one to the next, it cut the clouds along contours)
  const float COV_KM = 2.0f;
  int node = -2;
  float cov0 = 0.0f, cov1 = 0.0f;
  for (int k = 0; k < N && s < tb; k++) {
    V3 p = o + d * s;
    float h = alt_flat(p);
    float along = (s - ta) * (1.0f / COV_KM);
    int at = (int)along;
    if (at != node) {
      cov0 = at == node + 1 ? cov1 : cloud_cov(o + d * (ta + at * COV_KM));
      cov1 = cloud_cov(o + d * (ta + (at + 1) * COV_KM));
      node = at;
    }
    float cov = mixf(cov0, cov1, along - at);
    // the steps lengthen as they are used up, so a ray that skims along a cloud still gets past it
    float fine = fmaxf(least, pix * s) * (1.0f + grow * k);
    if (cov <= 0.01f) {
      s += fmaxf(1.0f, fine) * stretch;
      continue;
    }
    CloudEnv e = cloud_env(p, h, cov);
    float reach = cloud_reach(e) + (cheap ? 0.0f : 0.42f * CLOUD_DETAIL);
    if (e.d < -reach) {
      age = 0;
      s += fmaxf(fine, 0.8f * (-e.d - reach) + fine) * stretch;
      continue;
    }
    float dist = cloud_body(p, h, e), body = dist;
    if (!cheap && s < 60.0f && dist > -0.4f * CLOUD_DETAIL) dist = cloud_eroded(p, h, dist, e.scale, s < 8.0f && out.T > 0.3f);
    if (dist <= 0.0f) {
      age = 0;  // the next cloud's light is its own
      s += fmaxf(fine, -0.6f * dist) * stretch;
      continue;
    }
    float ds = fmaxf(fine, 0.03f + 0.25f * dist) * stretch;
    float sig = cloud_sigma(dist, h);
    if (s > fade_start) sig *= __expf(-(s - fade_start) * (1.0f / 40.0f));
    if (!lit) {
      lit = true;
      cloud_phases(c, ph);
      amb_top = sky_lookup(v3(0, 1, 0)) * 1.1f;
      amb_bot = sky_lookup(normalize(v3(0.3f, 0.15f, 0.2f))) * 0.5f;
    }
    // the light march is the expensive part; past the surface it changes slowly
    if (age++ % (cP.hq ? 2 : 3) == 0) {
      float u = jitter * 7.0f + 0.618f * age;
      od = cloud_light_od(p, cov, cheap ? 4 : 5, u - floorf(u));
    }
    float S = cloud_scatter_ph(ph, od);
    // light that has scattered many times: it leaves a thick cloud by diffusion, which falls
    // off with the depth it crossed and not with its exponential, so a cloud's shaded side
    // and base stay grey and not black
    S += (0.45f / (4.0f * PI_F)) / (1.0f + 0.2f * od);
    // "powder": the rim of a lump with no cloud between it and the sun lacks
    // the light scattered out of the cloud behind it, so lumps facing the sun
    // get darker outlines; looking toward the sun the silver lining wins
    float powder = 1.0f - 0.5f * __expf(-14.0f * dist) * sat(0.8f - 0.8f * c);
    // sky light from above, less of it the deeper under the cloud's top, and from the horizon
    // and the ground below
    V3 amb = amb_top * (0.15f + 0.85f * __expf(-1.6f * fmaxf(e.up, 0.0f) - 5.0f * dist)) + amb_bot * 0.6f;
    // the crowns of the billows see more of the light around them than the creases between them
    float crown = 1.4f * (body - e.d) + 4.5f * (dist - body);
    amb = amb * clampf(0.8f + 1.3f * crown, 0.3f, 1.35f);
    V3 Lin = sun_at(p) * (S * 4.0f * PI_F * 0.52f * powder * clampf(0.9f + 0.5f * crown, 0.5f, 1.15f)) + amb;
    float st = __expf(-sig * ds);
    float w = out.T * (1.0f - st);
    out.L += Lin * w;
    wsum += w;
    dsum += w * s;
    out.T *= st;
    s += ds;
    // nearly opaque: the rest of the cloud adds what this step's light would,
    // and the march ends (cheaper than walking on to T < 0.03)
    if (out.T < (cP.hq ? 0.01f : 0.05f)) {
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

// ---------------------------------------------------------------- volumes and map

__device__ __forceinline__ float vhash3(int x, int y, int z, int period, uint32_t seed) {
  x = ((x % period) + period) % period;
  y = ((y % period) + period) % period;
  z = ((z % period) + period) % period;
  return u01(hash4((uint32_t)x, (uint32_t)y, (uint32_t)z, seed));
}
__device__ float vnoise3(V3 p, int period, uint32_t seed) {
  int ix = (int)floorf(p.x), iy = (int)floorf(p.y), iz = (int)floorf(p.z);
  float fx = p.x - ix, fy = p.y - iy, fz = p.z - iz;
  fx = fx * fx * (3 - 2 * fx); fy = fy * fy * (3 - 2 * fy); fz = fz * fz * (3 - 2 * fz);
  float c[8];
  for (int k = 0; k < 8; k++) c[k] = vhash3(ix + (k & 1), iy + ((k >> 1) & 1), iz + (k >> 2), period, seed);
  float x00 = mixf(c[0], c[1], fx), x10 = mixf(c[2], c[3], fx), x01 = mixf(c[4], c[5], fx), x11 = mixf(c[6], c[7], fx);
  return mixf(mixf(x00, x10, fy), mixf(x01, x11, fy), fz);
}
// Squared distance to the nearest of one random point per cell.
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
  return best;
}
// Round bumps (a paraboloid around each point) with creases where they meet.
__device__ __forceinline__ float billow3(V3 p, int freq, uint32_t seed) { return sat(1.0f - worley3(p * (float)freq, freq, seed)); }

// One voxel of the billows (CLOUD_VOL_KM across: bumps of 875, 440 and 220 m) and of the detail
// (CLOUD_DET_KM: 220, 110 and 55 m).
__device__ float cloud_voxel(int x, int y, int z) {
  V3 p = v3((x + 0.5f) / CLOUD_N, (y + 0.5f) / CLOUD_N, (z + 0.5f) / CLOUD_N);
  // large soft noise first, so the bumps do not all stand at one height
  float soft = 0.6f * vnoise3(p * 5.0f, 5, 11u) + 0.4f * vnoise3(p * 11.0f, 11, 12u);
  // and bend the lattice of the bumps with it
  p = p + v3(vnoise3(p * 9.0f, 9, 21u) - 0.5f, vnoise3(p * 9.0f, 9, 22u) - 0.5f, vnoise3(p * 9.0f, 9, 23u) - 0.5f) * 0.05f;
  float b = billow3(p, 8, 101u) * 0.55f + billow3(p, 16, 202u) * 0.26f + billow3(p, 32, 303u) * 0.11f;
  return sat((b * (0.78f / 0.92f) + 0.35f * (soft - 0.5f) + 0.05f - 0.3f) * 2.0f);
}
__device__ float cloud_detail_voxel(int x, int y, int z) {
  V3 p = v3((x + 0.5f) / CLOUD_N, (y + 0.5f) / CLOUD_N, (z + 0.5f) / CLOUD_N);
  p = p + v3(vnoise3(p * 7.0f, 7, 31u) - 0.5f, vnoise3(p * 7.0f, 7, 32u) - 0.5f, vnoise3(p * 7.0f, 7, 33u) - 0.5f) * 0.09f;
  return sat(((billow3(p, 8, 404u) * 0.5f + billow3(p, 16, 505u) * 0.3f + billow3(p, 32, 606u) * 0.17f) * (0.85f / 0.97f) - 0.3f) * 2.0f);
}

// Tiling value noise of the map, 0..1.
__device__ float cloud_map_noise(V2 p, int freq, uint32_t seed) { return vnoise3(v3(p.x * freq, 0.5f, p.y * freq), freq, seed); }

// The same with px by pz cells to the tile.
__device__ float cloud_strand(V2 p, int px, int pz, uint32_t seed) {
  V2 q = v2(p.x * px, p.y * pz);
  int ix = (int)floorf(q.x), iz = (int)floorf(q.y);
  float fx = q.x - ix, fz = q.y - iz;
  fx = fx * fx * (3 - 2 * fx); fz = fz * fz * (3 - 2 * fz);
  float c[4];
  for (int k = 0; k < 4; k++) {
    int x = ix + (k & 1), z = iz + (k >> 1);
    c[k] = u01(hash4((uint32_t)(((x % px) + px) % px), 0u, (uint32_t)(((z % pz) + pz) % pz), seed));
  }
  return mixf(mixf(c[0], c[1], fx), mixf(c[2], c[3], fx), fz);
}

// One texel of the map of cells, CLOUD_TILE_KM across: the strength of the strongest cell here
// (falling off from its middle as a paraboloid, so that whatever exceeds the coverage's
// threshold is a dome), its radius in km, its height for its width, and the cirrus above.
__device__ V4 cloud_map_texel(int x, int y) {
  V2 p = v2((x + 0.5f) / CLOUD_MAP_N, (y + 0.5f) / CLOUD_MAP_N);
  V2 q = p + v2(cloud_map_noise(p, 28, 41u) - 0.5f + 0.5f * (cloud_map_noise(p, 64, 43u) - 0.5f),
                cloud_map_noise(p, 28, 42u) - 0.5f + 0.5f * (cloud_map_noise(p, 64, 44u) - 0.5f)) * 0.016f;
  float sum = 0.0f, all = 0.0f, rad = 0.0f, tall = 0.0f;
  const float K = 14.0f;  // the radius and height pass from one cell to the next more softly, or a cliff stands between them
  int freq = 17;  // cells across the tile: 3.3 km apart, then 1.6, 0.8 and 0.4
  for (int l = 0; l < 4; l++, freq *= 2) {
    float S = CLOUD_TILE_KM / freq;
    V2 g = q * (float)freq;
    int ix = (int)floorf(g.x), iy = (int)floorf(g.y);
    for (int k = 0; k < 9; k++) {
      int cx = ix + k % 3 - 1, cy = iy + k / 3 - 1;
      float hx = vhash3(cx, l, cy, freq, 51u), hy = vhash3(cx, l, cy, freq, 52u), hs = vhash3(cx, l, cy, freq, 53u), hr = vhash3(cx, l, cy, freq, 54u);
      V2 m = v2(cx + 0.15f + 0.7f * hx, cy + 0.15f + 0.7f * hy);
      float R = S * (0.6f + 0.35f * hr);
      // small cells crowd where a slow noise is high and are missing elsewhere
      float crowd = cloud_map_noise(m * (1.0f / freq), 9, 61u);
      float str = hs * (l == 0 ? 1.0f : 0.25f + 0.85f * smoothstepf(0.35f, 0.75f, crowd)) * (1.0f - 0.08f * l);
      V2 dd = (g - m) * (S / R);
      float v = fmaxf(str - (dd.x * dd.x + dd.y * dd.y), -5.0f), w = expf(8.0f * v);
      sum += expf(K * v);
      all += w;
      rad += w * R;
      tall += w * (0.75f + 0.6f * vhash3(cx, l, cy, freq, 55u)) * (l < 2 ? 1.0f : 0.6f);
    }
  }
  // the domes grow turrets and lobes
  float lobes = 0.75f * sat(1.0f - worley3(v3(q.x * 38.0f, 0.5f, q.y * 38.0f), 38, 71u)) + 0.25f * sat(1.0f - worley3(v3(q.x * 83.0f, 0.5f, q.y * 83.0f), 83, 74u));
  // the cirrus' streaks: noise drawn out along x, bent, with finer strands across it
  V2 b = p + v2(0.0f, 0.035f * (cloud_map_noise(p, 6, 81u) - 0.5f) + 0.012f * (cloud_map_noise(p, 17, 82u) - 0.5f));
  float fib = 0.0f, amp = 0.5f;
  for (int o = 0, fx = 5, fz = 24; o < 5; o++, fx *= 2, fz *= 2, amp *= 0.62f)
    fib += amp * (cloud_strand(b, fx, fz, 90u + o) - 0.5f);
  float ci = smoothstepf(-0.12f, 0.5f, fib + 0.5f * (cloud_map_noise(p, 7, 83u) - 0.5f));
  return v4(logf(fmaxf(sum, 1e-30f)) / K - 0.26f + 0.36f * (lobes - 0.55f), rad / all, tall / all, ci);
}
